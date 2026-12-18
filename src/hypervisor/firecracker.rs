//! Firecracker backend.
//!
//! Implements [`Hypervisor`](super::Hypervisor) over the low-level
//! [`crate::firecracker`] API client + process manager ([`VmManager`]). Every method
//! is a direct delegation to the existing call, so routing the orchestration through
//! the trait is behavior-identical to the pre-trait code.
//!
//! The snapshot/restore path is Firecracker-specific and not part of the trait (P0).
//! That code reaches the concrete backend via [`Hypervisor::as_any`](super::Hypervisor::as_any)
//! / [`Hypervisor::as_any_mut`](super::Hypervisor::as_any_mut) and uses [`Self::client`],
//! [`Self::vm`], [`Self::vm_mut`].

use anyhow::Result;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use tokio::sync::mpsc;

use super::{Backend, Capabilities, DriveSpec, Hypervisor, NetIfaceSpec, PmemSpec, ProcessSpec};
use crate::firecracker::{api, BalloonDevice, FirecrackerClient, FirecrackerConfig, VmManager};

/// Guest CID for the host↔guest vsock device (host is always CID 2).
const GUEST_CID: u32 = 3;

/// Firecracker implementation of the [`Hypervisor`](super::Hypervisor) trait.
pub struct FirecrackerBackend {
    vm: VmManager,
    /// Host-side vsock Unix socket path, recorded when [`Hypervisor::set_vsock`] runs.
    vsock_path: Option<PathBuf>,
    /// Firecracker was spawned with its PCI transport on (`--enable-pci`).
    pci_transport: bool,
    /// Where the spawned binary serves a drive's queue, read from its version at spawn.
    drive_queue: api::DriveQueue,
    /// The spawned binary takes a drive's `discard`, read from its version at spawn.
    drive_discard: bool,
    /// The spawned binary.
    binary: PathBuf,
    /// The launch config has Firecracker prefault guest memory, which it does before it
    /// answers `InstanceStart`.
    prefault_memory: bool,
}

/// How long a boot that prefaults guest memory may take. On a host that has to write back and
/// drop its page cache first, a large guest needs minutes.
const PREFAULT_BOOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

impl FirecrackerBackend {
    /// Create a backend that will manage a fresh Firecracker process.
    pub fn new(
        vm_id: String,
        socket_path: PathBuf,
        log: crate::firecracker::vm::FirecrackerLog,
        decision: crate::confine::Decision,
    ) -> Self {
        Self {
            vm: VmManager::with_log(vm_id, socket_path, log, decision),
            vsock_path: None,
            pci_transport: false,
            drive_queue: api::DriveQueue::VmmThread,
            drive_discard: false,
            binary: PathBuf::new(),
            prefault_memory: false,
        }
    }

    /// Wrap an already-constructed [`VmManager`]. Used by the Firecracker-specific
    /// restore path, which builds and configures the `VmManager` itself before
    /// loading a snapshot.
    pub fn from_vm_manager(vm: VmManager) -> Self {
        Self {
            vm,
            vsock_path: None,
            pci_transport: false,
            drive_queue: api::DriveQueue::VmmThread,
            drive_discard: false,
            binary: PathBuf::new(),
            prefault_memory: false,
        }
    }

    /// Low-level Firecracker API client (Firecracker-only snapshot/restore path).
    pub fn client(&self) -> Result<&FirecrackerClient> {
        self.vm.client()
    }

    /// The underlying [`VmManager`] (Firecracker-only snapshot/restore path).
    pub fn vm(&self) -> &VmManager {
        &self.vm
    }

    /// The underlying [`VmManager`], mutably (Firecracker-only snapshot/restore path).
    pub fn vm_mut(&mut self) -> &mut VmManager {
        &mut self.vm
    }
}

#[async_trait::async_trait]
impl Hypervisor for FirecrackerBackend {
    fn backend(&self) -> Backend {
        Backend::Firecracker
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::firecracker()
    }

    fn vmm_log_path(&self) -> Option<&std::path::Path> {
        self.vm.log_path()
    }

    async fn spawn(&mut self, spec: &ProcessSpec) -> Result<()> {
        if let Some(name) = &spec.vm_name {
            self.vm.set_vm_name(name.clone());
        }
        if let Some(id) = &spec.namespace_id {
            self.vm.set_namespace(id.clone());
        }
        if let Some(pid) = spec.holder_pid {
            self.vm.set_holder_pid(pid);
        }
        if let Some(path) = &spec.user_namespace_path {
            self.vm.set_user_namespace_path(path.clone());
        }
        if let Some(path) = &spec.net_namespace_path {
            self.vm.set_net_namespace_path(path.clone());
        }
        // An empty list keeps what an earlier spawn set, as the fields below do: a relaunch
        // after a guest reboot passes a minimal spec.
        if !spec.keep_fds.is_empty() {
            self.vm.set_keep_fds(spec.keep_fds.clone());
        }
        if let Some(redirects) = &spec.mount_redirects {
            self.vm.set_mount_redirects(redirects.clone());
        }
        if spec.tap_owner.is_some() {
            self.vm.set_tap_owner(spec.tap_owner.clone());
        }
        self.pci_transport = crate::gpu::pci_transport_enabled(spec.extra_args.as_deref());
        self.drive_queue = crate::commands::common::firecracker_drive_queue(&spec.binary);
        self.drive_discard = crate::commands::common::firecracker_takes_discard(&spec.binary);
        self.binary = spec.binary.clone();
        self.vm
            .start(&spec.binary, None, spec.extra_args.as_deref())
            .await
    }

    fn pid(&self) -> Result<u32> {
        self.vm.pid()
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        self.vm.try_wait()
    }

    async fn wait(&mut self) -> Result<ExitStatus> {
        self.vm.wait().await
    }

    fn start_kill(&mut self) -> Result<()> {
        self.vm.start_kill()
    }

    async fn reap(&mut self) {
        self.vm.reap().await
    }

    async fn stream_console(&self, console_path: &Path) -> Result<mpsc::Receiver<String>> {
        self.vm.stream_console(console_path).await
    }

    fn console_line_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        self.vm.console_line_counter()
    }

    async fn apply_launch_config(
        &mut self,
        config: &FirecrackerConfig,
        runtime_boot_args: &str,
        track_dirty: bool,
    ) -> Result<()> {
        // Every drive of the VM gets the count: the root drive below, and those added after it.
        self.drive_queue = self
            .drive_queue
            .with_count(config.drive_queues.unwrap_or(1))?;
        self.prefault_memory = config.machine_config.prefault_memory;
        if self.prefault_memory {
            crate::commands::common::firecracker_must_prefault(&self.binary)?;
        }
        let client = self.vm.client()?;
        config
            .apply(
                client,
                runtime_boot_args,
                track_dirty,
                self.pci_transport,
                self.drive_queue,
                self.drive_discard,
            )
            .await
    }

    async fn add_drive(&mut self, drive: &DriveSpec) -> Result<()> {
        self.vm
            .client()?
            .add_drive(
                &drive.drive_id,
                api::Drive::new(
                    drive.drive_id.clone(),
                    drive.path_on_host.display().to_string(),
                    drive.is_root_device,
                    drive.is_read_only,
                    self.drive_queue,
                    self.drive_discard,
                ),
            )
            .await
    }

    async fn add_pmem(&mut self, pmem: &PmemSpec) -> Result<()> {
        self.vm
            .client()?
            .put_pmem(api::Pmem {
                id: pmem.id.clone(),
                path_on_host: pmem.path_on_host.display().to_string(),
                root_device: false,
                read_only: pmem.is_read_only,
                rate_limiter: None,
            })
            .await
    }

    async fn add_network_interface(&mut self, iface: &NetIfaceSpec) -> Result<()> {
        self.vm
            .client()?
            .add_network_interface(
                &iface.iface_id,
                api::NetworkInterface {
                    iface_id: iface.iface_id.clone(),
                    host_dev_name: iface.host_dev_name.clone(),
                    host_dev_fd: iface.host_dev_fd,
                    guest_mac: iface.guest_mac.clone(),
                    rx_rate_limiter: None,
                    tx_rate_limiter: None,
                },
            )
            .await
    }

    async fn configure_metadata_service(&mut self) -> Result<()> {
        self.vm
            .client()?
            .set_mmds_config(api::MmdsConfig {
                version: "V2".to_string(),
                network_interfaces: Some(vec!["eth0".to_string()]),
                ipv4_address: Some("169.254.169.254".to_string()),
            })
            .await
    }

    async fn set_vsock(&mut self, guest_cid: u32, uds_path: &Path) -> Result<()> {
        // Remove any stale host-side vsock socket left by a prior Firecracker child so
        // the new one can bind it (a reboot relaunch reuses the same uds_path). This
        // removes ONLY the main uds_path socket — the per-port listener sockets
        // (uds_path_4999 / _4997) use their own paths and are untouched.
        let _ = std::fs::remove_file(uds_path);
        self.vsock_path = Some(uds_path.to_path_buf());
        self.vm
            .client()?
            .set_vsock(api::Vsock {
                guest_cid,
                uds_path: uds_path.display().to_string(),
            })
            .await
    }

    async fn publish_boot_plan(&mut self, plan: serde_json::Value) -> Result<()> {
        self.vm.client()?.put_mmds(plan).await
    }

    async fn add_entropy_device(&mut self) -> Result<()> {
        self.vm
            .client()?
            .set_entropy_device(api::EntropyDevice { rate_limiter: None })
            .await
    }

    async fn add_balloon(&mut self, device: BalloonDevice) -> Result<()> {
        self.vm
            .client()?
            .set_balloon(api::Balloon::attach(device))
            .await
    }

    async fn boot(&mut self) -> Result<()> {
        let mut client = self.vm.client()?.clone();
        if self.prefault_memory {
            client = client.with_timeout(PREFAULT_BOOT_TIMEOUT);
        }
        client
            .put_action(api::InstanceAction::InstanceStart)
            .await?;
        // Firecracker installs the seccomp filters as the VM starts: a confined VMM is
        // checked here, before the boot is reported.
        self.vm.verify_confined().await
    }

    async fn pause(&self) -> Result<()> {
        self.vm
            .client()?
            .patch_vm_state(api::VmState {
                state: "Paused".to_string(),
            })
            .await
    }

    async fn resume(&self) -> Result<()> {
        self.vm
            .client()?
            .patch_vm_state(api::VmState {
                state: "Resumed".to_string(),
            })
            .await
    }

    fn vsock_socket_path(&self) -> Option<&Path> {
        self.vsock_path.as_deref()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The default guest CID fcvm uses for the host↔guest vsock device.
pub const fn default_guest_cid() -> u32 {
    GUEST_CID
}
