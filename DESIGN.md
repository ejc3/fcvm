# FCVM - MicroVM Manager Design Specification (Pluggable Hypervisor Backends: Firecracker + Cloud Hypervisor)

## Table of Contents
1. [Overview](#overview)
2. [Requirements](#requirements)
3. [Architecture](#architecture)
4. [Core Components](#core-components)
5. [Networking](#networking)
6. [Storage & Cloning](#storage--cloning)
7. [VM Lifecycle](#vm-lifecycle)
8. [Guest Agent](#guest-agent)
9. [CLI Interface](#cli-interface)
10. [Implementation Details](#implementation-details)

---

## Overview

**fcvm** is a microVM manager designed to run Podman containers inside lightweight microVMs with lightning-fast cloning capabilities. It runs VMs behind a pluggable `Hypervisor` trait (`src/hypervisor/`) supporting two backends — **Firecracker** (default) and **Cloud Hypervisor** — selected with `--hypervisor firecracker|cloud-hypervisor` on `fcvm podman run`. It provides a simple CLI interface for spinning up isolated container environments with:

- **Full-featured VMs**: Filesystem access, outbound networking, port forwarding
- **Fast cloning**: Clone running VMs in <1s using snapshots and CoW disks
- **Flexible networking**: Both rootless and privileged modes
- **Process lifetime binding**: VM lifetime tied to controlling process
- **Resource configuration**: Configurable vCPU/memory with overcommit support

**Target Platform**: Linux only (requires KVM)

---

## Requirements

### Functional Requirements

1. **`fcvm podman run` Command**
   - Takes a Docker/Podman container image
   - Spins up a microVM (Firecracker or Cloud Hypervisor, via `--hypervisor`) running the container
   - Supports volume mounts via FUSE passthrough (host → guest)
   - Supports port forwarding (host → guest)
   - Process blocks until VM exits (hanging/foreground mode)
   - VM dies when process is killed (lifetime binding)

2. **`fcvm exec` Command**
   - Execute commands in running VMs
   - Supports running in guest OS or inside container (`-c` flag)
   - Interactive mode with stdin forwarding (`-i` flag)
   - TTY allocation for terminal apps (`-t` flag)

3. **`fcvm snapshot` Commands**
   - `fcvm snapshot create`: Create snapshot from running VM
   - `fcvm snapshot serve`: Start UFFD memory server for cloning
   - `fcvm snapshot run`: Spawn clone from memory server
   - `fcvm snapshot export`: Write a snapshot, with the image disk and pmem images it reads, as one archive
   - `fcvm snapshot import`: Install the snapshot in such an archive
   - Lightning-fast clone startup (<1 second)
   - Serves guest memory through a UFFD page fault handler; clones share clean pages only in minor mode (`--uffd-mode minor`)
   - Creates independent VM with its own networking

4. **Networking Modes**
   - **Rootless**: Works without root privileges using pasta (from passt)
   - **Privileged**: Uses iptables + TAP for better performance
   - **Routed**: IPv6 veth pairs with kernel routing at line rate (no userspace proxy)
   - **Port mapping**: `[HOSTIP:]HOSTPORT:GUESTPORT[/PROTO]` syntax
   - Support multiple ports, TCP/UDP protocols

5. **Volume Mounting**
   - Map local directories to guest filesystem
   - Support block devices, sshfs, and NFS modes
   - Read-only and read-write mounts

6. **Resource Configuration**
   - vCPU overcommit (more vCPUs than physical cores)
   - Memory overcommit with balloon device
   - Configurable memory ballooning

7. **Snapshot & Clone**
   - Save VM state at "warm" checkpoint (after container ready)
   - Fast restore from snapshot
   - CoW disks for instant cloning
   - Identity patching (MAC addresses, hostnames)

### Non-Functional Requirements

- **Performance**: Clone startup <1s
- **Isolation**: Full VM isolation via KVM (Firecracker or Cloud Hypervisor backends)
- **Compatibility**: Works with rootless Podman in guest
- **Portability**: Runs on bare metal or nested VMs (VM-in-VM)
- **Reliability**: Clean shutdown, resource cleanup

---

## Architecture

### High-Level Design

```
┌──────────────────────────────────────────────────────┐
│                  fcvm CLI (Host)                      │
│  ┌────────────┐  ┌──────────────┐  ┌─────────────┐  │
│  │ Networking │  │  Hypervisor  │  │  Storage &  │  │
│  │  Manager   │  │  Abstraction │  │  Snapshots  │  │
│  └────────────┘  └──────────────┘  └─────────────┘  │
│         │                │                 │          │
│         └────────────────┴─────────────────┘          │
│                          │                            │
└──────────────────────────┼────────────────────────────┘
                           │
                           ▼
              ┌────────────────────────┐
              │   Hypervisor Process   │
              │ (Firecracker / CH)     │
              │  (microVM)             │
              │  ┌──────────────────┐  │
              │  │   Linux Kernel   │  │
              │  │  ┌────────────┐  │  │
              │  │  │ fc-agent   │  │  │
              │  │  │     │      │  │  │
              │  │  │  Podman    │  │  │
              │  │  │     │      │  │  │
              │  │  │ Container  │  │  │
              │  │  └────────────┘  │  │
              │  └──────────────────┘  │
              └────────────────────────┘
```

### Component Breakdown

1. **fcvm CLI** (Rust)
   - Command-line interface
   - Orchestrates VM lifecycle
   - Manages networking, storage, snapshots
   - Streams logs and handles signals

2. **Hypervisor backend** (External binary, pluggable via `--hypervisor`)
   - Runs the microVM and manages VM resources (vCPU, memory, drives, network)
   - **Firecracker** (default): REST API over a Unix socket; boot metadata via MMDS
   - **Cloud Hypervisor**: REST API over the `--api-socket` Unix socket (`/api/v1/vm.create` + `vm.boot`); boot metadata served over vsock (boot-plan port 4995, no MMDS)
   - Selected behind the `Hypervisor` trait (`src/hypervisor/`); see Core Components for backend-specific details

3. **fc-agent** (Rust, runs in guest)
   - Fetches container configuration (boot plan) via MMDS (Firecracker) or vsock (Cloud Hypervisor)
   - Launches Podman with correct parameters
   - Streams container logs to host via vsock
   - Signals readiness to host

---

## Core Components

### 1. Firecracker API Client

**Location**: `fcvm/src/firecracker/api.rs`

Provides Rust interface to Firecracker REST API over Unix socket using `hyper` + `hyperlocal`.

**Key Functions**:
- `set_boot_source()` - Configure kernel + boot args
- `set_machine_config()` - Set vCPU, memory, SMT
- `add_drive()` - Attach rootfs and data disks
- `add_network_interface()` - Setup networking
- `set_mmds_config()` - Configure metadata service
- `put_mmds()` - Provide container plan to guest
- `create_snapshot()` - Save VM state
- `load_snapshot()` - Restore from snapshot
- `set_balloon()` - Configure memory balloon

**API Structures**:
```rust
struct BootSource {
    kernel_image_path: String,
    initrd_path: Option<String>,
    boot_args: Option<String>,
}

struct MachineConfig {
    vcpu_count: u8,
    mem_size_mib: u32,
    smt: Option<bool>,
    track_dirty_pages: Option<bool>,
}

struct Drive {
    drive_id: String,
    path_on_host: String,
    is_root_device: bool,
    is_read_only: bool,
}

struct NetworkInterface {
    iface_id: String,
    host_dev_name: String,  // TAP device
    guest_mac: Option<String>,
}
```

### 2. VM Manager

**Location**: `fcvm/src/firecracker/vm.rs`

Manages Firecracker process lifecycle.

**Responsibilities**:
- Spawn Firecracker process with correct args
- Wait for API socket to be ready
- Stream stdout/stderr to tracing logs
- Handle graceful shutdown
- Clean up resources (socket, processes)

**Key Functions**:
```rust
impl VmManager {
    async fn start(&mut self, firecracker_bin, config) -> Result<()>
    async fn wait(&mut self) -> Result<ExitStatus>
    async fn kill(&mut self) -> Result<()>
    async fn stream_console(&self, console_path) -> Result<Receiver<String>>
    fn client(&self) -> Result<&FirecrackerClient>
}
```

### 3. Networking Managers

**Location**: `fcvm/src/network/`

Three implementations based on execution mode.

#### Eligible published TCP ports reach guest loopback

**Location**: `fc-agent/src/network.rs::publish_to_loopback`

`--publish` delivers a packet to the guest's external interface. A guest service
listening on `0.0.0.0` receives it; one listening on `127.0.0.1` does not. fcvm
therefore DNATs each eligible published TCP port to `127.0.0.1:<port>` inside the
guest when containment, `route_localnet`, and that port's DNAT setup succeed.
Port 12345 is ineligible because it is fcvm's egress proxy, and a TCP port also
given to `--forward-localhost` is rejected before boot. A setup failure leaves
the existing wildcard- and guest-address publication path unchanged and logs
that loopback-only listeners are not reachable.

```text
host:P --publish--> guest eth0:P --DNAT--> 127.0.0.1:P --> the listener
```

**Why unconditional.** The rewrite breaks one case — a service bound to the
guest's own address (`10.0.2.100:P`), whose socket stops matching. Netfilter can
express the exception, `-m socket --nowildcard -j RETURN`, and the shipped guest
kernel **cannot run it**: Kata 6.12.47 has no `xt_socket`, and `/lib/modules`
holds the rootfs's module tree rather than the running kernel's, so no netfilter
match can be loaded at runtime. Inferring the exception in userspace (poll
`/proc/net/tcp`, add and remove the rule as listeners change) was written and
rejected — there is no safe moment to decide, because the address a service will
bind does not exist until it binds, so every such design has a window.

The exception is also close to unreachable here. The guest netns has exactly one
external interface with one IPv4 address (`eth0 10.0.2.100/24`, plus `lo`), so
binding it and binding the wildcard are equivalent; a specific bind exists to
EXCLUDE other interfaces and there are none. The hostname resolves to nothing
(`/etc/hosts` carries only `127.0.0.1 localhost`), so `InetAddress.getLocalHost()`
throws rather than yielding the guest address. No listener in this repo binds a
specific non-loopback address.

**Known limits**: TCP only (a published UDP port to a loopback service stays
unreachable); `127.0.0.1` exactly, so a service on `127.0.1.1` — Debian's
hostname convention, and Akka/Pekko's default — is not matched; and a service
bound to `10.0.2.100:P` loses `--publish`.

Two further details that are not obvious:

- **`route_localnet=1` is required.** Without it the kernel treats a packet
  routed to `127.0.0.0/8` that arrived on a non-loopback interface as a martian
  source and drops it. fcvm already depends on the same switch host-side —
  `src/network/portmap.rs::enable_route_localnet`. It is set on `eth0` only, not
  `all`: `all` would also cover interfaces a nested workload creates later.
- **This direction works where the reverse does not.** `setup_localhost_forwarding`
  (guest → host) documents that DNAT is unusable there, because the DNAT'd packet
  keeps its `127.0.0.1` **source** and pasta's L4 translation cannot carry a
  loopback source out through the TAP. Here only the **destination** becomes
  loopback; conntrack rewrites the reply's source back to the original
  destination, so nothing downstream ever sees a loopback source.

The container inherits this for free: fc-agent always runs it with
`--network=host` (`fc-agent/src/container.rs:1203`), so container loopback *is*
guest loopback.

**Why it exists.** Chromium's DevTools endpoint ignores
`--remote-debugging-address`: measured on chromium 151.0.7922.71 (Debian bookworm
arm64), with the flag confirmed in `/proc/<pid>/cmdline`, `/proc/net/tcp` shows
`0100007F:2406` (`127.0.0.1:9222`) and nothing else. Before this, the only way in
was a userspace relay process running inside every clone, in the byte path — and
the direct DNAT removes that process and hop. A prior request-path A/B that
reported connection drops was withdrawn because its arms were not comparable;
it does not establish that the relay caused those failures.

##### Containing `route_localnet`

`route_localnet` is per-interface, **not** per-port. Switching it on makes the
guest's *entire* loopback listener set reachable from the guest's network
segment, not merely the published ports — measurably: a frame addressed to
`127.0.0.1:7777` for an unpublished, un-DNAT'd listener is answered with the
sysctl on and dropped with it off. That is strictly wider than what `--publish`
opened, and "the microVM guards ingress" does not justify it.

`install_loopback_containment` closes the gap:

```text
iptables -I INPUT 1 -i eth0 -d 127.0.0.0/8 -m conntrack ! --ctstate DNAT -j DROP
```

Conntrack records whether a connection's destination was translated, so this
admits exactly the packets our PREROUTING rules rewrote and drops anything an
attacker addressed to `127.0.0.1` directly. `xt_conntrack` **is** built into the
Kata kernel — verified in the guest, unlike `xt_socket`. Scoped to `-i eth0`, so
locally-generated traffic (which re-enters on `lo`) is untouched, including the
egress proxy's `nat OUTPUT` REDIRECT. The rule is inserted at position 1 because
an earlier terminating ACCEPT would bypass an appended security rule.

##### Ports that must not be published

- **`12345` — the transparent egress proxy** (`fc-agent/src/proxy.rs::PROXY_LISTEN_PORT`)
  listens on guest `127.0.0.1:12345` and relays out through a host-side
  `TcpStream::connect` that validates no destination and sets no timeout.
  DNAT'ing it would hand external clients that relay, so `publish_to_loopback`
  refuses the port and warns.
- **Any port also given to `--forward-localhost`.** That flag binds a relay on
  guest `127.0.0.1:<port>` pointing at the host, so publishing the same guest
  port makes the published port answer with the **host's** service instead of the
  guest's — a successful response from the wrong machine, not an error. Rejected
  at argument-parse time in `src/commands/podman/mod.rs`.

#### Rootless Networking (`pasta.rs`)

Uses `pasta` (from the passt project) for L4 splice-based networking.

**Features**:
- No root privileges required
- Port forwarding via pasta CLI flags (`-t` for TCP, `-u` for UDP)
- Default guest IP: `10.0.2.100`
- Default host IP: `10.0.2.2`

**Implementation**:
```rust
struct PastaNetwork {
    vm_id: String,
    tap_device: String,
    port_mappings: Vec<PortMapping>,
    pasta_process: Option<Child>,
}

async fn setup() -> Result<NetworkConfig> {
    // TAP device created by Firecracker
    // pasta started after VM boots
    // Port forwarding configured via -t/-u CLI flags
}
```

#### Privileged Networking (`bridged.rs`)

Uses TAP devices + iptables for native performance.

**Features**:
- Requires root or CAP_NET_ADMIN
- Better performance than rootless
- Uses DNAT for port forwarding (scoped to veth IP)
- Network namespace isolation per VM

**Implementation**:
```rust
struct BridgedNetwork {
    vm_id: String,
    tap_device: String,
    namespace_id: String,
    host_veth: String,      // veth_outer in host namespace
    guest_veth: String,     // veth_inner in VM namespace
    guest_ip: String,
    host_ip: String,        // veth's host IP (used for port forwarding)
    port_mappings: Vec<PortMapping>,
}

async fn setup() -> Result<NetworkConfig> {
    create_namespace(namespace_id)
    create_veth_pair(host_veth, guest_veth)
    move_veth_to_namespace(guest_veth, namespace_id)
    create_tap_device_in_namespace(tap_name, namespace_id)
    for mapping in port_mappings {
        // Scope DNAT to veth IP so same port works across VMs
        setup_nat_rule(mapping, guest_ip, host_ip)
    }
}
```

**NAT Rule Example** (scoped to veth IP):
```bash
iptables -t nat -A PREROUTING -d 172.30.x.1 -p tcp --dport 8080 -j DNAT --to-destination 172.30.x.2:80
```

#### Routed Networking (`routed.rs`)

Uses veth pairs + IPv6 routing for kernel line-rate networking without userspace proxies.

**Features**:
- Requires root and a host with a global IPv6 /64 subnet (or `--ipv6-prefix` to specify one explicitly)
- Native IPv6 routing through the kernel stack (no userspace L4 translation)
- Each VM gets a unique IPv6 derived from the host's /64 prefix, or the address `--ipv6-address` names inside the prefix in use (not its address 0 or 1)
- A VM leases its address before using it: an exclusive `flock` on `/run/fcvm/routed-ipv6/<address>.lock`, held until its network is torn down and released by the kernel if the process dies. A killed VM's lease file is removed by a sweep of the directory, which a start runs at most once per 5 s (`src/sweep.rs`); a start holds the directory's `flock` shared while it opens and locks its own file, and the sweep tries the files' locks only under that lock held exclusively. Of two VMs that ask for one address together, exactly one gets it. If the lease is free but the host already has a /128 route for the address, in any routing table, the route belongs to something other than a live fcvm VM (the host itself, a VM that died without cleanup, another program), so a given address is refused and a derived one is re-derived
- Port forwarding via built-in TCP proxy (`setns` + tokio relay): a mapping listens on its HOSTIP, or on the VM's loopback IP (same allocation as rootless) when it names none
- Parallel-safe: per-VM routes, proxy NDP, ip6tables rules

**Implementation**:
```rust
struct RoutedNetwork {
    vm_id: String,
    tap_device: String,
    port_mappings: Vec<PortMapping>,
    forward_localhost: Vec<u16>,       // guest localhost:<port> -> host loopback:<port> relays (127.0.0.1, else ::1)
    loopback_ip: Option<String>,
    namespace_id: Option<String>,
    host_veth: Option<String>,
    vm_ipv6: Option<String>,
    address_lease: Option<AddressLease>, // held until cleanup has removed everything naming vm_ipv6
    default_iface: Option<String>,
    proxy_handles: Vec<Relay>,
    ipv6_prefix: Option<String>,       // explicit /64 prefix (skips auto-detect + MASQUERADE)
    ipv6_address: Option<Ipv6Addr>,    // --ipv6-address, instead of a derived address
}

async fn setup() -> Result<NetworkConfig> {
    self.preflight_check()             // root, IPv6, ip6tables (skipped if --ipv6-prefix); rejects /udp publishes
    detect_host_ipv6()                 // find /64 subnet (or /128 with on-link /64); skipped if --ipv6-prefix
    generate_vm_ipv6(prefix, vm_id)    // deterministic IPv6 from hash, or the --ipv6-address given
    lease_address(vm_ipv6)             // flock held for the VM's life; refused if held or routed
    create_namespace(ns_name)
    // Disable DAD inside namespace (accept_dad=0 on all + default)
    create_veth_pair(host_veth, guest_veth)
    // Suppress host veth link-local autogeneration (addr_gen_mode=1, keep_addr_on_down=1)
    create_tap_in_ns(ns_name, tap)
    connect_tap_to_veth(ns_name, tap, guest_veth)  // bridge for L2
    // Assign bridge IPs: 10.0.2.1/24 + fd00::1/64
    // Host veth: enable forwarding, assign link-local with nodad (hard error on failure)
    // Namespace: default IPv6 route via host veth link-local
    // Host: /128 route to VM IPv6 via host veth
    // Proxy NDP on default interface
    // ip6tables MASQUERADE for outbound (skipped if --ipv6-prefix is set)
    // TCP proxy port forwarding (setns + tokio relay): each mapping on its HOSTIP, else on the loopback IP
    // --forward-localhost: 10.0.2.2/32 alias on bridge + TCP relays to host loopback ports
}
```

#### Port Mapping Format

**Grammar**: `[HOSTIP:]HOSTPORT:GUESTPORT[/PROTO]`

**Examples**:
```
8080:80              # TCP port 8080 → guest:80
127.0.0.1:8080:80    # Bind to localhost only
8080:80/udp          # UDP protocol
0.0.0.0:53:53/udp    # DNS forwarding
```

**Parsing Logic** (`network/types.rs`):
```rust
impl PortMapping {
    pub fn parse(s: &str) -> Result<Self> {
        // Split on ':'
        // Extract optional host IP
        // Extract protocol suffix (/tcp or /udp)
        // Default to TCP if not specified
    }
}
```

**Listening on a named host address**: A mapping can name the host address to listen on instead: `--publish 127.0.0.1:8080:80`,
or `--publish '[::]:80:80'` for every address of the host. An IPv6 address goes in
brackets, quoted for the shell. `config.port_mappings[].host_ip` records the address.
- **Rootless** and **Routed** listen on that address. In routed mode `[::]` accepts IPv4
  and IPv6 clients; in rootless mode pasta's IPv6 listeners accept IPv6 only, and an IPv6
  HOSTIP needs a global IPv6 address on the host: without one the guest has no IPv6
  address and the mapping is refused. A routed VM whose mappings all name an address has
  no `loopback_ip`.
- **Bridged** always listens on the VM's veth address: it ignores an IPv4 HOSTIP and
  rejects an IPv6 one. Two mappings with the same host port and protocol are one socket
  there whatever their HOSTIPs, and are refused.
- A listener on routed `[::]` or on `0.0.0.0` holds its port on every 127.x.y.z address
  too. While it runs, a VM that publishes the same port on its per-VM IP fails to start
  with "Address already in use", and the reverse.

---

## Storage & Cloning

### Disk Layout

Each VM has:
1. **Kernel**: Shared across all VMs (read-only)
2. **Base rootfs**: Shared base image with Podman + fc-agent
3. **CoW overlay**: Per-VM writable layer (using btrfs reflinks)
4. **Volume mounts**: Optional host directory mounts

```
/mnt/fcvm-btrfs/               # btrfs filesystem (CoW reflinks work here)
├── kernels/
│   ├── vmlinux.bin            # Symlink to active kernel
│   └── vmlinux-{sha}.bin      # Kernel (SHA of URL for cache key)
├── rootfs/
│   └── layer2-{sha}.raw       # Base rootfs (~10GB, SHA of setup script)
├── initrd/
│   └── fc-agent-{sha}.initrd  # fc-agent injection initrd (SHA of binary)
├── vm-disks/
│   └── {bucket}/              # first byte of sha256(vm-id), two hex digits
│       └── vm-{id}/
│           └── disks/rootfs.raw   # CoW reflink copy per VM
├── snapshots/
│   └── {snapshot-name}/
│       ├── vmstate.snap       # VM memory snapshot
│       ├── disk.snap          # Disk snapshot
│       └── config.json        # VM configuration
├── state/                     # markers: which runtime directory holds the VM states
├── image-cache/               # Container image layers (sha256:{digest}/)
└── cache/                     # Downloaded cloud images
```

### Copy-on-Write (CoW) Strategy

**Goal**: Share base rootfs across VMs, only store deltas per-VM.

**Options**:

1. **overlayfs** (preferred for simplicity)
   ```bash
   mount -t overlay overlay \
     -o lowerdir=/base/rootfs,upperdir=/vm/upper,workdir=/vm/work \
     /vm/merged
   ```

2. **btrfs reflinks** (current implementation)
   ```bash
   cp --reflink=always /mnt/fcvm-btrfs/rootfs/layer2-{sha}.raw /mnt/fcvm-btrfs/vm-disks/{bucket}/{id}/disks/rootfs.raw
   ```

**Benefits**:
- Instant cloning (no disk copy)
- Shared memory pages across VMs
- Fast snapshot restore

### Snapshot Format

**Memory Snapshot**: Firecracker native format
```json
{
  "snapshot_path": "/snapshots/warm/disk.snap",
  "mem_file_path": "/snapshots/warm/memory.snap",
  "snapshot_type": "Full"
}
```

**Clone Process**:
1. Load snapshot via Firecracker API
2. Create new CoW overlay disk
3. Patch identity (MAC address, hostname, VM ID)
4. Setup new networking (TAP device, ports)
5. Resume VM

**Identity Patching**:
- Generate new MAC address
- Update hostname in guest
- Regenerate machine IDs
- Update MMDS with new config

### A Restore Gives Runnable vCPUs a PV Kick (x86_64)

On x86_64, a guest with paravirtual spinlocks waits for a lock by checking the lock word and
then executing HLT (`kvm_wait()`), with interrupts off when it took the lock in interrupt
context. When the lock holder's kick (`KVM_HC_KICK_CPU`) lands between the check and the HLT,
KVM holds it in `vcpu->arch.pv.pv_unhalted` and the HLT returns at once. No ioctl reads that
flag for a runnable vCPU (`KVM_GET_MP_STATE` folds it in only for a halted one), so a snapshot
taken at that moment does not hold the kick. Restored without it, the vCPU halts with
interrupts off and only an NMI, an SMI or an INIT wakes it, the next vCPU to send it an IPI
and wait spins, and every clone of that snapshot hangs the same way (#2131).

The Firecracker fork therefore ends a snapshot load, after every vCPU's state is set and
before the guest runs, by giving one kick to each vCPU the snapshot holds as runnable, in a
guest whose CPUID offers `KVM_FEATURE_PV_UNHALT` (`KvmVm::kick_runnable_vcpus`). It is
delivered as KVM delivers a guest's: an interrupt with the reserved "remote read" delivery
mode, sent with `KVM_SIGNAL_MSI` to the vCPU's APIC id. Firecracker does nothing between the
load and the guest's next instruction that clears it, so loading paused (`resume_vm: false`)
and resuming later needs no second one. Firecracker's log says how many vCPUs it kicked.

Which vCPUs get one:

- A halted vCPU gets none: KVM reports a halted vCPU with a kick pending as runnable, so one
  saved as halted had none to lose.
- A vCPU that waits for INIT or SIPI gets none. With a kick recorded KVM takes it for
  runnable, and its `KVM_RUN` returns at once or spins in the kernel where it would block.
- A guest whose CPUID does not offer `KVM_FEATURE_PV_UNHALT` gets none: a Linux guest
  without it has no paravirtual spinlocks.
- A vCPU whose local APIC is off, or has the id 0xff, gets none: a kick cannot reach the
  first, and the second is the address of every local APIC.
- The source VM needs nothing: saving reads its state, and its flag stays in the kernel.
- arm64 has no such kick. Its queued spinlocks spin, and a vCPU in WFI wakes on an interrupt
  that the vGIC state in the snapshot holds.

What the kick does to a vCPU that was not waiting for one:

- Its next HLT returns early once. The spinlock wait and the idle loop check again and halt
  again.
- If it receives an INIT before that HLT, a vCPU other than the boot CPU enters the
  wait for SIPI with the flag still set, and its `KVM_RUN` spins in the kernel until the SIPI
  arrives, which clears it. KVM does the same after a guest's own kick. The restore puts
  the flag on every runnable vCPU, where before only a kicked one carried it.
- A vCPU saved while it ran a nested guest holds the flag as the L1 vCPU. The first exit
  from L2 to L1 clears it. An L2 that executes HLT first, with HLT not intercepted by L1,
  has that HLT return early once.

**The host kernel has to keep the kick.** From Linux 6.15 on, `kvm_arch_async_page_present()`
clears a pending kick, and a restored vCPU runs that function on its first `KVM_RUN`, before
it runs an instruction: restoring `MSR_KVM_ASYNC_PF_EN` with async page faults enabled queues
a completion that wakes every waiter in the guest (#2132). A Linux guest enables them unless
it was booted with `no-kvmapf` or was not offered `KVM_FEATURE_ASYNC_PF_INT`, and fcvm's
guests enable them. The completion runs inside `KVM_RUN`, so no order of the restore's ioctls
avoids it. One case keeps the kick without help: a vCPU whose page-ready slot was still
occupied at the snapshot, because KVM holds the completion back until the guest frees the
slot. Otherwise, on such a kernel, the kick reaches the HLT only when KVM carries
`0003-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch` (#2125,
kernel/README.md). A kernel on 6.14 or earlier keeps the kick as it is.

Which kernels carry that patch:

| KVM that runs the restored guest | carries the patch |
|---|---|
| fcvm's x86_64 host kernel (`[kernel_profiles.nested.amd64.host_kernel]`, `kernel/patches-x86-host`), on the x64 runners and the fleet's GPU hosts once their images are rebuilt from a main that has it | yes |
| KVM inside an fcvm guest, for a VM restored inside that guest: `nested.amd64` and `phone.amd64` (7.3.8, links to the host's patch in `kernel/patches-x86` and `kernel/patches-phone-7.3`) | yes |
| a distribution's or any other kernel from 6.15 on that fcvm did not build | no |

`every_x86_kernel_that_builds_kvm_carries_the_pv_kick_patch`
(`tests/test_kernel_patch_invariants.rs`) takes the first two rows from rootfs-config.toml:
it fails when an x86_64 host kernel, or a guest kernel whose config builds KVM, is on 6.15 or
later and its patch set lacks the patch. Under a kernel of the last row the kick is given and
then cleared, #2131 stays as it was, and the same kernel loses the guest's own kicks to
#2125 until the patch is upstream. Measured on Linux 7.0.0 with a vCPU set up as Linux sets
one up: with the distribution's KVM the restored vCPU was still halted after 10 s, and with
the same KVM rebuilt with that one change it ran on.

A snapshot restores on the Firecracker binary that took it while that file exists, so a
snapshot taken before this build restores without the kick until it is taken again, or is
run with `--firecracker-bin` naming the current build.

`every_x86_64_firecracker_pin_kicks_runnable_vcpus_on_restore` (`src/setup/rootfs.rs`) is a
tripwire: it fails when an x86_64 pin moves to a commit nobody has listed as carrying the
kick. It cannot tell whether a commit does. The fork's own tests do that
(`cargo test -p vmm --lib -- arch::x86_64::vm::tests`, on KVM); fcvm's CI does not run them,
and nothing at run time tells a kernel that keeps the kick from one that clears it. On
x86_64 the direct snapshot run tests require the kick line in the clone's Firecracker log,
which shows the `[firecracker]` build ran the step, not that the kick lasted.

### Cloud Hypervisor: the build and its snapshots

fcvm's Cloud Hypervisor is the commit `[cloud_hypervisor]` in `rootfs-config.toml` names:
upstream's main branch at a42bc5231d44 with two arm64 patches of fcvm's own on the branch
`fcvm-vgic-level-info` of ejc3/cloud-hypervisor (#2173). One sets the guest's counter back to
its value at a pause when the VM resumes in place, so a snapshot's source does not count the
pause. The other saves the input line of every SPI (`KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO`), so a
level-triggered interrupt pending at the pause is pending in the clone. Until 2026-11 it was a fork branch
49 commits past v52.0 carrying a restore mode of fcvm's (`memory_restore_mode=map`). Upstream
has had the same mechanism since v54.0 as `copyonwrite`, and in the 2,412 commits between
the two it fixed three defects in arm64 snapshot and restore that fcvm hit on the fork
(#2155).

`FCVM_CLOUD_HYPERVISOR_BIN` names another binary instead; it has to take the restore options fcvm passes (`memory_restore_mode=copyonwrite`, in releases from v54.0, and `clock_restore_mode=preserve`, on upstream's main since 2026-11-23 and in no release up to v55.0). `cloud-hypervisor` on PATH is used only with a config that has no `[cloud_hypervisor]` section. A snapshot restores only on the Cloud Hypervisor build that wrote it.

- **One build.** `fcvm setup --cloud-hypervisor` clones the repository, checks out the
  configured commit, refuses a checkout whose HEAD is anything else, and builds it with
  `--locked` and the toolchain in fcvm's `rust-toolchain.toml`. It installs the binary only
  if its `--version` ends in `-g` and the commit's first twelve digits, the form
  `git describe` gives it. The binary is
  `cloud-hypervisor-<hash>.bin` in the store, the hash over the repository, the commit, the
  architecture and the libc. Launch computes that name from the config and runs that file.
  When it is absent the launch fails and names the setup command: no other build in the
  store and nothing on PATH stands in. `FCVM_CLOUD_HYPERVISOR_BIN` names another binary on
  purpose.
- **What a restore passes** (`ch_restore_args`, `src/commands/common.rs`):
  - `memory_restore_mode=copyonwrite` maps the snapshot's memory file `MAP_PRIVATE` over
    guest RAM, so clones of one snapshot share its clean pages through the page cache.
    Upstream falls back to reading the whole file, with one line in its log, when it
    judges the guest's RAM unsuitable. fcvm configures nothing that triggers it, and reads
    the VMM's `/proc/<pid>/maps` after the resume: a restore whose VMM does not map the
    memory file fails.
  - `clock_restore_mode=preserve` resumes the guest's clock at its value when the source
    was paused. Upstream's default (`advance`) adds the wall time since the snapshot, so a
    clone of a day-old snapshot would start a day ahead on CLOCK_MONOTONIC with every armed
    timer expired. The guest's wall clock is fcvm's to set: fc-agent's restore handler
    steps it from the host's time, and a raw guest's agent sets it from the clock line its
    namespace serves. `preserve` is on upstream's main (2026-11-23) and in no release.
- **A snapshot belongs to the build that wrote it.** The snapshot's metadata records what
  its VMM printed for `--version`, and a restore on a build that prints anything else, or of
  a snapshot that records none, is refused before it creates anything, with both builds
  named. A create whose VMM's build cannot be named (its binary was replaced after it
  started) fails before the pause. Cloud Hypervisor's `state.json` is that build's device
  state, and upstream promises compatibility for live migration from the two previous
  releases only. The snapshot cache key holds the binary's path, which holds the commit for
  the configured build, so a cached snapshot is taken again after the pin moves. A binary
  named by `FCVM_CLOUD_HYPERVISOR_BIN` and replaced in place keeps its path: `podman run`
  then meets the refusal, deletes the cached entry and boots fresh. The fleet's Windows gold
  snapshot is keyed by the build too (`gold_key`, `src/fleet/agent/windows.rs`).
- **The config section is `repo` and `commit`.** A config written by an older fcvm has
  `branch` and no `commit` there and does not parse; `make build` and
  `fcvm setup --generate-config --force` write the current one.
- **A source resumed in place keeps the host's time.** `snapshot create` without `--stop`
  pauses the VM, saves it and resumes it. On x86_64 the fork set the guest's clock back to
  its value at the pause, so the guest fell behind by every pause; upstream sets it with
  the wall time that passed. On arm64 the counter ran through the pause on both; fcvm's build carries a patch that sets it back to its value at the pause (#2173).
  Measured in docs/fleet/windows-sandboxes.md, "The fork against upstream".
- **A snapshot of a clone** is written by cloning the extents of the memory file the clone
  maps (FICLONERANGE) and then writing the pages the clone changed. The result holds every
  page: `test_cloud_hypervisor_snapshot_of_a_clone_outlives_its_parent_snapshot` deletes the
  parent snapshot and reads back memory from both generations.
- **`vm.create`** asks for the virtio-net offloads (checksum, TSO, UFO), which upstream
  stopped offering by default in v54.0.

**Moving the pin.** Change `commit`, read upstream's release notes and the commits since
the old one for the options and defaults above, then run the Cloud Hypervisor tests
(`make test-root FILTER="-E 'test(/cloud_hypervisor/) | test(/^gym_pairs_/)'"`) on arm64 and
`fleet/windows/measure-restore.sh` on an x86_64 host. Every Cloud Hypervisor snapshot is
created again afterwards.

### Disk-Only Snapshots & Cold-Boot Clones

`fcvm snapshot create --disk-only` captures only the disk (`kind: DiskOnly`):
`sync` → `fsfreeze --freeze /` over the exec vsock → btrfs reflink of the disk →
`fsfreeze --unfreeze /`. No vCPU pause, no memory/vmstate files. The podman
container store (`btrfs.img` loopback) is a file ON the rootfs, so freezing `/`
freezes it too — the capture is crash-consistent.

Clones of a disk-only tag **cold-boot** (`snapshot run --snapshot <tag>` dispatches
to the podman boot machinery with `rootfs_override` = captured disk). The guest
self-detects the situation via a **provisioned marker** (`/var/lib/fcvm/provisioned`,
written by fc-agent after first-boot provisioning): when present, fc-agent skips the
storage wipe and image import, re-mounts the existing storage loopback (never mkfs),
`podman start`s the captured `fcvm-container` (preserving its writable layer), and
regenerates per-machine identity (machine-id, SSH host keys). No policies, no MMDS
plumbing — the disk itself carries the signal.

### In-Place Reboot (and the shared boot primitive)

Every VM is configured "reboot possible" **up front**: each lifecycle path builds a
launch plan (`RebootSpec`: firecracker binary/args, fully-resolved launch config,
boot args, vsock path, boot-plan transport) before the VM runs, and all paths boot
through one shared primitive, `configure_and_boot_vm`:

- initial `fcvm podman run` boot
- disk-only clone cold boot (via `prepare_vm` with `rootfs_override`)
- in-place relaunch after a guest reboot (both the podman run loop and the
  snapshot-restore run loop)

Reboot detection: a systemd unit in the guest (`fcvm-reboot-notify.service`,
`WantedBy=reboot.target` — pulled in only on reboot, never poweroff/halt) runs
`fc-agent --notify-reboot`, which sends `reboot` on the vsock status port before
the guest resets. The host's status listener sets a flag and stays alive; when the
Firecracker child exits, the run loop sees the flag and relaunches in place —
same fcvm process/PID, same disk, same network namespace/holder, same listeners
and health monitor. The re-boot lands on the provisioned-marker path, so a reboot
is semantically identical to a disk-only clone cold boot. fc-agent's own
post-container shutdown uses `poweroff -f`, which never reaches `reboot.target`,
so normal termination is unaffected. After a relaunch the recorded snapshot parent
is cleared (fresh-boot memory must never be diff-snapshotted against the old
lineage).

---

## Networking

### Rootless Mode (pasta with Bridge Architecture)

**Key Insight**: pasta and Firecracker CANNOT share a TAP device (both need exclusive access).
**Solution**: Use a Linux bridge (br0) for L2 forwarding between pasta and Firecracker inside a user namespace.

**Architecture**: pasta uses splice(2) zero-copy L4 translation for inbound port forwarding (host socket to namespace socket) and L2 TAP path for outbound VM traffic.

**Topology**:
```
Host                     │ User Namespace (the holder's)
                         │
pasta <──────────────────┼── pasta0 ─┐
  (L4 splice/TAP)        │           │
                         │        br0 (10.0.2.1/24)  ← namespace IP for health checks
                         │           │
                         │   tap-fc ─┘
                         │      │
                         │      ▼
                         │   Firecracker VM
                         │     eth0: 10.0.2.100
```

**Why Bridge Instead of IP Forwarding?**
- Bridge operates at L2 (MAC addresses) - preserves source MAC for proper ARP/NDP learning
- pasta expects traffic from specific MAC addresses for its internal NAT tables
- IP forwarding rewrites source MAC, breaking pasta's connection tracking
- Bridge also enables IPv6 with proper NDP neighbor discovery

**Setup Sequence**:
1. Spawn holder process: `fcvm __netns-agent`, which unshares its user and network namespaces (UID/GID mappings written externally)
2. The holder builds every link on one `build` request from fcvm, over netlink in its own namespace (`netns_agent::build`): loopback up, the bridge with its MAC, MTU and `addrgenmode none` while it is down, the Firecracker TAP and pasta's TAP as persistent devices on it, then the bridge up and its address
3. Start pasta attached to the holder's namespace; it attaches to the pasta0 the holder made
4. Start Firecracker in the holder's namespaces (`setns` in `pre_exec`); it attaches to its TAP
5. Health checks: an HTTP GET to 10.0.2.100:80 from a socket the holder made in the namespace

**What the holder builds** (step 2), as the `ip` commands it replaces:
```bash
ip link set lo up

# L2 bridge, configured while it is down
ip link add br0 address 02:fc:00:00:02:01 type bridge
ip link set br0 mtu 65520 addrgenmode none

# Persistent TAPs on the bridge: pasta and the VMM attach to devices that already exist
ip tuntap add pasta0 mode tap
ip link set pasta0 mtu 65520 master br0 addrgenmode none up
ip tuntap add tap-fc mode tap
ip link set tap-fc mtu 65520 master br0 addrgenmode none up

# The bridge comes up after its ports, then gets the address health checks come from:
# a socket made in the namespace routes to the guest via the 10.0.2.x subnet
ip link set br0 up
ip addr add 10.0.2.1/24 dev br0
```
Each line is one request and one `rtnl_mutex` hold, except a TAP's first line, which is three
(`TUNSETIFF`, `TUNSETPERSIST` and the close that leaves the device detached, `rtnl::add_tap`);
its second line is the netlink request. The bridge takes four: its
address generation has to be off before it is up, because the kernel applies the up flag
first and a bridge that has a carrier at that moment gets a link-local address
(`the_bridge_stops_generating_addresses_before_it_comes_up`). The two TAPs and the bridge
get `addrgenmode none`: nothing in the namespace's own stack speaks IPv6.
Nothing forwards at L3 there either (the TAPs are bridged, and pasta reaches the guest from
inside the namespace), so `ip_forward` is not set and nothing under /proc/sys is opened: a
lookup there walks an entry for every other network namespace under one global lock.

**Port Forwarding** (unique loopback IPs):
```bash
# Each VM gets a unique loopback IP (127.x.y.z) for port forwarding
# No IP aliasing needed - Linux routes all 127.0.0.0/8 to loopback
# Port forwarding is configured via pasta CLI flags:
#   -t <bind_addr>/<host_port>:<guest_port> for TCP
#   -u <bind_addr>/<host_port>:<guest_port> for UDP
pasta \
  --foreground \
  --quiet \
  -P <pid-file> \
  --ns-ifname pasta0 \
  -a 10.0.2.100 \
  -n 255.255.255.0 \
  -g 10.0.2.2 \
  --no-dhcp \
  -t 127.0.0.2/8080:80 \
  -T none -U none \
  <holder-pid>
```

**Traffic Flow** (VM to Internet):
```
Guest (10.0.2.100) → tap-fc → br0 (L2) → pasta0 → pasta → Host → Internet
```

**Traffic Flow** (Health Check from namespace):
```
HTTP GET from a socket the holder made → br0 (10.0.2.1) → L2 forward → tap-fc → Guest (10.0.2.100:80)
```

**Traffic Flow** (Host to VM port forward):
```
Host (127.0.0.x:8080) → pasta → pasta0 → br0 (L2) → tap-fc → Guest (10.0.2.100:80)
```

**IPv6 Support**:
- pasta has native IPv6 support (no custom build needed)
- Guest uses fd00::2 (IPv6 gateway), fd00::100 (guest IPv6)
- Guest DNS uses host DNS servers directly (via `fcvm_dns=` kernel cmdline parameter)
- fc-agent sends gratuitous NDP NA at boot for MAC learning
- On snapshot restore, fc-agent re-sends NDP NA to teach new pasta process

**Characteristics**:
- No root required (runs entirely in user namespace)
- All VMs use same 10.0.2.x subnet (isolated by user namespace)
- Unique loopback IP per VM enables same port on multiple VMs
- Bridge-based L2 preserves MAC addresses for proper pasta ARP/NDP learning
- Namespace IP (10.0.2.1) is the source address of health checks, made from a socket the holder hands out
- IPv6 support with native pasta IPv6 forwarding
- Works in nested VMs and restricted environments
- Fully compatible with rootless Podman in guest

#### Without pasta (`--rootless-stack tun`)

`--rootless-stack tun` (or `FCVM_ROOTLESS_STACK=tun`) runs a rootless VM with no pasta process, for hosts where pasta is not available or not wanted. It is the default for the sandboxes of `fcvm serve`, whose `--rootless-stack pasta` turns it off:

- Guest TCP leaves the VM as packets and fcvm relays it. Two nftables rules in the namespace's prerouting hand every TCP connection that arrives from the bridge for an address beyond the namespace to a transparent listener on the namespace's loopback (TPROXY, with a policy route for the marked packets), which the namespace holder makes and passes to fcvm. fcvm reads the destination from the accepted socket, dials it as the egress proxy does (the gateway mapping, `--host-loopback-ports`, the metadata refusal and the dial turns), and relays with splice(2). The guest redirects no TCP. The rules take no connection for the namespace's own addresses, for link-local addresses or while no listener exists, and the TUN forwarder resets any TCP that reaches it. A VM relays at most 16,384 connections at once where fcvm may have 65,536 descriptors open, and up to 32,768 where it may have more: two descriptors each, after 32,768 kept for the rest of fcvm. A connection above the limit is open to the guest but waits for another one to end, and fcvm logs a warning that names the limit. The guest's handshake ends before the host dials, so a destination that refuses, or a limit that does, resets the connection.
- Where the namespace cannot take guest TCP (no `nft`, no `nft_tproxy`), fcvm logs one warning and guest TCP goes over vsock to the egress proxy, as under pasta. There the gateway connection to a closed host port is accepted and then closed rather than refused, and an open one ends at `snapshot create` (whose vsock reset ends every proxied connection).
- Every other packet the guest sends beyond its namespace is routed to a TUN device in the namespace, which fcvm reads. fcvm carries UDP (DNS included) and ICMP echo, sending each flow from a socket on the host, so the traffic carries the host's own address. Each packet leaves with the TTL it had when fcvm read it, and an ICMP error the host gets for one goes to the guest from the host that sent it, so path MTU discovery and traceroute work in the guest. It drops and counts every other protocol and fragments, as pasta does.
- The namespace's kernel answers ARP and neighbour solicitations for the gateways with the bridge's pinned MAC, and forwards between the bridge and the TUN. The bridge has a fixed link-local address, `fe80::fc:ff:fe00:201`, added without duplicate detection: a reply from the TUN carries an address the namespace does not have, and the kernel sources its solicitation for the guest from the link-local address, or sends none without one. Nothing outside the VM's user and network namespaces changes: no host netfilter rule, no host sysctl, no root.
- It also works where `/proc/sys` is mounted read-only, as in a rootless container. fcvm makes the IPv4 settings over netlink everywhere. IPv6 forwarding and `proxy_ndp` have no netlink request, so where fcvm may not write them it carries the guest's IPv6 UDP and echo itself. The namespace holder opens a packet socket on the bridge, and over it fcvm answers solicitations for `fd00::2`, counts the hop limit down and sends the replies (`src/network/packet6.rs`). Guest TCP and published ports work as elsewhere, and a snapshot made on either kind of host restores on the other. fcvm uses the socket only there, because a kernel that forwards IPv6 also ignores the router advertisements and redirects a guest sends. Where it does not forward, a rule beside the TCP ones drops them. Without `nft` nothing does, which fcvm's warning also says, and a guest can change the IPv6 settings of its own namespace; the pool then destroys that namespace instead of lending it again.
- The container needs `/dev/kvm` and `/dev/net/tun`. Without `nft` in its image, or without the kernel's `nft_tproxy`, guest TCP uses the egress proxy, with the warning above. So it does where the host has `br_netfilter` loaded: a new namespace starts with `net.bridge.bridge-nf-call-iptables` on, which takes the guest's TCP away from the rules, and a container cannot turn it off.
- The gateways stand for the host's loopback, as under pasta: TCP to `10.0.2.2` reaches 127.0.0.1, or ::1 when 127.0.0.1 refuses; `fd00::2` reaches ::1, for UDP as well. An open TCP connection of the guest survives `snapshot create`, because both its ends are sockets of the host's kernel; a clone destroys the sockets it restored, as under pasta.
- The guest's addresses, routes and MTU are the same under both stacks, so a snapshot made under one restores under the other, and the stack is not part of the snapshot key.
- The guest's echo requests go out through unprivileged ping sockets, which the host's `net.ipv4.ping_group_range` must allow for the user running fcvm (it covers IPv6 too). A host whose range excludes that user drops them, and fcvm logs one warning naming the sysctl; `sudo sysctl -w net.ipv4.ping_group_range="0 2147483647"` allows every group.
- `--publish` works as under pasta, with fcvm forwarding the ports instead of pasta. fcvm listens on the mapping's host address (the VM's loopback address when it names none) and reaches the guest through sockets the namespace holder makes in the namespace: a connection per TCP client connection, and for UDP a socket per client address, which closes after 180 s with no datagram either way (at most 4,096 a port). The guest sees each client come from the bridge, `10.0.2.1`, or `fd00::1` for a mapping on an IPv6 address. `--publish-limit-per-source` applies to the TCP mappings, as in routed mode.
- The namespace pool (below) lends TUN namespaces when it is started with `--rootless-stack tun` (or `FCVM_ROOTLESS_STACK=tun`). A clone in a pooled namespace runs its own forwarder, as one that built its namespace does.

#### Connections that outlast a move (`fcvm proxy`, `--proxy`)

With `--proxy` a VM has an address of its own, at a proxy on another machine, which it keeps when it changes hosts. [docs/proxy.md](docs/proxy.md) says how to use it, and `src/proxy/` is the code.

- **Packets, not connections.** The VM's host frames the guest's IPv4 packets (one kind byte, three length bytes) onto a TLS 1.3 connection to each proxy. A proxy puts the VM's address in the place of `10.0.2.100`, which every guest believes it has, and a real name server in the place of `10.0.2.3`, corrects the checksums, and writes the packet to a TUN device of its machine, whose kernel routes it. Ports, sequence numbers and everything else pass as they are. So both ends of a connection are in the guest and in its peer, and the proxy has nothing to hand over: an upgrade is a restart, and what was on the way is sent again by TCP. Only `--nat` adds state, the connection tracking of the machine's kernel, which outlasts the proxy but not a reboot.
- **The document.** What must be kept is who may run the VM. That is one small JSON file per VM (`src/proxy/document.rs`): the epoch, one more with each move, and the nonce of the VMM process that holds the VM. It is changed only over what was read, and is there to stay before anybody is answered: in a directory under a lock and with a sync, in an S3 bucket by a conditional write (`src/proxy/bucket.rs`). Proxies of the same VMs share the store, and each decides from the file and never from memory.
- **A move.** `snapshot create --move` has fc-agent freeze the container and leave every socket alone: no gate, no socket retired, and a manifest that says so. Once the image is written, the VM is marked as moving, its fcvm stops it, and only when the VMM process is gone is the snapshot published. `snapshot run --proxy` loads it and claims the next epoch as the last step before the guest's first instruction. One host gets it, and one that asks again is told the same.
- **Which proxy.** A host has a tunnel to every proxy and sends through one until that one is silent for about a second. Each proxy has a route per VM in table 118, whose metric says how good its way to the VM is: that of a tunnel of a newer epoch is better, then that of the last one the host turned to, and that of no tunnel the worst. A routing daemon announces the routes with the metric, so replies come back through the proxy the host sends through.
- **While the VM is away** its packets are dropped without an ICMP error, for which a peer would give up. So are they while a proxy is not running: on its machine the route that drops the prefix stays, and the routers need one too.
- **The proof.** `verify/MoveVerify` proves in a model that one copy of a VM runs at most, and that no order of moves, crashes, lost answers and repeated packets loses, doubles or changes a byte of an established TCP connection, for hosts that keep to the protocol and a store that keeps what it confirmed. Each rule above has a run that goes wrong without it.
- **On the VM's host** the vsock egress proxy refuses everything, so no connection is made from there that a move would end.

#### Limiting which host ports a guest reaches (`--host-loopback-ports`)

A rootless guest reaches every service the host runs, on the gateways and on the host's own addresses. `--host-loopback-ports` limits it to the ports you name, for a guest that runs code you do not trust:

```bash
fcvm podman run --name ci --rootless-stack tun --host-loopback-ports 8080,9000 alpine:latest
```

- The guest reaches the listed ports of the host's loopback at `10.0.2.2` and `fd00::2`, over TCP and UDP. An empty list (`--host-loopback-ports ""`) allows none. Without the option nothing is limited.
- Everything else that is this host is refused, on listed ports too: other ports at the gateways, `127.0.0.1`, `::1`, `0.0.0.0` and their IPv4-mapped forms, and every address the host's routing tables call local. Broadcast, multicast and anycast addresses, and ICMP echo to the host, are refused as well, and so is an address whose route lookup fails. Every address outside the host stays reachable, and some of those lead back to the same machine (below).
- fcvm decides once for each TCP connection and each UDP or echo flow, when it opens the host socket. An address the host gains later is refused to new ones; a connection or flow that is already open to it keeps going until it ends. Root in the guest gains nothing by removing the guest's redirect rules or by writing its own frames to the egress proxy.
- It needs `--network rootless --rootless-stack tun`. pasta opens the guest's host sockets itself, and in bridged and routed mode the host's kernel forwards the guest's packets, so fcvm refuses to start a limited VM there.
- A VM's limit goes into its snapshots. `fcvm snapshot run` applies the recorded limit, or in its place a list you give it, wider or narrower. It cannot lift the limit, and it refuses to restore a limited snapshot on the default pasta stack. `podman run` always applies its own limit, also when it starts from a cached snapshot. An older fcvm refuses to restore a limited snapshot and to snapshot a limited VM, if it is from 2026-10-23 or later; one from before that restores the snapshot without the limit.
- Name every host service the guest needs, such as a proxy on the host's loopback. `podman run` and `snapshot run` refuse to start with a list that leaves out a `--forward-localhost` port. A snapshot's guest keeps the ports its source forwarded, so to leave one out, restore a snapshot of a VM run without it. They also refuse a list that keeps the guest from every DNS server it would use, which are the first three it gets. A clone that reboots gets its host's servers of that moment, and stops with a warning when the list refuses those. A guest whose host names no resolver asks `10.0.2.2`; for that, or for `--dns 10.0.2.2`, list 53.

"This host" means the addresses of the network namespace fcvm runs in, and fcvm judges the address the guest names. The guest can still reach these, on any port, unless the host's own firewall stops it:

- the parent machine, at its own address, when fcvm runs in a container or a VM;
- other containers and VMs on this machine, at their addresses on its bridge, which the host has an ordinary route to;
- this host itself, at a public address that a NAT outside it maps back to it;
- wherever a NAT rule or a BPF `connect` program on the host sends a connection, because that runs after the check.

#### The host's instance metadata service (`--allow-host-metadata`)

On a cloud machine, `169.254.169.254` and `fd00:ec2::254` are the instance metadata service, which gives whoever asks the credentials of the machine's role. fcvm's egress proxy and the TUN stack's TCP relays, which carry a rootless guest's TCP, refuse to connect to either address. It judges the address it is about to dial, so a host name that resolves to one of them is refused too. `--allow-host-metadata` on `podman run` or `snapshot run` allows them; a snapshot does not record it, so give it to each clone that needs it. Runs with and without it share the pre-start snapshot and have a startup snapshot each, because a program that started without the service keeps the fallback it chose.

The refusal covers what goes through the proxy or those relays. It does not cover:

- the packets pasta carries: `169.254.169.254` from a Cloud Hypervisor guest, and whatever the guest's root sends past the redirect to the proxy;
- UDP and ICMP echo on the TUN stack. The metadata service hands out credentials over TCP, which that stack carries through the proxy or its relays alone;
- bridged and routed networking, where the host's kernel forwards the guest's packets.

In a Firecracker guest `169.254.169.254` is Firecracker's own metadata service, with the option or without it. IMDSv2 with a hop limit of 1 keeps its tokens from bridged and routed guests, whose packets the host forwards. It does not stop a rootless guest's connection, which a process of the host makes, so give a host whose guests you do not trust a role with only what it needs.

#### Recycled namespaces (`fcvm netpool serve`)

Building and destroying a rootless namespace holds the kernel's `rtnl_mutex`, one lock for the whole host, for milliseconds. A host that starts and stops many clones can keep a pool of namespaces instead: a clone's start then takes a namespace in under a millisecond, and the cleaning happens after the clone has stopped. The pool cleans 114 to 120 namespaces a second (`bench/start-rate/pieces/RESULTS.md`, changelog 7), so that is the rate of starts and stops it sustains; it does not yet raise the rate above building namespaces afresh.

```bash
fcvm netpool serve --slots 2000 &     # one per user and data directory; SIGTERM stops it
fcvm snapshot run --snapshot my-snapshot --name clone1   # takes a pooled namespace when one is free
fcvm netpool stats                    # {"ready":1999,"leased":1,"grants":1,"recycled_grants":0,...}
```

- A restored clone takes a pooled namespace when a pool runs and one is free, and gives it back when its VMM has exited. The pool has the namespace's pasta drop the VM's flows, removes what the VM left, and checks the namespace against a fingerprint taken when it was built; one that differs is destroyed and built again.
- A pooled namespace's TAP stays attached by the pool, and the clone's Firecracker uses it through a descriptor it inherits, so a start and a stop change no link. That takes the Firecracker `fcvm setup` builds; a snapshot that restores with an older binary, and a Cloud Hypervisor clone, are not pooled.
- A clone with published TCP ports is pooled on the TUN stack only, where the clone forwards its ports itself and stops doing so before it gives the namespace back.
- A clone that publishes a port on the pasta stack, or publishes a UDP port, a cold boot (`podman run`), and any clone when no pool runs or none is free build their own namespace, as before. When none is free and one is being reset, the clone first waits for it, half a second at most.
- `fcvm netpool serve --rootless-stack tun` keeps TUN-stack namespaces, for clones run with `--rootless-stack tun`. The pool runs no forwarder: each clone runs its own over the namespace's TUN and stops it before giving the namespace back. A clone takes a namespace only from a pool on its own stack.
- Every holder and pasta of a pool is the pool's child. If the pool dies they die with it, and the clones in its namespaces exit with an error.
- `--ready N` keeps N namespaces free whatever is lent: one that is lent is replaced, up to `--slots` in all, and one given back is destroyed when more than 2N are free. Without it all `--slots` are built at the start and kept, so clones that stay up use the pool up.
- `fcvm serve` runs a pool of its own this way (`--ready-networks`, up to 4096 slots), unless it runs with `--no-snapshot`. The pool is named after the server's port (`FCVM_NETPOOL_NAME=s<port>`) and lends to that server's sandboxes only, so a server that stops takes no other's sandboxes with it. If the pool dies, the sandboxes in its namespaces end and later ones build their own. `FCVM_NETPOOL_NAME=s8090 fcvm netpool stats` prints its counters.
- A second pool in a data directory exits with an error. With `--wait` it waits for the first to stop and then serves, so a service that is restarted while its previous pool still drains gets a pool.
- A clone's state records its namespace as `netpool: {slot, generation}`; a generation of 2 or more is a recycled namespace.

#### Recycled namespaces (`src/netpool/`)

`fcvm netpool serve --slots N` builds N rootless namespaces through the builder above and lends each to one restored clone at a time.

| | |
|---|---|
| Owner | One pool process per data directory, user and pool name (`<data_dir>/netpool/<user>/`, and in it the directory of a pool that has a name, `FCVM_NETPOOL_NAME`; `pool.lock` held for life, `pool.sock`). Holders and pastas are its children with `PR_SET_PDEATHSIG`, forked from its main thread. |
| Claim | `PastaNetwork::setup` of a restored clone (one that publishes no port, or on the TUN stack only TCP ports) connects to `pool.sock` and sends the key of its network (`PastaNetwork::pool_key`: the links, pasta's command line with the host's IPv6 address, the ids the holder's user namespace maps with digests of `/etc/subuid` and `/etc/subgid`, which decide their layout, and a digest of `/etc/resolv.conf`, which pasta reads at its start; a TUN pool's key holds the links and the ids, since no pasta runs in its namespaces). The pool answers with the user and network namespace descriptors, a channel to the holder for sockets, the TAP's name, the slot and its generation. The claimer checks that the socket is served by its own user (`SO_PEERCRED`). A claim that fails in any way (no answer in 2 s, a pool that is stopping, a wrong reply) is logged and the clone builds its own namespace: a clone is never worse off because a pool exists. When a clone asks for another key, the pool probes the host again (at most once a second): if the host has changed since its namespaces were built (its IPv6 address, a resolver file, the invoking user), it builds for the host as it is now, destroying every ready namespace at once and every lent one when its lease ends. A pool whose key no clone asks for otherwise says so in its log. |
| Wait | A claim that finds no namespace ready waits for one that is being reset, up to 500 ms (`CLAIM_WAIT`). Waiting claims are woken in the order they came. No more claims wait than namespaces are ready or in reset, so a pool whose namespaces are all lent refuses at once; a stop, a change of the host or the claimer's exit ends the wait. A refused clone builds its own namespace under `rtnl_mutex`, which the resets need too: with 40 starts in flight on a pool of 80, on 192 cores, refusals slowed the resets from 4 to 32 ms to 130 to 520 ms and the start rate stayed at half (#3009). `fcvm netpool stats` shows the claims waiting (`waiting`) and the grants that waited (`waited_grants`). |
| Lease | The connection. The VMM inherits it across its exec (`NamespaceParams::keep_fds`), so it reads end-of-file only when the clone and its VMM have both closed it, the VMM by exiting. A process closes its files partway through its exit, so the VMM may not be a zombie yet; it runs no more of its own code and has no descriptor of the TAP. |
| TAP | The holder makes the VMM's TAP attached and keeps the queue open (`rtnl::add_attached_tap`): the device has a carrier from its build on. The grant carries a copy of the queue, the VMM inherits it beside the lease, and Firecracker uses the device through it (`host_dev_fd` in the snapshot load's network override and in `PUT /network-interfaces`; ejc3/firecracker builds whose version says `tap-fd`). No VMM attaches or detaches, so a clone's start and stop take no `rtnl_mutex` hold for a link event or a grace period (an attach and detach by name hold it 1.5 ms or more per clone life on a host with 2000 namespaces, `bench/start-rate/pieces/RESULTS.md`). The kernel purges a queue only when it is closed, so the holder empties it before each lessee (`rtnl::drain_queue`, at `adopt`), and a TUN namespace's TUN queue with it. A TUN namespace's forwarder runs in the clone, over the TUN it asks the holder for on its own channel, and holds a descriptor of the lease for as long as it runs, so the pool cannot lend the namespace again while a past clone's forwarder can read the TUN. A clone whose VMM does not take a queue is not pooled (`vmm_takes_a_tap_queue`). |
| Reset | The lease's end is all that says the VMM is off the TAP: the TAP stays attached by its holder, so its carrier says nothing, and the wait for it that a by-name TAP allowed is not made. The VMM alone is given the queue, with the lease, and both are close-on-exec everywhere else. pasta is told over its control socket to forget the guest (`src/network/pesto.rs`: every flow closed, the guest MAC and addresses it learned put back; a patch fcvm carries on passt, as is `--no-neigh-notify`, which these pastas run with), so pasta is not restarted and its TAP never changes carrier; the holder destroys every TCP socket, deletes every resolved neighbour and every address the bridge learned, and removes and re-adds the namespace's addresses, which makes their routes anew and drops a path MTU or redirect a guest's ICMP left on them (`netns_agent::reset`). No `/proc/sys` path is opened. |
| Verify | The holder's fingerprint of the namespace (`src/network/fingerprint.rs`: links with their carrier, addresses, routes, policy rules, neighbours, bridge table, extra qdiscs, per-link settings, cached routes, nftables tables, sockets in use by protocol; its module doc lists what it does not read and why) must equal the one taken at build. It is retried for 2 s, for the state that trails a link change. A dump the kernel interrupted or failed is an error, never a shorter listing, and so is a fingerprint too long for one message. A namespace that still differs is destroyed and built again. |
| Destroy | While serving, one namespace at a time, 50 ms apart. The kernel destroys the namespaces that died since its cleanup worker last ran as one batch under `rtnl_mutex`, and each bridge in a batch costs an `rcu_barrier()` under it on kernels before Linux 25ae123db10b (14 ms on 192 CPUs, measured). A stopping pool starts no build and destroys its namespaces within its stop budget (`--stop-budget-secs`, 30 s by default): one batch every 50 ms, each an even share of what is left over the batches the budget still holds (14 at a time for 8000 namespaces), and the rest at once when the budget has passed. One at a time, a stop took 80 to 130 ms a namespace on a c9gd.metal-48xl, 11 to 18 minutes for 8000, and a supervisor that killed the pool sooner left the rest to the kernel in one batch. |
| Not pooled | A clone with a published port on the pasta stack or a published UDP port, an isolated namespace, a cold boot, a clone whose network key is not the pool's, and any clone when no pool runs or no namespace is free in time. They build their own namespace through the same builder. |

**Who is trusted with a pooled TAP's queue.** A TAP a VMM attached by name showed every process attached to it as its carrier, which the kernel keeps: the pool could wait for the carrier to drop, and destroy a namespace whose TAP still had one. With the queue kept open by the holder the TAP always has a carrier, and that check does not exist. What says the last tenant is off the TAP is its lease reading end-of-file, and what makes that enough is where the queue goes: fcvm has it close-on-exec, and it is left open across one exec, the VMM's, together with the lease (`the_queue_is_kept_open_only_where_the_lease_is`; `clones_run_in_recycled_namespaces` walks the clone's process tree and finds the queue in fcvm and the VMM alone). The queue is therefore shared among the VMMs the pool's own user runs, one after another. A VMM that its guest has taken over, and that passes the descriptor to another process before it exits, is not detected: that process can read the next tenant's frames and write frames to it. The same VMM already runs as the pool's user on the host. No cheap check closes this: comparing the queue against every descriptor of the user's processes (`kcmp`) costs a walk of `/proc` per reset, and it misses a descriptor in flight in a Unix socket's queue or held in another PID namespace.

The slot table (`src/netpool/slots.rs`) is pure state: Idle (nothing built), Building, Ready, Leased(lease), Resetting, Destroying. A lease's end is refused for any lease but the one the namespace has, so a connection seen closing late cannot take a namespace from its next tenant.

### Egress Proxy (Outbound IPv4 TCP)

In rootless mode, outbound IPv4 TCP from the guest requires a transparent proxy because
there is no NAT gateway. The egress proxy multiplexes all outbound TCP connections over
a **single vsock connection** using a frame-based protocol.

Note: Routed mode does **not** use the egress proxy. All external traffic in routed mode
goes natively through the kernel's IPv6 routing stack at line rate. IPv4 stays internal
to the namespace (for health checks and port forwarding only).

**Architecture**:
```
Guest VM                                          Host
─────────                                         ────
App connects to 93.184.216.34:80
  ↓
iptables REDIRECT → proxy (127.0.0.1:12345)
  ↓
SO_ORIGINAL_DST → 93.184.216.34:80
  ↓
Assign stream_id, send OPEN frame
  ↓                                               ↓
Single persistent vsock (port 52000)     ───→   UnixStream reader
                                                  ↓ OPEN → spawn TCP to destination
                                                  ↓ send OPEN_OK back
  ↓ (OPEN_OK received)
Bidirectional DATA frames              ←──→     DATA frames relayed to/from TCP
  ↓
CLOSE frame when done                  ───→     Close TCP, cleanup
```

**Frame Format** (10-byte header):
- `stream_id` (u32 LE): unique per TCP connection
- `frame_type` (u8): OPEN=1, DATA=2, CLOSE=3, RST=4, OPEN_OK=5, OPEN_FAIL=6
- `flags` (u8): reserved
- `payload_len` (u32 LE): payload length after header

**Guest Side** (`fc-agent/src/proxy.rs`):
- iptables REDIRECT captures outbound TCP (excluding local, link-local, MMDS)
- The agent installs a family's rules in one transaction, with one program that reads the nat
  table and one `iptables-restore`, then connects. The container starts after the first
  connection, or the launch fails after 30 s (`FIRST_CONNECT_LIMIT`)
- Single writer task serializes frame writes to vsock
- Reader task routes incoming frames to per-stream channels via `DashMap`
- Per-connection handler: accept → SO_ORIGINAL_DST → OPEN → relay DATA
- An application that closes its socket before OPEN_OK gets its stream a RST. One that only
  ended its sending side keeps its stream: a sock_diag lookup of the application's socket,
  every 500 ms, tells the two apart

**Host Side** (`src/network/egress_proxy.rs`):
- Accepts vsock connections from guest
- OPEN frames spawn TCP connections to real destinations
- DATA frames relayed bidirectionally between vsock and TCP
- CLOSE/RST frames trigger cleanup
- A RST during the connect drops the connecting socket, so it stops sending SYNs

**Snapshot Restore**: After `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET`, a `tokio::sync::Notify`
signal breaks the stale mux session and triggers immediate vsock reconnection.

**Dial concurrency**: fcvm dials at most 64 destinations at once, and further connections wait for their turn, so a guest that opens thousands in a second does not flood the network of a container that fcvm runs in. A dial that gets no answer for 250 ms goes on without its turn, and one that has waited 10 s goes on without waiting for one.

### Privileged Mode (Network Namespace + veth + iptables)

**Topology**:
```
┌─────────────────────────────────────────────────────────────────┐
│ Host Namespace                                                   │
│  ┌──────────────┐        veth pair         ┌──────────────────┐ │
│  │ veth_outer   │◄─────────────────────────►│ VM Namespace     │ │
│  │ 172.30.x.1   │                          │ (fcvm-vm-xxxxxx) │ │
│  └──────────────┘                          │                  │ │
│                                            │  veth_inner      │ │
│  iptables DNAT (scoped to veth IP):        │  172.30.x.2      │ │
│  -d 172.30.x.1 --dport 8080 → 172.30.x.2   │       │          │ │
│                                            │       ▼          │ │
│                                            │  ┌──────────┐    │ │
│                                            │  │ TAP      │    │ │
│                                            │  └────┬─────┘    │ │
│                                            │       │          │ │
│                                            │  ┌────▼─────┐    │ │
│                                            │  │Firecracker│   │ │
│                                            │  │eth0:      │   │ │
│                                            │  │172.30.x.2 │   │ │
│                                            │  └───────────┘   │ │
│                                            └──────────────────┘ │
└─────────────────────────────────────────────────────────────────┘
```

**Accessing port-forwarded services**:
```bash
# Curl the veth's host IP (172.30.x.1), NOT localhost
curl http://172.30.x.1:8080

# Get the veth IP from VM state
fcvm ls --json | jq '.[0].config.network.host_ip'
```

**iptables Rules** (from `src/network/portmap.rs`):
```bash
# DNAT for external traffic - scoped to veth's host IP to avoid port conflicts
# Each VM has unique veth IP (172.30.x.y) so same port works across VMs
iptables -t nat -A PREROUTING -d 172.30.x.1 -p tcp --dport 8080 -j DNAT --to-destination 172.30.x.2:80

# DNAT for localhost traffic (OUTPUT chain) - also scoped to veth IP
iptables -t nat -A OUTPUT -d 172.30.x.1 -p tcp --dport 8080 -j DNAT --to-destination 172.30.x.2:80

# MASQUERADE for outbound (guest → internet)
iptables -t nat -A POSTROUTING -s 172.30.x.0/30 -j MASQUERADE
```

**Accessing port-forwarded services**:
```bash
# Curl the veth's host IP (172.30.x.1), NOT localhost
curl http://172.30.x.1:8080
```

**IP Allocation**:
- Each VM gets unique /30 subnet: `172.30.{x}.{y}/30`
- Veth host IP: `172.30.{x}.{y}` (used for port forwarding)
- Guest IP: `172.30.{x}.{y+1}`

### Routed Mode (veth + IPv6 Kernel Routing)

**Key Insight**: pasta's userspace L4 translation adds latency and doesn't scale to many parallel clones.
**Solution**: Use veth pairs with native IPv6 routing through the kernel stack at line rate.

**Topology**:
```
┌─────────────────────────────────────────────────────────────────┐
│ Host Namespace                                                   │
│  ┌──────────────┐        veth pair         ┌──────────────────┐ │
│  │ veth-host    │◄─────────────────────────►│ Namespace        │ │
│  │ (link-local) │                          │ (fcvm-xxxxxxxx)  │ │
│  └──────────────┘                          │                  │ │
│        │                                   │  veth-ns         │ │
│  proxy NDP on eth0                         │       │          │ │
│  ip6tables MASQUERADE                      │  ┌────▼───────┐  │ │
│  route: vm_ipv6/128 via veth-host          │  │ br0        │  │ │
│                                            │  │ 10.0.2.1   │  │ │
│                                            │  │ fd00::1    │  │ │
│                                            │  └────┬───────┘  │ │
│                                            │       │          │ │
│                                            │  ┌────▼─────┐    │ │
│                                            │  │ TAP      │    │ │
│                                            │  └────┬─────┘    │ │
│                                            │       │          │ │
│                                            │  ┌────▼─────┐    │ │
│                                            │  │Firecracker│   │ │
│                                            │  │eth0:      │   │ │
│                                            │  │10.0.2.100 │   │ │
│                                            │  │vm_ipv6/128│   │ │
│                                            │  └───────────┘   │ │
│                                            └──────────────────┘ │
└─────────────────────────────────────────────────────────────────┘
```

**Setup Sequence** (16 steps):
1. Preflight: verify root, global IPv6, ip6tables
2. Detect host IPv6 /64 subnet (supports direct /64 or AWS-style /128 with on-link /64 route)
3. Generate deterministic VM IPv6 from host prefix + hash of vm_id, or take `--ipv6-address`; lease it (collision detection: the lease, then the host's /128 routes)
4. Create network namespace (`ip netns add fcvm-XXXX`)
5. Disable IPv6 DAD inside namespace (`accept_dad=0` on all + default, before any interface exists)
6. Create veth pair, move guest side to namespace
7. Suppress host veth link-local autogeneration (`addr_gen_mode=1`, `keep_addr_on_down=1`, before link-up)
8. Create TAP device in namespace, connect to bridge (br0) with veth
9. Assign bridge IPs: `10.0.2.1/24` (IPv4 gateway) + `fd00::1/64` (IPv6 gateway, nodad)
10. Bring up host veth, enable per-interface IPv6 forwarding
11. Assign EUI-64 link-local to host veth with `nodad` (hard error if nexthop address cannot be made usable)
12. Namespace default IPv6 route: via host veth link-local through bridge
13. Host: route `vm_ipv6/128` via host veth
14. Proxy NDP for vm_ipv6 on default interface (so network fabric routes to this host)
15. ip6tables MASQUERADE on outbound interface (required for AWS source/dest check)
16. TCP proxy port forwarding: each mapping on its HOSTIP, or on the VM's unique loopback IP (127.x.y.z) when it names none

**Port Forwarding** (built-in TCP proxy):
```
# Rust TCP proxy: bind on the host, connect inside namespace via setns(2)
# --publish 8080:80        listens on the VM's loopback IP (same allocation as rootless)
Host 127.0.0.2:8080 → tcp_proxy → setns(namespace) → connect 10.0.2.100:80
# --publish '[::]:80:80'   listens on the address the mapping names
Host [::]:80        → tcp_proxy → setns(namespace) → connect 10.0.2.100:80
# Bidirectional relay via tokio::io::copy_bidirectional
```

An IPv6 listener is created with `IPV6_V6ONLY` off, so `[::]` accepts IPv4 and IPv6
clients whatever `net.ipv6.bindv6only` says. Every listener is bound before any relay
starts: a bind failure (address in use, address not on this host) fails the VM start with
the address and port in the error, and closes the listeners already bound. The loopback
IP is allocated, and reported as `config.network.loopback_ip`, only when a mapping names
no HOSTIP.

**Traffic Flow** (VM to Internet, IPv6):
```
Guest → TAP → br0 → veth-ns → veth-host → host kernel → ip6tables MASQUERADE → eth0 → Internet
```

**Traffic Flow** (Internet to VM, IPv6):
```
Internet → eth0 → proxy NDP → host kernel → route vm_ipv6/128 via veth-host → veth-ns → br0 → TAP → Guest
```

**Traffic Flow** (Host to VM port forward):
```
Host (127.0.0.x:8080) → tcp_proxy (setns) → 10.0.2.100:80 → br0 → TAP → Guest
```

**Traffic Flow** (Health check):
```
ip netns exec curl → br0 (10.0.2.1) → L2 forward → TAP → Guest (10.0.2.100:80)
```

**IPv6 Addressing**:
- Each VM gets a deterministic IPv6 from the host's /64 subnet (hash of vm_id)
- VM uses /128 prefix (fc-agent configures via boot parameter) to prevent on-link NDP for other subnet addresses
- fd00::1 on the bridge serves as the VM's IPv6 gateway
- Proxy NDP advertises the VM's IPv6 on the host's physical interface

**Setup** makes the links, addresses, neighbours and routes with netlink requests from fcvm's own process, and
the switches with writes under `/proc/sys`. What is inside the namespace is made in one visit by a thread that
enters it. Three processes are left: `ip netns add`, `ip link add` for the veth pair, and the look for a host route
to the address. Without `--ipv6-prefix` there are two more: the look for a default IPv6 route, and the `ip6tables`
MASQUERADE rule.

**Cleanup** (on VM exit):
1. Stop TCP proxy relays and wait for them, which closes their listeners and ends their connections (in-process, no external PIDs)
2. Remove ip6tables MASQUERADE rule (scoped to vm_ipv6/128), when there is one
3. Remove proxy NDP entry
4. Destroy every TCP socket in the namespace. Only this VM uses it. A connection whose guest is dead otherwise repeats
   its FIN for about 100 s, and the kernel keeps the namespace that long
5. Delete the veth pair, which takes the VM's host route and the peer with it
6. Delete the namespace's name

Deleting a veth waits 25 to 40 ms for the kernel (two `rcu_barrier` calls). `fcvm snapshot run` exits after its last
VM, so with `--ipv6-prefix` step 5 removes only the route there: the peer is in the namespace, and the kernel destroys
the pair with the namespace once its last process is gone. Without a prefix the pair is deleted. In both cases nothing
on the host names the address when its lease is given back. Steps 2 to 6 run beside the wait for the VMM's exit. When
step 4 fails, or the VMM is still there after that wait, the pair is deleted. An fcvm killed during that wait leaves a
pair that nothing records, which goes when the VMM, already sent SIGKILL, does.

**Characteristics**:
- Requires root and global IPv6 on host
- Kernel line-rate IPv6 (no userspace proxy for traffic forwarding)
- Each VM gets unique /128 IPv6 — parallel clones route correctly without NAT
- IPv4 internal only (10.0.2.x for health checks, no external IPv4 routing)
- Port forwarding via built-in TCP proxy, on the mapping's HOSTIP or on the VM's loopback IP
- All resources per-VM: no shared state, clean parallel operation

#### Choosing a routed VM's address (`--ipv6-address`)

A routed VM's address is derived from its random VM id unless `--ipv6-address` names one.
That address must lie inside the prefix in use (`--ipv6-prefix`, `FCVM_IPV6_PREFIX`, or the
detected /64) and must not be its address 0 or 1. An address another live VM holds is
refused, naming that VM, and so is one the host already routes when no live VM holds it
(a VM that exited without cleanup leaves its route). The flag is refused with any other
network mode.

---

## VM Lifecycle

### VM Names

VM names are unique among running VMs: `podman run --name X` and `snapshot run --name X`
are refused, naming the VM's pid, while a live VM is named X. A VM whose process exited
frees its name, SIGKILL included, so `exec --name X` always finds at most one VM.

### `fcvm podman run` Flow

```
┌─────────────────────────────────────────────────────────┐
│ 1. Parse CLI arguments                                   │
│    - Image, vCPU, memory, ports, volumes, snapshot name │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 2. Detect execution mode (rootless/bridged/routed)      │
│    - Check for root privileges                          │
│    - Check for /dev/kvm access                          │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 3. Setup networking                                      │
│    - Create TAP device (bridged/routed) or prepare pasta│
│    - Parse port mappings                                │
│    - Generate MAC address                               │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 4. Prepare disks                                         │
│    - Create CoW overlay from base rootfs                │
│    - Setup volume mounts (block/sshfs/nfs)              │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 5. Start Firecracker process                            │
│    - Spawn with Unix socket API                         │
│    - Wait for socket ready                              │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 6. Configure VM via API                                  │
│    - set_boot_source (kernel)                           │
│    - set_machine_config (vCPU, memory)                  │
│    - add_drive (rootfs)                                 │
│    - add_network_interface (TAP device)                 │
│    - set_mmds_config (metadata service)                 │
│    - put_mmds (container plan)                          │
│    - set_balloon (memory balloon if configured)         │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 7. Start VM                                              │
│    - put_action(InstanceStart)                          │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 8. Stream serial console logs                           │
│    - Open serial console device                         │
│    - Stream to stdout                                   │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 9. Monitor health                                       │
│    - Poll the guest until it reports healthy            │
│    - --health-check URL adds an HTTP check              │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 10. Save the pre-start snapshot (unless --no-snapshot)  │
│     - create_snapshot(memory + disk)                    │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 11. Setup signal handlers                               │
│     - SIGINT/SIGTERM → graceful shutdown                │
│     - SIGCHLD → detect VM exit                          │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 12. Wait for VM exit or signal                          │
│     - Process blocks here (hanging mode)                │
│     - VM lifetime = process lifetime                    │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 13. Cleanup                                              │
│     - Kill Firecracker process                          │
│     - Remove TAP device                                 │
│     - Remove NAT rules                                  │
│     - Clean up temp files                               │
└─────────────────────────────────────────────────────────┘
```

### `fcvm snapshot` Flow (Create → Serve → Run)

**Step 1: Create Snapshot** (`fcvm snapshot create`)
```
┌─────────────────────────────────────────────────────────┐
│ 1. Pause the running VM                                  │
│    - Firecracker API: pause                             │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 2. Create Firecracker snapshot                          │
│    - Snapshot memory to file                            │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 3. Copy disk via reflink (VM still paused)              │
│    - Ensures memory/disk consistency                    │
│    - Reflink time grows with the disk's extents         │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 4. Resume the original VM                               │
│    - VM continues running                               │
└─────────────────────────────────────────────────────────┘
```

**Step 2: Start Memory Server** (`fcvm snapshot serve`)
```
┌─────────────────────────────────────────────────────────┐
│ 1. Open the snapshot memory file                        │
│    - copy mode (default): map it read-only; each served │
│      page is copied into the clone's private memory     │
│    - minor mode: copy it once into a sealed memfd that  │
│      every clone maps; clean pages are shared           │
│    - prefetch on (default): load the recorded working   │
│      set; copy mode reads it into the page cache        │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 2. Create Unix socket for clone connections             │
│    - uffd-{snapshot}-{pid}-{pid_start_time}.sock        │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 3. Register state in state manager                      │
│    - process_type: "serve"                              │
│    - snapshot_name                                      │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 4. Wait for clone connections (async)                   │
│    - Handle UFFD page faults from clones                │
│    - Serve memory pages on-demand                       │
└─────────────────────────────────────────────────────────┘
```

**Step 3: Spawn Clone** (`fcvm snapshot run`)
```
┌─────────────────────────────────────────────────────────┐
│ 1. Create CoW overlay disk (btrfs)                      │
│    - reflink up to 128 extents; larger disks normally   │
│      take a subvolume snapshot                          │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 2. Setup new networking                                  │
│    - Generate new MAC address                           │
│    - Create TAP device (bridged) or pasta (rootless)    │
│    - Allocate loopback IP for health checks             │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 3. Start Firecracker with UFFD backend                  │
│    - Connect to memory server's Unix socket             │
│    - Firecracker fetches pages via UFFD on access       │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 4. Load snapshot via Firecracker API                    │
│    - track_dirty_pages = !hugepages                     │
│    - resume_vm = false; the load retargets the TAP,     │
│      fcvm patches the rootfs drive, then resumes the VM │
│    - Working-set replay starts at the UFFD handshake;   │
│      the resume does not wait for it                    │
└────────────────┬────────────────────────────────────────┘
                 ▼
┌─────────────────────────────────────────────────────────┐
│ 5. VM resumes (< 1 second total startup)                │
│    - prefetch on (default): recorded working set        │
│      populated in 2 MiB chunks, demand faults served    │
│      between chunks                                     │
│    - Other pages served on first touch                  │
│    - copy mode: every served page is private to clone   │
│    - minor mode: clean pages shared via sealed memfd    │
└─────────────────────────────────────────────────────────┘
```

### Signal Handling (Process Lifetime Binding)

**Goal**: VM dies when `fcvm podman run` process exits.

**Implementation** (using `tokio::signal`):
```rust
use tokio::signal::unix::{signal, SignalKind};

async fn main() -> Result<()> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    // Start VM
    let mut vm = VmManager::new(...);
    vm.start().await?;

    // Wait for signal or VM exit
    tokio::select! {
        _ = sigterm.recv() => {
            info!("received SIGTERM, shutting down");
            vm.kill().await?;
        }
        _ = sigint.recv() => {
            info!("received SIGINT, shutting down");
            vm.kill().await?;
        }
        status = vm.wait() => {
            info!("VM exited with status: {:?}", status);
        }
    }

    // Cleanup
    network.cleanup().await?;
    Ok(())
}
```

**Graceful Shutdown**:
1. Receive SIGTERM/SIGINT
2. Send shutdown signal to Firecracker
3. Wait up to 10 seconds for graceful exit
4. Force kill if timeout
5. Clean up network resources
6. Remove temporary files

### The VM's Own Cgroup

cgroup v2 charges a page to the cgroup of the process that instantiated it and does not
move the charge when the process moves. `podman run`, `podman prepare`, `snapshot run` and
`snapshot serve` therefore move the fcvm process into its scope in `main`, before the
command runs, and every child (Firecracker, holder, pasta) and every in-process server
(UFFD, FUSE) starts there. Implementation and the reasons for each choice: `src/cgroup.rs`.

| | |
|---|---|
| where | for root, `fcvm.slice/fcvm-<pid>-<starttime>.scope` at the cgroup2 root, written to cgroupfs directly (`FCVM_CGROUP_PARENT` names another parent, `none` disables it); unprivileged with `FCVM_CGROUP_PARENT` unset, `fcvm.slice` inside the cgroup delegated to the caller |
| joining one instead | `FCVM_CGROUP_JOIN` names an existing cgroup that fcvm moves into, making and removing nothing. The Starts demo spreads its clones over 16 lasting ones (`cgroup::shared_groups`): the kernel has one page LRU and lock per memory cgroup and NUMA node, and with every clone in one cgroup that lock bounded the starts (192 cores, 128 in flight: 842 verified starts/s in one cgroup, 1,203 in 16) |
| why not systemd | `systemd-run --scope` cannot place a running process; `StartTransientUnit` needs a bus client and a running systemd, which containers and nested guests do not all have. A caller that wants a systemd unit starts fcvm in one (`systemd-run --scope ... env FCVM_CGROUP_PARENT=none fcvm ...`) |
| oomd | outside the user slice, so a rule that kills a session scope does not kill the VM; a slice oomd watches is one `FCVM_CGROUP_PARENT` away |
| confined callers | a cgroup namespace still confines (the root is the namespace's); a root caller in a sandbox slice leaves it unless `FCVM_CGROUP_PARENT` names that slice |
| unprivileged | a scope inside the cgroup delegated to it: a system unit run for the user with `Delegate=yes` and `DelegateSubgroup=`, or a subtree handed to the user outside any systemd tree. The kernel lets a process move only inside a subtree whose root it can write, and systemd forbids cgroups below ones it manages unless delegated, so `user@<uid>.service` is never used, and a user manager unit counts only once systemd marks it (`user.delegate`, after systemd commit 70a8c5eb; systemd 255 to 262 mark none). Anywhere else (an SSH session, a service, a CI runner) it stays in its own cgroup, one log line |
| `--no-swap` | `memory.swap.max=0` on the scope before the VMM starts; refused when there is no scope with a memory controller |
| lifetime | pdeathsig is per process and survives the move: a VM dies with its launcher where the launcher armed it; a foreground fcvm dies with its terminal's SIGHUP; a detached one outlives the session |
| removal | at exit fcvm moves back to the cgroup it came from and removes the scope; a start sweeps the parent when a sweep is due (`src/sweep.rs`: at most once per 5 s and parent, behind a stamp under `<data_dir>/cgroup-sweep/`), removing the scopes whose (pid, start time) is gone and the empty `fcvm-<pid>.scope`s of earlier releases. A start holds the parent's `flock` shared across the empty window between its scope's `mkdir` and its entry, and a sweep removes only under that lock held exclusively, which it waits for at most 100 ms. The name is the owner record, not a `reclaim` record, because reclaim records are per data_dir and per user and a cgroup is per kernel |

#### Using a VM's own cgroup

Run as root, `podman run`, `podman prepare`, `snapshot run`, `snapshot serve` and `snapshot hold` move the
fcvm process into `/sys/fs/cgroup/fcvm.slice/fcvm-<pid>-<starttime>.scope` before they
start anything. Firecracker, the namespace holder, pasta, the memory server and the FUSE
servers start inside it, so guest memory and the memory server's page cache are charged to
the VM's cgroup and not to the session that ran fcvm, and a session that is killed for
memory does not take the VM with it. `FCVM_CGROUP_PARENT` moves the scopes under another
parent (for instance a slice your oomd watches), or `none` keeps fcvm where it was started;
to run a VM in a systemd unit instead, start fcvm in one with
`systemd-run --scope [-p MemorySwapMax=0] env FCVM_CGROUP_PARENT=none fcvm ...`.
fcvm removes its scope when it exits; a scope whose fcvm was killed is removed by the first
fcvm that starts under that parent 5 s or more after the last sweep of it began.

An unprivileged fcvm with `FCVM_CGROUP_PARENT` unset makes its scope in
`<delegated>/fcvm.slice/`, inside a cgroup delegated to its user, when it was started in one:

- a system unit run for the user with `Delegate=yes` and `DelegateSubgroup=`:
  `sudo systemd-run --uid=$USER --gid=$(id -g) -p Delegate=yes -p DelegateSubgroup=payload ... fcvm ...`.
  `DelegateSubgroup=` runs the command in a leaf, so the unit's cgroup holds no process and
  can give its children a memory controller; without it fcvm gets no scope;
- a subtree root made and handed to the user (`mkdir`, `echo +memory >
  cgroup.subtree_control`, `chown -R`) outside any systemd manager's tree.

The kernel lets a process move only inside a subtree whose root it can write, so an fcvm
started from an SSH session, a system service or a CI runner stays in its own cgroup, as
does one started in a unit of the systemd user manager: `user@<uid>.service` belongs to the
user manager, and systemd 255 to 262 do not mark the user manager's units delegated, so a
`systemd-run --user -p Delegate=yes` unit cannot be told apart from one fcvm must not write.
A systemd with commit 70a8c5eb ("core: Apply more cgroups for the user manager", after v262)
marks them, and `systemd-run --user -p Delegate=yes -p DelegateSubgroup=payload` works there.

`--no-swap` (on `podman run`, `podman prepare`, `snapshot run` and `snapshot serve`) sets `memory.swap.max` to 0 on that cgroup before the
VMM starts. It needs the cgroup, so fcvm refuses the flag when it cannot create one with a
memory controller: unprivileged outside a delegated cgroup, with `FCVM_CGROUP_PARENT=none`,
or on a host without cgroup2.

---

## Guest Agent

### fc-agent Architecture

**Location**: `fc-agent/src/main.rs`

Runs inside the microVM as a systemd service (both Firecracker and Cloud Hypervisor).

**Responsibilities**:
1. Fetch container plan (boot plan) via MMDS (Firecracker) or vsock port 4995 (Cloud Hypervisor)
2. Launch Podman with correct configuration
3. Stream container logs to serial console
4. Signal readiness to host (via vsock)
5. Handle container lifecycle

### MMDS (Metadata Service)

Firecracker provides a metadata service accessible at `http://169.254.169.254/`.

**Container Plan Format**:
```json
{
  "image": "nginx:latest",
  "env": {
    "KEY": "VALUE",
    "DB_HOST": "localhost"
  },
  "cmd": ["/bin/sh", "-c", "nginx -g 'daemon off;'"],
  "volumes": [
    {
      "host": "/data",
      "guest": "/mnt/data",
      "readonly": false
    }
  ],
  "podman": {
    "rootless": true,
    "network": "host",
    "privileged": false
  },
  "readiness": {
    "mode": "http",
    "url": "http://127.0.0.1:80/health"
  },
  "logs": {
    "mode": "stream"
  }
}
```

### fc-agent Implementation

```rust
#[tokio::main]
async fn main() -> Result<()> {
    // 1. Fetch plan via MMDS (Firecracker) or vsock (Cloud Hypervisor)
    let plan = fetch_plan().await?;

    // 2. Build Podman command
    let mut cmd = Command::new("podman");
    cmd.arg("run").arg("--rm");

    // Network mode
    if plan.podman.network == "host" {
        cmd.arg("--network=host");
    }

    // Environment variables
    for (key, val) in plan.env {
        cmd.arg("-e").arg(format!("{}={}", key, val));
    }

    // Volume mounts
    for vol in plan.volumes {
        let mount = if vol.readonly {
            format!("{}:{}:ro", vol.guest, vol.guest)
        } else {
            format!("{}:{}", vol.guest, vol.guest)
        };
        cmd.arg("-v").arg(mount);
    }

    // Image
    cmd.arg(&plan.image);

    // Command override
    if let Some(cmd_override) = plan.cmd {
        cmd.args(cmd_override);
    }

    // 3. Spawn container
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // 4. Stream logs to serial console
    stream_to_console(child.stdout.take(), "stdout").await;
    stream_to_console(child.stderr.take(), "stderr").await;

    // 5. Signal readiness (vsock or log marker)
    if let Some(readiness) = plan.readiness {
        signal_ready(readiness).await?;
    }

    // 6. Wait for container exit
    let status = child.wait().await?;
    eprintln!("[agent] container exited: {}", status);

    Ok(())
}

// Actual implementation auto-detects transport via /proc/cmdline
// (fcvm_bootplan=vsock → vsock port 4995; otherwise → MMDS at 169.254.169.254)
async fn fetch_plan() -> Result<Plan> {
    match detect_transport() {
        Transport::Vsock => read_vsock_plan().await,
        Transport::Mmds => {
            loop {
                match reqwest::get("http://169.254.169.254/").await {
                    Ok(resp) => return resp.json().await.context("parsing MMDS"),
                    Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
                }
            }
        }
    }
}
```

---

## Exec Sessions, TTY & Interactive Mode

`fcvm exec` and `podman run -it` share one session implementation on each side. Its reference is `podman exec`: `tests/test_exec_podman_parity.rs` runs every case through `podman exec`, `fcvm exec` and `fcvm exec --vm` (one case, `--privileged`, has no `--vm` form) and requires the compared parts of each result to match: stdout bytes, stderr bytes, exit code, and whether the call returned. A case says which parts it compares, and why, where it leaves one out.

### Architecture

```
┌─────────────────────────────────────────────────────────────────────────┐
│ Host Process (fcvm)                                                     │
│  ┌──────────────┐     ┌──────────────────┐     ┌──────────────────────┐│
│  │ stdin/stdout │────►│ Raw mode (-t on  │────►│ exec_proto frames    ││
│  │ stderr       │◄────│ a terminal only) │◄────│                      ││
│  └──────────────┘     └──────────────────┘     └──────────┬───────────┘│
│                                                           │            │
└───────────────────────────────────────────────────────────┼────────────┘
                                                            │ vsock
                                                            ▼
┌───────────────────────────────────────────────────────────────────────┐
│ Guest (fc-agent)                                          │           │
│  ┌──────────────────┐     ┌──────────────┐     ┌──────────▼─────────┐ │
│  │ exec_proto       │────►│ PTY (-t) or  │────►│ Command, or the    │ │
│  │ frames           │◄────│ three pipes  │◄────│ container runtime  │ │
│  └──────────────────┘     └──────────────┘     └────────────────────┘ │
└───────────────────────────────────────────────────────────────────────┘
```

### Flags

| Flag | Meaning | Implementation |
|------|---------|----------------|
| `-i` | Forward stdin | Host sends STDIN frames, then STDIN_EOF when its stdin ends |
| `-t` | Allocate PTY | Guest runs the command on a PTY sized like the host's terminal |
| `-it` | Both | Interactive shell with full terminal support |
| neither | Plain exec | Pipes for stdout and stderr, `/dev/null` on stdin |
| `-e`, `--env-file` | Environment | Resolved on the host into `KEY=VALUE`, files first so `-e` wins |
| `-w`, `-u` | Directory, user | In a container crun applies the directory and `podman exec` the user; fc-agent applies both to a guest command |
| `--privileged` | Extended capabilities | Container only; a `--vm` command is already the guest's root |
| `-d` | Detach | Returns one identifier line and exit 0; the command keeps running. With `-t` it has a terminal of its own and no `TERM`, as under podman |

`-t` does not need a terminal on the host. With a pipe or file on stdin the guest still allocates the PTY and the host skips raw mode, as `podman exec -t` does.

### Wire Protocol (exec_proto)

The handshake is three text lines: the JSON `ExecRequest`, the server's `ACK2`, the client's `GO`. The ACK token names the protocol version. A client that reads the older `ACK` refuses the session before GO, so nothing runs on an agent that would not understand the frames below. After GO every mode speaks length-prefixed frames:

```
┌─────────┬─────────┬──────────────────┐
│ Type(1) │ Len(4)  │ Payload(N)       │
└─────────┴─────────┴──────────────────┘
```

**Message Types**:
- `DATA (0x01)`: Command stdout, or everything the PTY produced with `-t`
- `EXIT (0x02)`: Command exit code (4 bytes, big-endian i32)
- `ERROR (0x03)`: Error message string
- `STDIN (0x04)`: Input from the host
- `STDIN_EOF (0x05)`: The host's stdin ended (no payload)
- `STDERR (0x06)`: Command stderr; never sent with `-t`, where the PTY merges both streams
- `RESIZE (0x07)`: The host terminal's size (rows and cols, big-endian u16 each)
- `STDIN_WINDOW (0x08)`: Guest to host: this many more STDIN bytes may be sent (big-endian u32). The first one is the first frame of a session that forwards stdin

Frames carry raw bytes, so output is exact: no line splitting, no UTF-8 requirement, no added newline.

**STDIN is flow-controlled by the guest**, the way SSH does it. The host starts with no window. fc-agent grants 256 KiB when an `-i` session starts and grants back every chunk once the command has taken it, so the host sends exactly as fast as the command reads and the connection itself never backs up. This is what keeps the client-death kill (below) true with `-i`: measured on a VM, a host hangup does not reach the guest across a vsock connection that has backed up, and a command that ignored its stdin survived its killed client. With the window, fc-agent always has a read outstanding and sees the hangup at once. A host that sends beyond its window is treated as gone. Grants travel to the host on the same connection as the command's output, so a client whose output consumer has stalled also stops uploading stdin, as with SSH.

### Host Side (`src/commands/tty.rs`)

- A reader thread writes DATA to stdout and STDERR to stderr, and returns the EXIT code. A session that ends without one (connection closed, snapshot-pause orphan, not a frame) is an error, never an invented exit code. When the client's own stdout is gone, as in `fcvm exec ... | head -1`, the client dies of SIGPIPE like any Unix tool.
- The session socket has no write timeout, so a write that is slow for any reason never drops input. When the session ends the socket is shut down before the input thread is joined, which releases a write that is still blocked.
- An input thread polls stdin (with `-i`, and only while the guest's window is open), a pipe the SIGWINCH handler writes to (with `-t` and a terminal on stdin), a pipe the reader thread pokes when a window grant arrives, and a wake pipe that ends the thread when the session is over. End of input, including a closed fd 0, becomes STDIN_EOF.
- With `-t` and a terminal on stdin, `fcvm exec` puts the terminal's size in the request, so the PTY is sized before the command starts. Such a session also sends its size as the first frame, which is what `podman run -it` relies on because it has no request. With `-t` and a pipe on stdin there is no size to send.

### Guest Side (`fc-agent/src/tty.rs`)

One async session per connection:

- Without `-t` the command gets three pipes and its own process group. With `-t` it gets a PTY as controlling terminal in a new session.
- A plain container exec (no `-t`, `-d`, `-u` or `--privileged`) is `crun exec`, the last step of `podman exec`, without podman's client, database and monitor process around it: in a 2 vCPU guest `podman exec` of `echo` took 93 ms and `crun exec` 3 ms. fc-agent gives crun the process podman would make for the session (`exec_process` in `fc-agent/src/snapshot_network.rs`, which the restore hook and health checks use too), with `-w` and `-e` applied. podman still runs the command when the container belongs to a guest user, when the guest holds more than one container, and when crun could not start it: nothing has run then, and the exit code is podman's. The error text is crun's line, which crun has already written, so podman's `Error: crun: ...` line that repeats it is dropped. Such an exec leaves no exec session or event in podman.
- With `--ready-exec` (off by default, `fcvm serve` passes it) that `crun exec` is started before there is a command. It runs `fcvm-ready` (`fc-agent/helper/fcvm_ready.rs`, a static binary fc-agent holds in a sealed memfd), which waits in the container, with the namespaces, cgroup, user, capabilities, seccomp filter and limits of any exec, for the arguments, environment, directory and descriptors of one command, and execs it. crun stays its parent, so the exit status is the command's. Two sessions wait, so that two commands back to back each find one: fc-agent starts them before reporting the container started, so a startup snapshot holds them, and starts another after one is taken. A command that finds none runs as above. A command is sent to a session once, and runs another way only when the session answers that nothing of it ran; when that is not known the client gets an error. The waiting processes show in the container's process list and count against its pids limit, and a `crun exec` for each waits in fc-agent's cgroup.
- For any other container exec the command is `podman exec` with the same `-i` and `-t`. Its PTY starts in raw mode: the container's own PTY does the echo, line editing and signal keys, and fc-agent's PTY only carries bytes to it.
- The session ends when the command exits. Whatever it wrote is forwarded first: a pipe is drained of the bytes it held at exit, and a PTY is read until it hangs up, for at most a second. A background process that inherited the output does not hold the session open, and what it writes afterwards is dropped.
- Frames from the host are read by one task and applied by another. A command that does not read its stdin blocks only the applier. The reader never stops, because the window bounds what the host may send, so it notices the host hanging up at once.
- STDIN_EOF closes the command's stdin. A PTY has no half-close, so with `-t` it does nothing and Ctrl-D is the way to end input.
- A command killed by signal N exits `128+N`. One that cannot be found exits 127, and one that cannot be run exits 126. When fcvm itself fails (no such VM, no connection, a refused request) the client exits 125.

### Differences from `podman exec`

- **Client death kills a guest command.** When the host side of an `fcvm exec --vm` disappears, fc-agent kills the command's process group (#636), so a host-side timeout cannot leak a guest process. For a container exec under podman the group is the guest's `podman exec` client; the process inside the container outlives it and conmon reads what it writes. A container exec without podman is left running, and fc-agent reads and drops what it writes, so the command outlives its client the same way; only an fc-agent that restarts closes its output. Exempt: a detached command (`-d`), and the VM's own `podman run -it` console, whose connection a snapshot drops and whose container a snapshot must not disturb.
- **Shell auto-detection.** `fcvm exec -- bash` on a terminal behaves as `-it`. `podman exec` requires the flags.
- **`-t` implies `--quiet`.** fcvm's own log shares stderr with the command, so a terminal session suppresses it.
- **`-d` on a guest command prints its pid.** podman prints an exec session id. Both print one line and exit 0.
- **Old agents are refused.** The handshake token names the protocol version. A VM started, or a snapshot taken, by an fcvm from before the framed protocol is refused before GO, with a message that says to restart or re-create it. Nothing runs. The `podman run -it` console has no handshake. The stdin window is the first frame of every session that forwards stdin, so there the host reports an older fc-agent when output arrives before one.
- **No detach keys in piped input.** Without a terminal, `podman exec -i` ends the session with exit 0 at a Ctrl-P Ctrl-Q that arrives a byte at a time and drops the rest of the input. fcvm passes the bytes on.
- **Not offered:** `--detach-keys` (a session ends with its command), `--preserve-fd`, `--preserve-fds`, `--cidfile`, `--latest`, `--no-session`.

### Limitations

- **Web terminal, closed tab.** While 1 MiB of input waits for a program that is not reading it, the `fcvm serve` bridge stops reading the websocket, so a tab closed in that state is noticed only when the program reads again or exits. Before stdin was flow-controlled, any input the program left unread had this effect, and guest output stopped with it.
- **Job control**: Background/foreground (`bg`, `fg`) work within the container, but signals are not forwarded to the host.

---

## CLI Interface

> **Full CLI documentation with examples**: See [README.md](README.md#cli-reference)

### Command Summary

| Command | Purpose |
|---------|---------|
| `fcvm setup` | Download kernel, create rootfs (first-time setup, ~5-10 min) |
| `fcvm podman run` | Launch container in a microVM (Firecracker by default, or Cloud Hypervisor via `--hypervisor cloud-hypervisor`) |
| `fcvm exec` | Execute command in running VM/container |
| `fcvm balloon` | Print a VM's balloon target and size; with MIB, set the target first |
| `fcvm ls` | List running VMs |
| `fcvm paths` | Print the state and data directories this binary uses |
| `fcvm snapshot create` | Create snapshot from running VM |
| `fcvm snapshot serve` | Start UFFD memory server for cloning |
| `fcvm snapshot run` | Spawn clone from memory server |
| `fcvm snapshot export` | Write a snapshot, with the image disk and pmem images it reads, as one archive |
| `fcvm snapshot import` | Install the snapshot in an archive that `snapshot export` wrote |
| `fcvm snapshots ls` | List stored snapshots (also: `delete <NAME>`, `prune`) |
| `fcvm netpool serve` | Keep a pool of rootless network namespaces for restored clones (also: `stats`) |

### Key CLI Design Decisions

1. **Trailing arguments**: Both `podman run` and `exec` support trailing args after `--`:
   ```bash
   fcvm podman run --name test alpine:latest echo "hello"
   fcvm exec --name test -it -- sh -c "ls -la"
   ```

2. **`--name` vs `--pid`**: VM identification uses named flags (not positional):
   ```bash
   fcvm exec --name my-vm -- hostname    # By name
   fcvm exec --pid 12345 -- hostname     # By PID
   ```
   Names are unique among live VMs. A launch writes its first state through
   `StateManager::claim_name`, which holds `names.lock` in the state directory while it
   checks every state with that name and writes its own, so of two launches with one name
   exactly one proceeds. A state is live while its process runs (PID, start time, not a
   zombie); a state with the name whose process is gone is deleted by the claim.

3. **Interactive flags** (`-i`, `-t`): Match docker/podman semantics:
   - `-i`: Keep stdin open
   - `-t`: Allocate PTY
   - `-it`: Both (interactive shell)

4. **Network modes**: `--network rootless` (default, no sudo), `--network bridged` (sudo), or `--network routed` (sudo + IPv6)

#### `fcvm podman prepare`

`podman prepare` boots one disposable VM, installs its startup snapshot and reaps the VM
(README.md, "Building a Snapshot Without Leaving a VM Behind"). How it treats memory,
a cached pre-start snapshot and free space:

The VM a `prepare` boots runs without dirty page tracking and asks for the host's
transparent huge pages, so a guest that writes much of its memory gets it faster. Restores
of the snapshot use 4 KiB pages, as any other restore does. The host's
`/sys/kernel/mm/transparent_hugepage/enabled` has to be `madvise` or `always`. The VM can
take more host memory while it runs, because a 2 MiB page is taken whole.

The gain depends on the host's free memory being in 2 MiB blocks, and a host that has just
copied and unpacked images has few: its page cache is full. On a host that runs nothing
else, empty the cache and let a huge page fault gather free memory before the `prepare`:

```bash
sync; echo 3 | sudo tee /proc/sys/vm/drop_caches
echo madvise | sudo tee /sys/kernel/mm/transparent_hugepage/defrag
```

`--prefault-memory` needs neither setting: the VMM allocates all of the VM's memory and maps
it before the guest starts, with one thread per vCPU, whatever pages the host has. The VM then
takes all of `--mem` from the start, and a small guest that touches little of its memory only
gets slower. It needs a Firecracker whose `--version` has `prefault` in it, and a `prepare`
that is given another one fails before the guest starts. A `prepare` that restores a cached
pre-start snapshot ignores it.

A `prepare` whose image import is already in the cache, from a `podman run` of the same
image and VM shape, restores that pre-start snapshot instead of booting cold, then waits
for healthy as a cold `prepare` does. `--health-check` is not part of that snapshot's
key, only of the startup snapshot's. `--force` always boots cold. A `prepare` that boots
cold takes no pre-start snapshot of its own.

Before any VM starts, `prepare` checks that the snapshot filesystem has room for the
snapshot it will take: `--mem` MiB for a cold boot's full snapshot, a tenth of that for
the diff on a restored pre-start snapshot. It refuses when it does not, and so does a
cold `--gpu` run for its pre-start snapshot. The check is repeated when the snapshot is
taken, because the VM's own disk and other writers use space meanwhile; a refusal there
says how far free space fell since the start. A snapshot that `--force` or `--tag`
replaces keeps its space until the new one is installed, and both refusals say how much
it holds.

#### `fcvm snapshot create`

**Purpose**: Create a snapshot from a running VM.

**Usage**:
```bash
fcvm snapshot create [--pid <PID> | <VM_NAME>] [--tag <TAG>]
```

**Options**:
```
--pid <PID>               fcvm process PID to snapshot
--tag <TAG>               Snapshot name (defaults to VM name)
--await-restore <SECONDS> Wait this long for a restored VM's restore to be acknowledged
                          before refusing to snapshot it (default 0: refuse at once)
<VM_NAME>                 VM name to snapshot (alternative to --pid)
```

**Examples**:
```bash
# Create snapshot by PID
fcvm snapshot create --pid 12345 --tag my-snapshot

# Create snapshot by name
fcvm snapshot create my-vm --tag warm-nginx
```

**A restored VM is snapshotted only after its restore is acknowledged**: a VM restored from a memory snapshot
(`snapshot run`, or `podman run` on a snapshot cache hit) resumes behind its snapshot's network gate with its
container frozen, and its guest acknowledges the restore only after it has retired the source's connections, run the
restore hook and opened the gate. A snapshot taken before that would open the gate early and capture a restore part
way through, so `snapshot create` refuses such a VM, `--stop` included, and leaves it as it was. The test is the VM's
state: `process_type` is `clone` and `restore_acknowledged` is not set. `snapshot run` records the acknowledgement on
the state and then prints its restored record, so once the record is printed a create is taken; `fcvm ls --json --pid
<PID>` shows `"restore_acknowledged": true`. Taken is not yet run: `snapshot run` still has its own checks of the clone
to do (the guest's output connection, the port check) and holds the VM's snapshot lock until it has published
`lifecycle_ready`, so a create asked for in that stretch (7 ms measured) waits for it and does not pause the guest
under those checks; it gives up after 60 s if the clone is never published. A clone whose state says `failed` is
refused, whether its restore failed before the acknowledgement or after it; the state says so until the VM's teardown
removes it. A caller that learns a clone is up from the clone's own ports can be a few
milliseconds ahead of the record; `--await-restore <SECONDS>` waits for it, and ends early when the restore fails,
the VM's fcvm exits or its state is removed. A VM that was booted is not checked.

**Zero pages are holes**: with the default Firecracker build (`[firecracker]` in `rootfs-config.toml`, used by every
kernel profile that does not set its own `firecracker_repo`), a Full snapshot written to a new memory file leaves
every run of all-zero 4 KiB pages of 64 KiB or more as a hole, which reads back as zeros. The fork tests each page as
it dumps. A shorter run is written with the data around it, because each hole ends an extent, and a guest with
scattered free memory gave a file of more than a million. With dirty tracking on, a diff from that build also holds
the pages a discard emptied (balloon inflation, free page reporting) as zeros: a discard is not a guest write, so
KVM's dirty log never records it, and the fork marks each discarded range itself. A diff writes every page the VM
touched or a discard emptied, zeros included, and its merge punches each run of its all-zero pages at least
`MERGE_MIN_PUNCH` long, measured within its 8 MiB merge window, as a hole, so memory a restored guest gave back in
runs that long is a hole in its snapshot. The `nested` arm64 profile builds its own NV2 fork, which writes every page
of a Full snapshot that holds data, leaves the pages the guest never wrote as holes without reading them (reading one
would map it to the zero page, and the guest's first write after the resume would then be a copy-on-write, #1264), and
leaves discarded pages out of a diff. A diff starts from a clone or copy of the parent's `memory.bin`, which on btrfs
shares the parent's extents, so a child keeps its parent's holes.

**A snapshot of a restored VM**: a VM that was itself restored from a snapshot is saved as a diff, written in
place when the store allows it. The VM's state names that snapshot and its `generation_id`. The VM is saved as a full
snapshot instead when that snapshot is gone, when the snapshot of that name now has another id (another VM was saved
under the name, or it was deleted and made again, and its memory is not the VM's), and when the state has no id (an
older fcvm started the VM): `parent_generation_matches`, `src/commands/common.rs`.

A VM without dirty tracking cannot say what it changed, so its diff is every page it has, in millions of short runs.
Such a VM, and any VM with `--full`, is saved as one new file: Firecracker writes the pages the VM has from its memory
and reads the others from the parent's `memory.bin`. Without `--full` this needs a VM that has at least an eighth of
the parent's data in memory, and room for a whole file. A confined VM, one with a balloon, one whose
memory maps a file, and one whose Firecracker does not name `save-base` are saved without the parent's file:
`whole_file_from_parent`, `src/commands/common.rs`.

The store then holds two whole memory files until the parent is deleted. `--consume-parent` (with `--full --stop`)
gives the parent's back while the new one is written: Firecracker puts each 4 MiB piece together before it writes any
of it, so data in a chunk of the new file says that the save no longer reads that chunk of the parent's, and fcvm
punches it. A save that fails half way costs the parent, so its memory file is renamed to `memory.consumed` before the
first byte goes, and a restore of it is refused. It needs a parent that nothing but the VM reads:
`src/storage/consume.rs`.

##### Copying memory while the VM runs (`--copy-ahead`)

A create pauses the VM while its memory is written: all of it, or for a diff what changed since the parent.
`snapshot create --copy-ahead` has Firecracker write that while the VM runs, so that the pause writes only what changed
since the last round of the copy began:

1. fcvm stages the memory file as for any create, asks Firecracker for the copy (`PUT /snapshot/copy-ahead`) and waits
   until it is ready. The guest's network is open and its CPUs run.
2. Each round stops the vCPUs, takes the marks of the pages written or discarded since the round before, lets them run
   again, and copies those pages on four threads. The first round of a Full copies all memory. There are at most five
   rounds, and none after one that copied 8 MiB or less, or more than half of what the one before it copied: a guest
   that writes as fast as it is copied gets a long pause, not an endless copy.
3. Then the sequence is the ordinary one: gate, pause, save, disks, resume. The save finds the copy, takes the last
   marks and writes those pages. Every save marks a page after it was written, by a vCPU or by a device, so a page is
   either in the file as it is at the pause or in those last marks.
4. The memory file and the state are flushed after the resume and before the snapshot is published.

A copy that fails or is cancelled gives back every mark it took, so the next diff over the older parent is complete. The
same holds when the create itself fails, or is killed: a create that is not for the same file and type cancels the copy
first. The log has the bytes and times of each round (`memory copied ahead of the pause`) beside the
`snapshot boundary timings`.

It is refused, before anything is changed, for a VM that does not track dirty pages (started with
`--no-snapshot`, or restored with `--no-dirty-tracking`), for a confined VM (its Firecracker
may start no thread), for Cloud Hypervisor, and for a Firecracker that does not say `copy-ahead` in its version. Firecracker refuses it,
after the parent was forgotten, for huge pages, nested virtualization, hotpluggable memory, and a Full of a VM that a
memory server backs. The create as a whole takes longer, and writes a page again for each round it changed in. Of a
restored VM only pages it has are read, so the copy fetches nothing from the memory server.

##### Giving the parent's memory back (`--consume-parent`)

`snapshot create --full --stop --consume-parent` gives the parent snapshot's memory file
back to the store while the new one is written, for a store without room for two memory
files of a large VM. It works only for a VM restored through fcvm's own memory server in
copy mode:

```bash
FCVM_FORCE_UFFD=1 FCVM_UFFD_MODE=copy fcvm snapshot run --snapshot big --name big1
fcvm snapshot create --pid <big1 pid> --tag big2 --full --stop --consume-parent
```

A clone restored the default way (`snapshot run --snapshot TAG`, whose memory maps the
snapshot's file) and a clone of a separate `snapshot serve` are refused, with the reason,
before anything is saved, and the VM is left running.

With `--memory-dir DIR` in place of `--full`, for a VM restored from a snapshot whose memory file is in
DIR, the parent's file is not given back but becomes the new snapshot's (`src/storage/in_place.rs`):

```bash
fcvm snapshot run --snapshot p7 --name p7
fcvm snapshot create --pid <p7 pid> --tag p7 --stop --memory-dir /dev/shm/x --consume-parent
```

Firecracker saves the VM's state alone, and fcvm writes the VM's own pages over the file. A private file
mapping has a page of its own for each page the VM wrote, so those are the pages `/proc/PID/pagemap` shows as
present or swapped and not of the file. The VM is paused and never resumes, and the pages are looked up after the
state is saved, since saving a device can write to guest memory. The pages are written last, after the disk is copied
and everything else of the new snapshot is in place, so a create that fails before then leaves the parent whole. The
parent is marked `memory.consumed`, the file gets a new name, and then its bytes change. A create that cannot rename the
file takes the mark back. From the new name on every restore, serve and export of the parent is refused, also when the create is killed half way.

Whether anything else reads the file is known from the shared lock (`flock`) that a restore's VMM and a memory server
hold on it. A restore or a serve that cannot take that lock fails, so a store on a filesystem without `flock` cannot
be restored from.

Where the file cannot be taken over, the create writes a whole new file, leaves the parent as it was and logs the
reason: the parent's file is not in DIR (a VM's first sleep, whose parent is the snapshot all of them are made from),
anything else reads it, a memory server serves the VM, the VM has a balloon or huge pages, or its Firecracker does not
say `mem-map` in its version.

The two ways to write a diff:

- **In place.** Before the pause, fcvm clones the parent's `memory.bin` into the new snapshot with FICLONE
  (`clone_base_for_in_place_diff`, `src/commands/common.rs`), and Firecracker writes the dirty pages into that clone:
  every fork fcvm builds writes a diff into an existing memory file of the guest's size instead of truncating it. The
  extents the snapshot wrote are then the clone's only extents no other file shares, which FIEMAP reports
  (`src/storage/extents.rs`); Firecracker syncs the file before its create returns, so they are on disk when counted.
  The dirty-tracking check below counts them, stopping at its minimum, and a diff whose extents cannot be read counts
  as nothing written, so it is retried as Full. After the resume `punch_in_place_diff` reads those of them long enough
  to hold a run to punch (most of a diff of scattered pages is not), punches their long zero runs as a merge does, and
  flushes the file. A clone costs one reference per extent of the parent: 31.3 s for a 128 GiB guest's memory file of
  4.34 million extents. The check found its minimum in 0.17 s on that clone after a million scattered page writes, and
  a full walk of its extents took 7.1 s.
- **Merged.** When the parent's `memory.bin` is not the guest's size (Firecracker would truncate it), the store
  cannot clone it (another filesystem, tmpfs), or its filesystem does not report shared extents, Firecracker
  writes the pages to a sparse `memory.diff`, fcvm copies the base snapshot's `memory.bin` after the resume, and
  `merge_diff_snapshot` copies each data run of the diff to the same offset of that copy. On a 128 GiB guest that
  had dirtied 6.4 GB in 1,008,048 runs, the merge took 236 s, against 66 s for Firecracker's write of the diff.

The merge:

- **Workers.** One for each 256 MiB or 4,096 writes (`MERGE_BYTES_PER_WORKER`, `MERGE_WRITES_PER_WORKER`), up to 16
  (`MERGE_WORKERS`), because one reader waits for one read at a time: on a 128 GiB guest with 38.1 GiB touched in
  2,328,992 runs, one worker took 1,646 s and 16 took 323 s. A first walk writes nothing and counts the runs. Each
  worker then takes the next 8 MiB of the file nobody has taken (`MERGE_WINDOW`), so they stay busy wherever in
  the file the diff's data lies. The calling thread is one of them, so a merge of at most 256 MiB in at most
  4,096 writes starts no thread. A worker that fails stops the others before their next write.
- **Zero pages.** A worker reads each piece of a run once. Each run of its all-zero 4 KiB pages (`GRANULE`) at least
  `MERGE_MIN_PUNCH` (128 KiB) long is punched as a hole (`FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`), and the rest is
  written: the data, a shorter zero run with the data beside it, and a page the piece holds only part of. A run is
  measured inside its piece's window, so a zero run of 128 to 248 KiB that straddles a window boundary can be cut into
  two shorter runs and written. A short zero run costs more to punch than to write: on btrfs with compress-force=zstd, a
  merge of 1 GiB of alternating 4 KiB pages of data and zeros took 4.3 s with every zero page punched, 1.3 s with each
  zero page written by its own call, and 0.80 s with the zeros written in one call with the data beside them, which is
  what a run shorter than the minimum gets and what the merge did before it punched anything. Runs of 2 MiB took 0.48 s
  punched, against 0.76 s written in one call per piece. The holes never took more disk than the written zeros. The
  window is a multiple of the granule, so one worker alone writes or punches each page. A worker that fails stops the
  others between the runs of a piece as well as between pieces. A filesystem that refuses a punch with EOPNOTSUPP gets
  the zeros written, counted apart and logged once per merge, and is not asked again during that merge. Any other punch
  error fails the merge. `zero_bytes` counts the bytes of the punches that succeeded. They are holes on a filesystem of
  4 KiB blocks, as btrfs is. A filesystem of larger blocks zeroes in place the part of a block a punch does not cover
  whole, so there some of them stay allocated.
- **Flush and cleanup.** The merged file is flushed before the snapshot's `config.json` is written, and a failed
  flush fails the snapshot. The diff is removed once it is merged. A failed merge removes the unfinished snapshot
  directory.
- `create_snapshot_core` logs `diff merge complete` with the diff's bytes and runs, the pieces written (`writes`), the
  holes punched (`punches`), the bytes they covered (`zero_bytes`), the bytes of zero runs written after a refusal
  (`unpunched_zero_bytes`), the workers and the duration.
- An in-place diff logs `cloned the parent's memory file` with the clone's duration before the pause, or why it is
  merged instead, and `diff written in place` after the resume with the bytes written (`written_bytes`), the
  extents they lie in (`ranges`), the bytes read to find zero runs (`read_bytes`), the punches, `zero_bytes`,
  `unpunched_zero_bytes` and the duration.


#### `fcvm snapshot serve`

**Purpose**: Start a UFFD memory server for cloning.

**Usage**:
```bash
fcvm snapshot serve <SNAPSHOT_NAME> [--uffd-mode copy|minor] [--uffd-fault-around BYTES]
                    [--uffd-replay-threads COUNT]
                    [--uffd-prefetch on|off] [--uffd-prefetch-record-window SECS]
```

The memory server:
- Loads the snapshot's memory file
- Listens for clone connections via Unix socket
- Serves memory pages on-demand via UFFD (userfaultfd)
- In copy mode (the default), copies each page a clone is served into that clone's private memory, so clones share no guest pages. In minor mode (`--uffd-mode minor`), clones map one sealed memfd: a clean page has one physical copy, and a page a clone writes becomes private to that clone
- Records each clone's restore working set and replays it into the next clone
- In copy mode, reads the recorded working set into the page cache when it starts and when
  a clone connects, so a restore does not replay it from disk one page at a time. On a
  128 GiB guest with a cold cache, replay went from 94.5 s to 32.3 s, and to 22.3 s when the
  clone connected after the warm-up, and demand faults during replay from 992,535 to 562,321

**Flags**:

| Flag | Env var | Default | Effect |
|------|---------|---------|--------|
| `--uffd-mode copy\|minor` | `FCVM_UFFD_MODE` | `copy` | `copy` fills faults with `UFFDIO_COPY` (private per-clone pages); `minor` serves a sealed memfd with `UFFDIO_CONTINUE` (true page sharing) |
| `--uffd-fault-around BYTES` | `FCVM_UFFD_FAULT_AROUND` | `0` (off) | Experimental. Copy mode only. A demand fault is served first exactly as without the option, then the rest of its granule is populated: `BYTES` aligned in snapshot file offsets and clipped to the region. A fault on a page the balloon gave back is answered with zeros and gets no fault-around. A fault on a hole in the memory file is answered with zeros and gets fault-around like any other. A given-back page or a hole inside a fault's granule is stepped over. `0`, or a power of two above the host page size through `2097152`. Each fault privately materialises the rest of its granule, bar pages the balloon gave back and holes, so memory per clone grows and clones per host drop. Measured once, on a 128 GiB guest at 64 KiB: the first real page after a restore went from 518.4 s to 336.2 s, restore to healthy went from 2m23s to 4m07s, and 17.5 million pages were installed beyond the demanded ones, 14.5 per fault. Limitation: with the option on, a page that fault-around installed is never recorded, so the recorded working set converges one demanded page per granule per clone, and replay never restores what fault-around would have installed. Record the working set with the option off. A non-zero value with `--uffd-mode minor` is an error |
| `--uffd-replay-threads COUNT` | `FCVM_UFFD_REPLAY_THREADS` | `snapshot serve`: the host's core count, up to `64`. A restore's implicit server: `8`, or the core count if lower | Copy mode only. The threads of the server's one replay pool, started when the first clone replays and shared by every clone it serves; the handler keeps planning, stepping over given-back pages and holes, and serving demand faults. `1` through `64`. One thread took 15.3 s to replay a 128 GiB guest's 9.0 GiB recorded set of 1.00 M runs, during which the guest demand-faulted 479,129 pages replay had not reached |
| `--uffd-prefetch on\|off` | `FCVM_UFFD_PREFETCH` | `on` | Working-set replay. `on` records faulted offsets to `<memory.bin>.working-set`, replays them into later clones, and in copy mode reads the recorded set into the page cache when the serve starts and when a clone connects; `off` is fully inert: no recording, no replay, no warm-up, no files |
| `--uffd-prefetch-record-window SECS` | `FCVM_UFFD_PREFETCH_RECORD_WINDOW` | `300` | Seconds after a clone's UFFD handshake during which its demand faults are recorded into the working set. Later faults are served but not recorded. `0` records nothing; replay of an existing record is unaffected |
| `--working-set-key NAME` | `FCVM_UFFD_WORKING_SET_KEY` | none | Record and replay this workload's own set, `<memory.bin>.working-set@NAME` with its own lock, instead of the set every unkeyed serve of the snapshot shares. NAME is `[a-z0-9][a-z0-9-]{0,62}`. A new key starts empty. The env var also keys the implicit server inside `snapshot run`. Keyed sets are not exported, inherited or imported |

**Example**:
```bash
# Start memory server (blocks, keeps running)
fcvm snapshot serve my-snapshot

# Baseline arm for measurement: pure demand paging, nothing recorded
fcvm snapshot serve my-snapshot --uffd-prefetch off
```

See "Fault-Around" in `docs/reference/technical-reference.md` for what `--uffd-fault-around` trades and when to use it.
See "Working-Set Replay" in `docs/reference/technical-reference.md` for the fault-locality data behind the default and for
the invalidation/isolation rules.

#### `fcvm snapshot run`

**Purpose**: Spawn a clone VM from a running memory server.

**Usage**:
```bash
fcvm snapshot run --pid <SERVE_PID> [OPTIONS]
fcvm snapshot run --snapshot <NAME> [OPTIONS]
```

**Options**:
```
--pid <SERVE_PID>         Memory server PID (UFFD lazy-restore mode)
--snapshot <NAME>         Snapshot name (no serve process needed)
                          (Either --pid or --snapshot is required; mutually exclusive)
--name <NAME>             Clone VM name (auto-generated if not provided; unique among running VMs)
--ipv6-address <ADDR>     Routed snapshots only: the clone's address, swapped in on restore
--host-ipv6 <ADDR>        This host's identity address, replacing HOST_IPV6 on the guest's lo
                          before the restore hook (also FCVM_HOST_IPV6; without it, none)
--exec <CMD>              Execute command in container after clone is healthy
--publish <SPEC>          [HOSTIP:]HOSTPORT:GUESTPORT[/PROTO], comma-separated or repeated.
                          The clone publishes these mappings instead of the snapshot's
```

Network mode, TTY, interactive flags, and `--ipv6-prefix` are inherited from the snapshot
metadata, and so are the port mappings unless `--publish` is given.

`--publish` moves the host side of a mapping (address and port). Its guest port and
protocol must be one the snapshot published: a guest restored from memory set up its
published ports when it booted (fc-agent's DNAT to loopback), and the restore does not
run that again. The rule is the same for a disk-only clone and for UDP, which would not
need it. A bridged clone listens on its veth address whatever HOSTIP says. A snapshot
taken of a clone records that clone's mappings, so a guest port the clone dropped is not
offered to clones of the new snapshot. The
choice is one function, `clone_port_mappings` in `src/commands/snapshot.rs`, which runs
right after the snapshot's config is loaded, so a refused mapping fails before a VM id,
state file, or network exists. The clone's state (`config.port_mappings`) records the
mappings it uses, a disk-only clone sets its network up from the same list, and no
snapshot key includes the flag. `fcvm podman run` restoring from its snapshot cache
passes its own `--publish` through the same path.

`--map HOST:GUEST:ro` moves the host side of a read-only volume the snapshot mapped
(`clone_volumes`); a read-write one is refused, since the guest keeps its sizes, times and
pages through the writeback cache. The moved directory must hold every file the snapshot's
guest held in that volume (the paths in its inode table): a restore answers EIO for one it
cannot find, so `snapshot run` refuses such a directory before anything starts. The
pre-start snapshot key holds a read-only map by its guest path and mode only, and `fcvm
podman run` restoring from it passes its own read-only maps through the same path, so runs
that map one guest path from different directories share it (#2239). If the run's
directory lacks a file the snapshot's guest held, the run boots cold and takes no snapshot.
A startup snapshot's name keeps the host path: its container already read the files.

**Examples**:
```bash
# Spawn a clone (inherits network/ports from snapshot)
fcvm snapshot run --pid 12345 --name clone1

# Multiple clones in parallel
for i in {1..10}; do
  fcvm snapshot run --pid 12345 --name clone$i &
done
wait  # Lightning fast: all start in <1 second each
```

##### Taking the snapshot's cached disk (`--take-cached-disk`)

A clone's disk is a copy-on-write copy of the snapshot's, and Linux caches a file by its
inode, so the clone's reads start with nothing in memory, even right after a `snapshot
import` has left the whole disk there. `snapshot run --snapshot <TAG> --take-cached-disk`
gives the clone the snapshot's own file and leaves the snapshot the copy. Use it on a host
that restores a snapshot once. The clone keeps a copy, with a warning, while another command
uses the snapshot, when another user owns the disk, or when the snapshot is in a btrfs
subvolume of its own, where fcvm puts it on btrfs when it can. On overlayfs, as in most
containers, there are no subvolumes and the exchange works.

##### A clone's port mappings (`--publish`)

A clone inherits the snapshot's port mappings, host address included. An address and
port belong to one VM at a time, so a clone of a VM published on a host address fails
to start with "Address already in use" while its source or another clone runs.
`snapshot run --publish` replaces the mappings with the ones given, in the grammar of
`podman run --publish`:

```bash
# The baseline publishes guest port 80
fcvm podman run --name web --publish 8080:80 nginx:alpine
fcvm snapshot create web --tag web-warm

# Inherits 8080:80, on the clone's own per-VM IP
fcvm snapshot run --snapshot web-warm --name clone1
# Publishes guest port 80 on 127.0.0.1:9090 and nowhere else
fcvm snapshot run --snapshot web-warm --name clone2 --publish 127.0.0.1:9090:80
```

Each mapping's guest port and protocol must be one the snapshot published, because a
guest restored from memory keeps the port setup it booted with. Anything else is refused
before the clone starts, with the snapshot's guest ports in the error. A bridged clone
listens on its veth address and ignores an IPv4 HOSTIP, as `podman run` does. `fcvm ls --json` shows the
mappings a clone uses in `config.port_mappings`. The flag is in no snapshot key: with
`--network routed`, one snapshot serves a clone on `--publish '[::]:80:80'` (port 80 on
every host address) and clones on their per-VM IPs.

##### A routed clone's address (`--ipv6-prefix`, `--ipv6-address`)

A routed clone's IPv6 address comes from the host that runs it, as for `podman run`:
from `snapshot run --ipv6-prefix` (also read from `FCVM_IPV6_PREFIX`), in the forms
`podman run --ipv6-prefix` takes, and otherwise from the host's own /64. The prefix the
snapshot was created under is never used, so a clone on another host, or on a host whose
routed prefix changed, gets an address the network routes to it. On a host with no
routable /64 of its own, set the variable. Other network modes ignore it.
`snapshot run --ipv6-address` gives a routed clone that address instead of a derived one,
under the rules `podman run --ipv6-address` follows; fc-agent swaps it in for the
snapshot's address on restore. The address is in no snapshot key.

##### A clone takes the restoring host's identity (`--host-ipv6`, resolv.conf)

A clone also takes the restoring host's identity before its `--on-restore` hook runs.
`snapshot run --host-ipv6 <ADDR>` (also read from `FCVM_HOST_IPV6`) replaces the host
identity address the guest was booted with (`podman run --env HOST_IPV6=<ADDR>`) on lo,
and on eth0 outside routed mode; without it the guest holds none. The address is there for
services that look their host up. On eth0 it is deprecated, so the guest's outbound IPv6
still leaves from the guest's own address, the only one the TUN stack carries. A disk-only snapshot's
cold boot, and the relaunch of a clone whose guest reboots, get the same address as their
`HOST_IPV6`. A `podman run` cache hit passes its own `HOST_IPV6`, which is not in the
pre-start snapshot key, and the container the clone launches is given that value too. A
startup snapshot's container already runs with one, so the startup snapshot's name
carries it. The guest's resolv.conf is rewritten with the resolvers and search domains a
boot on the restoring host would give it, unless the snapshot was made with `--dns`; a
restore that cannot write it fails. A running container that has the guest's list gets the
new one too. A container with a resolv.conf of its own, or with other name servers in it,
keeps what it has.

#### A server's write sets (`fcvm serve`)

A snapshot's write set lists the memory pages a VM writes in the 2 s after it is restored. It holds their locations, not what was written. For a VM restored from the snapshot's memory file, a Firecracker build that supports write sets copies those pages from the snapshot before the VM runs, so the VM does not take a copy-on-write fault for each (`src/storage/write_set.rs`).

A VM records the set only if it is still running 2 s after its restore, and the VM that does so is itself restored without a set. A server whose sandboxes all end sooner would never have one. So the first time a running server creates a sandbox from a snapshot generation, it checks whether that generation has a set. If it has none, and is not marked as getting none, the server restores the snapshot in a VM of its own in the background (`snapshot run --record-write-set --publish none`, a hidden option). If a sandbox is already recording, that restore waits for it, and records only if the sandbox did not. The server's VM then runs `sh -c echo` in its container, the way the server runs a client's command, and reads the set again, so that the set also holds the pages a sandbox writes for its first command. If that command fails, as it does in an image without a shell, or takes longer than 2 s, the set read before it is kept. The VM stops once it is healthy and the recording is over. Sandboxes created before the set is there start without it.

- The extra VM resumes the snapshot's container, with outbound network and no published ports. A workload that calls out when it resumes does so from this VM as well.
- The server makes one recording at a time, and one attempt for each generation until the server restarts. A failure is logged as a warning, and sandboxes keep starting as before. The attempt is stopped after `--create-timeout` plus 60 s, or when the server shuts down.
- When the VM wrote more than a quarter of the memory image, or nothing, the generation is marked as getting no set. Nothing records it again, and its sandboxes start without one.
- `--no-record-write-sets` turns the server's recording off. Sets already recorded are still used, and a sandbox that lives 2 s after its restore can still record a set. With `--no-snapshot` no sandbox is restored from a snapshot, so there is no set.

Measured on 2026-12-28 on one x86 host with 96 hardware threads, in one boot: 512 MiB VMs, 100 created at once, timed until all 100 had answered their first command. Each snapshot was measured without a set and then with one, taking the median of four rounds each. The table gives the median over six snapshots of each kind:

| Container | Without a set | With a set |
|---|---|---|
| idle | 247 ms, 20.1 MiB per VM | 209 ms, 21.9 MiB per VM |
| a Python server | 356 ms, 34.2 MiB per VM | 318 ms, 36.5 MiB per VM |

The set made all six idle snapshots faster (by 30 to 49 ms), and five of the six with the Python server (by 27 to 66 ms; the sixth was 12 ms slower). Memory is higher because each VM holds its own copy of every page in the set.

#### `fcvm snapshot ls`

**Purpose**: List running memory servers.

```bash
fcvm snapshot ls
```

#### `fcvm snapshot export`

**Purpose**: Write one snapshot as an archive, to copy it to another host.

```bash
fcvm snapshot export <TAG> [--output <FILE> | --without-image-disk <DIGEST>]

# Over a pipe
fcvm snapshot export nginx-warm | ssh other-host 'cat > nginx-warm.archive'
```

The archive is one pax tar stream that GNU tar lists and extracts
(`src/storage/snapshot_archive.rs`): a manifest, every regular file of the snapshot's
directory with its holes kept as holes, the image disk the snapshot attaches and the pmem
store entry of each of its pmem devices, and a trailer of digests that a reader checks
before it accepts the archive. The memory image is read from where the snapshot's config
says it is, so a snapshot made with `--memory-dir` exports like any other. Lock files and
temporaries are left out.

On arm64 a guest has SVE where its host does, with the host's vector lengths, and the snapshot of one
restores only on a host that has them: Graviton2 has no SVE, Graviton3 256 bits, and Graviton4 128.

- Without `--output` the archive goes to stdout, and a terminal is refused. With it, the
  archive is written under a temporary name beside FILE and renamed over FILE once it is
  whole and synced; the file is readable by its owner only, because it holds the guest's
  memory. A FILE that exists and is not a regular file is refused, before the stream and
  again before the rename.
- The export holds the snapshot's lock shared until the last byte is written, as
  `snapshot serve` does, so a `snapshot create` or a delete of the same tag waits for it. A
  tag that ends in `.creating` or `.old` is refused: a create of the tag without the suffix
  works in a directory of that name, under its own lock.
- Firecracker snapshots only. A Cloud Hypervisor snapshot is refused.
- The image disk and the pmem store entries follow the directory's files. The manifest
  describes each with what the snapshot's config records of its bytes (the image disk
  identity, which is the SHA-256 of the disk, and the digest in a store entry's name), so
  no external file is read to write the manifest. Where the snapshot recorded an identity
  for its image disk (it records one for an overlay storage image, and none for a Docker
  archive disk), the export fails unless the disk's SHA-256 is the recorded identity. One
  processor computes it, more slowly than the archive is written, so a thread reads the disk
  for it from the start of the export on. The archive has the disk by the time the answer is
  there, and gets no trailer when it is wrong. The digest in the disk's row of the trailer
  must be the same for the bytes that this thread read and for those that were written. An
  identity that is not `sha256:` and 64 lowercase hex digits is refused before anything is
  written. The pmem entries are checked
  as a restore checks them, before the first is opened and after the last is streamed.
- `--without-image-disk <DIGEST>` leaves the image disk's data out of the stream, for a reader
  that has it from an earlier export and puts it back where the disk's map ends. The result is
  byte for byte what a whole export writes. No VM writes to an image disk, and every snapshot of
  one image names the same file. DIGEST is the disk's digest in the trailer of that earlier
  archive. An export that has read the disk whole keeps its digests
  (`src/storage/sent_disk.rs`) under the file's inode, change time, modification time, length,
  the places of its data, a sample of its bytes and the boot of the host. The export fails before
  its first byte if nothing is kept under these, or if DIGEST or the snapshot's recorded identity
  differs from what is kept. The caller then takes a whole export. `fcvm snapshot import` refuses
  the archive until the data is back, and its error gives the length of the data and the byte of
  the archive where it goes. The archive cannot say that the data was left out, because it is the
  whole archive once the data is back, so an archive cut short in or after the disk's data gets
  the same error.
- The archive version is still 1. The manifest's `externals` entries changed type (the
  role is one of two names, and the digest can be absent). An import built before this
  change refuses every archive that lists an external file, by its own check or, for an
  entry without a digest, by its parser, and this import refuses an archive whose manifest
  does not list what its config names. There is no code for the other tree's archives on
  either side.
- What else a restore reads outside the snapshot's directory is not in the archive. The
  manifest lists, by path, what the snapshot's config records: mapped directories, NFS
  shares and firmware. It cannot list a read-only `--disk` file outside the VM's directory
  or a kernel profile's NVIDIA driver image, because a snapshot's config does not record
  them; Firecracker reopens them from the paths in its VM state.
- The manifest describes the Firecracker binary that is at the snapshot's recorded path when
  the export runs (its `--version` output and SHA-256), not the binary as it was when the
  snapshot was taken.
- An export that fails while it streams writes no trailer, so what it wrote is not an
  archive. With `--output`, a failure after the stream (the temporary's sync, the second
  check of FILE, the rename) removes the temporary, and FILE keeps what it held. The
  exception is a failed sync of FILE's directory
  after the rename: FILE then holds the whole archive, and the error says so.
- When the memory image has been written and no memory server or VM holds it in use, the
  export asks the kernel to drop it from the page cache, as a memory server does for idle
  snapshots when it starts. Every other file of the snapshot's directory is dropped once it
  is written, so a large disk does not hold the page cache for the rest of the export. A
  thread of its own does that, and the archive does not wait for it. The memory image is
  looked through for zero pages, which the archive leaves out, while the disks are written.
  Both this and the reading of the image disk for its SHA-256 are done ahead only when the export
  may run on more than two processors and `MemAvailable` holds the two files. Elsewhere the
  memory image is looked through when its entry begins, and the image disk is read once: its
  SHA-256 is computed of the bytes as they are sent.
  The image disk and the pmem store entries are read by the running VMs of their image, so
  their page cache is left as the export found it: one is dropped after it is written only
  if none of it was cached before the export read it (`mincore`) and nobody else has it open
  by then (the kernel refuses a write lease on it if so: a VM of the image that started during
  the export). It is left alone when the first cannot be asked. It cannot be asked about a file
  the exporting user neither owns nor can write (a rootless export of a disk root built): the
  kernel reports every page of such a file as cached.
- Before it writes anything, the export holds the image disk against the rules an import
  has for its place, its name and its identity (below), on the exporting host's image
  cache, and refuses a snapshot whose image disk an import refuses.

#### `fcvm snapshot import`

**Purpose**: Install the snapshot that an archive from `fcvm snapshot export` carries.

```bash
fcvm snapshot import [--input <FILE> | --input-socket <SOCKET> | --input-dir <DIR> [--memory-arrives]]

# Over a pipe
ssh other-host 'fcvm snapshot export nginx-warm' | fcvm snapshot import
```

The snapshot is installed under the tag it was exported from. Without one of the
three options the archive is read from stdin, and a terminal is refused.

**A pipe is read by one thread, and other inputs by several.** Each file of an archive has a
SHA-256 of its own in the trailer, and one core computes about 1.4 GiB of it a second, so an
archive read in order imports no faster than that. From a regular file (`--input`) or a
server that answers for any offset (`--input-socket`), the import reads up to four files at
once, each with a thread that reads, one that hashes and one that writes. The checks are the
same as for a pipe, and nothing is installed before every file has passed them.

`--input-socket` names a Unix socket. For each file it reads, the import connects, sends one
HTTP/1.1 `GET /` with `Range: bytes=<offset>-`, and reads on until it has the file. The server
answers `206` with a `Content-Range` that starts at that offset and a `Content-Length`. The
import fails on any other answer, and on a connection that closes before that length. It
closes the connection when it has the file, so a server has to expect a client that leaves
early. It is for an archive that is stored in pieces, which the server fetches as they are
asked for.

`--input-dir` names a directory where the archive is unpacked already: `manifest.json`,
`trailer.json`, and every other file under its name in the archive. The import moves the
files into the snapshot, so DIR has to be on the snapshot store's filesystem and serves one
import. A move is a rename, or on btrfs, where the snapshot is a subvolume that no rename
enters, a reflink. It checks that each file of the trailer is there, a regular file of the recorded
length, and it does not compute the digests: whoever unpacked the archive answers for the
bytes. A caller that fetches an archive in pieces it has checked can write them with any
number of threads, and a file then arrives faster than one thread hashes it. Two files can be
copied and not moved. A pmem image is, because its store names images by content, so the
import copies and hashes it. A `memory.bin` on btrfs is, unless it is nodatacow (`chattr +C` on
the directory it is unpacked into), because btrfs may have compressed it.

**A disk can arrive after the import.** The process that unpacks the archive into DIR may still be
filling the snapshot's disks (`snapshot/disk/disk.raw` and those of `--disk-dir` beside it) and the
image disk, if that is a storage image, when the import runs. It says so with a table beside the
file, at its path with `.arriving` added: 32-bit words in the host's byte order, the piece size and
then one state per piece (0 missing, 1 present, 2 failed, 3 missing and waited for). The process
checks a piece, writes it, stores 1, and never writes it again. Firecracker's block device holds
each request of the VM until the pieces it touches are present, so nothing overwrites what the VM
wrote, and the VM reads no byte that was not checked. A piece that failed, or does not come within
60 s, is an I/O error in the VM: whoever fills the disk then has to stop the VM and start over. The
process never removes a table, because by then its path can belong to another file. A table in which
every piece is present says that the disk is whole. An image disk that did not change after that
still has the digest its archive names, so the next import or restore does not read it to compare
builds. After a restart of the host it does, since nothing synced the disk. Once the disks that a
clone took and its image disk have arrived, `snapshot run` asks the kernel to drop them from the page
cache: all of each disk went through it, and the VM reads a small part. It asks four times in 70 s,
because a page stays until the kernel has written it. `snapshot hold` does the same for a snapshot
whose memory waits for a VM. Until the disk is whole:

- the first clone takes the disk itself, with its table, because a copy would lack what comes
  later. The snapshot has no disk for a second clone.
- a restore is refused unless Firecracker's `--version` says `disk-arrival`. Another build would
  read zeros.
- an image disk that the VM has as virtio-pmem (`image_disk_pmem`) is a mapping of the file, so
  no request of the VM can be held back for a piece: the restore waits until the whole image disk
  is present before it loads the VM.
- the VM is not snapshotted, also when only its image disk is unfinished. The snapshot is not
  exported, and no VM boots on the disk without a memory image.
- nothing reads or syncs the file as a whole, so the installed snapshot does not survive a
  crash of the host. The image disk's build is the one its archive names
  (`<disk>.arriving.sha256`, with the file's inode and the host's boot id), and a snapshot that
  recorded another build does not take it.
- the image disk, which lies in the host's image cache, counts as one that this host does not
  have, because whoever fills it may be gone. The next import, or a launch that needs the disk,
  replaces it. It does so under the lock of the image. A restore holds that lock until
  Firecracker has the disk open, and a VM that has it open keeps the one it has.

That lock does not reach between a host and a guest that has the host's store through a FUSE map
(`--map`, a nested fcvm). So a guest never removes an unfinished image disk from such a store. An
import or a launch in the guest that needs the disk fails, and says that the image has to be launched
or imported on the machine that owns the store. The cost is that a guest cannot replace the disk
that its own killed import left there. Only the host can.

For the same reason a host and a guest can give one image disk its name at once, and the table of
one could end up beside the disk of the other (#2820). So only the machine that owns the store
names an image disk that is still arriving. An import in a guest waits until its disk is whole and
gives it the name without a table, and a launch in a guest links its copy and never renames it over
a disk that is there. The host binds the table to its disk: the table and a link of the disk lie in
a directory of their own, `<disk>.arrival-<id>`, and `<disk>.arriving` is a relative link to the
table there. A reader takes the table for the disk's own only while that link of the disk is the
file under the disk's name; a disk with another disk's table counts as unfinished and is not
restored. When a guest's disk got the name first, the host's import removes its own table and keeps
the guest's disk. `src/storage/arrival.rs` and `src/setup/guest_files.rs` hold each interleaving
of #2820 in a test.

**Which pieces come first.** `snapshot run --record-disk-reads FILE` writes down what a clone uses
of its disks, so that a sender can send that first. It uses the same tables: each disk of the clone
is whole and gets a table that says every piece is missing, Firecracker asks for a piece at the first
request that touches it, and fcvm answers and writes a line to FILE
(`src/storage/disk_reads.rs`):

    {"disk":"snapshot/disk/disk.raw","offset":8388608,"length":4194304,"at_ms":1700000000000}

`disk` is the file's name in an archive of the snapshot (`external/0` is the image disk), and the
lines are in the order of first use. A piece the guest has in its memory is not used from the disk
and not listed. At most 8,192 pieces of a disk are listed. The image disk is shared by the VMs of
its image, so the clone opens it through a symbolic link in its own directory, and the table lies
beside the link. An image disk that is still arriving is refused, because the table beside the link
would hide which of its pieces are missing. `snapshot create` refuses a clone with such a link, because
Firecracker would write the link's path into the snapshot, and any other recorded clone until every
piece of its disks was used, as it refuses one whose disks are arriving. An empty file beside each
recorded disk (`<disk>.recorded`, `arrival::recording_mark_of`) makes that refusal name the recording
and not an archive.

**Memory that arrives.** With `--memory-arrives`, DIR has `snapshot/memory.runs` in place of
`snapshot/memory.bin`. Such a snapshot is restored by `fcvm snapshot run --snapshot TAG
--memory-from SOCK`, and the process that has the memory, the sender, sends it to SOCK while the
VM runs. It goes straight into the guest, so the image is never a file on this host. The server is
`src/uffd/arriving.rs`. Stretches of the image without data go to the kernel at the start
(`src/uffd/handover.rs`), and all of guest memory does when the last page has arrived.

`memory.runs` is little-endian: the bytes `FCVMRUN1`, the image's length as a 64-bit number, then
the offset and the length of each run of data. Runs are whole pages of 4,096 bytes, in order, and
do not touch. The rest of the image is zeros.

fcvm makes SOCK, for its own user only, once Firecracker is there. A connection says with its
first byte what it is for: `C` for the one control connection, `D` for one of up to 64 data
connections.

- On the control connection each side writes lines of JSON. The sender begins with
  `{"hello":1}`. fcvm says `{"want":[OFFSET,...]}` for pages that the VM waits for, each once,
  and `{"done":true}` when every page of every run is in the guest. The sender says
  `{"failed":"REASON"}` when it cannot get a part.
- On a data connection the sender writes frames: the number of runs (1 to 65,536) and the number
  of bytes (up to 64 MiB) as 32-bit numbers, the offset and the length of each run as 64-bit
  numbers, then the bytes of the runs in that order. A run lies inside one run of `memory.runs`
  and may begin and end inside a page. Every byte is sent once, in any order, on any connection.

A page of a run is answered only with the bytes that came for it. A vCPU that touches it earlier
sleeps until then. A page outside the runs, or one the balloon gave back, is zeros. The sender
answers for the bytes: it checks each part before it sends any of it. fcvm checks that a frame
stays inside the runs, that no byte comes twice, and that every page came before it says `done`.

The memory cannot arrive whole when the sender says `failed`, when the control connection closes
before `done`, when a data connection closes inside a frame, when a frame or a line breaks a rule
above, when nothing comes for 60 s (no sender connected, or the sender fell silent), or when the
VM waits 60 s for one page. fcvm then kills the VM and `snapshot run` fails with `the VM's memory
did not arrive: ` and the reason, which says how many bytes the sender sent where that matters.
The snapshot load itself touches guest memory and waits for those pages, so it is given the
server's 61 s bound plus Firecracker's usual 30 s, from the start of the load: a sender that is
not there, falls silent or leaves while the load waits is reported with the server's reason. A
load that is still waiting for pages 91 s after it began, because each came just before its own
60 s ran out, ends at the load's timeout. A SIGTERM ends the load at once. After `done` the sender
may close everything.

`snapshot serve`, `snapshot export` and a `snapshot run` without `--memory-from` or `--memory-base`
refuse such a snapshot, and `snapshot create` refuses its VM. `--memory-from` restores a Firecracker VM on 4 KiB
pages, without nested virtualization and without GPUs.

**Memory that waits.** `fcvm snapshot hold TAG --memory-from SOCK` takes the memory of such a
snapshot into a memfd and keeps it until the command is ended. The sender does what it does for a
VM. No Firecracker runs meanwhile, so nothing in the snapshot runs, connects or gets a credential.
Once all of the memory is here, one line of JSON on stdout names it: `{"memory_base":PATH}`. A
sender without a control connection 10 s after the last page is an error. The
memfd is sealed: nothing can change it any more. Beside it the command holds a second sealed memfd, the list
of where the memory has data, in the format of `memory.runs`. The name of the memory ends in the number
of the list's descriptor. A VM looks up there which of its listed pages (below) are zeros. To ask the
kernel instead takes a second for a memory with a million stretches of data.

Without `--memory-from`, `snapshot hold TAG` reads the memory image that TAG has on this host. The host
that made an overlay can start a VM from it this way, before anybody else gets it. TAG's lock is held
while the image is read, so no save with `--consume-parent` takes pages out of it meanwhile. TAG has to
be a whole Firecracker snapshot on 4 KiB pages.

While it runs, `snapshot hold` also keeps one copy of TAG's root disk ready, where the store makes no
subvolume snapshots and a VM's disk is a reflink (`src/storage/vm_disks/ready.rs`). A VM on the held
memory takes it with one rename, so two starts never get the same one, and the hold makes the next. A
start that finds none waits for one that is being made, or makes its own. The copy is made once
the disk is whole, and gets the name it is taken by when it is finished. It goes with the hold, and
after a SIGKILL with the next sweep.

`fcvm snapshot run --snapshot TAG --memory-base PATH` maps it privately into the VM. A page that
the guest only reads is the memfd's own, so several VMs on one host share it, and a page it writes
becomes the VM's own. The kernel answers every fault on a page that the memfd has
(`src/uffd/base.rs`).

The memfd has no page where the snapshot has zeros. Left to the kernel, a VM's first touch there would
add a page to the memfd, which stays for as long as the memory is held, and a write would copy it too.
So fcvm answers those faults: it registers the VM's memory for missing pages, and gives each touched
one a page of zeros of the VM's own, also when the guest only reads it. The zeros behind it come along,
to the end of its 64 KiB block: the VM most often asks for them next. A VM does not get the kernel's
shared zero page, because the later write replaces that, and the host then interrupts every processor
the VM runs on. If fcvm ends, the VM ends with it, so no fault stays without an answer. When fcvm is
killed while a fault waits, the host's KVM still finishes that fault for the dying VM
(`async_pf_execute`), and then the kernel answers it: the memfd gets one page, or 2 MiB of them where
the host gives shared memory large pages. A VM that is stopped adds none.

An overlay's pages have to be there before Firecracker touches the memory, or it would see the base's.
Firecracker reads its list of pages (below) after it has given its userfaultfd to fcvm and before it
touches the memory. So the path that the load gets is a pipe in the VM's runtime directory, and fcvm
writes the list into it when the memory is registered and the overlay's pages are in. Without a list it
writes one that names no page. A Firecracker that takes no list does not wait: an overlay is then
refused, and a VM without one can add the pages of zeros to the memfd that its load touches.

A save of the whole VM (`snapshot create --full`) reads every page of it, so it gives the VM a page of
its own for each page of zeros, while the VM is paused. A save of what the VM changed does not.

TAG is the held snapshot or an overlay on it. The restrictions of `--memory-from` hold here too, and
`--no-swap` is refused: it keeps a VM's own cgroup out of swap, and the held memory belongs to the
command that holds it. fcvm checks that the held memory is as long as the snapshot's, and that it is
of the same generation of the snapshot: one that was imported again under that name since is refused.

**Pages put in ahead.** A VM on held memory takes a fault for each page it touches, and a copy for each
page of the base that it writes. `fcvm snapshot prefault-list --pid PID` writes down which pages a
running VM used so far, as `memory.bin.prefault` in the directory of the VM's snapshot
(`src/storage/prefault_list.rs` has the format). `snapshot run --memory-base` gives
Firecracker that list through a pipe, and Firecracker asks the kernel for a private copy of each page the first
VM wrote, before the guest runs. The kernel makes the copies, so the VM sees the bytes of its own
memory whatever the list says. The listed pages that the held memory does not have get their zeros from
fcvm at the same time.

- *When to record.* Once, when a VM of the snapshot has done what the next VMs do first. The VM may run
  meanwhile, and must not have rebooted. It has to run on held memory. The list of a VM of an overlay
  goes to the overlay's base. It has the overlay's pages too, because they are the VM's own from the
  start, and a VM that does not bring them gets copies of the base's. A second recording replaces the
  first. A VM that was started with a list has the written pages of that list too, so they are in its own
  list. The others are in it if this VM read them as well, or ran with `--prefault-map`. To begin anew,
  delete `memory.bin.prefault` before the VM starts.
- *Without a recording.* `snapshot hold` gives a snapshot that has no list one of the pages in its write
  set (`src/storage/write_set.rs`), if an earlier VM left one, and logs a warning if none did. A list made of
  a set that no VM of this snapshot recorded (the provisional one of a create, or the one that came in a
  manifest) lists more than its VMs write, so a later hold replaces it once a File-backend VM of the snapshot
  has recorded one. `memory.bin.prefault.provisional` holds the bytes of such a list; a list that differs
  from it, as `prefault-list` records, stays. `snapshot pack` puts that set into the
  manifest, so a hold of a snapshot from an object store has it too. All of those pages were written, so
  the VM has its copies of them before it runs and maps the others itself.
- *Read or written.* The memory of such a VM maps the held memory privately, so its page table
  (`/proc/PID/pagemap`) says which pages it wrote: those are its own copies, also the ones that got the
  bytes they had, and a page of zeros that the held memory does not have is the VM's own from its first
  read. The others were only read. More of them are listed than the VM touched, because the
  kernel maps the neighbours of a touched page as well. The VM gets its copies of the written ones. With `snapshot run --prefault-map` KVM also maps every page of the list for the VM, so
  its first touch of one takes no fault; the pages of the base that were only read stay the base's. This takes
  `KVM_PRE_FAULT_MEMORY` (x86_64, Linux 6.11), and where that is missing only the copies are made.
- *Which snapshot.* The list names the SHA-256 of the snapshot's `vmstate.bin`. An export carries the
  list, and it still fits after the import. A list of another snapshot is not used.
- *An overlay* uses the list of its base. A page that the overlay brings is the VM's own already and
  keeps the overlay's bytes. A page that the overlay's VMs write and the first VM did not costs what it
  does without a list, and one that they never write costs each of them 4 KiB.
- *Cost.* Each VM has all written pages of the list from the start. Recording refuses more than a
  quarter of the VM's memory.
- *Without it.* A snapshot without a list, a list that is damaged or of another snapshot, or a
  Firecracker whose version does not say `prefault-list`: the VM starts and takes its pages one by one.
  A VM of an overlay needs such a Firecracker, with a list or without, and fcvm refuses to start it on
  another one: it would touch pages before the overlay's are there.
  fcvm logs why a list that is there is not used, and for one that is used, what Firecracker says it
  did with it.
- *Time.* The load has its usual 30 s and as long as a quarter of the VM's memory takes at 50 MiB/s.
  SIGTERM ends it at once.

**Overlays.** `fcvm snapshot create --pid PID --tag TAG --overlay` saves only what a VM changed in the
snapshot it was made from, its base (`src/commands/snapshot_overlay.rs`). A host that has the base
installs it with `fcvm snapshot import --overlay DIR --on BASE --tag TAG`, and starts VMs of it with
`fcvm snapshot run --snapshot TAG --memory-base PATH`, where PATH is the base's held memory. DIR has
the files of the directory that the create made: `config.json`, `vmstate.bin`, the volumes' inode
tables, and three files for the memory (`memory`) and for each disk (`disk`, and for an extra disk its
file's name without the ending, `disk-dir-0`). Other files in it are ignored.

- `NAME.runs`: where the changed pages are, in the format of `memory.runs` above but with the header
  `FCVMOVR1`. A page that no list names is as in the base. With another header neither reader takes
  the other's list. The last run of a disk that is not whole pages ends where the disk does.
- `NAME.zero`: the runs of pages that became zeros, with the same header. No page is in both lists.
- `NAME.pack`: the bytes of the runs in `NAME.runs`, in that order, packed. All numbers are
  little-endian. `FCVMOVP2`, the SHA-256 of the base's `vmstate.bin` (32 bytes), then as 64-bit
  numbers the image's length, the length of the unpacked bytes, the length of a chunk (2 MiB) and the
  number of chunks. For each chunk 40 bytes: its packed length and a zero, 32 bits each, and the
  SHA-256 of its unpacked bytes. Then the chunks in order, each a zstd frame. The prefix (dictionary)
  of a frame is what the base has at the places of the same bytes, so any thread can unpack any
  chunk, and a page that changed in a few bytes takes few.

A base is named by its `vmstate.bin`, because no two saves have the same one, and an import keeps it
while it gives the snapshot a new generation. The import refuses an overlay that was made on another
snapshot, or whose VM had another memory size, Firecracker, image disk or set of disks than the
base has here. The overlay's `config.json` has a digest of each of its other files (the SHA-256 of the
SHA-256s of every 4 MiB), and the import checks them all: a list that lost its end would leave old
pages in the VM, and files of two saves on one base would put a VM's state on another's memory. When a
pack is read, a chunk that does not unpack to the bytes with its digest is an error before any of it
is put anywhere.

With `--stop` the VM never runs again once it is paused, so the create reads what changed on its disks
from the VM's own files, beside its memory. Without it the VM goes on, and the create compares a
reflink copy of the disks that it made during the pause. The create flushes the overlay before it
is published. `--no-sync` leaves that out, for an overlay that nobody needs after a loss of power.

The VM stands still while its memory is compared and packed, and then while the files travel. Most of
that can be done before. `fcvm snapshot overlay-ahead NAME --dir DIR` writes what the VM has changed by
then in its memory, and the VM runs on. `snapshot create --overlay --ahead DIR` then packs only the pages
that are not as those files say. The overlay's memory is in two parts then: `memory-ahead` is what DIR
has, and `memory-since` has each page that is different now, also one that is the base's again. Each
has the three files above, and no `memory` is there, so an fcvm that does not know of the two refuses
the overlay. Where both have a page, `memory-since` has it as it was last. The import needs both, in one
directory. The mover sends `memory-ahead` while the VM runs and the rest after the create.

Before the create pauses the VM it unpacks the first part, which checks it, and keeps the SHA-256 of each
page. A first part that is damaged or on another snapshot is refused there, and the VM runs on, with
`--stop` too. During the pause the create compares those digests with what the VM has. So nothing depends
on how the first part was made: it may have a page that is half of one moment and half of the next, be
old, or be of another VM of the same base, and costs only packing. It has no disks, which the create
reads beside the memory with `--stop`. `overlay-ahead` finds the memory of a running VM where
`snapshot hold` gave it out or where Firecracker mapped the base's memory file. A VM whose memory comes
from a memory server (`snapshot run --pid`) has neither and is refused.

The import copies the files and syncs them, so an installed overlay is whole after a loss of power.
With `--link` it links the files and syncs nothing. That is for a machine that nobody starts again,
such as a container: on btrfs a copy and a sync both wait until the disk has written what it was
given before, and beside a base that is still arriving that can be gigabytes. The digests are
checked in both cases. No link leads out of a btrfs subvolume, and `snapshot create --overlay`
leaves its files in one. Such files are copied, and fcvm logs that.

With `--throwaway` the import does the same, and also moves the base's disks into the overlay's
snapshot and puts the overlay on them, so a start of its VM does not wait for that. The base has no
disks after that, and neither have other overlays on it, whose disks are the base's. That is so
after a failed import, too: to keep a second copy of the disks would be the wait that `--throwaway`
is there to avoid. A VM of any of them is refused, as when a clone took a disk that was still
arriving, unless `snapshot hold` has a copy of the base's disk ready. The next VM on the held memory
still gets that one. The overlay's `config.json` still names the disks that the base had: that says
which snapshot the base is, so its VM finds the base's list of pages (above).

A disk that did not change has empty lists. One without lists is an error, since lists that were lost
would otherwise leave the VM with the base's disk. The overlay has no disks of its own: its
`config.json` names the base's, and the base's generation (`overlay_of`). A VM of it gets its disks as
a VM of the base does, and fcvm writes the overlay's pages into them before Firecracker opens them. A
run of zeros of 128 KiB or more becomes a hole, as in a merge of a diff.
So the base has to stay in the store. `snapshots prune` keeps it, and a run is refused once it was
deleted or made again. The base's disks may still be arriving: fcvm asks for the pieces that the
overlay writes into, waits for them, and leaves the others to Firecracker. The memory's pages are put
into the VM as pages of its own before Firecracker reads any guest memory: whoever touches a page
earlier waits.

The create writes no memory file, not even for a moment. Firecracker saves the VM's state alone and
says where guest memory is in its process (`mem_map_path`, only a build whose version says
`mem-map`). While the VM is paused, fcvm asks `/proc/PID/pagemap` which pages it has, compares those
with the base's memory file, and packs what differs. A page that the VM does not have is as in the
base. That is not so for a page that a balloon gave back, so a VM with a balloon is refused, and one on
huge pages is, too. The VM's record of what it changed since its last snapshot stays, so its next diff
is over the same parent. After the resume the disks are compared: the VM's share the base's blocks
wherever the guest wrote nothing, so fcvm asks the filesystem for the extents of both (FIEMAP), reads
only the pages whose blocks differ, and leaves out those that hold the same bytes again. Of a
compressed extent btrfs tells where the whole starts and not which part a file has, so do not run a
block deduplicator on the store: fcvm reads the pages where one has left its usual trace, two touching
parts of one extent, and could miss others.

A VM of an overlay can be saved with `--overlay` too, and its list of pages recorded. fcvm makes both on
the overlay's base, which the VM's state names (`overlay_base`), and not on the overlay: that one is not
needed any more, and no snapshot is an overlay on an overlay. What the new one has to hold is the VM's
whole difference from the base, and it is found as for a VM of the base:

- *Memory.* The VM maps the base's held memory privately. fcvm put each page of the overlay into the VM
  as one of its own before it ran, the zeros too, so they are among the pages that the save compares
  with the base's memory file. A page that the VM does not have is the base's.
- *Disks.* The VM's disks are copies of the base's that share its blocks, and the overlay was written
  into them before Firecracker opened them. The save compares the VM's disks with the base's, block for
  block, wherever the two no longer share them.

The create refuses, before it pauses the VM, when the base was deleted or made again, when the base has
no disks any more (after an import with `--throwaway`), and when the VM's Firecracker is not the one
that was given the held memory. Without `--overlay` a VM of an overlay is not saved: the overlay has no
memory file that a diff could be written over.

**An archive is trusted as a snapshot made on this host is.** The import checks that the
archive is whole and that it describes itself consistently. It does not make an archive
from an untrusted source safe to restore. The archived config names host paths a restored
VM is given (mapped directories, NFS shares, the image disk), the memory image and the VM
state are loaded as they are, and an image disk the import installs becomes this host's
cached disk for that image: later launches of the image attach it. Import only archives
whose exporter you would let create snapshots on this host.

Before it writes anything the import reads the archive's manifest and its `config.json`,
and refuses the archive unless:

- it is this fcvm's archive version, and the snapshot has the versions this fcvm restores;
- the snapshot was taken on this architecture, with Firecracker;
- it was taken under a data directory with this host's path (`paths.data_dir`): the VM state
  embeds paths under it;
- the Firecracker binary it was taken on is at the recorded path, with the same SHA-256;
- its kernel profile is configured;
- the tag does not exist here;
- the manifest lists the image disk and the pmem store entries the config names, with the
  digests the config records for them;
- the image disk's recorded path is one this host's image cache gives the disk of an image,
  whether this host has the file or not: directly under the cache, named as a launch names
  such a disk (`<digest>.storage-v<N>.img` of this build's format, or
  `<digest>.docker.tar`). `<digest>` is the key a launch gives the image: the encoded part
  of the digest or image id podman prints, or an algorithm, a colon and the encoded part,
  since a launch takes only `sha256:` off the front. A launch reuses a file of that name
  without looking inside. A storage image has to come with the identity the snapshot
  recorded, as `sha256:` and 64 lowercase hex digits;
- an image disk this host has at that path is a regular file and, where the snapshot
  recorded an identity, the build it recorded;
- a pmem store entry is named in this host's store, and for an entry this host lacks, the
  entries belong to the uid the import runs for. An entry's name is a digest of its owner's
  uid and its bytes, and Firecracker reopens the recorded path, so pmem images import only
  for the uid that owns them on the exporting host.

The import then stages the snapshot the way `snapshot create` does: under the tag's lock,
in `<tag>.creating`, which is recorded for reclaim before it is made, with the directory
and its `disk/` as btrfs subvolumes where the store can make them. Every file is written at
the offsets of its data runs, so holes stay holes. The staged directory is renamed to
`<tag>` only after the archive's trailer has verified every file, the directory holds every
file a restore opens, and the files are synced. The rename replaces nothing
(`RENAME_NOREPLACE`): a tag that appeared in the meantime is kept and the import fails. A
cut stream or a digest that does not match installs nothing and removes the staging
directory; a killed import leaves it to the next import or VM launch.

The order after the trailer has verified is the same for every import: the staged directory
is checked for every file a restore opens, the external files are published, `config.json`
is written, the working set is written under the staged snapshot's key, the directory is
synced, and the directory is renamed.

The image disk and the pmem store entries are installed where this host lacks them, and
kept as they are where it has them (the archived copy is then read and dropped). An image
disk is written to a temporary beside its path, recorded for reclaim before the file
exists. Where the snapshot recorded an identity, the temporary must hash to it; a Docker
archive disk has no recorded identity and is installed as the archive carries it, checked
by the archive's trailer only. A pmem entry is written to a temp of the pmem store under
the store's lock, and the name the store gives its bytes must be the recorded path. Both
are published only after the trailer has verified, and neither replaces a file: one that
another process published meanwhile is kept, and an image disk among them has to be the
recorded build.

The image disk gets its name, or the one this host has is checked again, under the lock of
its image in the image cache (`<digest>.lock`), which a launch holds from its look for the
image's disk through the rename that publishes the one it builds. So an import never
publishes into a build in flight on the same kernel: it waits, and then finds the build's
disk under the name. The lock is a flock, which one kernel grants. VMs that share the store
through a FUSE map each get it from their own guest kernel, so a build in another VM is not
kept out, as a launch there is not: a build that replaces the disk an import linked leaves
a snapshot whose restore is refused (image disk build changed). The staged disk is synced
before the lock is taken, so a launch of the image does not wait behind that flush. The
lock file is opened without following a link and is not truncated, a sudo import hands it
to its invoker with the disk, and a user who cannot write the lock file (a run as root left
it) takes the lock through a read-only descriptor.
The digest the import computed while writing the disk is recorded for the published file,
so the first restore does not read the disk again to check it.

A failed import removes its temporaries and their reclaim records; directories it made (the
image cache, the pmem store) and lock files stay. A killed import leaves no temporary for
good: the next import or VM launch removes the image disk's through its reclaim record and
the pmem entry's through the store's collector. External files that were published before a
later step failed stay: each is a whole, verified entry of its store.

- The memory image is always a file in the snapshot's directory, also when the exported
  snapshot was made with `--memory-dir`.
- `config.json` gets a new generation id, no parent snapshot, and each pmem device's
  identity (inode, length and modification time) as its store entry has it on this host.
  Every other field is kept as the export wrote it.
- The working set recorded beside the memory image (`memory.bin.working-set`) is installed
  under the imported snapshot's key, so the first clone restored through a memory server
  replays the pages the exporting host recorded, in their first-touch tiers. The sidecar's
  key is a digest of the snapshot's `config.json` and of the memory image's length and
  modification time, and the import writes both anew. It decodes the archived sidecar under
  the key the exporting host gave it, which it builds from the archived `config.json` and
  the manifest's record of the memory image, and writes the set into the staging directory
  under the key of the staged files. No file of it is written before the trailer has
  verified, and it is synced and renamed into place with the rest of the directory.
  A working set recorded for one workload (`memory.bin.working-set@NAME`, `snapshot serve
  --working-set-key`) is not in the archive: the export leaves it behind like a lock file.
- A working set is a hint and never fails an import. An archive that carries none installs
  a snapshot without one, and the import says so at info level. An archive that carries
  one the import cannot use also installs a snapshot without one, with one warning that
  gives the reason. The reasons, in the order the import checks them:
  - the snapshot has no memory image;
  - the manifest gives the sidecar another format version than this build's;
  - the sidecar comes ahead of the memory image in the archive (an export writes it after);
  - the staged memory image is not as long as the manifest says, or its size cannot be
    read;
  - the memory image is longer than a working set is recorded for (1 TiB);
  - the sidecar is longer than the working set of an image of that length can be;
  - the sidecar does not decode, or its own header gives another format version or another
    image length;
  - the sidecar's key is not the one the archive's own facts give;
  - the set records no pages;
  - the set cannot be written beside the staged memory image.

  The first six are decided when the sidecar's entry is reached, from the staged memory
  image's real length, and the import then holds none of the sidecar's bytes. After any of
  them, the first clones restored through a memory server fault their pages in on demand
  and record a set.
- What a restore of the snapshot reads that the archive does not carry (mapped
  directories, NFS shares, firmware) is logged as a warning, one line each.

#### Snapshots in an object store: `fcvm snapshot pack`, `snapshot run --from`

**Purpose**: Start a VM whose snapshot is not on the host, from S3 or any other store that answers
HTTP range requests, while the snapshot is still being fetched.

```bash
# Once, on a host that has the snapshot
fcvm snapshot pack browser --out ./packed --disk-reads reads.jsonl
aws s3 cp --recursive ./packed s3://BUCKET/browser/

# On any host. urls.json: {"manifest":URL,"data":URL}, for example two presigned URLs
fcvm snapshot run --from urls.json --fetch-connections 256

# Or fetch it once and start many VMs on the one copy of its memory
fcvm snapshot hold --from urls.json                 # prints {"memory_base":PATH}
fcvm snapshot run --snapshot browser --memory-base PATH
```

`pack` writes two objects. `data` has the bytes of the memory and of the disks, without pages of
zeros, in this order:

1. the memory pages that VMs of the snapshot used so far, by the time of their first use. `snapshot
   serve` records them (see "Working-Set Replay"), so run a VM or two from it first;
2. the 4 MiB disk pieces in the list of `snapshot run --record-disk-reads`, if one is given;
3. the memory in the same 64 KiB as one of the first pages, then what is in the same 2 MiB. The
   guest's kernel hands out other pages in each VM, but mostly near the recorded ones;
4. the rest of the memory, then the rest of the disks.

`manifest` cuts that into chunks, 1 MiB each in front and up to 8 MiB after that, and says for each one its
SHA-256 and which pages or disk pieces its bytes are. It also carries the small files of the
snapshot's archive, without the recorded working set (the order of `data` says the same, and a fetch
leaves it out of an older pack that holds it), and the snapshot's write set if it has one, for `snapshot hold --from`. The directory
and both files are for their owner only, because they hold the VM's memory. The format is in `src/remote/manifest.rs`.

`--from` (`src/remote/fetch.rs`) opens its connections, reads the manifest, and does what a caller of
`snapshot import --memory-arrives` and `--memory-from` would: it writes the archive without the data,
imports it, and starts the VM. Meanwhile each connection fetches chunks, one request each:

- *Order.* First the chunk that a processor or a disk request of the VM waits for, else the next in
  the object. A starting VM therefore finds most of what it touches there already, and what the
  recording missed jumps the queue. When the fetch is for a VM, nothing after the front is asked for
  until the front is here: on a 300 Gbit/s host with 512 connections the rest took so much of the
  network and of the processors that the front came 3 times later. The threads that fetch also have a
  lower priority than those that start and run the VM.
- *Slow answers.* A store answers a few requests in a thousand many times slower than the rest. A
  chunk that the VM waits for, or one of the last, is asked for again on another connection after
  150 ms, and the first answer counts.
- *Checks.* A chunk is checked before the VM gets any byte of it. A chunk with another SHA-256, or
  one that fails six times, ends the VM with the reason.
- *Before the VM is there* up to 4 GiB of memory chunks wait in buffers. A forked child does not get
  them (`MADV_DONTFORK`): fcvm forks to start Firecracker.
- *Holes in a disk.* Holes of up to 256 KiB inside a piece are written as zeros. Each VM of a hold gets
  its own reflink copy of the disk, and the time that takes grows with the runs in it.

The snapshot is installed under its tag for this one VM, because the VM takes the arriving disk, and
is removed when the VM ends, or by the next launch after a killed fcvm. A host that already has a
snapshot of that name refuses it. A snapshot with `--pmem` images cannot be packed. A URL can
carry a signature that lets anybody read the object, so the URLs come from a file and no error that
fcvm prints shows a URL's query (`utils::without_queries`). A snapshot is trusted as an archive is
(`fcvm snapshot import`): start only those whose maker you would let create snapshots on this host.
The restrictions of `--memory-from` hold.

With `RUST_LOG=fcvm=info` one line, `fetched snapshot`, says when the manifest, the front, the memory
and the disks were there, in milliseconds from the start, and how many requests that took.

#### `fcvm ls`

**Purpose**: List running VMs.

**Usage**:
```bash
fcvm ls [--json] [--pid <PID>]
```

**Options**:
```
--json                    Output in JSON format
--pid <PID>               Filter by fcvm process PID
```

**Example output**:
```
NAME           PID     STATUS    HEALTH    NETWORK   IMAGE
my-nginx       12345   running   healthy   bridged   nginx:alpine
clone-1        12350   running   healthy   rootless  (clone)
```

#### `fcvm paths`

**Purpose**: Name the directories this binary keeps VM state and data in, for tools
outside fcvm that read state files (the benchmark harnesses under `bench/`).

**Usage**:
```bash
fcvm paths [--json]
```

With `--json` it prints one JSON object on one line, for example
`{"state_dir":"/mnt/fcvm-btrfs/state","data_dir":"/mnt/fcvm-btrfs"}`; without, one
`name<TAB>path` line per directory. Each value is what `paths::state_dir()` and
`paths::data_dir()` return for this config and `FCVM_DATA_DIR`, so a tool that asks
follows the binary wherever it keeps its state. Fields are added, never renamed or
removed. It reads no VM state and creates nothing. A tool asks with the binary and
environment its VMs run with: `sudo` without `-E` drops FCVM_DATA_DIR, and the answer
under it is then the configured directory, as it is for the VMs.

#### `fcvm balloon`

**Purpose**: Read or set the balloon target of a running VM.

**Usage**:
```bash
fcvm balloon (--pid <PID> | --name <NAME>) [MIB]
```

It prints one JSON line, `{"target_mib":96,"actual_mib":64}`: the target the
device was asked to reach, and the size the guest has given it so far. With MIB
it sets the target first (`PATCH /balloon`) and prints right after, so the size
is still on its way. Refused before any request: a Cloud Hypervisor VM (fcvm's
client for it has no balloon call) and a target above the VM's memory. A VM
booted without `--balloon` has no device and cannot get one; whether it has
one is read from `GET /vm/config`. When Firecracker answers the set with a 400,
the error says what it refuses (a device the guest never activated, as with a
kernel that has no virtio balloon driver).

A set holds the VM's snapshot lock from its device check to its report. Every
snapshot of the VM holds that lock from its read of the balloon to its save, and
a pause does not keep a `PATCH` out (Firecracker applies it to a paused VM), so
without the lock a target could land in between and leave a snapshot whose
record and saved device disagree. Two sets cannot interleave either, so each
reports the target it set. A set waits up to 60 seconds for the lock, then fails
and says the target was not set: a snapshot of a large VM holds the lock for
minutes. A report without MIB changes nothing, takes no lock and does not wait.
A `PATCH /balloon` sent to the API socket by anything else is outside the lock.

A set while a workload initializes costs the run its startup snapshot. That
snapshot is named for the target its workload initialized under
(`<key>-balloon<MIB>-startup`), and a restore can set a target but cannot replay
the initialization. When the run turns healthy and its device is no longer at
the target the run started with, the workload initialized under a mix of two
targets and is the startup state of neither. The run takes no startup snapshot,
under either name, and logs why at info. The comparison runs under the per-VM
snapshot lock and before the VM is paused, so a set cannot land between it and
the save, and a VM whose snapshot is not taken is not disturbed. Later runs
restore the shared pre-start snapshot and make their own startup snapshot.
`podman prepare` fails instead, because the snapshot is what it was asked for.
The pre-start snapshot needs no such check: it is taken before the workload
starts and is shared between targets. A target that was changed and changed
back before the run turned healthy is not seen.

The command writes no state. What follows the new target, and what does not:

- **The next snapshot of the VM does.** A memory snapshot and a disk-only
  capture read the device from the VMM, so they record the new target. A
  clone of that snapshot records it in its state, and its relaunch after a
  guest reboot attaches the device at it. The exception is `podman run`'s own
  startup snapshot, which is named for the target the run started with: a run
  whose device is at another target when it turns healthy does not take it
  (below).
- **The VM's own state does not.** `config.balloon_mib` (`fcvm ls --json`)
  keeps the target the VM booted with or, for a clone, the one its restore
  read.
- **The VM's own relaunch after a guest reboot does not.** A cold-booted VM
  relaunches from its launch config and a restored clone from its state, both
  of which hold the earlier target. Firecracker has exited by then, so there
  is nothing to ask.

`test_balloon_command_sets_and_reports_the_target` covers the report, the set,
the unchanged state and the snapshot's record.
`test_balloon_set_cannot_land_between_a_snapshots_read_and_its_save` and
`test_two_balloon_sets_each_report_their_own_target` cover the lock, each with a
failpoint that holds the other side where the set must not land.
`test_startup_snapshot_is_not_taken_after_the_balloon_target_was_changed` covers
the startup snapshot, in the `podman run` loop and in the restore loop, with a
workload that starts only when the test lets it. `podman prepare`'s refusal is
pinned by source, with the two loops' call sites, in
`tests/test_balloon_call_sites.rs`.

#### `fcvm snapshots`

**Purpose**: Manage stored snapshots. A subcommand is required (`ls`, `delete`, or `prune`).

**List snapshots**:
```bash
fcvm snapshots ls [--json] [--filter <user|system>] [--image <NAME>] [--shared]
```

**Delete a specific snapshot**:
```bash
fcvm snapshots delete <NAME> [--force]
```

**Prune snapshots** (deletes system/auto-generated snapshots by default):
```bash
fcvm snapshots prune [--force] [--all] [--image <NAME>]
```

**Options**:
```
ls:
  --json                  Output in JSON format
  --filter <user|system>  Filter by snapshot type
  --image <NAME>          Filter by container image name
  --shared                Show accurate disk usage accounting for btrfs shared extents (slower)

delete:
  --force, -f             Force deletion without confirmation

prune:
  --force, -f             Force deletion without confirmation
  --all                   Delete ALL snapshots (including user-created ones)
  --image <NAME>          Only delete snapshots matching this container image name
```

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `FCVM_DATA_DIR` | `/mnt/fcvm-btrfs` | Base directory for all data |
| `FCVM_RUNTIME_DIR` | `/run/fcvm-<uid>` if it exists or as root, else `<data_dir>/run` | Base directory under which each data directory keeps its VM states and namespace pool, in a subdirectory named from the data directory's path (`paths.runtime_dir` in the config). `sudo fcvm setup --runtime-dir` makes `/run/fcvm-<uid>` (tmpfs: faster starts) and installs `/etc/tmpfiles.d/fcvm-<uid>.conf`, which makes it at every boot; remove that file to undo. Every process that uses a data directory must see the same directory: a container with its own `/run` needs a base named here, and fcvm refuses a data directory whose runtime directory it cannot see. When root makes the runtime directory of another user's data directory in a base that user does not own, the path to the base must hold no symbolic link, or the start fails and says so; a runtime directory that exists is used as it is. `fcvm ls --runtime-dir` prints where a data directory's states are |
| `FCVM_NO_SNAPSHOT` | unset | `1` to disable snapshot creation (same as `--no-snapshot`) |
| `FCVM_NO_WRITEBACK_CACHE` | unset | `1` to mount read-write `--map` volumes without the FUSE writeback cache, so every write goes to the host as it is made and the guest takes a file's size and mtime from the host even while a guest process has it open for writing. Read-only maps never use that cache, and a run with no read-write map is the same run with or without it |
| `FCVM_SNAPSHOT_CONCURRENCY` | `10` | Max concurrent snapshot creations |
| `FCVM_UFFD_MAX_CLONES` | `256` | Clones one `fcvm snapshot serve` will accept. They share that server's failure and fairness domain, so raising it widens the blast radius. Running two serve processes with half the clones each halves what one crashed or overloaded handler takes down |
| `FCVM_SWEEP_EVERY_MS` | unset | How often a start sweeps for what killed fcvm processes left, as `name=milliseconds` pairs separated by commas. The sweeps are `state` (VM states, 60 s), `reclaim` (owner records, 1 s), `cgroup-scopes` (per-VM cgroups, 5 s) and `routed-leases` (routed IPv6 address leases, 5 s); `*` names every sweep not named. `0` makes every start sweep, which costs each start a pass over every VM running |
| `FCVM_CGROUP_PARENT` | `fcvm.slice` | Parent, below the cgroup2 root, of the cgroup each VM and memory server runs in; `none` keeps fcvm in the cgroup it was started in. Unset, an unprivileged fcvm puts `fcvm.slice` inside the cgroup delegated to it. See [Using a VM's own cgroup](#using-a-vms-own-cgroup) |
| `FCVM_CLOUD_HYPERVISOR_BIN` | unset | Path to a `cloud-hypervisor` binary to run instead of the build `[cloud_hypervisor]` pins |
| `FCVM_FIRECRACKER_LOG_LEVEL` | `Info` | Level of Firecracker's own per-VM `firecracker.log`: `Error`, `Warning`, `Info` or `Debug`. Below `Debug` the log is in the VM's runtime directory (tmpfs) and fcvm keeps its last 1 MiB. `Debug` adds one line per vsock packet, which is gigabytes an hour under FUSE-over-vsock volumes, so at `Debug` the log is in the VM's disk directory on the store and kept whole. With `FCVM_KEEP_FIRECRACKER_LOG` set, teardown copies the log's last 16 MiB to `/tmp/fcvm-firecracker-<vm_id>.log`; unset, it copies nothing |
| `FCVM_FIRECRACKER_RESOLVE_TTL_SECS` | `3600` | How long a cached firecracker-fork resolution stays valid before a launch re-queries the remote; `0` forces a query every launch |
| `FCVM_CONFINE` | config | `required` confines every VMM this host starts (see [Confining the VMM](#confining-the-vmm---confine)); it can tighten the config's `[confine] mode`, never loosen it |
| `FCVM_CONFINE_SECCOMP` | `enforce` | `log` allows a confined VMM the syscalls its allowlist does not list and has the kernel record each one, to check a workload before enforcing. It restricts nothing, so `fcvm ls` shows the layer as `seccomp-log`, every such start warns, and a host whose config has `[confine] mode = "required"` refuses it unless the config also has `allow_seccomp_log = true` |
| `FCVM_FIRECRACKER_BIN` | unset | A Firecracker binary for the setup VM of `fcvm setup`, which tries it first, and for a run or restore whose config, kernel profile and snapshot name no Firecracker. With the stock config every run's profile names one, so the variable is not used there; a clone runs another binary with `snapshot run --firecracker-bin` |
| `FCVM_KEEP_FIRECRACKER_LOG` | unset | Set to anything but empty or `0`, teardown copies the last 16 MiB of the VM's `firecracker.log` to `/tmp/fcvm-firecracker-<vm_id>.log`; unset, it copies nothing |
| `FCVM_IPV6_PREFIX` | unset | `--ipv6-prefix` of `podman run` and `snapshot run`: routed mode's prefix, for a host whose own addresses are not a routable /64 |
| `FCVM_NETPOOL_NAME` | none | The namespace pool a clone takes its namespace from and `fcvm netpool` runs or reports on. Without it, the user's shared one |
| `FCVM_ROOTLESS_STACK` | `pasta`, and `tun` for `fcvm serve` | `--rootless-stack` of `podman run`, `podman prepare`, `snapshot run`, `netpool serve` and `serve`: `pasta`, or `tun` (see [Without pasta](#without-pasta---rootless-stack-tun)) |
| `FCVM_UFFD_MODE` | `copy` | `--uffd-mode` of `snapshot serve`, and the mode of the memory server `snapshot run --snapshot` starts for itself: `copy` or `minor`. An NV2 snapshot is always served in copy mode |
| `FCVM_FORCE_UFFD` | unset | Set, `snapshot run --snapshot` restores through a memory server of its own instead of the snapshot's memory file (for debugging and tests, and for `--consume-parent`) |
| `FCVM_HOST_IPV6` | unset | `--host-ipv6` of `snapshot run`: the host identity address a clone takes before its `--on-restore` hook |
| `RUST_LOG` | `warn` | Logging level (`info`, `debug` for verbose) |

---

## Implementation Details

### Directory Structure

```
fcvm/
├── Cargo.toml              # Workspace manifest
├── DESIGN.md               # This document
├── README.md               # User-facing documentation
├── Makefile                # Build and test commands
├── Containerfile           # Test container definition
│
├── src/                    # Host CLI (fcvm binary)
│   ├── main.rs             # Entry point
│   ├── lib.rs              # Module exports
│   ├── paths.rs            # Path utilities for btrfs layout
│   ├── health.rs           # Health monitoring
│   │
│   ├── cli/                # Command-line parsing
│   │   ├── mod.rs
│   │   └── args.rs         # Clap structures
│   │
│   ├── commands/           # CLI command implementations
│   │   ├── mod.rs
│   │   ├── common.rs       # Shared utilities
│   │   ├── exec.rs         # fcvm exec
│   │   ├── ls.rs           # fcvm ls
│   │   ├── paths.rs        # fcvm paths
│   │   ├── podman.rs       # fcvm podman run
│   │   ├── setup.rs        # fcvm setup
│   │   ├── snapshot.rs     # fcvm snapshot {create,serve,run} + UFFD server
│   │   └── snapshots.rs    # fcvm snapshots
│   │
│   ├── firecracker/        # Firecracker integration
│   │   ├── mod.rs
│   │   ├── api.rs          # API client (hyper + hyperlocal)
│   │   └── vm.rs           # VM manager
│   │
│   ├── network/            # Networking
│   │   ├── mod.rs
│   │   ├── bridged.rs      # Bridged networking (iptables)
│   │   ├── pasta.rs        # Rootless networking (pasta)
│   │   ├── routed.rs       # Routed networking (IPv6 veth)
│   │   ├── namespace.rs    # Network namespace management
│   │   ├── veth.rs         # Veth pair management
│   │   ├── types.rs        # Network types
│   │   ├── portmap.rs      # Port mapping utilities
│   │   └── egress_proxy.rs # Host-side multiplexed egress proxy
│   │
│   ├── storage/            # Storage & snapshots
│   │   ├── mod.rs
│   │   ├── disk.rs         # btrfs CoW disk management
│   │   ├── snapshot.rs     # Snapshot management
│   │   └── volume.rs       # Volume handling
│   │
│   ├── state/              # VM state management
│   │   ├── mod.rs
│   │   ├── types.rs        # VmState, VmConfig
│   │   ├── manager.rs      # StateManager (CRUD + loopback IPs)
│   │   └── utils.rs        # State utilities
│   │
│   ├── uffd/               # UFFD memory server
│   │   ├── mod.rs
│   │   ├── server.rs       # Userfaultfd page handler
│   │   ├── handler.rs      # UffdHandler: spawns an external uffd_handler binary; nothing calls it and no crate builds that binary
│   │   ├── working_set.rs  # Record/persist the restore working set
│   │   ├── prefetch.rs     # Replay it into a restoring clone
│   │   └── warmup.rs       # Read it into the page cache ahead of replay
│   │
│   ├── volume/             # FUSE volume handling
│   │   └── mod.rs          # Host → guest filesystem mapping
│   │
│   └── setup/              # Setup utilities
│       ├── mod.rs
│       ├── kernel.rs       # Kernel + firecracker setup/build
│       ├── pasta.rs        # Pinned pasta build (upstream commit)
│       ├── rootfs.rs       # Rootfs setup
│       └── storage.rs      # btrfs storage setup
│
├── fc-agent/               # Guest agent crate
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs         # Entry point
│       ├── agent.rs        # MMDS + Podman orchestration
│       ├── container.rs    # Container lifecycle management
│       ├── exec.rs         # Exec command handler
│       ├── mmds.rs         # MMDS client + restore-epoch watcher
│       ├── mounts.rs       # Mount setup (overlayfs, volumes)
│       ├── network.rs      # ARP/NDP, TCP cleanup, localhost forwarding
│       ├── output.rs       # Container log streaming via vsock
│       ├── proxy.rs        # Guest-side multiplexed egress proxy
│       ├── restore.rs      # Snapshot restore handler
│       ├── system.rs       # System setup (sysctl, cgroups)
│       ├── tty.rs          # TTY/PTY handling
│       ├── types.rs        # Shared types (MMDS config)
│       └── vsock.rs        # Vsock connection utilities
│
├── fuse-pipe/              # FUSE passthrough library
│   ├── Cargo.toml
│   ├── src/
│   │   ├── client/         # FUSE client (mounts in VM)
│   │   ├── server/         # Async server (runs on host)
│   │   ├── protocol/       # Wire protocol (request/response)
│   │   └── transport/      # vsock/Unix socket transport
│   ├── tests/              # Integration tests
│   └── benches/            # Performance benchmarks
│
└── tests/                  # fcvm integration tests
    ├── common/mod.rs       # Shared test utilities
    ├── test_sanity.rs      # VM sanity tests (rootless + bridged)
    ├── test_snapshot_clone.rs # Snapshot/clone workflow tests
    ├── test_egress.rs      # Egress proxy tests (rootless + bridged)
    ├── test_egress_stress.rs  # Egress proxy stress tests
    ├── test_egress_proxy_bench.rs # 8000-connection benchmark
    ├── test_port_forward.rs   # Port forwarding tests
    ├── test_rootless_ipv6.rs  # IPv6 networking tests
    ├── test_exec.rs        # Exec command tests
    ├── test_fuse_in_vm_matrix.rs # In-VM pjdfstest
    ├── test_localhost_image.rs
    ├── test_state_manager.rs
    ├── test_health_monitor.rs
    └── ...                 # 35+ additional test files
```

### Dependencies

**fcvm** (`Cargo.toml`):
```toml
[dependencies]
anyhow = "1"
clap = { version = "4", features = ["derive"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
serde_yaml = "0.9"
tokio = { version = "1", features = ["full"] }
reqwest = { version = "0.11", features = ["json", "rustls-tls"] }
which = "6"
nix = { version = "0.29", features = ["user", "process", "signal", "ioctl", "net"] }
uuid = { version = "1", features = ["v4", "serde"] }
sha2 = "0.10"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
libc = "0.2"
hex = "0.4"
chrono = { version = "0.4", features = ["serde"] }
tempfile = "3"
rand = "0.8"
async-trait = "0.1"
hyper = { version = "0.14", features = ["client", "http1"] }
hyperlocal = "0.8"
```

**fc-agent** (`fc-agent/Cargo.toml`):
```toml
[dependencies]
anyhow = "1"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros", "process", "io-util"] }
reqwest = { version = "0.11", features = ["json", "rustls-tls"] }
```

### Build System (Makefile)

All builds are done via the root Makefile. Run `make help` for the complete target list (see also [CLAUDE.md](.claude/CLAUDE.md#always-use-the-makefile)).

```bash
make build      # Build fcvm + fc-agent
make test-root  # Run all tests (requires sudo + KVM)
make help       # Show available targets
```

### Data Directory

All fcvm data is stored under `/mnt/fcvm-btrfs/` (btrfs filesystem for CoW reflinks).
Override with `FCVM_BASE_DIR` environment variable.

**Layout** (from `src/paths.rs`):
```
/mnt/fcvm-btrfs/
├── kernels/           # Kernel binaries
│   └── vmlinux-{sha}.bin
├── rootfs/            # Base rootfs images (contains /etc/fcvm-setup-complete marker)
│   └── layer2-{sha}.raw
├── initrd/            # fc-agent injection initrds
│   └── fc-agent-{sha}.initrd
├── vm-disks/          # Per-VM CoW disk copies
│   └── {bucket}/{vm-id}/disks/rootfs.raw
├── snapshots/         # Firecracker snapshots
├── state/             # markers: layout, runtime (the directory that holds the VM states)
└── cache/             # Downloaded images and packages
    ├── ubuntu-24.04-arm64-{sha}.img  # Cloud image cache
    └── packages-{sha}/               # Downloaded .deb files
```

**Rootfs Hash Calculation:**
The layer2-{sha}.raw name is computed from:
- Init script (embeds install + setup scripts)
- Kernel URL
- Download script (package list + Ubuntu codename)

This ensures automatic cache invalidation when any component changes.

### State Persistence

**VM State** (`<runtime_dir>/state/vms/<bb>/{vm-id}.json`, `<bb>` the first byte of the vm-id's SHA-256 as two hex digits; the runtime directory is `/run/fcvm-<uid>/<key of the data directory>/boot-<boot id>` when root has made that base (`sudo fcvm setup`) or the caller is root, else `<data_dir>/run/boot-<boot id>`, unless `paths.runtime_dir` names a base; the data directory records which one it is bound to in `state/runtime`, and `fcvm ls --runtime-dir` prints it):
```json
{
  "schema_version": 1,
  "vm_id": "vm-abc123...",
  "name": "my-nginx",
  "status": "running",
  "health_status": "healthy",
  "exit_code": null,
  "pid": 12345,
  "created_at": "2025-01-09T12:00:00Z",
  "last_updated": "2025-01-09T12:00:05Z",
  "config": {
    "image": "nginx:alpine",
    "vcpu": 2,
    "memory_mib": 1024,
    "network": {
      "tap_device": "tap-abc123",
      "guest_ip": "172.16.29.2",
      "loopback_ip": "127.0.0.2"
    },
    "volumes": [],
    "process_type": "vm",
    "snapshot_name": null,
    "serve_pid": null
  }
}
```

### Error Handling

**Strategy**: Use `anyhow::Result` everywhere, with context.

**Example**:
```rust
use anyhow::{Context, Result, bail};

async fn setup_network() -> Result<NetworkConfig> {
    create_tap_device("tap0")
        .await
        .context("creating TAP device for VM network")?;

    add_to_bridge("tap0", "fcvmbr0")
        .await
        .context("adding TAP to bridge")?;

    Ok(NetworkConfig { ... })
}
```

**User-facing errors**:
```rust
// In main.rs
if let Err(e) = run().await {
    eprintln!("Error: {:#}", e);  // Pretty print error chain
    std::process::exit(1);
}
```

### Logging

**Setup** (in `main.rs`):
```rust
use tracing_subscriber::{fmt, EnvFilter};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_target(false)
        .init();

    // ...
}
```

**Usage**:
```rust
use tracing::{info, warn, error, debug};

info!(vm_id = %vm.id(), "starting VM");
warn!(tap = "tap0", "TAP device already exists");
error!(error = %e, "failed to start Firecracker");
debug!(config = ?config, "loaded configuration");
```

**Environment**:
```bash
# Set log level
export RUST_LOG=fcvm=debug

# Run with debug logs
RUST_LOG=trace fcvm podman run --name trace nginx:latest

# Firecracker's own level for the per-VM firecracker.log: Error, Warning, Info (default) or Debug.
# Debug adds one line per vsock packet, which is gigabytes an hour under FUSE-over-vsock volumes.
FCVM_FIRECRACKER_LOG_LEVEL=Debug fcvm podman run nginx:alpine
```

---

## Testing Strategy

### Test Infrastructure

**Network Mode Guards**: The fcvm binary enforces proper network mode usage:
- **Bridged without root**: Fails with helpful error message suggesting `sudo` or `--network rootless`
- **Rootless with root**: Runs but prints warning that bridged would be faster

**Test Isolation**: All tests use unique resource names to enable parallel execution:
- `unique_names()` helper generates timestamp+counter-based names
- PID-based naming for additional uniqueness
- Automatic cleanup on test exit

**Test Tier Organization** (feature-gated):
- `test-unit`: No feature flags, fast tests without VMs
- `test-integration-fast`: `--features integration-fast,privileged-tests` (quick VM tests <30s)
- `test-root`: All features including `integration-slow` (pjdfstest, slow VM tests)
- Filter by name pattern: `make test-root FILTER=exec`
- Container configs: `CONTAINER_RUN_ROOTLESS` (unit) and `CONTAINER_RUN_ROOT` (VM tests)

### Unit Tests

Test individual components in isolation:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_port_mapping() {
        let pm = PortMapping::parse("8080:80").unwrap();
        assert_eq!(pm.host_port, 8080);
        assert_eq!(pm.guest_port, 80);
        assert_eq!(pm.proto, Protocol::Tcp);
    }

    #[tokio::test]
    async fn test_firecracker_client() {
        // Mock Firecracker API
        // Test API calls
    }
}
```

### Integration Tests

Test full workflows:

```bash
#!/bin/bash
# tests/integration/test_run.sh

# Test rootless mode (no sudo required)
fcvm podman run --name test-nginx --network rootless nginx:alpine &
PID=$!
sleep 5
kill $PID

# Test bridged mode with port forwarding (requires sudo for iptables/TAP)
sudo fcvm podman run --name web --network bridged --publish 8080:80 nginx:alpine &
PID=$!
sleep 5
curl http://localhost:8080  # Should return nginx page
kill $PID

# Test snapshot & clone (rootless with port forwarding)
fcvm podman run --name baseline --network rootless --publish 9090:80 nginx:alpine &
BASELINE_PID=$!
sleep 5  # Wait for VM to be healthy

# Create snapshot
fcvm snapshot create --pid $BASELINE_PID --tag warm

# Start memory server
fcvm snapshot serve warm &
SERVE_PID=$!
sleep 2

# Spawn clone (inherits network mode + port mappings from snapshot)
fcvm snapshot run --pid $SERVE_PID --name clone1 &
CLONE_PID=$!
sleep 2
curl http://localhost:9090  # Should return nginx page in <2s

kill $CLONE_PID $SERVE_PID $BASELINE_PID
```

**Note**: Network mode is set on the baseline VM: `--network rootless` (default, no root required) or `--network bridged` (iptables/TAP, requires sudo). Clones inherit the network mode and port mappings from the snapshot automatically.

### POSIX Compliance (pjdfstest)

The fuse-pipe library passes the pjdfstest POSIX compliance suite. Tests run via `make test-root` or `make container-test-all`.

**Test Counts**:
- 237 total test files in pjdfstest
- 54 skipped on Linux (FreeBSD/ZFS/UFS-specific)
- 183 real test files run
- **8789 assertions** pass

**Skipped Categories** (via `quick_exit()` - outputs trivial "ok 1"):

| Category | Files | Skipped | Real | Reason |
|----------|-------|---------|------|--------|
| granular | 7 | 7 | 0 | FreeBSD extended ACLs only |
| open | 26 | 8 | 18 | FreeBSD-specific open behaviors |
| link | 18 | 6 | 12 | FreeBSD hardlink semantics |
| rename | 25 | 5 | 20 | FreeBSD rename edge cases |
| rmdir | 16 | 4 | 12 | FreeBSD rmdir behaviors |
| ftruncate | 15 | 3 | 12 | FreeBSD:UFS specific |
| mkdir | 13 | 3 | 10 | FreeBSD:UFS specific |
| mkfifo | 13 | 3 | 10 | FreeBSD:UFS specific |
| symlink | 13 | 3 | 10 | FreeBSD:UFS specific |
| truncate | 15 | 3 | 12 | FreeBSD:UFS specific |
| unlink | 15 | 3 | 12 | FreeBSD:UFS specific |
| chflags | 14 | 2 | 12 | Some UFS-specific flags |
| chmod | 13 | 2 | 11 | FreeBSD:ZFS specific |
| chown | 11 | 2 | 9 | FreeBSD:ZFS specific |
| mknod | 12 | 0 | 12 | All run |
| posix_fallocate | 1 | 0 | 1 | All run |
| utimensat | 10 | 0 | 10 | All run |

**Skip mechanism**: Tests check `${os}:${fs}` and call `quick_exit()` for unsupported OS/filesystem combinations. This outputs TAP format `1..1` + `ok 1` (trivial pass) rather than running real assertions.

---

## Performance Targets

### Clone Speed

**Goal**: <1 second from `fcvm snapshot run` to ready

**Measured**: 34 ms median to exec-ready, by stage in
[PERFORMANCE.md](PERFORMANCE.md#clone-spawn--exec-ready-latency)

**Optimizations**:
- Pre-warmed snapshot (container already running)
- CoW disks (no disk copy)
- Shared memory pages
- Fast network setup (TAP device creation)

### Resource Efficiency

**Memory**:
- What a clone holds depends on the restore backend and on what the workload writes;
  [Clone Memory Sharing](#clone-memory-sharing) has the measurements for four nginx clones

**CPU**:
- Support vCPU overcommit (e.g., 32 vCPUs on 8 cores)
- KVM handles scheduling efficiently
- Minimal overhead when VMs are idle

---

## Security Considerations

### Isolation

- **VM-level isolation**: Full hardware virtualization via KVM
- **No shared kernel**: Each VM has its own kernel
- **No container escape**: Podman runs inside VM, not on host

### Rootless Mode

- **No root required**: Entire stack runs as regular user
- **User namespaces**: pasta uses user namespaces
- **No privileged operations**: No sudo, no CAP_NET_ADMIN

### Privileged Mode

- **Requires CAP_NET_ADMIN**: For TAP/iptables setup
- **Minimal privileges**: Only for network setup, not VM execution
- **Firecracker jailer**: Can use jailer for additional sandboxing (future)

### Snapshot Security

- **Snapshot contains full VM state**: Including memory (may have secrets)
- **Encrypt snapshots**: Option to encrypt at rest (future)
- **Access control**: Snapshots stored in user-owned directories

### `fcvm serve`

`fcvm serve` checks no credentials and listens on 127.0.0.1, so to keep web pages in a browser on the same host from using it, it answers 403 to any request whose `Host` is not a loopback name or address or whose `Origin` is not the server's own.

### Confining the VMM (`--confine`)

`--confine` on `podman run` or `snapshot run` (or, for every start on a host,
`[confine] mode = "required"` in the config or `FCVM_CONFINE=required`) runs the VM's
Firecracker with two layers:

- **Process:** no capabilities and none regained by its exec, `no_new_privs`, no core dumps.
- **Syscalls:** an allowlist per Firecracker thread
  (`resources/seccomp/firecracker-confined-<arch>.json`): Firecracker's own shipped filter
  for the pinned commit, less io_uring, plus the calls glibc makes where musl makes others
  and `fstatfs`, which that Firecracker calls and its filter omits. It has no process
  creation, exec, ptrace, mount, bpf, unshare or setns. The VMM runs with
  `MALLOC_ARENA_MAX=1`, so that glibc grows the heap with `brk`, which the allowlist has,
  and does not reserve an arena for each thread with a kind of `mmap` that three of the
  four thread classes lack; and
  with `TZ=<UTC>0`, so that glibc reads no time zone file at the first log line, which the
  API and vCPU threads could not do. Firecracker's own log is therefore stamped in UTC.

A start that cannot be confined is refused, never run unconfined. Confinement needs
rootless networking, the Firecracker backend, the default build of Firecracker, and a
kernel with Landlock ABI 9 or later. A kernel profile that pins its own Firecracker is
refused, and so is a start that passes a host device through (`--gpu`): the allowlist has
no VFIO request. `fcvm setup` compiles the allowlist beside each Firecracker it builds from the
commit the allowlist is derived from, and records the compiled file's SHA-256 beside it
(`<filter>.sha256`). A confined start opens the filter without following a symbolic link
and refuses one that is not a regular file owned by the user (or root, or the owner of
the Firecracker binary), that its group or other users can write, that sits under a
directory someone else owns or its group or other users can write (a sticky directory
such as `/tmp` excepted), or whose bytes are not the recorded ones. It checks before
anything is created, so a host that was upgraded and not set up again, or whose
Firecracker binary is not there, is told to run `fcvm setup` with nothing started.
`fcvm setup` rebuilds a filter that does not match its record, writes the filter and the
record with mode 0644 whatever the umask, and takes group and other write off the
directory of the Firecracker it builds. The launch checks again and hands the VMM the bytes it
checked, in a sealed memory file. Another binary (`--firecracker-bin`, or the one an
older snapshot recorded) has no recorded filter and is refused the same way. Once
Firecracker has built the VM, fcvm reads every thread of the VMM from `/proc` and
requires each to run under a seccomp filter of its own: more filters than fcvm's own
threads have, since a VMM inherits whatever fcvm runs under (a systemd unit's
`SystemCallFilter=`, a container's default profile). Otherwise it kills the VMM and fails
the start naming the threads, because Firecracker accepts a filter file that installs
nothing. A restore is checked before its guest resumes; a boot within 5 s of its guest's
start (the check waited 0 to 6 ms in the test suites). `fcvm ls` shows the layers a VM
runs with.

The `[confine]` table takes `mode` and `allow_seccomp_log` and refuses any other key, so
a misspelled `mode` is an error and not `off`. When `fcvm setup` cannot build the
allowlist's compiler it warns, removes the build's checkout and records the failure
beside the Firecracker binary (`<firecracker>.seccompiler-bin.build-failed`); it does not
build again for a day or until that file is removed, and a confined start is refused
meanwhile.

**What the two layers do not stop.** The record and the filter belong to the same user
as fcvm, so the digest catches a damaged, truncated or half-replaced filter and not a
process that already runs as that user. A confined VMM is such a process, and the
allowlist still lets it open and write any file its uid can (`openat`, `write`), connect
to any Unix socket its uid can reach (`socket`, `connect`), and signal any process of its
uid, fcvm included (`tgkill`, `tkill`). A compromised confined VMM can therefore replace
the filter, its record or the Firecracker binary for later starts, or stop the fcvm that
watches it. Closing that needs the file and socket layer (Landlock: the paths the VMM may
read and write, the Unix sockets it may reach, signals scoped to itself), which fcvm does
not apply yet. Until it does, confinement narrows what a compromised VMM can ask the
kernel for; it is not a boundary between the VMM and the rest of the user's files.

**A syscall outside the allowlist kills the VMM, and the guest with it.** fcvm logs at ERROR
which Firecracker thread made which syscall. That holds at any point of the thread, also while
it allocates memory or writes a log line: Firecracker's handler for the trap allocates nothing
and takes no lock. The allowlist covers what fcvm's test suites
ask of Firecracker; a workload that takes Firecracker down a path they do not can hit a
syscall it does not list. Check a workload first with `FCVM_CONFINE_SECCOMP=log`: a syscall
outside the allowlist is then allowed and the kernel records it as an audit record of type
`SECCOMP` that names the thread (`comm=`, in hex when the name holds a space, as a vCPU
thread's `fc_vcpu 0` does) and the syscall number (`syscall=`):

```bash
FCVM_CONFINE_SECCOMP=log fcvm podman run --confine --name check my-image
sudo grep -h 'type=SECCOMP' /var/log/audit/audit.log* | grep 'exe="[^"]*firecracker'
```

(The kernel writes `exe=` as hex when the path holds a space, which this pattern misses;
`scripts/confine-seccomp-audit.sh` decodes those.) Log mode restricts nothing:
every start in it warns, `fcvm ls` lists the layer as `seccomp-log` and not `seccomp`, and
a host whose config sets `[confine] mode = "required"` refuses it unless the config also
sets `allow_seccomp_log = true`. Where only `FCVM_CONFINE=required` in the environment
requires confinement, log mode is accepted, since whoever sets that variable can leave it
unset.

Without auditd the records go to the kernel log, rate-limited, so a run can lose some.
auditd rotates its log (by default it keeps five files of 8 MB), so a syscall made in a
loop can push earlier records out of all of them: read every file, and raise
`max_log_file` in `/etc/audit/auditd.conf` if they filled. No record over a representative
run means enforce mode would not have stopped it.

A syscall made through another architecture's entry (on x86_64, `int 0x80`) is not trapped:
libseccomp's default for it, which Firecracker's compiler does not change, kills the
calling thread and leaves the process. That is the same under Firecracker's own filters.

---

## Kernel Profiles

Every kernel in fcvm is delivered through an explicit profile. The shipped `default`, `nested`, and `btrfs` profiles are built from source and downloaded from content-addressed GitHub releases. User-defined profiles may instead use an archive URL.

A profile delivers a kernel in one of three ways:
1. **Source release** (the shipped profiles): Downloads a published kernel or builds it locally from `kernel_version`/`kernel_repo`
2. **URL-based**: Downloads a pre-built kernel archive
3. **Inherited**: Uses the default profile's kernel, adding only runtime overrides (boot_args, firecracker_args, etc.)

### Configuration Reference

```toml
# Custom kernel profile (build from source)
[kernel_profiles.minimal.amd64]
description = "Minimal kernel for fast boot"
kernel_version = "6.12"
kernel_repo = "your-org/your-kernel-repo"
build_inputs = ["kernel/minimal.conf", "kernel/patches/*.patch"]
kernel_sha = "0123456789ab" # required when publishing the profile
kernel_config = "kernel/minimal.conf"
patches_dir = "kernel/patches"
# firecracker_bin = "/usr/local/bin/firecracker-custom"
# firecracker_args = "--extra-flag"
# boot_args = "quiet"
```

| Field | Required | Description |
|-------|----------|-------------|
| `kernel_url` | URL-based | URL to kernel archive (e.g., Kata release tarball) |
| `kernel_archive_path` | URL-based | Path within the archive to extract the kernel binary |
| `kernel_local_path` | No | Local filesystem path to kernel binary (overrides URL) |
| `kernel_version` | Custom | Kernel version (e.g., "6.18.3") |
| `kernel_repo` | Custom | GitHub repo for releases |
| `build_inputs` | Custom | Files to hash for kernel SHA (supports globs) |
| `kernel_sha` | Published custom | Verified 12-digit build-input hash used outside a source checkout |
| `base_config_url` | Custom | Base kernel .config URL (e.g., Firecracker's microvm config) |
| `kernel_config` | No | Kernel config fragment file path (applied on top of base) |
| `patches_dir` | No | Directory containing kernel patches |
| `firecracker_bin` | No | Custom Firecracker binary path |
| `firecracker_args` | No | Extra Firecracker CLI args |
| `boot_args` | No | Extra kernel boot parameters |
| `rootfs_type` | No | Root filesystem type: `"ext4"` (default) or `"btrfs"` (converts via btrfs-convert) |
| `nvidia` | No | Table pinning an NVIDIA driver and container toolkit; setup builds a driver image for the profile's kernel (see GPU Passthrough) |

### How It Works

1. **Config is source of truth**: All kernel versions and build settings flow from `rootfs-config.toml`
2. **SHA computation**: fcvm hashes all files matching `build_inputs` and verifies a published profile's `kernel_sha`; installed binaries use that manifest value when source files are absent
3. **Download first**: Tries `kernel_repo` releases with tag `kernel-{profile}-{version}-{arch}-{sha}`
4. **Build fallback**: If download fails and `--build-kernels` is set, Rust generates build scripts on-the-fly
5. **Config sync**: `make build` syncs embedded config to `~/.config/fcvm/`

### Customizing the Base Image

The rootfs is built from `rootfs-config.toml`:

```toml
[base]
version = "24.04"
codename = "noble"

[packages]
runtime = ["podman", "crun", "fuse-overlayfs", "skopeo"]
fuse = ["fuse3"]
system = ["haveged", "chrony"]
debug = ["strace"]

[services]
enable = ["haveged", "chrony", "systemd-networkd"]
disable = ["snapd", "cloud-init"]

[files."/etc/myconfig"]
content = """
my custom config
"""
```

After changing the config, run `fcvm setup` to rebuild the rootfs with the new SHA.

### Firecracker Branch Resolution

A Firecracker that `[firecracker]` or a kernel profile
pins by `commit` (the default config does) is found with no network access. One that names
only a branch is built from the branch's head, which a launch resolves with `git ls-remote`
at most once per `FCVM_FIRECRACKER_RESOLVE_TTL_SECS`, caching the answer in
`<assets_dir>/firecracker/<profile>-<identity>.resolved.json`. `fcvm setup` always queries
the remote and rewrites that file, so a rebuilt branch takes effect at once. `<binary>
--version` probes are cached by the binary's path, mtime and size, so a rebuilt binary is
checked again.

---

## GPU Passthrough (guest side)

A container in an fcvm clone can use an NVIDIA GPU passed through to the VM
with VFIO. The golden snapshot is taken with Firecracker's PCI transport
(`--enable-pci`) and no GPU. Each clone restores from it, Firecracker attaches
the GPU to the paused VM (`device_passthrough` in the LoadSnapshot body), and
the guest makes it usable before the container starts. This section covers the
guest: the `gpu` kernel profile, the NVIDIA driver image, and fc-agent.

### Kernel: the `gpu` profile

`[kernel_profiles.gpu.{arm64,amd64}]` builds the default kernel plus
`kernel/gpu.conf` (`kernel/gpu-x86.conf`):

| Option | Why |
|--------|-----|
| `CONFIG_PCI`, `CONFIG_PCI_MSI`, `CONFIG_PCI_HOST_GENERIC` / `CONFIG_PCI_MMCONFIG`, `CONFIG_ARM_GIC_V3_ITS` | Firecracker's PCI transport: ECAM config space and MSI-X only (no INTx). All are in Firecracker's base config; declaring them makes the build fail if a base-config change drops one. |
| `CONFIG_MODULES`, `CONFIG_MODULE_UNLOAD` | The NVIDIA driver is out of tree. |
| `CONFIG_FW_LOADER` | GSP firmware, which the open modules boot on Turing and later. |
| `CONFIG_MMU_NOTIFIER` | nvidia-uvm calls `__mmu_notifier_register()`. The option has no prompt upstream and nothing in this kernel selects it, so `kernel/patches-gpu-7.3` carries a one-line Kconfig patch giving it one. |

It is a separate profile, not the default, because module support and the
Kconfig patch would change the default kernel's release identity and every
default snapshot cache key for VMs that never see a GPU, and because GPU VMs
need the device-passthrough Firecracker build and `--enable-pci`, which the
profile carries (`firecracker_branch = "fcvm/gpu-phone-9b58cc99-level-info"`, the
`[firecracker]` chain with the gpu commits on top). No release is published for
it yet; `make setup-gpu` builds it locally.

### The NVIDIA driver image

`[kernel_profiles.gpu.<arch>.nvidia]` pins one driver version per architecture
(amd64 580.196.07, the R580 long-term branch; arm64 595.112.07, the first branch
whose cuda-checkpoint supports ARM CPUs; both support Turing T4/T4G) and one
nvidia-container-toolkit version (1.20.1), each by URL and SHA-256.
`fcvm setup --kernel-profile gpu` builds a read-only ext4 image
(`src/setup/nvidia.rs`) holding:

```
lib/modules/<release>/extra/{nvidia,nvidia-uvm}.ko, nvidia.params
lib/firmware/nvidia/<version>/gsp_{tu10x,ga10x}.bin
usr/lib/<triplet>/lib*.so.<version> and their soname links
usr/bin/{nvidia-smi,nvidia-persistenced,nvidia-debugdump,nvidia-cuda-mps-*}
usr/bin/{nvidia-ctk,nvidia-cdi-hook}
```

The build configures and builds the profile's kernel tree from the same
inputs as the kernel artifact (`make <image> modules`, so `Module.symvers`
exists and modpost checks every symbol), then builds the modules from the
driver's `.run` against it. Modules, libraries and firmware come from that one
`.run`, and the build refuses a module whose `modinfo` version is not the
pinned version or whose vermagic is not this kernel.

The table's `module_type` picks the modules:

| `module_type` | Sources | nvidia.ko parameters | GPU initialisation on a T4 |
|---|---|---|---|
| `open` (default) | `kernel-open/` | none | boots the GSP firmware: 1,113 to 1,156 ms |
| `proprietary` | `kernel/` | `NVreg_EnableGpuFirmware=0` | resource manager on the CPU: 576 to 623 ms |

The times are `nvidia-persistenced`'s start in a gpu VM with the driver
unloaded and the GPU removed and rescanned, two rounds per variant, twice; the
proprietary modules with the GSP firmware left on took 1,111 to 1,223 ms. The
stage writes the parameters to `nvidia.params` beside the modules and fc-agent
passes them to `insmod`. The gpu profile uses `proprietary` on amd64 and on
arm64. On a g5g.metal (T4G) the proprietary modules took `nvidia-persistenced`'s
start from 1,285 to 609 ms and `gpu_ms` from 1,823 to 1,026, medians of eight
restores each (see "arm64: g5g.metal" under Verified on hardware). With the GSP firmware
off the proprietary modules are allowed on Turing and Ampere GPUs only:
`fcvm podman run --gpu` refuses any other NVIDIA GPU before launch when the
profile builds them, and names `module_type = "open"` as the setting that runs
it. `fcvm snapshot run --gpu` restores the driver image the snapshot recorded,
which the current profile does not name, so it does not check; the guest's
attach fails closed for a GPU that driver cannot run.

The stage also lets nvidia.ko load with no GPU on the bus. `nvidia_init_module`
refuses an empty bus unless an NVSwitch is present, and all three refusals
test one local, `is_nvswitch_present`; the stage sets it to `NV_TRUE` in the
chosen sources' `nv.c` and fails the build if the declaration is not there
exactly once. The image is named
`nvidia-<version>-<profile>-<kernel version>-<arch>-<key>.ext4` under
`<assets_dir>/nvidia/`, where the key hashes the kernel's identity, the pinned
table and the build stage. It is not in the rootfs: VMs without a GPU do not
carry it, and a driver bump does not rebuild the rootfs.

### Interface with the host

1. **Golden VM boot.** The host attaches the driver image
   (`crate::setup::ensure_nvidia_driver_image("gpu", allow_create)`) as a
   read-only virtio-blk drive and names it in the container plan:
   `"gpu_driver": {"device": "/dev/vdX"}`. fc-agent mounts it read-only at
   `/run/fcvm-gpu/driver` with the extra disks, before the pre-start snapshot,
   so every clone has it. It is not mounted into the container. Right after
   the mount, fc-agent points `firmware_class.path` at the image's firmware
   and loads `nvidia.ko` and `nvidia-uvm.ko` with no GPU present, so the
   snapshot carries the loaded driver. A failure there is logged and not
   fatal: the attach loads what is not loaded. The image path
   belongs in the snapshot cache key (it is content-addressed). It cannot be a
   pmem device: a restore with device passthrough refuses pmem.
2. **Restore.** The restore metadata document (the vsock `latest` document and
   its MMDS mirror) carries `"gpus": ["0000:01:00.0", ...]`, the host PCI
   addresses in attach order, and omits the key without GPUs. fc-agent only
   compares the count with what the guest bus shows; guest addresses are the
   VMM's.
3. **Before the ACK.** With a non-empty `gpus`, `handle_clone_restore` starts
   `gpu::attach` at the top of the restore sequence, concurrent with the
   network phases, and awaits it before publication. `attach`:
   - refuses if the container is already running (a clone of a snapshot taken
     after the container started cannot give the container a device);
   - checks the driver image holds modules for the running kernel release;
   - writes `/sys/bus/pci/rescan` and waits up to 10s for that many NVIDIA
     display functions (vendor 0x10de, class 0x03xxxx);
   - points `firmware_class.path` at the image's firmware and `insmod`s
     `nvidia.ko` and `nvidia-uvm.ko` if the boot did not load them (when it
     did, the rescan's synchronous probe binds the GPU to the loaded driver);
   - checks `/proc/driver/nvidia/gpus` lists every GPU and creates
     `/dev/nvidiactl`, `/dev/nvidia<minor>`, `/dev/nvidia-uvm{,-tools}`;
   - starts `nvidia-persistenced` from the image, which initialises the GPU and
     keeps it open, so later processes do not initialise it again;
   - zeroes every byte of each GPU's memory it can allocate with the image's
     `fcvm-gpu-scrub` (see GPU memory between tenants) and fails if any GPU
     was not zeroed;
   - runs, together, `nvidia-smi -L` from the image, requiring one line per
     GPU, and `nvidia-ctk cdi generate --driver-root=/run/fcvm-gpu/driver`
     into `/var/run/cdi/nvidia.yaml`. The spec cannot be generated before
     the GPU is there: it names each GPU by index and by UUID.
4. **Container start.** The container starts after the restore is
   acknowledged, as for any warm start, with `--device nvidia.com/gpu=all`.
   The ACK's phase record carries `gpu_ms`, `gpus` and `gpu_steps`, the
   milliseconds of each attach step (`check_ms`, `rescan_ms`, `nvidia_ms`,
   `uvm_ms`, `nodes_ms`, `persistenced_ms`, `scrub_ms`, `smi_ms`, `cdi_ms`;
   the last two overlap). fc-agent also logs each as
   `gpu: step=<name> elapsed_ms=<ms>`.

Any failure is fatal to the clone before the ACK: fc-agent prints
`FATAL: clone restore failed closed ... restore phase gpu-attach: <cause>` and
shuts the VM down with status 1. Each cause names what was expected and what
the guest saw: the PCI functions present after a rescan, the kernel release
the image was built for, the kernel log's NVRM lines after a failed `insmod`
or `nvidia-smi`.

### GPU memory between tenants

A GPU goes from one VM to the next (a wall GPU lent to a visitor and given
back, any pool of GPUs). NVIDIA documents that newly allocated memory is not
cleared, and documents a scrub on reset only for H100 confidential computing.
Two layers keep one VM's GPU memory from the next, each failing closed:

**In the guest, on every restore.** After `nvidia-persistenced` has
initialised the GPUs and before `nvidia-smi -L`, the CDI spec and the
container, fc-agent runs `/run/fcvm-gpu/driver/usr/bin/fcvm-gpu-scrub`
(`src/setup/nvidia_gpu_scrub.c`, compiled into the driver image by the image
stage). Per GPU it creates a CUDA context, allocates until the device refuses
2 MiB, memsets every allocation to zero, synchronises and frees. It loads the
image's `libcuda.so.1` with `dlopen`, so the stage needs only gcc, and the
stage refuses a binary that needs a glibc newer than 2.34. A context costs
guest memory, so fc-agent passes `--parallel N` from `MemAvailable` (256 MiB
for the first context, 64 MiB for each further one), and the tool sets
`CUDA_DEVICE_MAX_CONNECTIONS=1` and `CUDA_MODULE_LOADING=LAZY`, which cut a
context from about 230 to about 185 MiB. A failed scrub, a missing tool, or
fewer GPUs zeroed than the host attached fails the attach, so the clone is
never acknowledged. This layer holds even when the previous VM was killed and
nothing ran on the host in between. It is skipped when a host scrub vouches for the GPUs
(the clean token, below) and when each GPU reports that its own clear after a confirmed
reset has finished (see "The reset at the last VM's release").

**On the host, between VMs.** `sudo fcvm gpu scrub <sbdf>...`
(`src/gpu/scrub.rs`), for the fleet agent to run after a VM's Firecracker has
exited and before the GPU goes to another VM. On Turing, Ampere and Ada a GPU
clears its own memory after a secondary bus reset and reports when it has
finished; the scrub follows NVIDIA's gpu-admin-tools `--reset-with-sbr
--clear-memory` for that:

1. Refuse unless the GPU is NVIDIA, on vfio-pci, and its `reset_method` is
   `bus`.
2. Take the GPU's lock (`<sbdf>.lock`, exclusively and without waiting) and
   open its VFIO group, and hold both until the outcome is written. A group
   has one opener, so no VM can open the GPU mid-scrub, and a GPU a VM still
   holds (its lease on the lock, or its VFIO group) is reported `busy` and
   left alone.
   Before touching the GPU, mark its record quarantined ("a scrub started and
   has not recorded its outcome"); a scrub that cannot write that mark stops
   there, and one that dies leaves the GPU refused.
3. Set `power/control` to `on` (vfio-pci lets an idle GPU suspend to D3, where
   BAR0 reads all ones) and enable memory decoding; both are restored after.
4. Check `PMC_BOOT_0` names Turing, Ampere or Ada; set VBIOS scratch 22
   (`0x1458`) to 1.
5. Reset through sysfs `reset`, then require the scratch to read 0: the reset
   happened, so the clear-finished bit below is from this reset.
6. Wait up to 5 s each for boot (`0x118234 & 0x3ff == 0x3ff`) and for the clear
   (`0x100b20 & 1`). A read of all ones or 0xbadfxxxx never counts as done.

Each GPU's record is `/var/lib/fcvm/gpu/<sbdf>.json` (`FCVM_GPU_STATE_DIR`):
`scrubs`, `failures`, `quarantined`, the last error and the last timings. A
failed scrub quarantines the GPU, and `check_host_device` refuses a
quarantined GPU, so `podman run --gpu` and `snapshot run --gpu` do not hand it
out until a later scrub of it succeeds. An unreadable record also refuses.
`fcvm gpu scrub` prints one JSON line per GPU with `outcome` `scrubbed`,
`failed` or `busy` and exits 1 unless every GPU was scrubbed; `fcvm gpu
status` prints every record. Only root runs the scrub. Records are written to a
synced temporary file, renamed, and the directory synced.

**The lease.** `podman run --gpu` and `snapshot run --gpu` take a shared
`flock` on `/var/lib/fcvm/gpu/<sbdf>.lock` before the quarantine check, without
waiting, so a launch during a scrub is refused. `snapshot run`, the restore
that attaches the GPU, holds it until its VM has been torn down (the kernel
drops it if fcvm is killed), so a scrub cannot start between the check and
the VMM opening the GPU, nor while the VM runs. `podman run` releases its
lease after the check: its cold-booted VM has no GPU, and the restore that
attaches one takes its own. Each lease is its own open file, so one process
running several VMs holds one per VM. A rootless run cannot create the lock
file in the root-owned directory and is refused when it is missing; root
runs, the scrub and the fleet host's boot (`fleet/ami/host/bind-vfio.sh`)
create it, mode 0644.

**Measuring it.** `make gpu-residue-test GPU=<sbdf>` (`scripts/gpu-residue/`):
VM A fills all the memory it can allocate with 16-byte records (a 64-bit
marker and the offset) and then its container exits, or its fcvm is
SIGKILLed; VM B, restored on the same GPU, allocates as much with `cudaMalloc`,
`cuMemAlloc` or `cudaMallocManaged`, writes nothing, and counts the marker and
the non-zero words in a GPU kernel. A's fill reads its records back before it
reports, and each B scan then writes one marker into its own memory and fails
unless a second scan counts exactly one more. A `same-vm` case runs fill and
scan as two processes in one VM. `HOST_CLEAR="sudo fcvm gpu scrub <sbdf>"`
runs the host scrub between A and B.

**Measured** on 2026-10-23, g4dn.metal (T4, `reset_method` `bus`), driver
580.196.07, the default 1 GiB guest, with both module types:

- open modules (`kernel-open/`, GSP firmware booted): `cudaMemGetInfo` total
  15,636,037,632 bytes; B allocated 15,521,021,952 bytes (`cudaMalloc`,
  `cuMemAlloc`) and 15,456,010,240 (`cudaMallocManaged`);
- proprietary modules with `NVreg_EnableGpuFirmware=0`, the amd64 default since
  #1149 (in the guest, `/proc/driver/nvidia/version` reads "NVIDIA UNIX x86_64
  Kernel Module" and `/proc/driver/nvidia/params` `EnableGpuFirmware: 0`):
  `cudaMemGetInfo` total 15,828,320,256 bytes; B allocated 15,713,959,936 and
  15,648,948,224 bytes, 184 MiB more, since no GSP firmware is resident. No scrub and host only ran 2cb12514 (#1149 merged, before
  the scrub); in-guest only, both, and the host scrub ran 65122f8c (#1158 merged).
  The box was a fresh one for this run alone, checked before and after each
  matrix: CPU 98.97 to 100 percent idle over 5 s, no process holding a VFIO
  group, no fcvm or Firecracker left between runs; the 1-minute load average
  read 6.33 before the first matrix (a build had finished 2 minutes earlier)
  and 1.04 to 2.45 after it.

Each layer ran the nine cases (same-vm, exit and kill, each with the three
allocators). The host scrub runs between two VMs, so it acted on the six exit
and kill cases; same-vm is one VM and has no host step:

| modules | layers | marker words in B | non-zero words in B | scrub time |
|---|---|---|---|---|
| open | none | 0 in all 9 | 0 in all 9 | none |
| open | host only | 0 in all 9 | 0 in all 9 | host 1.21 to 1.24 s per scrub, wall |
| open | in-guest only | 0 in all 9 | 0 in all 9 | `scrub_ms` 413 to 459 |
| open | both | 0 in all 9 | 0 in all 9 | `scrub_ms` 401 to 450, host as above |
| proprietary | none | 0 in all 9 | 0 in all 9 | none |
| proprietary | host only | 0 in all 9 | 0 in all 9 | host 1.22 to 1.24 s per scrub, wall |
| proprietary | in-guest only | 0 in all 9 | 0 in all 9 | `scrub_ms` 280 to 328 |
| proprietary | both | 0 in all 9 | 0 in all 9 | `scrub_ms` 282 to 322, host 1.21 to 1.24 s |

Nothing was found even without either layer: on this driver a later process
of the same VM also gets zeroed memory, and the GPU runs its own clear after
the bus reset VFIO gives it when a VM opens or releases it. Neither is a
documented guarantee, and neither holds for a GPU or a host that resets
another way, which is why both layers stay.

Costs:

- In the guest, one T4, open modules: `scrub_ms` 410 to 447 over six restores,
  and `gpu_ms` 1,693 to 1,846 against 1,277 to 1,647 without the scrub. Inside
  the tool (347 to 401 ms): `cuInit` 47 to 68, context 75 to 87, alloc 3 to 99,
  zeroing 15.5 GB 64 to 73, free 31 to 37, context destroy about 90.
- In the guest, one T4, proprietary modules: `scrub_ms` 283 to 291 over six
  restores, and `gpu_ms` 970 to 1,012 against 681 to 804 without the scrub (15
  restores of 2cb12514).
- Open modules, two T4s in one VM: 632 to 646 ms. Eight in the 1 GiB guest (two at a time):
  2,609 to 2,674 ms, `gpu_ms` 11,798 to 11,834 against 9,249 on main. Before
  the contexts were bounded, eight at once OOM-killed the scrub and the guest.
- On the host, open modules: 1,178 to 1,212 ms per T4 over 17 scrubs (reset 179 to 188, boot
  95 to 103, clear 872 to 904); all eight GPUs at once, 1.23 s wall.
  gpu-admin-tools took 1.46 s for the same on one T4.

Which layer: the in-guest scrub is on every restore's critical path (0.3 to
0.4 s per GPU, and guest memory for a context) and holds whatever happened
before the VM started. The host scrub is off the critical path (between
tenants), confirms through the GPU's own registers that its memory was
cleared, and quarantines a GPU that does not, but it runs only when the fleet
agent runs it and only on Turing to Ada with a bus reset.

**The clean token.** When the host scrub has run, the guest's scrub zeroes memory that is
already zero, on the restore's path. A successful host scrub therefore leaves a token,
`/var/lib/fcvm/gpu/<sbdf>.clean`: it removes any token (and its key) before it touches the GPU
(with the quarantine mark) and writes the new pair, synced, after it records the success. The
token holds this boot's id and a random nonce, and is valid only while it equals
`<sbdf>.clean-key`, which holds the same and which only root can read (mode 0600). The token is
mode 0622, so any user can empty it and none but root can read it, which means none but root
can write a valid one. A restore that holds the GPU's lease takes the GPU's handoff lock
(`<sbdf>.handoff`, exclusively, in address order), takes the token by unlinking it
(`take_clean_token`) and keeps the handoff until its snapshot load has opened the GPU, which
VFIO then holds for that VM alone. So exactly one VM gets the GPU as clean, and no other
restore can open and use the GPU between that VM's token and its open. The restore document
then says `gpus-host-scrubbed` (only when every GPU's token was taken). fc-agent skips its
scrub on that word. Otherwise it scrubs, unless the restore confirmed the GPUs' reset and each
GPU says it has cleared its memory since ("The reset at the last VM's release", below); the
source's unpark always scrubs. A rootless restore cannot unlink the token in the root-owned
directory, so it empties it, which voids it for every VM after it, and scrubs in its own guest.
A scrub that fails or dies, a VM killed after taking the token, a reboot, or a host image baked
with a token (another boot's id) all leave the next VM without the word, so the cost of any of
them is one in-guest scrub, never a skipped one. The token speaks for fcvm's restores only: a
process that opens the VFIO device some other way is not covered, and on the fleet hosts
nothing does.

Measured on 2026-11-13 on one g4dn.metal, prefilled hugepage restores (above), five per
arm onto one T4, with and without `fcvm gpu scrub` of that GPU before each restore. The
GPU phase's parts, medians: the PCI rescan 119 to 125 ms, nvidia-persistenced 1,046 ms,
the scrub 251 to 252 ms, `nvidia-smi -L` 18 to 19 ms (run beside the clocks, 52 to 56 ms).
nvidia-persistenced initialises the GPU, and 575 ms of it is the wait for the T4's own
memory clear after the bus reset of the VFIO open (paused 1.2 s before resuming, it took
466 to 469 ms); it has to finish before anything uses the GPU. `nvidia-smi -L` is the
check that every GPU came up and costs nothing on the path. The scrub is the step the
host can vouch for (these ACKs start after the prefill, 159 to 251 ms before them; the
first frame and token are from the start of the fcvm command):

| | without the token | with it |
|---|---|---|
| phone: ACK, first frame | 2,716, 3,402 ms | 2,468, 3,326 ms |
| llama.cpp: ACK, first token | 2,451, 2,699 ms | 1,995, 2,238 ms |

The llama clone also restored its CUDA process in 309 instead of 509 ms with no scrub
before it.
### Warm GPU snapshots

A restore ends at an empty GPU, so a model server in a clone loads its weights,
compiles and allocates again before it answers. `fcvm snapshot create --gpu-warm`
takes a snapshot of a VM that has its GPUs attached and its CUDA processes running,
with their GPU memory in the snapshot. Firecracker cannot save a passthrough
device, so the GPU state leaves the GPU first, through NVIDIA's cuda-checkpoint
(`cuCheckpointProcess*`, R550 and later; `--device-map` from R580), which the driver
image carries at `usr/bin/cuda-checkpoint`.

cuda-checkpoint supports ARM CPUs from NVIDIA driver 595 (its README, "595
Features"), which is why the arm64 gpu profile pins 595.112.07 (measured on arm64
below). If the source does not get
its GPUs back after a snapshot that was taken, the snapshot is still recorded as
the VM's diff parent before the failure is reported: the VMM has reset its dirty
pages against it.

The sequence (`crate::gpu::warm_gpu_snapshot`, fc-agent/src/gpu_park.rs):

1. **Park** (`fc-agent --gpu-park` over the exec channel). fc-agent finds every
   process with a `/dev/nvidia*` descriptor open, other than nvidia-persistenced,
   and refuses unless cuda-checkpoint reports each one `running`. It locks all of
   them, then checkpoints all of them: the driver copies each process's device
   memory into the process's own memory and closes its GPU handles. It stops
   nvidia-persistenced, checks that nothing holds an NVIDIA device, removes each GPU
   from the guest's PCI bus (`/sys/bus/pci/devices/<addr>/remove`) and writes
   `/run/fcvm-gpu/parked.json` (pids, GPU UUIDs, guest addresses). /run is a tmpfs,
   so the record is in the snapshot. A failure undoes every step taken.
2. **Detach.** `DELETE /device-passthrough/gpu<i>` for each GPU (Firecracker fork
   branch `agent/vfio-passthrough-hotplug`): off the PCI and MMIO buses, device
   reset, BAR mappings and MSI-X routes removed, group out of the container; the
   container goes with the last device, which unpins guest memory.
3. **Snapshot**, as for any VM. Its metadata records `parked_gpus`.
4. **Re-attach** each GPU to the source (`PUT /device-passthrough/gpu<i>` after
   boot, which the fork now accepts) and **unpark** (`fc-agent --gpu-unpark`): the
   same bring-up a restore does (rescan, device nodes, nvidia-persistenced,
   `nvidia-smi -L`), then `cuda-checkpoint --action restore` for each parked
   process and `--action unlock`. The source keeps its GPUs; its CUDA work is
   stopped from the lock to the unlock. Once the park succeeded, step 4 runs
   whatever steps 2 and 3 did, and a failure there is reported with the
   snapshot's own result.

A clone is restored with as many `--gpu` addresses as the snapshot parked
(`snapshot run` refuses any other count before it starts anything). The GPUs are
attached by the load as for any GPU restore, and the restore's GPU step finds the
parked record: instead of the launch gate (which refuses a GPU for a running
container) it brings the GPUs up and restores each process onto them, with
`--device-map <snapshot UUID>=<clone UUID>` when the clone has other GPUs than the
source (each list sorted). The kernel modules stay loaded through the park, so the
container's device nodes keep their numbers. The guest needs memory for the GPU
state it holds: a process's device memory is in guest RAM from the park on.

A GPU restore, warm or not, also loads through a UFFD server (`snapshot serve`, then
`snapshot run --pid`). Attaching the GPU pins all guest memory for DMA with a
long-term `pin_user_pages_remote`, whose page walk cannot wait for a userfaultfd
handler: on a page the server had not filled yet it failed with `Bad address`
(`failed to add guest memory map into iommu table`). The gpu profile's Firecracker
(fork branch `agent/vfio-uffd-populate`) runs `madvise(MADV_POPULATE_WRITE)` over
each memory region before the pin; the populate faults every page as user space
does, the server fills it, and the pin finds it present. Every page is then a
recorded fault, so the snapshot's working set holds all of guest memory and later
clones replay it. Measured on a g4dn.metal, 4 GiB guest, one snapshot: ACK 11.2 s
for the first clone through a serve (every page a demand fault), 3.4 s for clones
that replayed the recorded set (three runs, 3.37 to 3.43 s), against 3.9 s through
the File backend (three runs, 3.86 to 3.92 s). Warm llama.cpp clones through a
serve answered their first token in 3.75 and 4.13 s after the recording clone
(16.2 s), against 5.5 to 6.6 s through the File backend.

#### GPU guest memory: prefilled hugepages

A restore with `--gpu` and no serve process gives its guest 2 MiB hugetlbfs memory that
already holds the snapshot (`src/storage/hugepage_spares.rs`). The DMA map's populate
then finds every page present and the pin walks 3,072 huge pages instead of faulting
1.5 million 4 KiB copy-on-write pages on one thread. fcvm claims a spare: a file on
`/dev/hugepages/fcvm-<uid>` (`FCVM_HUGEPAGE_SPARES_DIR`) whose pages were allocated,
and so zeroed by the kernel, before the restore asked, on the GPU's NUMA node. It
copies the memory file's data extents into the spare on 16 threads (a hole stays
the spare's zeros; a file whose holes take longer than 500 ms to find is copied whole
from there on) and hands the file to Firecracker over a socket (the fork's
`Prefilled` backend, ejc3/firecracker#24), which maps it shared with no userfaultfd.
With no spare the restore allocates the file itself. Once the clone is acknowledged a
detached `fcvm gpu spares fill` replaces the spare it used.

A spare is a `.tmp-<uuid>` file while it is being allocated (its creator holds its
`flock`), and becomes `spare-<uuid>` only once every page is allocated. A claimer opens
it, takes its lock without waiting and unlinks it before it writes a byte, so a named
spare has never held guest memory and two restores never get one file. From the unlink
on, the memory belongs to descriptors and mappings, and the kernel frees it when
Firecracker exits, SIGKILL included. A fill that finds an unlocked `.tmp-` file removes
it. `fill` creates a spare only while `MemAvailable` stays above the floor after it
(`FCVM_HUGEPAGE_SPARES_FLOOR_MIB`, default the larger of 8 GiB and a tenth of memory),
and `fcvm gpu spares trim` releases spares, largest first, while it is below. The fleet
host allows surplus hugepages up to three quarters of memory
(`vm.nr_overcommit_hugepages`, `fleet/ami/host/bind-vfio.sh`), which the kernel takes
from its allocator when a spare or a VM faults one and gives back when the file is
freed. A host that cannot give hugepages, a rootless run without a spare directory, a
snapshot whose guest reports free pages, or a snapshot whose Firecracker has no
`Prefilled` backend restores as before. `FCVM_GPU_GUEST_MEMORY=file` keeps the File
backend.

A clone in prefilled memory is a hugepage VM from then on (no dirty tracking, so its
snapshots are full ones, and they record `hugepages`). A GPU restore of such a snapshot
takes prefilled memory again; a restore without a GPU needs a hugepage pool.

Measured on 2026-11-13 on one g4dn.metal (T4, driver 580.196.07), one boot, five
restores per arm onto the same GPU on node 0, the memory file in the page cache: the
fleet's 6 GiB phone VM (warm snapshot, Robot Park drawing) and a 6 GiB, 8 vCPU llama.cpp
warm clone (Qwen2.5-0.5B, as above). The ACK column is the restored record's, which
then started after the prefill, so the prefill is listed beside it; the last column is
from the start of the fcvm command to the phone's first stamped frame or the first
streamed token. Medians, with the range of the last column:

| arm | prefill | load (populate, pin) | `gpu_ms` | ACK | first frame / token |
|---|---|---|---|---|---|
| phone, File backend (today) | | 3,316 | 2,192 | 5,558 | 6,448 (6,317 to 6,512) |
| phone, File, 1 populate thread, timed | | 3,325 (2,789, 142) | 2,210 | 5,566 | 6,246 |
| phone, File, 8 populate threads | | 3,263 (2,734, 140) | 2,217 | 5,505 | 6,230 |
| phone, hugetlbfs through the UFFD server, 8 threads | | 389 (2, 5) | 2,446 | 2,955 | 3,558 (3,468 to 3,762) |
| phone, prefilled spare | 256 | 406 (4, 5) | 2,435 | 2,869 | 3,750 (3,687 to 3,805) |
| phone, prefilled, no spare | 1,997 | 406 | 2,509 | 2,939 | 5,542 |
| llama, File backend (today) | | 3,639 | 1,731 | 5,402 | 5,478 (5,176 to 5,554) |
| llama, File, 8 populate threads | | 3,137 | 1,721 | 5,038 | 5,114 |
| llama, hugetlbfs through the UFFD server | | 1,186 | 1,358 | 2,582 | 2,723 (2,649 to 3,202) |
| llama, prefilled spare | 158 | 406 | 1,993 | 2,448 | 2,686 (2,663 to 2,700) |
| llama, prefilled, no spare | 2,025 | 410 | 1,996 | 2,454 | 4,564 |

What the arms show:

- The File backend's load is the populate: 2.8 s of 3.3 s faulting 1.5 million 4 KiB
  copy-on-write pages, then 142 ms to pin them. Eight populate threads did not help
  (2,734 ms): the faults do not scale on one private file mapping.
- 2 MiB pages that are present pin in 5 ms. The UFFD arm got there by replaying the
  recorded set (all of guest memory, since every page is a fault) during the load, and
  needs a hugepage pool and a recording restore first; the spare arm copies 5.8 GiB of
  data in 158 to 256 ms on eight threads and needs neither.
- Without a spare the allocation costs 1.4 to 1.9 s (the kernel finding and zeroing 3,072
  surplus huge pages), which is why the pool keeps one ready.
- `gpu_ms` grew by 200 to 250 ms in every hugepage arm, and nvidia-persistenced took 1,045
  instead of 477 ms. That is the T4 clearing its memory after the bus reset VFIO gives it
  when Firecracker opens it, about 0.9 s (the host scrub's `clear_ms`), which the 2.8 s
  populate used to hide. Holding the restored clone paused for 1.2 s before resuming it
  brought nvidia-persistenced back to 466 to 469 ms and the PCI rescan from 120 to 48 ms.

#### GPU resets: before the restore, not at the VFIO open

vfio-pci resets a GPU when a VMM opens it (`vfio_pci_core_enable`), and the Firecracker fork
resets it again through `VFIO_DEVICE_RESET`: two bus resets of about 180 ms each inside the
snapshot load, after which the T4 clears its memory and the guest's driver waits for it. A
root GPU restore now resets each GPU itself, through sysfs, at the start of the restore,
beside the prefill, and writes an empty `reset_method` so that neither the open nor the
ioctl resets it again; the guard puts `bus` back once the load has opened the GPU
(`src/gpu/reset.rs`). When the GPU's clean token says a host scrub reset and cleared it
since its last VM, it is not reset at all. A rootless restore cannot write sysfs and keeps
the reset at the open. Since 2026-12-25 a root restore also keeps the reset vfio-pci did when
the last VM let the GPU go, when it can prove it (next section).

Every VM still gets a GPU reset since its last tenant, and the place that holds it is the GPU's
handoff: the restore takes it (with its lease) before the token and the reset, and keeps it
until its load has opened the GPU, which VFIO then keeps to that VM; the reset is this
restore's own, the host scrub's that the token stands for, or the last VM's release's. A
restore killed while the method is empty leaves it empty: the next root restore and the next
host scrub put `bus` back before they rely on it. vfio-pci still resets the GPU at release (its
device-set bus reset), since the open recorded that the function reset was off.

Measured on 2026-11-13 on one g4dn.metal, one boot, five restores per arm onto one T4,
prefilled hugepage memory, warm snapshots made by this tree's fcvm (medians, ms; ACK from
the start of the prefill, first frame or token from the start of the fcvm command):

| arm | load | nvidia-persistenced | `gpu_ms` | ACK | first frame / token |
|---|---|---|---|---|---|
| phone, reset at the open, no host scrub | 402 | 1,048 | 2,239 | 2,925 | 3,429 |
| phone, reset at the open, host scrub | 407 | 1,052 | 2,044 | 2,737 | 3,351 |
| phone, early reset, no host scrub | 40 | 473 | 1,563 | 1,879 | 2,395 |
| phone, no reset, host scrub | 40 | 472 | 1,375 | 1,689 | 2,255 |
| llama, reset at the open, no host scrub | 410 | 1,050 | 2,003 | 2,605 | 2,689 |
| llama, reset at the open, host scrub | 406 | 1,049 | 1,569 | 2,168 | 2,256 |
| llama, early reset, no host scrub | 40 | 466 | 1,347 | 1,607 | 1,689 |
| llama, no reset, host scrub | 39 | 465 | 889 | 1,141 | 1,225 |

The early and no-reset arms were driven by hand (`reset` and `reset_method` written by the
benchmark around an unchanged fcvm, the early reset before fcvm started). The same boot, five
restores each, with this tree's fcvm doing it:

| arm | load | nvidia-persistenced | `gpu_ms` | ACK | first frame / token |
|---|---|---|---|---|---|
| phone, early reset beside the prefill, no host scrub | 40 | 990 | 1,994 | 2,296 | 2,833 |
| phone, host scrub, no reset | 40 | 469 | 1,302 | 1,605 | 2,126 |
| llama, early reset beside the prefill, no host scrub | 40 | 1,050 | 1,946 | 2,232 | 2,304 |
| llama, host scrub, no reset | 40 | 466 | 903 | 1,151 | 1,236 |

The load loses its two bus resets either way (405 to 40 ms). Without a host scrub the GPU's
memory clear, which starts at the reset, is still running when the guest's driver starts,
since the reset now begins only the prefill's 160 to 230 ms ahead of the guest; in the hand
driven arm it began earlier and the driver did not wait. After a host scrub nothing is reset
and nothing is waited for: nvidia-persistenced takes 466 to 473 ms in every arm with no clear
pending, which is the guest driver bringing the adapter up and cannot start before the guest
runs. A warm snapshot of a clone restored this way (`snapshot create --gpu-warm`, whose
re-attach finds the device's reset off) took 11.4 s, the source answered after it, and a clone
of that snapshot answered on another GPU.

#### The reset at the last VM's release

vfio-pci also resets the GPU when the last descriptor of its VMM closes, however the VMM ended,
and the T4 starts clearing its memory then. A tile that restarts on its own GPU used to reset
it again about 0.3 s later, which started the 0.9 s clear over, and its guest then zeroed the
same memory once more. The kernel does not report whether the release's reset happened
(`vfio_pci_dev_set_try_reset` drops a failed trylock), so a root restore proves it from the
GPU's registers (BAR0, `src/gpu/reset.rs`, `IdleGpu` in `src/gpu/scrub.rs`):

- The mark: VBIOS scratch 22 (0x1458), which a bus reset sets to 0. Each root restore sets it
  to 1 before its VM opens the GPU, reads it back, and then writes `marked:` in the GPU's
  token (`/var/lib/fcvm/gpu/<sbdf>.clean`), which follows every rule of the clean token: one
  restore takes it under the handoff, a rootless one voids it, a scrub removes it, and it is
  valid in this boot only. An fcvm that knows only clean tokens does not take it as one.
- The next root restore keeps the release's reset when the token says marked, the GPU has
  booted (0x118234), the mark reads 0 and the clear is still running (0x100b20 bit 0 reads 0).
  A finished clear is not enough: a guest can write the mark, and the bit reads 1 on a GPU
  nobody reset. Without all four the restore resets the GPU as before, and the mark then says
  whether that reset happened; one that did not fails the restore.
- Either way the restore document says `gpus-reset-confirmed`, and the guest, once
  nvidia-persistenced has started (the driver waits for the clear), reads bit 0 of 0x100b20
  from each GPU. 1 on every GPU: it does not scrub. Anything else: it scrubs.

Checked on a T4: writes to 0x100b20 change nothing, from the host or from a guest; the bit
means nothing until the GPU has booted (it read 1 twice in the first 80 ms after a reset); the
clear goes on, and the mark stays, while the idle GPU is in D3hot; and it finished 1.17 s after
the SIGTERM (1.20 s after a SIGKILL of fcvm), 0.9 s after fcvm had exited.

Whether a guest can make a booted T4 read "clearing" without the release's reset was tried on
2026-12-25, as root in a guest:

| tried | result |
|---|---|
| chip reset from the guest | the GPU left the PCIe link and every register read all ones; a restore takes that as unreadable and does not keep the reset. The host could not bring the GPU back on that boot |
| each PMC_ENABLE bit off and on, and all off | the bit stayed 1, the GPU stayed booted |
| function-level reset | not supported (device capability bit 28 is 0); writing the request bit did nothing |
| secondary bus reset, sysfs `reset` | no bridge above the GPU in the guest; sysfs refused it |
| `VFIO_DEVICE_RESET` from the host with the VM attached | the memory was cleared: 0 of 512 sampled offsets kept a marker |

Not tried: resets the GPU's own microcontrollers or its driver might start. A guest can write the mark, so what the
takeover rests on is the clear's bit, and on the kernel: vfio-pci resets the GPU at the release
whatever the guest did before. For memory to pass from one VM to the next, that reset has to be
dropped and the GPU has to read "clearing" at that moment for another reason. What passes then
is only what the previous VM itself left on the GPU, never an earlier VM's memory, because its
own restore had the GPU reset and cleared.

All of this was measured on Turing only. `IdleGpu::wake` refuses any other architecture, so a
restore resets an Ampere or Ada GPU as before, does not report the reset as confirmed, and the
guest scrubs.

| step | who resets | who proves it | who may open the GPU | if it dies here |
|---|---|---|---|---|
| the VMM exits or is killed | the kernel, at the last close | nobody yet; a reset dropped here leaves the bit at 1, caught by the next restore | nobody until the close returns | no fcvm code runs in this step |
| a restore is killed before its load | nobody since the mark | the mark reads 1 | the next handoff holder | the next restore resets |
| a restore keeps the release's reset | nobody again | token, booted, mark 0, clear running, read with the VFIO group held | that restore's VMM (handoff) | the next restore resets |
| a restore resets | that restore | the mark, 1 before and 0 after | that restore's VMM (handoff) | the next restore resets, and repairs `reset_method` |
| `snapshot create --gpu-warm` closes the source's GPU | the kernel, at that close, which also removes the mark while the token stays | nobody; the source scrubs when it takes the GPU back | the source's VMM | the release resets; the next restore keeps that only if the clear runs |
| a restore is refused because a VM has the GPU open | nobody | nobody; it has already taken that VM's token | that VM | that GPU's next restore resets |
| the guest, before its workload | nobody | each GPU's bit, only on a confirmed reset | this VM | the release resets |
| rootless restore | the VFIO open | nobody | its VMM | the guest scrubs; the token is void, so the next root restore resets |
| reboot | the platform | nobody: the token names another boot | the first restore | the first restore resets |

What this trusts: the GPU's report of its own clear, as the host scrub does. A GPU on another
reset method, or of any architecture but Turing, is reset and scrubbed as before.

Measured on 2026-12-25 on one g4dn.metal, one boot, through the fleet agent (root, routed, the
wall's renderer), the fcvm before and after this change alternating, ten measured restarts of
one tile and ten of all eight per arm, median (range), ms:

| | one tile, before | after | all eight, before | after |
|---|---|---|---|---|
| teardown | 275 (265-316) | 278 (263-284) | 296 (269-327) | 299 (267-319) |
| restore | 1,821 (1,788-1,840) | 1,178 (1,160-1,189) | 1,982 (1,775-2,181) | 1,158 (1,124-1,233) |
| `gpu_ms` | 1,452 (1,420-1,467) | 995 (970-1,014) | 1,453 (1,415-1,495) | 816 (679-1,027) |
| nvidia-persistenced | 1,060 (1,053-1,066) | 874 (862-888) | 1,060 (1,047-1,072) | 684 (565-898) |
| guest scrub | 222 (213-225) | 0 | 224 (213-243) | 0 |
| click to first frame | 2,797 (2,730-2,872) | 2,138 (2,081-2,221) | 2,989 (2,743-3,288) | 2,189 (2,115-2,307) |

In every measured restart of the new arm the release's reset stood, and the host's part took 31
ms at the median, where the old restore's own reset held up the snapshot load. The restarts
after each switch from the old arm, whose restores left no mark, reset the GPU themselves and
skipped only the guest's scrub: over 45 of them, 40 from races of all eight, restore was 1,763
ms against 1,959 for the old arm and 1,162 for a kept reset. So the scrub is worth about 0.2 s
and the second reset about 0.6 s.

The residue test (`scripts/gpu-residue`) on this path, as root: 0 marker words and 0 non-zero
words in all nine cases, with no guest scrub in any of them; the three `kill` cases kept the
release's reset. Then thirteen rounds in which A filled the GPU and was SIGKILLed, a restore of
the GPU was SIGKILLed 0.05 to 1.3 s after it started (none in the first round), and B scanned:
0 marker words in all. The killed restore had marked the GPU and not yet opened it in one round
(0.1 s), and B reset the GPU there. A rootless `kill` case scrubbed in its guest (223 ms),
found nothing and voided the token; the root restore after it reset the GPU. As above, this
test found nothing on this driver without either layer too, so it shows no leak on this path
but cannot by itself show that a check is needed; the unit tests in `src/gpu/reset.rs` and
fc-agent hold each check.

Measured on 2026-10-23 on a g4dn.metal (eight T4) with Qwen2.5-0.5B-Instruct and two
servers: vLLM 0.32.0 (`vllm/vllm-openai:v0.32.0-cu129`, fp16, TRITON_ATTN,
`--gpu-memory-utilization 0.2`, torch.compile and CUDA graphs on, 8 vCPU and 12 GiB
guests) and llama.cpp's CUDA server (`ghcr.io/ggml-org/llama.cpp:server-cuda`,
fp16 GGUF, 8 vCPU and 6 GiB guests). The weights are in the image. Time to first
token is from the start of the fcvm command to the first streamed token of a
16-token completion that the host retries every 20 ms. Each clone took the next of
the GPUs other than the source's, so every warm restore used `--device-map`. 20 runs
each, nearest-rank percentiles:

| server | path | p50 | p95 | min | max |
|--------|------|-----|-----|-----|-----|
| vLLM | warm: `snapshot run --snapshot <warm> --gpu X` | 10.30 s | 10.50 s | 9.94 s | 12.26 s |
| vLLM | cold: cache-hit `podman run --gpu X`, server start, model load | 108.08 s | 111.16 s | 104.49 s | 113.02 s |
| llama.cpp | warm | 5.90 s | 6.00 s | 5.77 s | 6.09 s |
| llama.cpp | cold | 52.63 s | 54.18 s | 50.86 s | 54.20 s |

vLLM's warm restores (p50): load 6,926 ms (12 GiB pinned), GPU step 3,266 ms, of
which bring-up 1,132 ms and cuda-checkpoint's restore of its two CUDA processes (the
API server and the engine core, 2,896 MiB of device memory) 2,096 ms; ACK 10,268 ms. Its cold start: ACK
8.2 s, model load 4.9 s, engine init 52.4 s (15.9 s of it torch.compile, the rest
profiling and CUDA graph capture), first token at about 106 s. Taking the vLLM
snapshot took 33.9 s.

Every answer was its source's at temperature 0 (vLLM: " Paris. It was founded in 789
AD by Charlemagne,"; llama.cpp: " Paris. It is the largest city in Europe and the
second largest city in the"). In llama.cpp's warm restores (p50, min to max):
the snapshot load took 3,718 ms (3,594 to 3,841) and vLLM's 12 GiB guests' 6,926 ms:
the load attaches the GPU, which pins all guest memory for DMA, and pinning the File
backend's private mapping for writing copies every page; the GPU step 2,083 ms, of which the bring-up (rescan, nvidia-persistenced
initialising the GPU, `nvidia-smi -L`) 1,140 ms and cuda-checkpoint's restore and
unlock of 1,124 MiB of device memory 918 ms; the ACK 5,881 ms. In the cold path the
restore ACK came at 4.9 s, llama-server loaded the model in 1.8 s, then spent 31 s
before it reported ready (its warm-up decode), and the first 16 tokens took 12 s,
against 0.15 s in a warm clone.

Taking a warm snapshot of a running warm llama.cpp clone took 9.1 s: park 1,066 ms,
detach 573 ms, snapshot 4,363 ms, attach 639 ms, unpark 2,466 ms. The clone kept
answering afterwards, and a clone of that snapshot answered on yet another GPU.

Rechecked on 2026-10-25 after rebasing onto the proprietary NVIDIA modules and the
in-guest memory scrub, which now runs in the warm restore's bring-up too (llama.cpp,
6 GiB guest, three restores on three GPUs other than the source's, every answer the
source's): first token 6.56, 5.53 and 5.52 s; the snapshot took 10.2 s.

On arm64, measured on 2026-10-26 on a g5g.metal (two NVIDIA T4G, driver 595.112.07,
proprietary modules with the GSP firmware off), with the same llama.cpp server
(`ghcr.io/ggml-org/llama.cpp:server-cuda`, its arm64 image, the same fp16 GGUF in the
image, 8 vCPU and 6 GiB guests, rootless). The source ran on one T4G and every clone
on the other, so every warm restore used `--device-map`. The fcvm store was a btrfs
loop file on the box's EBS work volume, not local NVMe. 8 runs each, nearest-rank
percentiles, time to first token as above:

| server | path | p50 | p95 | min | max |
|--------|------|-----|-----|-----|-----|
| llama.cpp | warm | 5.15 s | 6.46 s | 5.14 s | 6.46 s |
| llama.cpp | cold | 67.48 s | 68.46 s | 56.64 s | 68.46 s |

Every answer was the source's (" Paris. It is the largest city in Europe and the
second largest city in the"), as on x86. The slowest warm run was the first after
the snapshot. Warm restores (p50): snapshot load 3,441 ms, bring-up 842 ms,
cuda-checkpoint's restore 750 ms, ACK 5,100 ms. Taking the snapshot took 46.7 s:
park 1,201 ms, detach 9,806 ms, snapshot 33,231 ms, attach 720 ms, unpark 1,716 ms.
The source answered the same afterwards, and again after the eight clones. The
snapshot step writes the 6 GiB memory file to the EBS-backed store.

The detach was 17 times longer than on x86 (9.8 s against 573 ms) and grew with the
guest (6.65 s for 4 GiB) because it unmapped guest memory from the IOMMU. Dropping
the GPU's VFIO device took its group out of the container, and the kernel then
unmapped and unpinned all of guest memory. The g5g.metal's SMMUv3 has no range
invalidation (`features 0x00120d4f` at boot, bit 15 clear), so every 4 KiB page of
that unmap is one IOTLB invalidation command. bpftrace on a 6 GiB guest's detach
(9,883 ms): 9,495 ms in `vfio_unmap_unpin`, 9,176 ms of it in
`__arm_smmu_tlb_inv_range`, over 24,738 command lists; the three device resets took
576 ms. The arm64 gpu profile's Firecracker (#1317) now keeps a detached device's VFIO
device open, reset and with MSI-X disabled, so the container keeps its mappings,
and the attach after the snapshot reuses both instead of mapping guest memory again.
Measured on 2026-10-26 on a g5g.metal, rootless, a VM running `sleep infinity` with
one T4G, three warm snapshots per size, before and after:

| guest | detach before | detach after | attach before | attach after |
|---|---|---|---|---|
| 4 GiB | 6,678-6,683 ms | 182-191 ms | 611-623 ms | 198-200 ms |
| 6 GiB | 9,812-9,820 ms | 183-187 ms | 703-708 ms | 193-198 ms |

With the CUDA probe below (6 GiB guest, 1 GiB of device memory) the warm snapshot
took park 936 ms, detach 190 ms, snapshot 14,084 ms, attach 196 ms, unpark 2,004 ms;
the source and a clone on the other T4G kept counting with no mismatched word.

The device memory survives the move: a CUDA program that fills 1 GiB of device
memory with a position-derived pattern, increments a device-side counter every
200 ms and compares the whole buffer against the pattern on every step (4 GiB
guest) was snapshotted with `--gpu-warm` and restored eight times onto the other
T4G. Every clone resumed counting from the value at the park and found no
mismatched word, `nvidia-smi` in a clone showed the other T4G holding the
process's 1,128 MiB, and the source kept counting with no mismatch through the
snapshot and all eight clones.

### Verified on hardware

On 2026-10-22, on a g4dn.metal (x86_64, eight NVIDIA T4, each bound to vfio-pci), with
the gpu profile built by `make setup-gpu`:

- A gpu-profile VM boots under `--enable-pci`, mounts the driver image from
  `gpu_driver`, takes the pre-start snapshot, and is restored with `--gpu <sbdf>`
  attached through `device_passthrough`; in the container `nvidia-smi` lists a
  `Tesla T4` with driver 580.196.07.
- The restore's `gpu_ms` (rescan, module load, device nodes, `nvidia-smi -L`, CDI
  generation) was 3,337, 3,220, 3,028, 3,078 and 3,061 ms over five restores; the
  restore ACK came 4,157 to 4,569 ms after the load.
- A cache-hit `fcvm podman run --gpu ... nvidia-smi -L`, process start to exit, took
  6.7 s; two at once, on two GPUs from one snapshot, each saw its own T4 (different
  UUIDs) and finished in 6.9 s together.
- NVIDIA's CUDA vector-add sample (`nvcr.io/nvidia/k8s/cuda-sample:vectoradd-cuda12.5.0`)
  passes in a gpu VM with the default guest memory, so `nvidia-uvm`, its device nodes
  and the CDI injection work for a CUDA process.

A second run on another g4dn.metal the same day:

- Rootless podman in the guest (`--user 1000:1000`): `nvidia-smi -L` lists the T4 and
  the CUDA vector-add sample passes, as it does with root podman.
- In the guest the T4 is `0000:00:06.0`, class 0x030200, with BAR0 16 MiB, BAR1
  256 MiB and BAR3 32 MiB assigned. `dmesg` shows the open kernel module 580.196.07
  loading.
- Without `nvidia-persistenced` every process that opens the GPU initialises it:
  `nvidia-smi -L` in the container took 1.490, 1.436 and 1.447 s; with the daemon
  running, 0.031, 0.026 and 0.023 s. fc-agent now starts the daemon during the attach.

#### arm64: g5g.metal (#1139)

On 2026-10-23, on a g5g.metal (arm64, two NVIDIA T4G, each bound to vfio-pci), at
59f84996 with the gpu profile built by `make setup-gpu`, rootless fcvm and the default
1 GiB guest. Every step ran twice: with the profile's `open` modules, and with
`module_type = "proprietary"` added to `[kernel_profiles.gpu.arm64.nvidia]` (GSP
firmware off). Every step passed with both.

- `fcvm podman run --kernel-profile gpu --gpu <sbdf> ubuntu:24.04 nvidia-smi -L`, on a
  snapshot miss and then on cache hits: the container lists `NVIDIA T4G` with its UUID.
  `gpu_ms` on the miss was 1,611 (open) and 1,025 (proprietary); hits are in the table
  below.
- The same with `--user 1000:1000`, miss and hit: lists the T4G.
- `nvcr.io/nvidia/k8s/cuda-sample:vectoradd-cuda12.5.0`, as root and with
  `--user 1000:1000`, miss and hit: `Test PASSED`.
- Two cache hits at once from one snapshot, one per T4G: each listed its own T4G
  (different UUIDs); 6.93 and 7.00 s (open), 6.17 and 6.37 s (proprietary), process
  start to exit.
- In the guest the T4G is `0000:00:06.0`, `[10de:1eb4]`, class 0x030200, behind the
  host bridge the FDT describes (`pci-host-generic 70000000.pci`, ECAM, no
  `/sys/firmware/acpi`), with BAR0 16 MiB, BAR1 256 MiB and BAR3 32 MiB assigned, as on
  the x86 T4.
- MSI-X goes through the GIC ITS: the driver holds six vectors
  (`ITS-PCI-MSIX-0000:00:06.0`, `msi_irqs` 28 to 33) while `nvidia-persistenced` keeps
  the GPU open, and they deliver. With the proprietary modules one vector counted 76
  after the attach. Stopping the daemon released the vectors, so the counts started
  again when it was restarted: that vector read 10 after the restart and 39 after
  `fcvm-gpu-scrub` ran its CUDA work. With the open modules it counted 3 to 5.
- `dmesg` shows the aarch64 module loading ("NVIDIA UNIX Open Kernel Module for
  aarch64 580.196.07", or "NVIDIA UNIX aarch64 Kernel Module" with
  `EnableGpuFirmware: 0`) and three warnings, none of them a failure:
  `of_irq_parse_pci: failed with rc=-22` (the FDT's PCI node has no `interrupt-map`;
  Firecracker's PCI transport has no INTx and the driver uses MSI-X),
  `NVRM: Chipset not recognized (vendor ID 0x8086, device ID 0x0d57)` with "has not been
  qualified on this platform" (the ID of Firecracker's emulated host bridge), and, with
  the open modules, `objClInitPcieChipset: *** Unable to get PCI port handles` once per
  GPU initialisation.
- `nvidia-smi -L` in the container, three runs each: with the daemon 0.013 to 0.016 s
  (open) and 0.012 to 0.014 s (proprietary); with the daemon stopped 1.42 to 1.49 s
  (open) and 0.420 s (proprietary). Starting the daemon again took 1.12 s (open) and
  0.35 s (proprietary).
- `sudo fcvm gpu scrub` on both T4Gs (`reset_method` `bus`): `scrubbed`, 1.22 and
  1.23 s (reset 192 to 214 ms, boot 77 to 98, clear 898 to 903).

Eight cache-hit relaunches of `nvidia-smi -L` on one T4G per module type, after one
warm-up, on a quiet box (`mpstat` 99.99 to 100 percent idle over 5 s before and after,
no other Firecracker). Columns as in the table under Attach time, medians with the
range in parentheses:

| modules | runs | relaunch (s) | ACK (ms) | gpu_ms | rescan | persistenced | scrub | smi / cdi |
|---|---|---|---|---|---|---|---|---|
| open | 8 | 5.50 (5.48-5.52) | 2,783 (2,782-2,804) | 1,823 (1,809-1,854) | 56 | 1,285 | 428 | 21 / 54 |
| proprietary, GSP off | 8 | 4.77 (4.74-4.82) | 2,063 (2,014-2,112) | 1,026 (1,008-1,045) | 55 | 609 | 306 | 19 / 54 |

Both load the driver at boot, so `insmod` at restore is 0 ms. After these runs the
arm64 gpu profile switched to the proprietary modules, as amd64 had.

### Attach time

Measured on a g4dn.metal (T4) on 2026-10-22: a cache-hit `fcvm podman run --gpu <sbdf>
ubuntu:24.04 nvidia-smi -L`, relaunched in sequence on one GPU. "Relaunch" is process
start to exit; "ACK" is the host's `ack_ms`; the rest are the guest's `gpu_ms` and
`gpu_steps`. Medians, with the range in parentheses.

| | runs | relaunch (s) | ACK (ms) | gpu_ms | insmod nvidia + uvm | rescan | persistenced | smi / cdi |
|---|---|---|---|---|---|---|---|---|
| #1141 (daemon), open modules | 12 | 3.41 (3.33-3.48) | 2,370 | 1,362 (1,308-1,475) | 126 + 12 | 8 | 1,073 | 41 / 73, in sequence |
| + nvidia-smi and CDI together | 6 | 3.39 (3.30-3.41) | 2,356 | 1,318 (1,315-1,467) | 116 + 11 | 13 | 1,091 | 50 / 87, together |
| + driver loaded at boot | 12 | 3.38 (3.31-3.43) | 2,341 | 1,289 (1,233-1,405) | 0 | 65 | 1,140 | 48 / 85 |
| + proprietary modules, GSP off | 24 | 2.83 (2.75-2.93) | 1,791 | 724 (701-776) | 0 | 64 | 576 | 46 / 82 |
| the same without the boot load | 12 | 3.03 (2.90-3.16) | 1,987 | 951 (918-1,017) | 310 + 11 | 10 | 537 | 46 / 80 |

With the driver loaded at boot the rescan carries the PCI probe. The proprietary
nvidia.ko takes 280 to 340 ms to load at restore, so the boot load matters most with
it. Before #1141, `nvidia-smi -L` and `nvidia-ctk cdi generate` each initialised the
GPU, and `gpu_ms` was the 3,028 to 3,337 ms above.

The rest of the ACK is the host: Firecracker's `/snapshot/load` with the GPU in
`device_passthrough` took 955 ms in a debug-logged relaunch, almost all of it after
the load attached the PCI segment.

Not yet checked:

- MSI-X in use on x86_64: the idle guest had no MSI vectors allocated, since the driver
  allocates them only while a process holds the GPU open. A CUDA kernel completing
  implies interrupts work (Firecracker's PCI transport has no INTx), but no
  `/proc/interrupts` reading was taken under load.

## Known Limitations

### FUSE Volume Cache Coherency

`--map` volumes are FUSE over vsock with `AUTO_INVAL_DATA`. Nothing tells the guest that the host changed a file. The guest finds out when it asks the server again, which it does once its 1 second attribute and entry timeouts have run out. What it does with the answer depends on how the map is mounted.

**Read-only maps (`--map HOST:GUEST:ro`)** are mounted read-only in the guest and without `FUSE_WRITEBACK_CACHE`. `/proc/self/mountinfo` in the guest shows the mount as `ro`, and a write from the guest OS or from the container fails with EROFS. Without the writeback cache the guest takes the size and mtime the server reports and drops its cached pages when either changed. A file the host rewrites in place, longer or shorter, or replaces by rename is read whole, with its new size and mtime, after the attribute timeout. That holds in a running VM and in a clone restored from a snapshot taken before the host changed the file.

A rewrite in place that keeps both the size and the mtime (a tool that puts the mtime back) changes neither value the kernel compares, but it moves the host file's ctime, which nobody can set back. fc-agent's FUSE client keeps, for each regular file the guest's kernel holds, the size, mtime and ctime the server last reported. When a refresh (GETATTR, LOOKUP, READDIRPLUS) brings a new ctime with the same size and mtime, it sends `FUSE_NOTIFY_INVAL_INODE` for the file before the reply, and the kernel drops the file's pages (`fuse-pipe/src/client/host_change.rs`). The refreshes are the ones the attribute timeout already causes, so a file nobody changed costs no extra request; a change costs the notification and one more GETATTR. For such a rewrite, once the attribute timeout has passed:

- a read through a descriptor held open across it reads the new bytes, and so does a new open;
- a mapping held across it shows the old bytes until something in the guest asks for the file's attributes (a read, a stat, an open after the entry timeout), and the new bytes from then on. Touching mapped memory asks for nothing;
- a clone restored from a snapshot reads it too: the client's record is in the guest's memory with the pages it describes.

The host's ctime has to move. On a filesystem with multigrain timestamps (ext4, xfs, btrfs and tmpfs, from Linux 6.13) a change made after the server's last stat of the file always gets a new ctime. On other filesystems a change in the same clock tick as the previous change to the file can keep it, and is then not seen. `test_read_only_map_reads_a_rewrite_that_keeps_size_and_mtime` (tests/test_read_only_map.rs) and `fuse-pipe/tests/test_host_rewrite.rs` cover it.

A read-only map's VolumeServer answers OPEN and FLUSH with ENOSYS, fuse-backend-rs's zero-message open (`PassthroughFs::for_volume`). After the mount's first OPEN and FLUSH, which those replies switch off, the guest kernel sends no OPEN, FLUSH or RELEASE for it and keeps a file's pages from one open to the next. A read carries file handle 0, and the server opens the inode for it: about 7 us on a local btrfs, more where the host directory is itself on FUSE or NFS. A file read on every request (a credential, a config file) then costs a LOOKUP per path component and a GETATTR, each at most once a second, as the entry and attribute timeouts pass. A read-write map opens and closes through the server.

What that changes for a read-only map:

- A host change shows when the attribute timeout passes and the size, mtime or ctime differs, or, for a file replaced by rename, when the entry timeout passes. Before, every open dropped the cached pages.
- The host no longer checks permissions as the guest's caller when a file is opened, because nothing is opened. The guest kernel checks the mode bits (`default_permissions`), so host POSIX ACL entries and LSM rules that deny one uid no longer apply. The server's own open for each READ is checked instead, so a host change that takes the server's access away fails the next READ, also in a file the guest already has open.
- LSEEK answers ENOSYS, because fuse-backend-rs seeks only through a handle. The kernel then seeks by itself and takes every file on the mount for all data: SEEK_DATA and SEEK_HOLE stay correct, and a copy that skips holes reads a sparse file's holes as zeros.

The guest's kernel refuses the write first. The host's VolumeServer refuses it too: the server of a read-only map answers every request that could change the volume (SETATTR, MKDIR, MKNOD, RMDIR, CREATE, WRITE, UNLINK, RENAME, SYMLINK, LINK, SETXATTR, REMOVEXATTR, FALLOCATE, COPY_FILE_RANGE, REMAP_FILE_RANGE, an OPEN for writing or truncation, and ACCESS with `W_OK`) with EROFS (`PassthroughFs::handle_request`). A guest that remounts the volume read-write, or an fc-agent that mounts it read-write, gets EROFS from every write and the host directory stays as it was.

A mount point inside a read-only map cannot be created by the guest, so it has to be a directory of the map's host directory already. The mount points are those of another `--map`, of a `--disk`, `--disk-dir` or `--nfs` whose guest path lies under the map, and `/mnt/image-store`, where fc-agent mounts the image disk of a `localhost/` or `--pull host` image in overlay image mode (the default mode). fcvm checks them on the host and fails with an error that names the map, what is mounted there and the directory the host lacks. The check runs:

- in every `fcvm podman run` and `fcvm podman prepare`, before the kernel, the rootfs and the image are looked up and before the snapshot cache is consulted, so a refused run sets up nothing and a run that would have been a cache hit is checked too;
- in `fcvm snapshot run` of a disk-only snapshot, which cold-boots through the same code;
- before each relaunch after a guest reboot, because the new fc-agent mounts the volumes again. A `podman run` VM that fails it ends with the error. A restored clone that fails it logs the error and treats the reboot as the VM's exit.

`fcvm snapshot run` of a memory snapshot is not checked: the mounts are in the guest's memory and nothing is created. The check does not follow a symlink on the way to a mount point, which the guest resolves in its own namespace, and it cannot see a directory removed after it ran. In those cases fc-agent fails to create the mount point, the container exits with code 1, and fcvm's log has the cause on one line: `[fc-agent] Error: mounting FUSE volumes: creating mount point: /mnt/outer/inner: Read-only file system (os error 30)`.

fc-agent mounts an outer map before a map inside it, whatever order the arguments are in. Everything else is mounted in a fixed order after the maps: the `--disk` and `--disk-dir` disks as given, the pmem devices, the NFS shares and the image store. A mount at or above a path mounted before it would cover that mount, so `fcvm podman run` and `fcvm podman prepare` refuse such a run before boot, with an error that names both arguments: a map inside a disk's or an NFS share's guest path, a disk inside a share's, a disk inside a disk given after it, and two mounts at one guest path (`check_mount_order` in src/commands/podman/types.rs). A mount inside one mounted before it (a disk or a share inside a map, a share inside a disk) is mounted over that mount's directory. A host may replace or remove a directory that another mount sits on (the mount point of an inner map, a disk, a pmem device or an NFS share inside a map, and each directory on the way to it). The guest's kernel looks the name up again once its 1 second entry timeout passes, and drops a dentry, with every mount on it, when the answer is another inode, in a lookup or in a READDIRPLUS listing. The map's VolumeServer is told the mount points inside it (`VolumeConfig::mount_points`) and keeps answering each with the directory the guest first got there (`PassthroughFs::with_mount_points`), so the inner mount stays and the host's new directory stays hidden under it, as the old one was. The server logs a warning when it does. It keeps each one by the parent directory's inode and the name, so a directory the guest makes there itself (fc-agent creating a missing mount point) is kept from its MKDIR, and a guest rename moves what is kept with the directory it moved; the directory the guest moves it into is the guest's own choice and is not kept. Once the guest's kernel forgets a kept directory (it sends FORGET when it evicts the inode, which it does not while anything is mounted on it), the name follows the host again. A mount point whose guest path has a `..` keeps nothing, because where it leads depends on symlinks in the guest.

**Read-write maps** keep `FUSE_WRITEBACK_CACHE` unless the VM was booted with `FCVM_NO_WRITEBACK_CACHE=1`. Upstream, that cache makes the guest's kernel keep the size, mtime and ctime of a regular file it has cached for as long as the inode lives, because it may hold writes the server has not seen yet, so a file the host rewrote longer was read cut off at the old length, in the running VM and in clones restored from its snapshots (#1041). fcvm's guest kernels carry `kernel/patches-default/0002-fuse-trust-server-attributes-without-writers.patch`: the kernel keeps its own values only while a guest process has the file open for writing. The last release writes the dirty pages and the times back before the file leaves the inode's list of writers, and bumps the attribute version so a reply to a request sent before then is dropped, and the `stat()` that sent it gets the inode's own size and times. Once no guest process has a file open for writing, a host change shows after the 1 second attribute timeout, as it does for a read-only map. While one has it open for writing, the guest keeps its own size and times for that file, and a host change to it is not seen until the writer closes it. A changed size invalidates the file's cached pages instead of truncating them, so the pages of a writer that opens the file at that moment are written back, not dropped.

A rewrite that keeps the size and the mtime is handled by the client as on a read-only map, with the writeback cache or without it: the client compares the server's values, not the kernel's, and sends `FUSE_NOTIFY_INVAL_INODE` when only the ctime moved. A held descriptor, a mapping and a new open then see it as listed above. A change of the size or the mtime is left to the kernel, which with the writeback cache ignores it as just described. With that cache the mount's own changes can move the host's ctime alone (the kernel writes a file's times back with a SETATTR that sets the mtime it holds), so its writes, setattrs, xattr changes, links, fallocates and copies into a file are counted from when they are sent until a refresh asked after they finished, and a new ctime in that window is taken as the mount's own. A host change made while the guest itself is changing the same file can be taken for the guest's and is then not seen. With `FCVM_NO_WRITEBACK_CACHE=1` a read-write map behaves as a read-only one does above.

Directory changes (new files, deletions) are subject to the kernel's directory entry cache TTL. A new file created on the host may not appear in guest `readdir()` until the cache expires.

Nothing watches the host's trees. The guest discovers changes only on access, after the timeouts above, and the client's invalidations answer refreshes the guest asked for. inotify/fanotify in the guest watches the FUSE mount, not the host filesystem, so host-side changes don't trigger guest notifications.

### Nested VM Performance (NV2)

On 6.18.3, ARM64 FEAT_NV2 corrupted L2 vsock/FUSE data under double Stage 2 translation until a DSB SY kernel patch was carried. On 6.18.60 the nested tests pass without it, and the patch was dropped (#770). L2 VMs run at the default 2 vCPUs since #659, which measured no NETDEV WATCHDOG at 2 vCPUs on 6.18.60.

### Snapshot + FUSE Volumes

A snapshot of a VM with `--map` volumes holds the guest's FUSE mounts in its memory. A clone gets its own VolumeServers, and the guest's mounts reconnect to them over vsock without being mounted again. Each mount keeps the settings fc-agent made it with: read-only or read-write, with or without the writeback cache.

The guest and its host speak five protocols over vsock, and each side is built with its own copy of the messages: `volumes` (the FUSE messages of `--map`), `exec`, `egress-proxy`, `boot-plan` (the document a restored guest reads) and `control` (the lines on the status, output and restore-complete ports). A VM that boots gets its fc-agent from the fcvm that serves it, but the fc-agent in a memory snapshot is the one the snapshot was made with. A snapshot therefore records the version of each protocol its fc-agent speaks (`guest_protocols` in `config.json`, `src/guest_protocols.rs`). fcvm refuses a memory snapshot that records another version, or none, when it restores it and when it imports it, and names what differs. It still lists, exports and deletes such a snapshot. `volumes` counts only for a snapshot with mapped directories. Restored anyway, a guest with other `volumes` messages acknowledges its restore and hangs on its first use of a mapped directory, because it reconnects the map without end. It can still be Healthy, when its health check needs no mapped directory.

`fcvm snapshot check --config FILE` makes the same decision from `config.json` alone, so a host can ask before it fetches an archive. `--require-vmm-feature` also asks whether the Firecracker the snapshot restores on can do something, which its recorded version line says (`firecracker_version`). A version goes up when an fc-agent and an fcvm from before and after a change do not understand each other. For each protocol a test fails when its messages change without that decision. The versions are part of the snapshot cache key, so a run finds no cached snapshot that it would refuse.

A memory snapshot taken on an AMD host records that host's CPU vendor and family (`host_cpu`), because the guest's kernel chose its speculation mitigations for the CPU it booted on: a Zen 5 guest (family 0x1a) leaves Safe RET off, which Zen 4 (0x19) needs. `snapshot run` and `snapshot check` refuse it on an AMD host of another family, and the family is part of the snapshot cache key there, so `podman run` boots cold instead. Other hosts record nothing, and a snapshot without the field restores on any family.

The guest names files by the inode numbers and handles the source's servers gave it, and holds them across the snapshot: an open file, a mapped binary, a working directory, a directory whose entries it cached. Every snapshot therefore records, for each volume, an inode table: the path each of those inodes has at the snapshot and the highest handle given out. A portable volume's RemapFs keeps that table as it runs. A plain volume's server builds it from the inodes its backend holds (`PassthroughFs::capture_inodes`, `PassthroughFs::inode_table`). The backend drops an inode only at the guest's FORGET, so the inodes are captured while the guest is paused, one reference each, and their paths are read after it resumes: a resumed guest closes and forgets files at once, and reading paths inside the pause would lengthen it by one readlink per held inode (about 5.8 us each). A clone's server restores from the table through RemapFs, so the guest's inodes resolve by path and its handles are reopened. An inode whose file was deleted or moved out of the volume before the snapshot is recorded as gone and refused. A snapshot that has no table for a volume (one made before tables were recorded for plain volumes) is a cache miss for `podman run`, which rebuilds it; restored by hand, its clone answers an error for every inode the guest held (#1684).

A snapshot made by an fc-agent from before read-only maps were mounted read-only keeps read-write, writeback-cached mounts for them in every clone, until the snapshot is made again. The automatic snapshot cache does that by itself: its key covers the path of the fc-agent initrd, which is named after the hash of the fc-agent binary, so a new fc-agent never restores an older one's snapshot. A snapshot made with `fcvm snapshot create` or `fcvm podman prepare --tag` has to be made again by hand.

### Disk-Only Clone / Reboot Edge Cases

Snapshot metadata records the source's `kernel_profile`, `image_mode`,
`image_disk_path`, and `balloon_mib` (all `#[serde(default)]`, so old snapshots
still load):

- **Custom kernel profiles**: cold-boot clones and reboot plans resolve the
  recorded profile, so a btrfs/nested-profile disk boots with a kernel that can
  mount it. Snapshots created before these fields existed fall back to "default".
- **Overlay/archive (localhost/ and `--pull host`) images**: the recorded image device
  (content-addressed cache file) is re-attached on cold-boot clones and reboot
  relaunches, and the MMDS plan carries the mode so fc-agent re-mounts the
  additionalImageStore on a provisioned boot. The image layers stay reachable.
- **Balloon** (`--balloon`): a VM's balloon target is recorded in its state and
  in every snapshot of it. A disk-only clone and a restored clone's relaunch
  after a guest reboot are cold boots given that target, and attach the device
  at it. A memory restore attaches nothing: the device comes back with the VMM
  state. This is tested on Firecracker only:
  `test_disk_only_clone_keeps_the_balloon` and
  `test_restored_clone_reboot_keeps_its_balloon` read the target back from
  Firecracker's `GET /balloon/statistics`. No Cloud Hypervisor VM was run with
  a balloon. From the code, a disk-only clone of one cold-boots under Cloud
  Hypervisor with the recorded target as the `balloon` size in the VM config
  it is created from, and no test reads that device back. A restored Cloud
  Hypervisor clone has no reboot relaunch (a guest reboot ends it).
  On Firecracker the record follows the VMM, which is the authority on its
  device: the target can be changed on the VM's API socket after boot, and
  nothing writes that to the VM's state. The device is read from
  `GET /vm/config`. A memory snapshot reads it inside the shared creator, with
  the VM paused and right before the save, so `snapshot create` and
  `podman run`'s own pre-start and startup snapshots record the target the
  saved device holds. A disk-only capture has no pause and reads it under the
  per-VM snapshot lock. Every memory restore reads it before the resume, after
  it has set the caller's target if there is one, and the clone's state
  records what it reports
  (`test_snapshot_and_restored_clone_record_the_balloon_the_vmm_has`). A
  disk-only clone has no restored VM to ask. It cold-boots from the
  snapshot's record, and attaches no balloon device when the snapshot has
  none. Cloud Hypervisor has no call to ask, so its snapshots and clones copy
  the record.
- **Free page reporting** (`--free-page-reporting`): the switch on the balloon
  device that makes the guest report the memory it has freed, which the VMM
  then discards. It needs `--balloon` and Firecracker and is refused with
  `--hugepages`, all before the snapshot cache is looked up. It is recorded
  beside the target (`balloon_free_page_reporting` in the VM's state and in
  snapshot metadata) and travels with it. A cold boot records what fcvm sent.
  A restore and every snapshot record what `GET /vm/config` reports, from the
  same read that gives the target. A disk-only clone and a restored clone's
  relaunch after a guest reboot attach the device with the recorded switch
  (`test_disk_only_clone_keeps_the_balloon`,
  `test_restored_clone_reboot_keeps_its_balloon`), and a cold-booted VM's own
  relaunch attaches it from its launch config. The record says what the
  device offers, not what the guest negotiated. A memory restore cannot
  change the switch: Firecracker accepts it only when the device is attached
  before boot, and rebuilds a restored device from its saved feature bits.
  fcvm's minimum Firecracker is 1.14.0, the first whose balloon has the
  switch and whose `GET /vm/config` reply says whether a device has it.
  A guest that does not accept the feature leaves the whole balloon device
  inactive in Firecracker, where the same guest without the switch has a
  working balloon. That happens with `init_on_free=1`, with page poisoning,
  and with a balloon driver that has no free page reporting. A snapshot of
  such a VM would hand the dead device to every run restored from it, so the
  first cold boot of a VM with the switch checks that the guest brought the
  device up and fails the run if it did not
  (`test_free_page_reporting_run_fails_when_the_guest_leaves_the_balloon_inactive`).
  The check reads the balloon's statistics first. A balloon that holds
  memory was inflated by the guest's driver, and a device whose guest has
  sent its memory counters has served its statistics queue. Either shows an
  active device, which is sent nothing. A device with neither is sent,
  under the per-VM snapshot lock, a `PATCH /balloon` with the target it
  already has, which Firecracker refuses for an inactive device. fcvm
  attaches every balloon with statistics every second, so an active device
  is past that state about a second after its guest's driver came up, and
  the check changes nothing in a running guest's balloon
  (`test_snapshot_clone_free_page_reporting_reaches_the_page_server` reads
  the requests the source's Firecracker received).
  `podman run` makes it when the guest's agent first reports
  in, which is before the pre-start snapshot, and on `--no-snapshot` runs
  too. It makes it again before a startup snapshot if the agent's ask never
  came. `podman prepare` makes it after its health wait and before its
  snapshot. Every memory snapshot repeats the test with the VM paused, so no
  snapshot holds an inactive device
  (`test_snapshot_of_a_vm_with_an_inactive_reporting_balloon_is_refused`).
  Three boots are not failed early: one whose agent's ask never reaches fcvm
  (the agent could not quiet the console, could not read the image digest,
  or could not send the ask) and that arms no startup snapshot, a cold-booted
  VM that reboots before its first ask, and a restored clone's relaunch after
  a guest reboot, which takes extra kernel arguments from its own process's
  `FCVM_BOOT_ARGS` only and not from the kernel profile. Such a VM runs with
  an inactive balloon, `fcvm balloon` refuses a target for it, and a memory
  snapshot of it fails. A limit of the switch: Firecracker discards every
  range the guest reports, including memory the host holds, so memory the
  guest frees and uses again costs a first touch again. Measured in two runs
  on a host that is itself a virtual machine: writing 2 GiB for the first
  time took 22.0 s and 22.5 s, rewriting it right after freeing it took
  2.3 s and 1.1 s, and rewriting it once the guest had reported it took
  18.7 s and 19.4 s. Use the switch where giving memory back matters more
  than that.
- **Drive queues** (`--drive-queues N`; default one per vCPU): Firecracker
  serves a drive's queue on one thread, one request at a time, so with one queue a
  guest's parallel reads wait for each other. With N, each drive has N queues and N
  host threads (`fc_q0_rootfs` and so on), and the guest spreads its vCPUs over
  them. A read that the guest serves from its own page cache gains nothing, and
  neither does a guest with one reader.
  The default is decided once the run's Firecracker is known and before the
  snapshot key is built (`default_drive_queues`, `src/commands/podman/mod.rs`). It
  is one queue on Cloud Hypervisor, and one, with a warning, on a Firecracker whose
  `--version` does not say `block-queues`: that build refuses a drive with a queue
  count, and the run did not ask for one. An explicit N above 1 is refused in both
  cases. N may not exceed the vCPUs. That and the backend are checked before the
  snapshot cache is looked up.
  The guest finds the queues at boot and the saved device state holds them, so N
  is in the snapshot key (left out when it is 1) and a restore cannot change it: a
  snapshot made with one queue restores with one. It is recorded as `drive_queues`
  in the VM's state and in snapshot metadata, and a clone that boots from the disk
  gets the source's number, or its own vCPU count if that is lower
  (`test_drive_queues_follow_the_vm_through_its_snapshots`).
- **Free disk blocks**: a file deleted in the guest stays in the VM's disk file, and in every
  snapshot of the VM, until the guest gives its blocks back. Every writable drive offers
  discard to the guest when the Firecracker's `--version` is 1.17.0 or later (an earlier build
  refuses the field), so `fstrim -v /` in the guest makes the free blocks holes in the file on
  the host. Nothing runs `fstrim` for the guest. Discard is part of the device state in a
  snapshot: a clone has it only if the VM at the start of its line was booted with it.
- **Balloon target on a snapshot cache hit**: the snapshot key says whether a
  balloon device exists and not its target, so `podman run` invocations that
  differ only in the `--balloon` value share one pre-start snapshot. Whether
  the device exists stays in the key because one cannot be added to a restored
  VM. Whether it reports free pages (`--free-page-reporting`) is in the key
  for the same reason: a restore can turn it neither on nor off, so a run
  with the switch never restores a snapshot booted without it, nor the
  reverse. A cache hit sets its own target on the loaded, paused VM
  (`PATCH /balloon`) before the guest resumes, and its state records that
  target. A target that cannot be set ends the run, with no fallback to a cold
  boot. A target above `--mem` is refused before the cache is looked up, so a
  hit and a miss refuse alike. `fcvm snapshot run` has no flag for the target
  and restores the device as it was saved.
  `test_balloon_target_honored_on_snapshot_cache_hit` covers it with one hit
  above the snapshot's target and one below.
  The startup snapshot (taken by a run with `--startup-snapshot` or `--health-check`,
  which `fcvm serve` passes; a plain run takes and restores none, because every run
  restored from it shares the startup state the app made, such as keys, IDs and seeds)
  is not shared between targets. It
  holds a workload that initialised under the target of the run that made it
  (the memory the guest had, which a workload sizes itself by), and a restore
  can set a target but cannot replay that. So its name carries the target:
  `<key>-balloon<MIB>-startup`, and `<key>-startup` for a run without
  `--balloon`, as before. A run looks up and saves only its own target's
  startup snapshot. A run at a target that has none restores the shared
  pre-start snapshot, sets its target, starts the workload under it and saves
  a startup snapshot for that target, so no cold boot is added.
  `podman prepare` installs a startup snapshot, and its content key carries
  the target the same way. A run whose target `fcvm balloon` changed before it
  turned healthy takes no startup snapshot (see `fcvm balloon`).
  `test_startup_snapshot_is_per_balloon_target`
  covers the lookup and both places that save. One limit:
  - The guest has to have activated the device. Firecracker refuses a target
    for a device the guest never activated (a custom kernel without the
    virtio balloon driver), so the first run of such a configuration
    cold-boots and every later one, a cache hit, fails. On an NV2 profile the
    first run fails too: a miss there tears its cold-booted VM down and
    restores its own snapshot with the caller's target. `--no-snapshot` runs
    it.
- **Health check on a snapshot cache hit**: `--health-check` is host-side only
  (fc-agent never sees it) and decides when a VM is Healthy, which is when its
  startup snapshot is taken. So the startup snapshot's name holds it
  (`FirecrackerConfig::startup_snapshot_base_key`, the whole config) and the
  pre-start key does not (`snapshot_key`): a `podman run` and a `podman prepare`,
  or two runs, that differ only in the URL share the pre-start snapshot and the
  image import it holds (#953). A cache hit monitors the restoring run's own URL
  and `--health-check-timeout`, not those the snapshot recorded, which may be
  another run's; a command-line `fcvm snapshot run` monitors the recorded ones.
  Without a URL the startup base key equals the pre-start key, and with one it is
  the key both snapshots had before, so no existing directory changed name: a
  pre-start snapshot made with a URL is no longer looked up, one made without a
  URL is now also restored by runs with one, and every startup snapshot and
  prepared content key keeps its name. `podman prepare` restores a pre-start
  snapshot it finds, waits for Healthy, and installs its startup snapshot at its
  target as a cold prepare does; `prepare --force` cold-boots, because it is for
  content that changed under an unchanged key, which the pre-start snapshot holds
  too. `test_prepare_and_run_share_the_pre_start_snapshot_across_health_checks`
  covers a prepare and a run restoring a run's pre-start snapshot.
- **A prepare's VM has no dirty log and huge pages** (`guest_memory_plan`,
  `src/commands/podman/vm_config.rs`): it takes one full snapshot and ends, so nothing
  reads the log, and with the log on KVM maps guest memory in 4 KiB pages whatever backs
  it. Firecracker gets `track_dirty_pages: false` and `huge_pages: "Transparent"`
  (`madvise(MADV_HUGEPAGE)`), which also works where the host's setting cannot be changed.
  Not for `--hugepages`, an odd `--mem`, a host kernel without transparent huge pages, or
  the `nested` profile (only the log is off there: a huge page collapse on the host can
  drop the inner guest's stage-2 mappings). The snapshot key does not include either. A
  full snapshot leaves runs of zero pages as holes, so huge pages do not make it
  larger. The VMM's state records `Transparent`; the snapshot's metadata has `host_thp`,
  and a restore of it loads with `"None"`. A `snapshot create` on the prepare's VM works: the first
  is full, and a later one is a whole file again, or a diff that takes every resident page where
  Firecracker cannot complete a file from the parent's.
  Measured with a 96 GiB guest that writes all of its memory at boot (`init_on_free=1`),
  from fcvm's start to the first guest program: 434 to 444 s with the log, 440 s without
  it on 4 KiB pages, 1.7 to 11.0 s with huge pages. On a host whose page cache was full (2
  of 235 GiB free in 2 MiB blocks) it was 339 s, 158 s after dropping the cache, and 3.2 s
  after that with `defrag` set to `madvise` as well.
- **`podman prepare --prefault-memory`** (off by default): Firecracker allocates all guest
  memory (`MADV_POPULATE_WRITE`) and enters it in the stage-2 tables
  (`KVM_PRE_FAULT_MEMORY`, x86_64, Linux 6.11) with one thread per vCPU after the vCPUs are
  configured and before they run. The allocation comes first: the KVM call acts as a read
  fault and would map the shared zero page. It needs no host setting, so it is for a host whose
  settings are not the caller's. The same 96 GiB guest on a host with a full page cache, three
  runs each: 425, 465 and 450 s to its first program without the flag, 97, 111 and 100 s with
  it. The pages are still 4 KiB there. On a host that is itself a VM the guest's first writes
  stay slower than with 2 MiB pages although KVM takes no fault for them any more (25 million
  page faults became 18,768). `InstanceStart` answers when the memory is there, so its request
  gets 15 minutes. The flag is on the launch config only, never in the snapshot key, and a
  Firecracker without `prefault` in its version is refused.
- **Snapshot space before the boot** (#968): a `podman prepare` fails without
  its snapshot, and a cold `--gpu` run without its pre-start snapshot, so both
  check the snapshot filesystem before any VM process exists, with the
  requirement the snapshot-time check uses (`common::snapshot_space_required`:
  all of `--mem` for a full snapshot, a tenth for a diff). Any other run is not
  refused: a refused snapshot only leaves it uncached. The snapshot-time check
  stays, and for a prepare its refusal adds how far free space fell since the
  start and what a snapshot being replaced (`--force`, `--tag`) still holds.
- **Extra disks** (`--disk-dir`): intentionally fail-fast — disk-only capture
  rejects sources with extra disks, and reboot-in-place is disabled for restored
  clones that have them (a relaunch would silently drop the data disks).
  Re-attaching captured extra-disk images on cold boot is a follow-up.

---

## Future Enhancements

### Phase 2 (Post-MVP)

1. **Persistent volumes**:
   - Support Docker volumes API
   - Persistent storage across clones

2. **Custom networks**:
   - User-defined networks
   - VM-to-VM communication

3. **Resource limits**:
   - CPU pinning
   - Memory limits (cgroups)
   - I/O throttling

4. **Metrics & monitoring**:
   - Prometheus exporter
   - Real-time resource graphs

5. **Snapshot encryption**:
   - Encrypt memory snapshots
   - Key management

6. **Jailer integration**:
   - Use Firecracker jailer for additional sandboxing
   - chroot, cgroups, seccomp

7. **Multi-host support**:
   - Durable workloads across pluggable compute and storage providers
   - Stopped-only relocation between hosts
   - See [the durable remote workload design](docs/durable-workloads.md)

### Phase 3 (Advanced Features)

1. **GPU passthrough**:
   - vGPU support for ML workloads

2. **Kubernetes integration**:
   - Run as CRI runtime
   - Pod → Firecracker VM

---

## Glossary

- **Firecracker**: Lightweight VMM (Virtual Machine Monitor) from AWS
- **microVM**: Minimalistic virtual machine with fast boot times
- **KVM**: Kernel-based Virtual Machine, Linux's hypervisor
- **MMDS**: Micro Metadata Service, Firecracker's metadata API
- **TAP device**: Virtual network interface (TUN/TAP)
- **pasta**: L4 splice-based networking from the passt project for rootless containers
- **CoW**: Copy-on-Write, disk strategy for fast cloning
- **iptables**: Linux firewall/NAT configuration tool
- **vsock**: Virtual socket for host-guest communication
- **Balloon device**: Memory reclamation mechanism for VMs

---

## Build Performance

Benchmarked on c6g.metal (64 ARM cores, 128GB RAM).

### Compilation Times

| Scenario | Time | Notes |
|----------|------|-------|
| Cold build (clean target) | 44s | ~12 parallel rustc processes |
| Incremental (touch main.rs) | 13s | Only recompiles fcvm |
| test-unit LIST (cold) | 24s | Compiles test binaries |
| test-unit LIST (warm) | 1.2s | No recompilation |

### Optimization Attempts

| Tool | Cold Build | Incremental | Verdict |
|------|------------|-------------|---------|
| Default (no tools) | 44s | 13.7s | Baseline |
| mold linker | 43s | 12.7s | ~1s savings, not worth config |
| sccache | 52s cold / 21s warm | 13s | Overhead > benefit for local dev |

### Why Only 12 Parallel Processes?

Cargo parallelizes by **crate**, limited by the dependency graph:
- Early build: many leaf crates → high parallelism (11+ rustc)
- Late build: waiting on syn, tokio → low parallelism (1-3 rustc)

The 64 CPUs help within each crate (LLVM codegen), but crate-level parallelism is dependency-limited.

### Recommendations

- **Local dev**: Use defaults. Incremental builds are fast (13s).
- **CI**: Consider sccache if rebuilding from scratch frequently.
- **mold**: Not worth it - linking is not the bottleneck.

---

## KVM ARM64 Dirty Page Tracking Bug (2026-02)

### Problem

Under parallel test load on ARM64, diff snapshots occasionally capture only ~94 KB of dirty
pages instead of the expected ~37-43 MB. Restoring the merged snapshot kernel-panics with:

```
stack-protector: Kernel stack is corrupted in: do_idle
Kernel panic - not syncing: stack-protector: Kernel stack is corrupted in: do_idle
```

### Snapshot Workflow

1. Load pre-start snapshot with `track_dirty_pages: true`
2. Resume VM — VM boots, container initializes until healthy
3. Pause VM — Create diff snapshot
4. Write the diff into a clone of the pre-start base, in place or by a merge onto a copy → startup snapshot

### Root Cause

KVM ARM64's `KVM_GET_DIRTY_LOG` silently returns a nearly-empty bitmap. The diff snapshot
captures only device-emulation pages (virtio queue pages marked by Firecracker's internal
`AtomicBitmap` via `mark_virtio_queue_memory_dirty()`), while missing ALL guest OS memory
writes tracked by KVM's Stage-2 page tables.

**CI data showing the failure:**

| Round | bytes_merged | runs | Result |
|-------|-------------|-------------|--------|
| 07:54 | 37,834,752 | 2,824 | OK |
| 08:34 | 43,225,088 | 3,648 | OK |
| 15:20 | 40,157,184 | 3,039 | OK |
| **17:35** | **94,208** | **9** | **KERNEL PANIC** |

Both rootless AND routed snapshots created at the same time had EXACTLY 94,208 bytes —
a systematic KVM dirty tracking failure, not random corruption.

### Firecracker Is Correct

Investigated the Firecracker source (`ejc3/firecracker`, branch `bump-vsock-max-connections`):

- `KVM_MEM_LOG_DIRTY_PAGES` is correctly set on memory regions during `load_snapshot`
  (via `KVM_SET_USER_MEMORY_REGION` in `vstate/memory.rs`)
- No code path resets or discards the dirty bitmap between load and diff creation
- vCPU pause is properly synchronized before `KVM_GET_DIRTY_LOG`
- The ~94 KB corresponds to virtio queue pages marked by Firecracker's internal bitmap
  after the previous snapshot — these don't rely on KVM tracking

### Likely KVM-Level Causes

1. **UFFD + dirty tracking interaction** (highest suspicion): Pages populated via `UFFD_COPY`
   during snapshot restore may get Stage-2 mappings created without write-protection when
   dirty logging was enabled before the host PTE existed. Under load, delayed UFFD faults
   mean pages fault in after VM resumes, bypassing dirty tracking entirely.

2. **Stage-2 TLB stale entries**: Incomplete TLB invalidation after enabling dirty logging
   under heavy load (IPI delays) allows writes through stale entries that bypass tracking.

3. **Block mapping coalescing**: KVM ARM64 can create 2 MB block mappings in Stage-2. If
   splitting into 4 KB write-protected pages is delayed, writes bypass per-page tracking.

### Fix: Diff Validation + Full Retry

In `create_snapshot_core()`, after creating the diff snapshot but before resuming the VM:

1. Count what the diff wrote: the allocated blocks of a sparse `memory.diff` (`meta.blocks() * 512`), or the
   unshared extents of an in-place diff's clone (`unshared_bytes_up_to`), read only as far as the minimum.
   Extents that cannot be read count as nothing written
2. If that is under `memory_bytes / 1024` (0.1% of VM memory), the diff is corrupt
3. Remove the diff and retry as Full snapshot while VM is still paused. An in-place diff is `memory.bin` itself,
   and a Full snapshot leaves all-zero pages as holes, so its removal must succeed or the retry fails
4. Use the full snapshot directly, with no merge or punch pass

This is a detection + recovery approach because the bug is in KVM kernel code we don't control.

Additional defense:
- **Post-resume liveness check**: After restoring a snapshot, wait 200ms and `try_wait()` to
  detect immediate kernel panics. Returns error so the snapshot is known to be bad.

---

## Clone Memory Sharing

### Problem

Multiple clones from the same snapshot should share physical memory pages for read-only data.
A large container VM may have 131 GB of guest memory, but most of it is identical across clones
(kernel, application code, page cache). Only pages each clone writes to should be unique
(Private_Dirty).

### The three memory backends

RSS overstates the File and MINOR backends: every clone maps one copy of the clean pages
(page cache for File, the memfd for MINOR), and RSS counts it once per clone. The table sums
over *every* process belonging to a clone (fcvm, firecracker, pasta and the namespace holder)
and adds each backend's costs *outside* the clones. N=4 concurrent 1 GiB nginx:alpine clones
(aarch64, medians of 7 runs, details in the next section):

| Backend | PSS, all 4 clones | RSS, all 4 clones | Unreclaimable at N=4 (clones + server + backing) | Status |
|---------|------------|------------|------------------------------------------|--------|
| **File** (`MAP_PRIVATE` on memory.bin) | 387 MiB | 948 MiB (counts page cache shared between clones once per clone) | ≈ 195 MiB (only Private_Dirty) | Works; clean pages shared via page cache; rejected by Firecracker for hugetlbfs snapshots |
| **UFFD MISSING+COPY** | 358 MiB | 474 MiB | ≈ 344 MiB (336 in the clones, 8 of `Private_Dirty` in the serve process) | Works; no guest memory shared between clones |
| **UFFD MINOR+CONTINUE** (`--uffd-mode minor`) | 239 MiB | 475 MiB | ≈ 570 MiB (177 in the clones, 390 of shmem memfd, 5 of `Private_Dirty` in the serve process) | Works; true sharing via a sealed memfd mapped `MAP_PRIVATE` |

Each figure is its own median over the runs, so the parts in parentheses need not add up to the
total beside them. File's PSS counts the reclaimable page cache its clones map; compare backends
on the unreclaimable column.

**File backend**: Firecracker maps memory.bin with `MAP_PRIVATE | PROT_READ | PROT_WRITE`.
Faulted-but-clean pages stay page-cache-backed: they show up as Shared_Clean/Private_Clean
in each mapping process (which a count of the firecracker process's RSS reads as per-clone cost), but
there is ONE physical, *reclaimable* copy regardless of clone count. Only written pages
(`Private_Dirty`, 49 MiB/clone measured) are truly per-clone.

**UFFD MISSING+COPY**: Firecracker creates anonymous memory (`MAP_PRIVATE | MAP_ANONYMOUS`)
and registers it with UFFD in MISSING mode. On each fault the server `UFFDIO_COPY`s out of
memory.bin, so every faulted or replayed page becomes private anon in that clone (84
MiB/clone at idle, working-set replay on), and the serve process maps the pages it copies
from memory.bin (267 MiB PSS after serving 4 clones, 256 of it clean page cache). With a
balloon, a REMOVE event keeps
`mmap_changing` raised until the thread inside `madvise` runs again, and `UFFDIO_COPY`
returns `EAGAIN` with nothing copied until then. The handler parks such a fault and
retries it, bounded, exactly as the MINOR handler below does for `UFFDIO_CONTINUE`.
The handler installs nothing when it reads a REMOVE event: the kernel drops the pages only
after the event is read, so zeroing the range at that point is refused or undone. It
remembers the range, one bit per page, and the guest's next fault on a page of it is
answered with zeros and not with the snapshot's bytes. A fault that is on such a
page when it is first read is not recorded into the working set, and it gets no
fault-around. Replay and fault-around ask the set before each chunk and step over a page
in it, so a page in the set is filled only by the guest's own fault.

A hole in memory.bin is answered with zeros too. Once the server has bound its socket, it
maps the file's holes with `SEEK_HOLE`/`SEEK_DATA` on a thread of its own, so the build
reads no data and does not delay the bind (the walk costs about 1.7 us per data run on
btrfs, about 3.9 s for a file of 2.3 million runs). It publishes the map once, whole,
through a `OnceLock`: a fault sees either no map or all of it. Until then every fault is
served from the file, which reads a hole as zeros, so only the saving waits. A file without
holes costs one branch per fault. The memory file is flushed before the walk, on the same
thread, with FIEMAP's sync flag, and with `fdatasync` on a filesystem that has no FIEMAP
(an overlay mounted `volatile` ignores `fdatasync`): fuse-pipe forwards `SEEK_HOLE` to the host, so in a nested L1
with the writeback cache a page still dirty in the L1 would read as a hole. btrfs
answers each seek under a lock on the rest of the file, and looks at every dirty run
there, while page reads and the writeback wait for the lock: a file of 122,070 dirty
runs answered 26 seeks a second, and written to disk first (4.1 s for its 8 GB) it was
walked in 0.3 s. A fault on a hole is answered with zeros and recorded into the working
set like any other fault. Replay maps a run of recorded holes to the kernel's zero page
with one `UFFDIO_ZEROPAGE`, as a read fault on a hole is answered, and gives an NV2
clone and hugetlb memory private copies of zeros instead. Fault-around steps over holes,
and still runs after a fault on one, since a page of zeros among data says nothing about
its neighbours.

Long holes leave the userfaultfd as soon as the map is published (`src/uffd/handover.rs`,
`UFFDIO_UNREGISTER`), before the first fault is answered when the map is there by then. The
guest's touch of one is then an ordinary anonymous fault: no vCPU sleeps until a server thread
has run, and the server spends nothing. They are the longest holes that `vm.max_map_count`
leaves room for, because each splits a mapping of the VMM. Replay steps over them, and what the
balloon gives back in one raises no REMOVE event and reads zeros. A clone restored with
`--no-dirty-tracking` also asks Firecracker for transparent huge pages (`huge_pages:
Transparent` in the load), so one fault fills 2 MiB of such a hole. With dirty tracking KVM maps
4 KiB of it at a time whatever the host has, so those clones do not ask. 32 guest threads that
wrote 8 GiB of free memory took 38 to 39 s with every hole in the userfaultfd, 31 to 32 s with
the long ones out of it, and 1.3 to 1.8 s with 2 MiB pages too (three runs each, on a host that
is itself a VM). Holes stay in the userfaultfd for an NV2 clone, whose reads would map the zero
page (below), for hugetlb memory, and for `snapshot create`'s probe, whose writes the server
counts.

`UFFDIO_UNREGISTER` wakes the threads that sleep in the range, but a thread whose fault is under
way during the call can fall asleep on a page that is not registered any more, with its event
queued. No populate call wakes it, because each fails with ENOENT there. So the server answers
ENOENT with `UFFDIO_WAKE`, after it has checked that the page is one it handed over: on any
other page the kernel would hand the guest zeros in place of what it kept there, and the clone
is stopped.

The kind of zero answer depends on the fault. A read fault, on a hole or on a page the
balloon gave back, gets `UFFDIO_ZEROPAGE`, which maps the kernel's shared zero page
read-only: the read costs the clone no memory, and the guest's first write is a
copy-on-write fault the kernel resolves without the server, since a copy clone registers
MISSING faults only. A write fault (`UFFD_PAGEFAULT_FLAG_WRITE`, kept through a parked
retry) gets a private copy of zeros, mapped writable, so the write does not fault a second
time. Every fault of an NV2 clone gets a copy too: on arm64 the MMU-notifier invalidate of
that copy-on-write reaches `kvm_nested_s2_unmap` and drops every nested stage-2 mapping,
the cost that makes NV2 restores use UFFD. `snapshot serve` and the implicit server know a
snapshot's clones are NV2 from the Firecracker arguments they run with (`--enable-nv2`).
Hugetlb memory refuses `UFFDIO_ZEROPAGE` (EINVAL), so a clone whose page is larger than the
host's base page gets copies, and a clone whose `UFFDIO_ZEROPAGE` fails with EINVAL anyway
gets a copy for that fault and every later one.

**Free page reporting on each transport** (`--free-page-reporting`). In a copy-mode clone
each block the guest reports is one `MADV_DONTNEED` in Firecracker and one REMOVE event in
the handler, remembered as above
(`test_snapshot_clone_free_page_reporting_reaches_the_page_server`). Two limits follow from
the paragraph above. While a REMOVE is unread the kernel refuses populate calls for that
clone, so demand faults are parked, and one still refused after 2 s stops the clone. Replay
treats a refused chunk as speculation lost and leaves the rest of that recorded run to
demand faults, so reports that arrive while replay runs cost replay coverage, not data.
On the File backend, which every `podman run` cache hit uses except an NV2 guest, a run with
`FCVM_FORCE_UFFD` set and one past `vm.max_map_count` (below), and in minor mode,
Firecracker replaces each reported range with fresh anonymous memory, the kernel zero-fills
later touches, and the page server hears nothing. Each isolated range adds mappings to the
VMM. The worst case is guest memory divided by the reported block size: 512 mappings per GiB
at the guest's default of 2 MiB blocks. The block size can be lowered with
`page_reporting.page_reporting_order=` in the boot arguments or by a write inside the guest,
and at single pages the worst case is 262,144 mappings per GiB. Past `vm.max_map_count`
(65,530 by kernel default, 1,048,576 on Ubuntu 24.04) the replacement mapping fails after
`MAP_FIXED` has unmapped the range, and Firecracker panics. Copy mode's guest memory is
anonymous, so Firecracker discards a reported block with `MADV_DONTNEED` and adds no
mapping. `--free-page-reporting-kib` sets the block size with that boot argument (4 to 2048,
in powers of two); without it fcvm leaves the guest's default. A disk-only clone boots with
the size its snapshot recorded.

fcvm records the order and checks the count at restore. A memory snapshot of a guest that
reports free pages reads the guest's `page_reporting_order` parameter
(`/sys/module/page_reporting/parameters/page_reporting_order`, which holds the boot argument
or a later write) over the exec channel just before the network gate closes, and stores it
as `metadata.page_reporting_order`. A snapshot without the field (taken before it existed,
or whose read failed) is assumed to hold the default order, 9 (2 MiB blocks), and the
restore logs that. A restore that would split guest memory counts guest memory over the
block size, plus 4,096 for the mappings the VMM holds anyway (46 measured at 1 vCPU, 294 at
32), and compares that with `vm.max_map_count` (`free_page_reporting_shortfall` in
`src/commands/snapshot.rs`). When the sysctl is lower, a restore with no serve process,
which every `podman run` cache hit is, restores through an implicit copy-mode UFFD server
instead of the File backend, and an implicit server asked for minor mode by `FCVM_UFFD_MODE`
runs in copy mode; both log why. A minor-mode `snapshot serve`, and a clone of one, has no
other transport, so it is refused with an error that names `vm.max_map_count`, its value and
the value needed. The check covers the order recorded at the snapshot: a clone's workload
that lowers the order after its restore can still take the count past it.

**KSM**: Disabled (`/sys/kernel/mm/ksm/run=0`). Firecracker doesn't mark guest memory
with `MADV_MERGEABLE`. Even if enabled, KSM is after-the-fact dedup with scanning overhead.

### Implemented: UFFD MINOR mode with a shared memfd (`--uffd-mode minor`)

**The mechanism is NOT `MAP_SHARED`.** An earlier sketch in this document proposed mapping the
memfd `MAP_SHARED`; that is wrong and would let every clone's guest writes land in the golden
snapshot and in each other. The correct recipe, proven on kernel 6.18.3-fcvm and then
implemented, is:

```
snapshot serve --uffd-mode minor
  memfd_create(MFD_CLOEXEC|MFD_ALLOW_SEALING [| MFD_HUGETLB|MFD_HUGE_2MB])  # one per snapshot
  populate it once from memory.bin (all-zero pages left as holes on shmem)
  fcntl(F_ADD_SEALS, F_SEAL_SEAL|F_SEAL_SHRINK|F_SEAL_GROW|F_SEAL_WRITE)
  reopen O_RDONLY via /proc/self/fd — the ONLY fd clones ever see
  on each clone connection: SCM_RIGHTS that sealed read-only fd to Firecracker

Firecracker (mem_backend.backend_type = "UffdMinor")
  recv the memfd, mmap every guest region MAP_PRIVATE over it
    (MAP_NORESERVE for shmem; hugetlbfs RESERVES the full range -> ENOMEM at
     restore instead of SIGBUS at CoW when the pool is short)
  create a userfaultfd via /dev/userfaultfd, register MODE_MINOR
  send the usual mappings JSON + the uffd back

fcvm handler
  minor fault -> UFFDIO_CONTINUE(addr, page_size, wake)
    EEXIST        -> page already mapped by a racing fault: success
    EAGAIN        -> mmap_changing is set: park the fault, drain the event
                     queue, retry (bounded); NEVER drop it — the faulting vCPU
                     sleeps until a CONTINUE wakes it
    short mapped  -> advance by the reported byte count, continue the rest
```

The seal + read-only reopen exist because kernel CoW only covers *mapped* writes: an
unsealed fd received over SCM_RIGHTS could `pwrite(2)`/`ftruncate(2)` the backing file — or
be reopened O_RDWR via `/proc/self/fd` — and corrupt the golden snapshot for every clone,
the same catastrophe the MAP_SHARED experiment demonstrated through a different door.
Sealing is verified to work for `MFD_HUGETLB` on this kernel; enforcement is tested by
`uffd::server::tests::test_backing_memfd_is_sealed_*` (pwrite EBADF on the handed-out fd,
EPERM via an O_RDWR reopen, ftruncate EPERM, `mmap(MAP_SHARED, PROT_WRITE)` EPERM — while
MAP_PRIVATE + MINOR + CONTINUE keep working off the sealed fd).

`UFFDIO_CONTINUE` into a **non-shared** VMA installs a READ-ONLY PTE onto the shared
page-cache folio (`mm/userfaultfd.c`: `if (page_in_cache && !vm_shared) writable = false`;
`mm/hugetlb.c` `hugetlb_mfill_atomic_pte` does the same for hugetlb). Reads across all clones
therefore hit one physical page and the first guest write takes an ordinary copy-on-write
fault into private memory. The snapshot stays pristine and reusable — enforced by
`test_snapshot_clone_isolation_uffd_minor`.

Two kernel facts shape the implementation:

* MINOR registration requires a **hugetlb or shmem** VMA (`vma_can_userfault()`), so the
  backing file must be a memfd; a plain on-disk `memory.bin` cannot be registered MINOR.
* All-zero pages are left as **holes on shmem only**. `shmem_fault` allocates a hole's folio
  in the *inode's* page cache regardless of `VM_SHARED`, so the first clone to touch it
  populates the shared copy and every later clone faults MINOR onto it. `hugetlb_no_page()`
  only adds to the page cache when `VM_MAYSHARE`, so a hugetlb hole would become a private
  anon huge page per clone — hugetlb backings are therefore populated in full.

`UFFDIO_CONTINUE` refuses a hole, because the memfd has no page there to map, and a refused
populate gives up the rest of its run. The server keeps a map of the pages it left unwritten
(`src/uffd/holes.rs`), and each page in it is a candidate: the first clone to touch a hole
fills it in the memfd with no fault reaching the server. For a recorded run the map
marks, replay runs `mincore` over a read-only view of the memfd, maps the pages that are in
its page cache now, and steps over the rest. One `mincore` call answers a chunk, and replay
reuses the answer while it walks inside that chunk. A page that leaves the page cache (the
host swaps a filled page out, and `UFFDIO_CONTINUE` swaps it back in), or is filled after the
query, costs one demand fault. A MINOR fault on a filled hole is recorded like any other.
`lseek(SEEK_DATA)` on a private reopen of the memfd would answer the same question, but
`shmem_file_llseek` takes the inode lock exclusively, so every clone's queries would wait on
one another, while `mincore` needs only the view and the server's mm read lock.

### Measured: N=4 concurrent nginx:alpine clones, 1 GiB guest, aarch64

The readings are those of
[PERFORMANCE.md](PERFORMANCE.md#memory-shared-between-clones): 7 runs, each on a fresh
snapshot, medians. **PSS/RSS summed over every process belonging to a clone** (the `fcvm` clone
process, its `firecracker` child, the namespace holder and `pasta`, 4 processes per clone), read
10 s after all 4 clones were healthy, working-set replay on, plus the serve process read at the
same time. File's PSS counts the reclaimable page cache its clones map; compare backends on the
unreclaimable column of the table under [Clone Memory Sharing](#clone-memory-sharing).
[PERFORMANCE.md](PERFORMANCE.md#memory-per-idle-vm) has a separate measurement of host memory per VM
with 4 and 100 idle VMs under `fcvm serve`.

| Config | PSS, all 4 clones | RSS, all 4 clones | `Private_Dirty` per clone | Serve-process PSS | Shmem |
|--------|------------|------------|-------------|---------------------------|-------------------|
| UFFD MISSING+COPY | 358 MiB | 474 MiB | 84 MiB | 267 MiB | 0 |
| File `MAP_PRIVATE` | 387 MiB | 948 MiB | 49 MiB | n/a | 0 |
| UFFD MINOR+CONTINUE | 239 MiB | 475 MiB | 44 MiB | 8 MiB | 390 MiB |

Reading the table:

* COPY holds the pages it replays and faults as private copies, 40 MiB more per clone than
  MINOR. In a second pass over the same snapshots, replaying the recorded set (70 to 73 MiB by
  then) added 20 MiB per clone (84 against 64 with `--uffd-prefetch off`).
* MINOR paid **390 MiB of shmem** for the memfd (the server leaves all-zero pages as holes, so 1024 MiB
  of guest memory cost 390 MiB resident). On a host with no swap that memory cannot be
  reclaimed, unlike the page cache the other two backends use.
* At N=4 MINOR held more unreclaimable memory than COPY (570 against 344 MiB). If the costs
  stay as measured, MINOR holds less from about 10 clones.
* Against the **file backend** MINOR did not pay off for these 4 KiB guests: File's
  unreclaimable footprint is only its Private_Dirty (49 MiB/clone, no fixed cost) because it
  shares clean pages through *reclaimable* page cache for free. Use MINOR when you need
  hugepages, lazy/remote page fetch, or per-page interception, not as a blanket replacement.

### Hugepages: the case MINOR actually unlocks

Firecracker **rejects the File backend for hugetlbfs snapshots**, so a `--hugepages` clone must
use UFFD, and hugetlb pages are neither swappable nor reclaimable — exhaustion is not "slow",
it is `ENOMEM` or `SIGBUS`. Two facts (both measured on this host) shape the design:

* 2 MiB CoW granularity privatises most of an active guest fast: a restored
  Ubuntu+systemd+podman guest wrote into ~70% of its 2 MiB regions within seconds of restore.
  Overcommitting the pool against "clones won't write much" is therefore a mirage.
* With `MAP_NORESERVE` (the first implementation), pool exhaustion surfaced as a **SIGBUS on a
  copy-on-write fault of a running guest**: 4 concurrent 512 MiB MINOR clones on a 512-page
  pool all died mid-boot before fcvm even recorded their PIDs. Reproduced deterministically in
  a C harness (`MAP_NORESERVE` mapping + exhausted pool → child killed by SIGBUS).

The fix is kernel-enforced admission, not hope: hugetlb MINOR mappings now **reserve their
full guest size at restore** (the fork's `UffdMinor` backend maps the memfd `MAP_PRIVATE`
without `MAP_NORESERVE`; `HugePages_Rsvd` jumps by guest_size/2MiB per clone). An unservable
clone fails its `mmap` with a clean `ENOMEM` — surfaced as a restore error — and an admitted
clone's CoW always draws from its own reservation and can never SIGBUS. fcvm additionally
preflights the pool before spawning any hugepage UFFD clone (`preflight_clone_hugepages`) so
the operator sees "raise vm.nr_hugepages" instead of a dead process; that check is advisory
(concurrent spawns race), the kernel reservation is the authoritative gate.

The capacity contract is therefore explicit: a pool of P pages serves
`floor((P - guest_pages) / guest_pages)` MINOR clones (one guest_size for the fully-populated
memfd, one reserved per clone). What MINOR buys over COPY within that contract is *not* a
bigger N — COPY needs the same N × guest_size worst case, just unenforced — but:

Measured 2026-08-07, 4 concurrent 512 MiB nginx:alpine clones (aarch64):

| Pool | Mode | Outcome | HugePages actually allocated | Reserved (admission contract) | Serve RSS |
|------|------|---------|------------------------------|-------------------------------|-----------|
| 512 (1 GiB) | copy | **all 4 clones dead**: pool 512→0 free mid-boot, `UFFDIO_COPY` ENOMEM, never healthy | 512 (everything) | none — unenforced | 398 MiB |
| 512 (1 GiB) | minor | clone 0 **healthy and stays healthy** (its CoW draws on its own reservation); clones 1-3 fail *before the guest exists* — kernel `ENOMEM` at restore mmap when racing spawns, or fcvm's preflight error ("hugepage pool too small … Raise vm.nr_hugepages") when the shortfall is visible at spawn | 256 memfd + survivor's CoW | 256/clone | 10 MiB |
| 1536 (3 GiB) | copy | 4/4 healthy, isolation OK | 766 (~383 MiB/clone touched: reads AND writes privatise) | none | 398 MiB |
| 1536 (3 GiB) | minor | 4/4 healthy, isolation OK | 946 (256 memfd + ~345 MiB/clone written; ~28 MiB/clone visibly `Shared_Hugetlb`) | 1280 (memfd + 4×256) | 10 MiB |

Reading it honestly: at N=4 with a mostly-written idle guest, MINOR's *allocated* draw (946)
is not lower than COPY's (766) — the fully-populated memfd outweighs the small read-shared
set, and 2 MiB CoW granularity privatises ~70% of the guest either way. What MINOR buys is:

* **no SIGBUS, ever, and deterministic admission**: COPY-mode admission is unenforceable
  (anonymous `MAP_NORESERVE` memory); when the pool runs out, `UFFDIO_COPY` fails and running
  guests die (the pool-512 row). MINOR clones that start are guaranteed to finish, and clones
  that cannot be served fail up front with an explanation.
* **reads are shared**: COPY privatises every page a guest *touches*; MINOR only what it
  *writes*. The gap grows with read-heavy guests; it is ~150 MiB of the pool here.
* **the serve process costs almost nothing** (10 vs 398 MiB RSS: it drops its populate
  mapping; the memfd pages are page cache of the hugetlbfs inode).

## References

- [Firecracker Documentation](https://github.com/firecracker-microvm/firecracker/tree/main/docs)
- [Firecracker API Specification](https://github.com/firecracker-microvm/firecracker/blob/main/src/api_server/swagger/firecracker.yaml)
- [Podman Documentation](https://docs.podman.io/)
- [passt/pasta](https://passt.top/)
- [iptables Documentation](https://netfilter.org/documentation/)
- [KVM Documentation](https://www.linux-kvm.org/page/Documents)
- [Linux UFFD Documentation](https://docs.kernel.org/admin-guide/mm/userfaultfd.html)

---

**End of Design Specification**

*Version: 2.4*
*Date: 2026-02-28*
*Author: fcvm project*
