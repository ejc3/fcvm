use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::client::legacy::Client;
use hyperlocal::{UnixClientExt, Uri as UnixUri};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tracing::warn;

use super::config::BalloonDevice;

/// Firecracker API client for managing VMs via HTTP over Unix socket
#[derive(Debug, Clone)]
pub struct FirecrackerClient {
    socket_path: PathBuf,
    client: Client<hyperlocal::UnixConnector, Full<Bytes>>,
    /// Timeout for individual API requests
    request_timeout: Duration,
}

/// Default timeout for Firecracker API requests.
/// Firecracker API calls are local Unix socket RPCs and should complete quickly.
/// 30s is generous — if an API call takes this long, Firecracker is stuck.
pub(crate) const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

impl FirecrackerClient {
    pub fn new(socket_path: PathBuf) -> Result<Self> {
        let client = Client::unix();
        Ok(Self {
            socket_path,
            client,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        })
    }

    /// The API socket this client talks to.
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }

    /// Return a clone with a different request timeout.
    /// Use for long-running operations like snapshot create/load.
    pub fn with_timeout(&self, timeout: Duration) -> Self {
        Self {
            socket_path: self.socket_path.clone(),
            client: self.client.clone(),
            request_timeout: timeout,
        }
    }

    /// Build Unix socket URI for Firecracker API
    fn uri(&self, path: &str) -> hyper::Uri {
        UnixUri::new(&self.socket_path, path).into()
    }

    /// Send one request and read the whole reply. The deadline covers the reply's
    /// body as well as its head, so a VMM that sends the head and then stalls fails
    /// the call at the deadline.
    async fn request(
        &self,
        method: Method,
        path: &str,
        json: Option<String>,
    ) -> Result<(StatusCode, Bytes)> {
        let mut req = Request::builder()
            .method(method.clone())
            .uri(self.uri(path));
        if json.is_some() {
            req = req.header("Content-Type", "application/json");
        }
        let req = req.body(Full::new(Bytes::from(json.unwrap_or_default())))?;

        let reply = tokio::time::timeout(self.request_timeout, async {
            let resp = self.client.request(req).await?;
            let status = resp.status();
            let body = resp.into_body().collect().await?.to_bytes();
            anyhow::Ok((status, body))
        })
        .await;
        match reply {
            Ok(reply) => reply,
            Err(_) => {
                for thread in super::threads::behind(&self.socket_path).await {
                    warn!("Firecracker gave no answer to {method} {path}: {thread}");
                }
                anyhow::bail!(
                    "Firecracker API {} {} timed out after {:?}",
                    method,
                    path,
                    self.request_timeout
                )
            }
        }
    }

    /// Send a JSON body. Firecracker answers 204 (or 200) when it accepts one.
    async fn send_json<T: Serialize>(&self, method: Method, path: &str, body: &T) -> Result<()> {
        let json = serde_json::to_string(body)?;
        let (status, reply) = self.request(method, path, Some(json)).await?;
        if status != StatusCode::NO_CONTENT && status != StatusCode::OK {
            return Err(ApiRefusal::new(status, &reply).into());
        }
        Ok(())
    }

    /// Make a PUT request
    async fn put<T: Serialize>(&self, path: &str, body: &T) -> Result<()> {
        self.send_json(Method::PUT, path, body).await
    }

    /// Make a PATCH request
    async fn patch<T: Serialize>(&self, path: &str, body: &T) -> Result<()> {
        self.send_json(Method::PATCH, path, body).await
    }

    /// Make a GET request and parse the JSON body of the reply
    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let (status, reply) = self.request(Method::GET, path, None).await?;
        if status != StatusCode::OK {
            return Err(ApiRefusal::new(status, &reply).into());
        }
        serde_json::from_slice(&reply)
            .with_context(|| format!("parsing the reply to Firecracker API GET {path}"))
    }

    /// Configure boot source (kernel + optional initrd)
    pub async fn set_boot_source(&self, config: BootSource) -> Result<()> {
        self.put("/boot-source", &config).await
    }

    /// Configure machine (vCPU, memory)
    pub async fn set_machine_config(&self, config: MachineConfig) -> Result<()> {
        self.put("/machine-config", &config).await
    }

    /// Ask KVM for SVE in the vCPUs (arm64), before the start.
    pub async fn enable_sve(&self) -> Result<()> {
        // KVM_ARM_VCPU_SVE is bit 4 of the vCPU's features; x leaves a bit as Firecracker has it.
        let features =
            serde_json::json!({ "vcpu_features": [{ "index": 0, "bitmap": "0b1xxxx" }] });
        self.put("/cpu-config", &features).await
    }

    /// Add a drive (rootfs or data disk)
    pub async fn add_drive(&self, drive_id: &str, config: Drive) -> Result<()> {
        self.put(&format!("/drives/{}", drive_id), &config).await
    }

    /// Attach a virtio-pmem device backed by a host file (PUT /pmem/{id})
    pub async fn put_pmem(&self, config: Pmem) -> Result<()> {
        self.put(&format!("/pmem/{}", config.id), &config).await
    }

    /// Update an existing drive configuration (e.g., host path) after snapshot load
    pub async fn patch_drive(&self, drive_id: &str, patch: DrivePatch) -> Result<()> {
        self.patch(&format!("/drives/{}", drive_id), &patch).await
    }

    /// Add a network interface
    pub async fn add_network_interface(
        &self,
        iface_id: &str,
        config: NetworkInterface,
    ) -> Result<()> {
        self.put(&format!("/network-interfaces/{}", iface_id), &config)
            .await
    }

    /// Configure MMDS (metadata service)
    pub async fn set_mmds_config(&self, config: MmdsConfig) -> Result<()> {
        self.put("/mmds/config", &config).await
    }

    /// Put data into MMDS (replaces entire MMDS content)
    pub async fn put_mmds(&self, data: serde_json::Value) -> Result<()> {
        self.put("/mmds", &data).await
    }

    /// Patch data into MMDS (merges with existing MMDS content)
    pub async fn patch_mmds(&self, data: serde_json::Value) -> Result<()> {
        self.patch("/mmds", &data).await
    }

    /// Create a snapshot
    pub async fn create_snapshot(&self, config: SnapshotCreate) -> Result<()> {
        self.put("/snapshot/create", &config).await
    }

    /// Load a snapshot
    pub async fn load_snapshot(&self, config: SnapshotLoad) -> Result<()> {
        self.put("/snapshot/load", &config).await
    }

    /// Perform an action (InstanceStart, SendCtrlAltDel, etc.)
    pub async fn put_action(&self, action: InstanceAction) -> Result<()> {
        self.put("/actions", &action).await
    }

    /// Change VM state (Pause/Resume)
    pub async fn patch_vm_state(&self, state: VmState) -> Result<()> {
        self.patch("/vm", &state).await
    }

    /// Configure balloon device
    pub async fn set_balloon(&self, config: Balloon) -> Result<()> {
        self.put("/balloon", &config).await
    }

    /// Update balloon statistics polling interval
    pub async fn update_balloon_stats(&self, config: BalloonStatsUpdate) -> Result<()> {
        self.patch("/balloon/statistics", &config).await
    }

    /// Set the target size of the balloon device. Firecracker answers 400 when the
    /// VM has no balloon device, when the guest never activated the device, and when
    /// the target is above the guest's memory.
    pub async fn patch_balloon(&self, update: BalloonUpdate) -> Result<()> {
        self.patch("/balloon", &update).await
    }

    /// Target and current size of the balloon device. Firecracker answers 400 when
    /// the VM has no balloon device, when the device was attached with statistics
    /// off (fcvm attaches it with statistics on), and before the VM has booted.
    pub async fn balloon_stats(&self) -> Result<BalloonStats> {
        self.get("/balloon/statistics").await
    }

    /// The VM's balloon device, or None when the VM has none: its target and
    /// whether it offers free page reporting, from one `GET /vm/config`. That call
    /// answers 200 either way and reports the device as it is now: at the target it
    /// was restored with, or the one set since. No device is a null `balloon` member
    /// or none at all. A refusal is an error, and so is a device that does not say
    /// its target.
    pub async fn balloon_device(&self) -> Result<Option<BalloonDevice>> {
        let config: VmConfig = self.get("/vm/config").await?;
        Ok(config.balloon.map(|balloon| BalloonDevice {
            target_mib: balloon.amount_mib,
            free_page_reporting: balloon.free_page_reporting,
        }))
    }

    /// What decides how the VM's memory is saved, from one `GET /vm/config`.
    pub async fn memory_facts(&self) -> Result<MemoryFacts> {
        let config: VmConfig = self.get("/vm/config").await?;
        Ok(MemoryFacts {
            tracks_dirty_pages: config.machine_config.track_dirty_pages,
            balloon: config.balloon.is_some(),
            anonymous: config
                .machine_config
                .mem_backend
                .is_none_or(|backend| backend.backend_type == "Uffd"),
        })
    }

    /// The version of the VMM that runs the VM, which can be an older build than the binary at
    /// its path.
    pub async fn version(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Version {
            firecracker_version: String,
        }
        let version: Version = self.get("/version").await?;
        Ok(version.firecracker_version)
    }

    /// Target of the VM's balloon device in MiB, or None when the VM has no balloon
    /// device. See `balloon_device`.
    pub async fn balloon_target_mib(&self) -> Result<Option<u32>> {
        Ok(self.balloon_device().await?.map(|device| device.target_mib))
    }

    /// Configure entropy device (virtio-rng)
    pub async fn set_entropy_device(&self, config: EntropyDevice) -> Result<()> {
        self.put("/entropy", &config).await
    }

    /// Configure vsock device for host-guest communication
    /// Attach a passthrough device to the running VM (`PUT /device-passthrough/{id}`
    /// after boot, ejc3/firecracker agent/vfio-passthrough-hotplug). The guest must
    /// rescan its PCI bus to find it.
    pub async fn attach_passthrough(&self, device: &DevicePassthrough) -> Result<()> {
        self.put(&format!("/device-passthrough/{}", device.id), device)
            .await
            .with_context(|| {
                format!(
                    "attaching passthrough device {} ({})",
                    device.id, device.sbdf
                )
            })
    }

    /// Detach a passthrough device from the running VM (`DELETE /device-passthrough/{id}`).
    /// The guest must have removed the device first.
    pub async fn detach_passthrough(&self, id: &str) -> Result<()> {
        let path = format!("/device-passthrough/{id}");
        let (status, reply) = self.request(Method::DELETE, &path, None).await?;
        if status != StatusCode::NO_CONTENT && status != StatusCode::OK {
            return Err(anyhow::Error::from(ApiRefusal::new(status, &reply))
                .context(format!("detaching passthrough device {id}")));
        }
        Ok(())
    }

    /// Start to copy guest memory to the file of a snapshot that will be created while the VM
    /// runs (`copy-ahead` in the build's version). The answer comes at once.
    pub async fn start_copy_ahead(&self, snapshot_type: &str, mem_file_path: &str) -> Result<()> {
        let params = serde_json::json!({
            "snapshot_type": snapshot_type,
            "mem_file_path": mem_file_path,
        });
        self.put("/snapshot/copy-ahead", &params).await
    }

    /// Where that copy is.
    pub async fn copy_ahead(&self) -> Result<CopyAhead> {
        self.get("/snapshot/copy-ahead").await
    }

    /// End that copy, if there is one. The next snapshot is as if it had never been.
    pub async fn cancel_copy_ahead(&self) -> Result<()> {
        let path = "/snapshot/copy-ahead";
        let (status, reply) = self.request(Method::DELETE, path, None).await?;
        if status != StatusCode::NO_CONTENT {
            return Err(ApiRefusal::new(status, &reply).into());
        }
        Ok(())
    }

    pub async fn set_vsock(&self, config: Vsock) -> Result<()> {
        self.put("/vsock", &config).await
    }
}

/// A reply whose status says Firecracker did not do what was asked. A caller that
/// treats a refusal differently from a timeout or a dead VMM finds it in the error
/// chain.
#[derive(Debug)]
pub struct ApiRefusal {
    pub status: StatusCode,
    pub reply: String,
}

impl ApiRefusal {
    fn new(status: StatusCode, reply: &[u8]) -> Self {
        Self {
            status,
            reply: String::from_utf8_lossy(reply).into_owned(),
        }
    }

    /// Whether Firecracker answered 400: it understood the request and refused it.
    pub fn is_bad_request(&self) -> bool {
        self.status == StatusCode::BAD_REQUEST
    }
}

impl std::fmt::Display for ApiRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Firecracker API error: {} - {}", self.status, self.reply)
    }
}

impl std::error::Error for ApiRefusal {}

// API data structures

#[derive(Debug, Serialize, Deserialize)]
pub struct BootSource {
    pub kernel_image_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initrd_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_args: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MachineConfig {
    pub vcpu_count: u8,
    pub mem_size_mib: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smt: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_dirty_pages: Option<bool>,
    /// Guest memory backing: "2M" (hugetlbfs), "Transparent" (MADV_HUGEPAGE), or None (4 KiB)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub huge_pages: Option<String>,
    /// Allocate and map all guest memory before the vCPUs start (`prefault` in the version)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefault_memory: Option<bool>,
}

/// Where Firecracker serves a drive's queue.
///
/// Firecracker's VMM thread serves every device that has no thread of its own: vsock (and so
/// every FUSE volume), the network, and, by default, each drive. Its synchronous drive engine
/// writes inside that thread, so while a guest writes out its page cache the thread sits in
/// `write` and a volume operation of the guest waits behind it: measured in a nested guest
/// whose disk file is on a FUSE volume, operations of 50 ms or more summed to 8.1 to 10.0 s
/// over one 700 MiB write-out, the longest 0.8 to 2.1 s, and to 0.9 to 1.5 s (longest 0.10 to
/// 0.15 s) with the queue on a worker thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveQueue {
    /// Each of this many queues on a worker thread of the drive's own (`num_queues`; Firecracker
    /// names queue N's thread `fc_qN_<drive id>`). Only a build whose version says
    /// `block-queues` takes the field.
    Workers(u16),
    /// On the VMM thread: what a build that does not take the field does.
    VmmThread,
}

impl DriveQueue {
    /// The same place with `count` queues, for a VM launched with `--drive-queues`. An error for
    /// a build that takes no queue count, which would serve one queue without a word.
    pub fn with_count(self, count: u16) -> Result<Self> {
        match self {
            Self::Workers(_) => Ok(Self::Workers(count)),
            Self::VmmThread if count == 1 => Ok(self),
            Self::VmmThread => anyhow::bail!(
                "--drive-queues {count} needs a Firecracker whose --version says block-queues"
            ),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Drive {
    pub drive_id: String,
    pub path_on_host: String,
    pub is_root_device: bool,
    pub is_read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partuuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiter>,
    /// The drive's queue count. Set, the queues are served by worker threads; left out, the
    /// one queue is served by the VMM thread. Firecracker's drive config refuses a field it
    /// does not know, so this is sent only to a build that takes it ([`DriveQueue`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_queues: Option<u16>,
    /// The guest may give back blocks it no longer uses (`fstrim`, `mount -o discard`), and
    /// Firecracker punches a hole there in the drive's file. Sent for a writable drive only,
    /// and only to a build that takes it (`firecracker_takes_discard`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discard: Option<bool>,
}

impl Drive {
    /// The config of a drive, the only place one is built: every drive fcvm attaches takes
    /// its queue's place from the binary it is attached to, and offers the guest discard when
    /// that binary takes the field (`takes_discard`) and the drive can be written.
    pub fn new(
        drive_id: String,
        path_on_host: String,
        is_root_device: bool,
        is_read_only: bool,
        queue: DriveQueue,
        takes_discard: bool,
    ) -> Self {
        Drive {
            drive_id,
            path_on_host,
            is_root_device,
            is_read_only,
            partuuid: None,
            rate_limiter: None,
            num_queues: match queue {
                DriveQueue::Workers(count) => Some(count),
                DriveQueue::VmmThread => None,
            },
            discard: (takes_discard && !is_read_only).then_some(true),
        }
    }
}

/// Body of `PUT /pmem/{id}`. Firecracker's PmemConfig is `deny_unknown_fields`, so
/// this carries exactly its members; `id` must equal the id in the path.
#[derive(Debug, Serialize, Deserialize)]
pub struct Pmem {
    pub id: String,
    pub path_on_host: String,
    pub root_device: bool,
    pub read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiter>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct DrivePatch {
    pub drive_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_on_host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiter>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NetworkInterface {
    pub iface_id: String,
    pub host_dev_name: String,
    /// A queue of `host_dev_name` the VMM inherited, to use instead of attaching by name
    /// (ejc3/firecracker builds whose version says `tap-fd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_dev_fd: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rx_rate_limiter: Option<RateLimiter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_rate_limiter: Option<RateLimiter>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RateLimiter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<TokenBucket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ops: Option<TokenBucket>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TokenBucket {
    pub size: u64,
    pub refill_time: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MmdsConfig {
    pub version: String, // "V1" or "V2"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_interfaces: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv4_address: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SnapshotCreate {
    pub snapshot_path: String,
    /// The memory file. This or `mem_map_path` is given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_file_path: Option<String>,
    /// Save the VM's state alone, and write to this new file where guest memory is in the VMM
    /// (`crate::storage::guest_memory`). Only a build whose version says `mem-map` takes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_map_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_type: Option<String>, // "Full" or "Diff"
    /// A file of the guest's memory that holds every page the VMM does not have, for a Full
    /// snapshot of a VM a memory server backs: the VMM reads those pages from it and not
    /// through the userfaultfd. Only a build whose version says `save-base` takes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_mem_file_path: Option<String>,
    /// `false`: do not flush the snapshot's files, for one that does not outlive a reboot. The
    /// VMM flushes them when it is not told.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_snapshot_files: Option<bool>,
}

/// The copy of guest memory ahead of a snapshot.
#[derive(Debug, Deserialize)]
pub struct CopyAhead {
    pub state: CopyAheadState,
    pub rounds: Vec<CopyAheadRound>,
    /// Why it failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum CopyAheadState {
    None,
    Copying,
    Ready,
    Failed,
}

/// The guest goes on during a round, but for `pause_us` at its start.
#[derive(Debug, Deserialize)]
pub struct CopyAheadRound {
    pub bytes: u64,
    pub pause_us: u64,
    pub copy_us: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SnapshotLoad {
    pub snapshot_path: String,
    pub mem_backend: MemBackend,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_dirty_pages: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_vm: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_overrides: Option<Vec<NetworkOverride>>,
    /// Host UDS path for the restored vsock device (Firecracker 1.16.0 and later).
    /// Omitted when None, so older binaries never see the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vsock_override: Option<VsockOverride>,
    /// Host files the load opens drives from instead of the ones the snapshot names.
    /// Omitted when None, so a binary without the field never sees it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_overrides: Option<Vec<DriveOverride>>,
    /// Host PCI devices the load attaches to the paused VM before any vCPU runs
    /// (ejc3/firecracker agent/vfio-hotplug-v1.17.0 and later). Omitted when None, so a
    /// Firecracker without the field never sees it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_passthrough: Option<Vec<DevicePassthrough>>,
    /// The page size guest memory is restored with ("None" or "2M"), when it differs from the
    /// one the snapshot recorded. Omitted when None, so a binary without the field never sees
    /// it (ejc3/firecracker agent/vfio-uffd-populate has it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub huge_pages: Option<String>,
    /// The pages of guest memory to put in before the load answers
    /// (`crate::storage::prefault_list`). Only a build whose version says `prefault-list` takes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefault_list_path: Option<String>,
    /// Whether KVM maps every page of that list for the VM before the load answers. Only a build
    /// whose version says `prefault-map` takes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefault_list_map: Option<bool>,
}

/// One passthrough device in a snapshot load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePassthrough {
    pub id: String,
    /// Host PCI address, `SSSS:BB:DD.F`.
    pub sbdf: String,
}

impl DevicePassthrough {
    /// The load's device list for these host addresses, or None for none.
    pub fn for_gpus(sbdfs: &[String]) -> Option<Vec<DevicePassthrough>> {
        (!sbdfs.is_empty()).then(|| {
            sbdfs
                .iter()
                .enumerate()
                .map(|(i, sbdf)| DevicePassthrough {
                    id: format!("gpu{i}"),
                    sbdf: sbdf.clone(),
                })
                .collect()
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NetworkOverride {
    pub iface_id: String,
    pub host_dev_name: String,
    /// A queue of `host_dev_name` the VMM inherited, to use instead of attaching by name
    /// (ejc3/firecracker builds whose version says `tap-fd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_dev_fd: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VsockOverride {
    pub uds_path: String,
}

/// A drive the snapshot load opens from another host file (ejc3/firecracker builds
/// whose `--version` carries `+fcvm.drive-overrides`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveOverride {
    pub drive_id: String,
    pub path_on_host: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MemBackend {
    pub backend_path: String,
    pub backend_type: String, // "File" or "Uffd"
    /// File backend: the recorded write set Firecracker populates writable before the VM runs
    /// (`crate::storage::write_set`). Left out of the request when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_set_path: Option<String>,
    /// File backend: the parts of the memory file that hold only zeros, as offset and length
    /// (`crate::storage::SnapshotConfig::free_ranges`). Only a build whose version says
    /// `free-ranges` takes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_ranges: Option<Vec<[u64; 2]>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "action_type")]
pub enum InstanceAction {
    InstanceStart,
    SendCtrlAltDel,
    FlushMetrics,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmState {
    pub state: String, // "Paused" or "Resumed"
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Balloon {
    pub amount_mib: u32,
    pub deflate_on_oom: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats_polling_interval_s: Option<u32>,
    /// Free page reporting. Sent only when it is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_page_reporting: Option<bool>,
}

impl Balloon {
    /// The body of the `PUT /balloon` that attaches `device` before boot: at its
    /// target, deflating when the guest runs out of memory, with statistics every
    /// second (`GET /balloon/statistics` needs them on), and with free page
    /// reporting when the device has it on.
    pub fn attach(device: BalloonDevice) -> Self {
        Self {
            amount_mib: device.target_mib,
            deflate_on_oom: true,
            stats_polling_interval_s: Some(1),
            free_page_reporting: device.free_page_reporting.then_some(true),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BalloonStatsUpdate {
    pub stats_polling_interval_s: u32,
}

/// Body of `PATCH /balloon`: the target and nothing else. Firecracker refuses a
/// body with any other member, so the `Balloon` a device is attached with cannot be
/// sent here.
#[derive(Debug, Serialize, Deserialize)]
pub struct BalloonUpdate {
    pub amount_mib: u32,
}

/// The part of the `GET /balloon/statistics` reply fcvm reads. The reply also
/// carries page counts and the guest's memory counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalloonStats {
    /// Size the device was asked to reach, in MiB.
    pub target_mib: u32,
    /// Size the guest has given the device so far, in MiB.
    pub actual_mib: u32,
    /// The guest's total memory in bytes, from the statistics its balloon driver
    /// sends. Firecracker has it only once an active device has received
    /// statistics from its guest. It is not part of what `fcvm balloon` prints.
    #[serde(skip_serializing)]
    pub total_memory: Option<u64>,
}

/// The part of the `GET /vm/config` reply fcvm reads.
#[derive(Debug, Deserialize)]
struct VmConfig {
    /// The device's configuration. For a VM with no device the Firecracker builds
    /// fcvm pins send null (their reply serializes an `Option` with no skip), and
    /// a build that leaves the member out means the same: both read as None.
    #[serde(default)]
    balloon: Option<VmConfigBalloon>,
    #[serde(default, rename = "machine-config")]
    machine_config: VmConfigMachine,
}

/// The machine configuration as `GET /vm/config` reports it.
#[derive(Debug, Default, Deserialize)]
struct VmConfigMachine {
    #[serde(default)]
    track_dirty_pages: bool,
    #[serde(default)]
    mem_backend: Option<VmConfigMemBackend>,
}

/// Where the VM's memory came from. `GET /vm/config` leaves it out for a VM that was booted, and
/// older builds leave it out for every VM.
#[derive(Debug, Deserialize)]
struct VmConfigMemBackend {
    backend_type: String,
}

/// What decides how a VM's memory is saved. See [`FirecrackerClient::memory_facts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryFacts {
    pub tracks_dirty_pages: bool,
    pub balloon: bool,
    /// Whether the memory is anonymous, as far as the VMM says: the VM was booted, or a memory
    /// server copies pages to it. The memory of a restore from the file, or of a server in minor
    /// mode, maps a file.
    pub anonymous: bool,
}

/// A balloon device as `GET /vm/config` reports it.
#[derive(Debug, Deserialize)]
struct VmConfigBalloon {
    /// Target size in MiB.
    amount_mib: u32,
    /// Whether the device offers free page reporting.
    free_page_reporting: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EntropyDevice {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiter>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Vsock {
    /// Guest CID (must be > 2, typically 3)
    pub guest_cid: u32,
    /// Path to Unix socket on host
    pub uds_path: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pmem body holds only members Firecracker's PmemConfig accepts: it is
    /// `deny_unknown_fields`, so any other member fails the whole PUT.
    #[test]
    fn put_pmem_body_carries_only_the_fields_firecracker_accepts() {
        let body = serde_json::to_value(Pmem {
            id: "pmem0".to_string(),
            path_on_host: "/mnt/fcvm-btrfs/pmem/cache.ext4".to_string(),
            root_device: false,
            read_only: true,
            rate_limiter: None,
        })
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "id": "pmem0",
                "path_on_host": "/mnt/fcvm-btrfs/pmem/cache.ext4",
                "root_device": false,
                "read_only": true,
            })
        );
    }

    /// A VM with no balloon device. The Firecracker builds fcvm pins send
    /// `"balloon": null`: their config reply serializes the `Option` as it is. A
    /// build that leaves the member out means the same, and both are "no device".
    /// A device that does not say its target is still not a reply fcvm can use.
    #[test]
    fn a_vm_config_reply_with_the_balloon_absent_or_null_means_no_device() {
        let target = |body: &str| {
            serde_json::from_str::<VmConfig>(body)
                .map(|config| config.balloon.map(|balloon| balloon.amount_mib))
                .map_err(|error| error.to_string())
        };
        assert_eq!(target(r#"{"drives":[]}"#), Ok(None), "the member is absent");
        assert_eq!(
            target(r#"{"balloon":null,"drives":[]}"#),
            Ok(None),
            "the member is null"
        );
        assert_eq!(
            target(
                r#"{"balloon":{"amount_mib":96,"deflate_on_oom":true,"free_page_reporting":false},"drives":[]}"#
            ),
            Ok(Some(96))
        );
        let no_target = target(r#"{"balloon":{"deflate_on_oom":true},"drives":[]}"#);
        assert!(
            no_target.is_err(),
            "a device that does not say its target was read as {no_target:?}"
        );
    }

    /// A drive for a build that takes a queue count asks for one queue, which Firecracker
    /// serves on a worker thread. A drive for any other build leaves the member out:
    /// Firecracker's drive config refuses a member it does not know, and without the
    /// member the queue is served by the VMM thread.
    #[test]
    fn a_drive_asks_for_a_worker_thread_only_of_a_build_that_has_them() {
        let drive = |queue| {
            serde_json::to_value(Drive::new(
                "rootfs".to_string(),
                "/data/rootfs.raw".to_string(),
                true,
                false,
                queue,
                false,
            ))
            .unwrap()
        };
        assert_eq!(
            drive(DriveQueue::Workers(1)),
            serde_json::json!({
                "drive_id": "rootfs",
                "path_on_host": "/data/rootfs.raw",
                "is_root_device": true,
                "is_read_only": false,
                "num_queues": 1,
            })
        );
        assert_eq!(
            drive(DriveQueue::VmmThread),
            serde_json::json!({
                "drive_id": "rootfs",
                "path_on_host": "/data/rootfs.raw",
                "is_root_device": true,
                "is_read_only": false,
            })
        );
        assert_eq!(drive(DriveQueue::Workers(8))["num_queues"], 8);
    }

    /// A guest can give a drive's free blocks back only when the drive offers discard.
    /// Firecracker refuses the member on a read-only drive, and a build before 1.17.0 does not
    /// know it, so neither is sent it.
    #[test]
    fn a_writable_drive_offers_discard_to_a_build_that_takes_it() {
        let discard = |is_read_only, takes_discard| {
            serde_json::to_value(Drive::new(
                "rootfs".to_string(),
                "/data/rootfs.raw".to_string(),
                true,
                is_read_only,
                DriveQueue::Workers(1),
                takes_discard,
            ))
            .unwrap()
            .get("discard")
            .cloned()
        };
        assert_eq!(discard(false, true), Some(serde_json::json!(true)));
        assert_eq!(discard(true, true), None, "a read-only drive");
        assert_eq!(discard(false, false), None, "a build that does not take it");
    }

    /// A build that takes no queue count would serve one queue and say nothing, so asking it
    /// for several is an error. One queue is what it has.
    #[test]
    fn several_queues_are_refused_for_a_build_that_takes_no_count() {
        assert_eq!(
            DriveQueue::Workers(1).with_count(8).unwrap(),
            DriveQueue::Workers(8)
        );
        assert_eq!(
            DriveQueue::VmmThread.with_count(1).unwrap(),
            DriveQueue::VmmThread
        );
        let error = DriveQueue::VmmThread.with_count(8).unwrap_err().to_string();
        assert!(error.contains("block-queues"), "{error}");
    }
}
