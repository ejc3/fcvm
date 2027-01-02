pub mod cargo_layout;
pub mod cgroup;
pub mod cli;
pub mod commands;
pub mod companion;
pub mod confine;
pub mod firecracker;
pub mod fleet;
pub mod gpu;
pub mod guest_protocols;
pub mod health;
pub mod hypervisor;
pub mod image_archive;
pub mod kvm_trace;
pub mod netpool;
pub mod network;
pub mod paths;
pub mod proxy;
pub mod ready_notice;
pub mod reclaim;
pub mod remote;
pub mod runtime_dir;
pub mod setup;
pub mod state;
pub mod stdio;
pub mod storage;
pub mod store_buckets;
pub mod sweep;
#[cfg(test)]
mod test_child;
#[cfg(test)]
mod test_env;
#[cfg(test)]
mod test_ports;
pub mod tls_provider;
pub mod uffd;
pub mod utils;
pub mod version_cache;
pub mod volume;

/// Get total host memory in MiB from /proc/meminfo.
pub fn host_memory_mib() -> Option<u32> {
    std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        s.lines()
            .find(|l| l.starts_with("MemTotal:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .map(|kb| (kb / 1024) as u32)
    })
}
