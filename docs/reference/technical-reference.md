## Technical Reference

### Backend Requirements

fcvm runs two microVM backends behind a pluggable `Hypervisor` trait (`src/hypervisor/`), selected with `--hypervisor firecracker|cloud-hypervisor` (default: firecracker). Both cold-boot fcvm's kernel + initrd + rootfs and run a Podman container; fc-agent is injected at boot via initrd in both cases. Rootfs is Ubuntu 24.04 with systemd, Podman, and iproute2 for both.

**Firecracker** (default)
- **Kernel**: vmlinux or bzImage, boot args: `console=ttyS0 reboot=t panic=1 net.ifnames=0` on x86_64 (`reboot=k` on arm64). The virtio devices are on PCI (`--enable-pci`, from the kernel profile); `pci=off` replaces `net.ifnames=0` for a profile without it
- **Rootfs**: ext4 or btrfs (via `--rootfs-type`)

**Cloud Hypervisor** (ARM64)
- **Kernel**: ARM64 `Image` (PE) format (not vmlinux/bzImage), boot args: `console=hvc0 reboot=k panic=1` (virtio console, no `pci=off`)
- **Rootfs**: declared with `image_type=Raw` (CH does not take an ext4/btrfs filesystem-type flag)

### Network Modes

| Mode | Flag | Requires Root | Performance | Port Forwarding |
|------|------|---------------|-------------|-----------------|
| Rootless (default) | `--network rootless` | No | Good | pasta CLI flags (-t/-u) |
| Bridged | `--network bridged` | Yes | Better | iptables DNAT |
| Routed | `--network routed` | Yes (+ IPv6 host) | Best (kernel line rate) | TCP proxy on the mapping's HOSTIP, else loopback IP |

**Rootless Architecture:**
- Holder process is `fcvm __netns-agent` (`src/network/netns_agent.rs`): it unshares its user and network namespaces, UID/GID mappings are written externally, and it hands sockets made in the namespace to the fcvm that started it
- Linux bridge (br0) connects pasta0 and tap-fc for L2 forwarding
- Bridge preserves MAC addresses for proper pasta ARP/NDP learning
- Namespace IP (10.0.2.1) on bridge is the source of health checks, which connect from a socket the holder made
- Guest uses pasta network (10.0.2.100)
- Port forwarding via pasta CLI flags (-t/-u)
- The holder builds every link over netlink in one `build` request from fcvm (`netns_agent::build`, `src/network/rtnl.rs`); both TAPs are persistent, so the VMM and pasta attach to devices that exist. The bridge takes four netlink requests (create, MTU and `addrgenmode none` while it is down, up after its ports have joined, address) and each TAP one
- IPv6 is used when the host has a global IPv6 address (detected at launch, `src/network/pasta.rs`), with native DNS proxying
- `fcvm netpool serve --slots N` (`src/netpool/`) keeps N such namespaces and lends each to one restored clone at a time. The lease is the clone's connection to the pool, which the VMM inherits; the pool resets a returned namespace, checks it against the fingerprint taken at build (`src/network/fingerprint.rs`) and destroys one that differs. When the host changes under it (IPv6 address, resolver file, invoking user), the first claim for the new key makes it destroy its namespaces and build for the host as it is now; a stopping pool destroys them in batches within `--stop-budget-secs` (30 s by default). A pooled namespace's TAP is attached once, by its holder, and the VMM uses it through the queue it inherits (`NetworkConfig::tap_fd`, Firecracker's `host_dev_fd`): nothing may attach to a pooled TAP by name, and a VMM that takes no queue (Cloud Hypervisor, a Firecracker without `tap-fd` in its version) is never pooled. A clone with a published port, a cold boot and a clone with no pool build their own. A pooled clone's `holder_pid` is the pool's process: never signal it from a clone

**Routed Architecture** (`src/network/routed.rs`):
- veth pair connects VM namespace to host with native IPv6 kernel routing (no userspace proxy)
- Each VM gets a unique IPv6 derived from host's /64 subnet via hash of vm_id
- Network namespace with bridge (br0) connecting TAP and veth for L2 forwarding
- Proxy NDP on default interface makes VM IPv6 routable from network fabric
- ip6tables MASQUERADE for AWS VPC source/dest checks (skipped when `--ipv6-prefix` is set)
- With `--ipv6-prefix`, the host gets one ip6tables rule per prefix (`hairpin_rule`): `FORWARD -i <uplink> -o <uplink> -d <prefix> -j REJECT --reject-with icmp6-addr-unreachable`. The network routes the prefix to the host whether or not a VM holds an address, and a packet for an address no VM held left by the default route and came straight back until its hop limit ran out: 9,560 of the 10,291 packets captured for one address in 64 s were one SYN going out and in again (#2109). The rule answers that packet the first time it comes back and matches nothing else: what the host sends is not forwarded, and a VM's traffic enters or leaves by its veth. It is host configuration fcvm adds once per prefix per boot and never removes (`hold_hairpin_rule`). A record in `/run/fcvm/routed-ipv6` (`hairpin-<network>-<len>.rule`, tmpfs, so a reboot clears it with the ruleset) lists the uplinks it was added for, and a launch that finds its uplink there runs no process. The record is a hint: a ruleset reload (`nft flush ruleset`, a firewalld restart) removes the rule and not the record, and `rm /run/fcvm/routed-ipv6/hairpin-*.rule` makes the next routed launch add it again
- Port forwarding via built-in TCP proxy (setns + tokio relay). A mapping with a HOSTIP (`--publish '[::]:80:80'`) listens on that address, and `[::]` accepts IPv4 and IPv6 clients. A mapping without one listens on the VM's unique loopback IP (same allocation as rootless), which is allocated only when a mapping needs it
- IPv4 stays internal to namespace (health checks only); all external traffic uses IPv6
- Egress proxy is NOT used — IPv6 goes natively through the kernel stack
- A restore moves the guest to the clone's own address. A listener bound to the snapshot's
  address (not `::`) keeps answering on the clone's: fc-agent keeps that address on `lo`,
  deprecated, and DNATs the clone's address to it for the listener's port
  (`fc-agent/src/retired_address.rs`, `test_routed_clone_reaches_a_listener_on_the_snapshot_address`)
- `--ipv6-prefix` is also read from `FCVM_IPV6_PREFIX`. On a host whose own addresses are not a routable /64, set it to the host's delegated subnet: the routed tests pass no prefix, so without it they stop at "routed mode preflight check failed" before a VM boots

**Loopback IP Allocation** (`src/state/manager.rs`):
- Leased host-wide with an abstract Unix socket (`fcvm-loopback-<address>`), which exactly one process wins and the kernel releases when that process dies, so VMs of other data directories and other users skip it (#1882)
- The lease writes no state of its own, so a start writes its state five times, not six. A start leases before its name claim (`lease_loopback_ip_for_claim`), and the claim's write, the VM's first state, carries the address: a restore's published port listens on it before the restore writes the state again, and a VM is never listed without the address its ports are on. Until the claim has written the state the lease's guard gives the address back (a refused name, a dropped start); after it `delete_state` does
- The search starts at an address picked from the vm_id (127.0.0.2 to 127.0.255.254), so it takes no lock and reads no other VM's state

### btrfs CoW Reflinks

**Performance: `cp --reflink` 1.7 ms and `btrfs subvolume snapshot` 3.7 ms, against 344 ms for a full copy of 2.7 GiB (PERFORMANCE.md). A clone reflinks a snapshot disk of at most 128 extents and normally snapshots the subvolume of a larger one**

**Architecture:**
- All data under `/mnt/fcvm-btrfs/` — native btrfs used directly if host is btrfs, otherwise a loopback image is created (size from `paths.btrfs_size` in rootfs-config.toml, default 60G)
- Base rootfs: `/mnt/fcvm-btrfs/rootfs/layer2-{sha}.raw` (~10GB raw disk with Ubuntu 24.04 + Podman)
- VM disks: `/mnt/fcvm-btrfs/vm-disks/{bucket}/{vm_id}/disks/rootfs.raw` (sparse, expanded per `--rootfs-size`), in the VM's disk directory; its sockets are in its runtime directory on tmpfs (`<runtime_dir>/vm/<16 hex digits of the id>`)
- A snapshot keeps its disks (`disk.raw` and the extra disks) in `snapshots/{tag}/disk/`, a btrfs subvolume, and a
  clone's `disks/` directory is one subvolume snapshot of it with the disk renamed to `rootfs.raw`, made in fcvm's own
  process with `BTRFS_IOC_SNAP_CREATE_V2` (`snapshot_subvolume`; a start forks and execs no `btrfs` tool). A reflink
  copy of the disk is O(extents): 9 to 11 s per clone on a 154 GB www root disk with 860,177 extents, 11 of a 25 s
  restore ACK (2026-10-15); the subvolume snapshot costs one transaction commit whatever the extent count: 20 to 60 ms
  on a quiet host, 0.2 to 1.0 s on a shared devserver at load 14 to 46. The disks sit in their own
  subvolume because taking a snapshot flushes the source subvolume's dirty data first, and the memory image of a
  fresh snapshot can hold tens of GiB of it, while unlinking a shared file inside a snapshot costs one reference per
  extent (2.57 s for a 128 GiB memory image of 2,969,599 extents). Where the store cannot make a subvolume (not
  btrfs, or btrfs behind a FUSE map in a nested guest) `disk/` is an ordinary directory and the clone reflinks the
  disk as before, and so does an unprivileged clone of a snapshot another user made (a snapshot keeps every inode's
  owner, so it would get a disk it cannot write or remove). A clone of a disk known to
  have at most `CLONE_REFLINK_MAX_EXTENTS` (128) extents reflinks it into a plain directory. Every other clone takes
  the subvolume snapshot and falls back to a reflink only when the snapshot is refused, with one exception: while a snapshot
  create runs on the store, a clone of disks of at most `REFLINK_MAX_EXTENTS` extents reflinks, holding one of the
  store's 8 reflink slots (`src/storage/creates_in_flight.rs`, #2301), into a plain directory, since creating an empty
  subvolume waits on the same commit (#2338). The snapshot ends in a transaction commit, and
  that commit waits out what the create has dirtied: in `potatobench burst` at 8 wakes beside 8 sleeps (7.3.6-fcvm,
  three local NVMe disks in btrfs RAID0) the clone's disk step took 17 to 21 ms at the median and 55 to 62 ms at
  p90 as a subvolume snapshot, 19 and 28 to 30 ms as a reflink, and wakes took p50 140 to 152 ms, p90 233 ms against
  124 to 125 ms and 163 ms. A create also holds its paused source 70 to 130 ms on that commit when the source's disk
  directory is a subvolume, against 10 ms for the reflink of a reflinked clone's disk. On fcvm's host kernel (7.3.3-fcvm, one local NVMe device, a standalone microbenchmark of 2000
  operations, 2026-11-28) reflinks of an 871-extent file ran one after another at 230 to 250 per second at every
  concurrency from 1 to 512, from one file, 16 reflinked copies or 16 byte copies alike: they serialize on the root of
  the one subvolume tree the clones land in (`btrfs_lock_root_node < btrfs_insert_replace_extent < btrfs_clone`), and
  unlinking reflinked files queues on the same tree (150 to 300 per second). Subvolume snapshots ran at 1,500 per
  second alone (against 250 for reflinks), 7,000 at 16 at once and 13,800 at 128, because the snapshots that wait
  together share one commit. Through fcvm at C=512 the 8 clones of 2000 that took a reflink slot, when there were slots, took 4.8 to
  7.8 s each, the slowest 0.4% of the starts (p99 was 1.6 s). `rm -rf` removes
  subvolumes, so teardown is unchanged, but btrfs reclaims a removed subvolume's space on its cleaner thread after the rmdir returns, where an unlinked reflink
  freed its space at once; `df` right after many clone teardowns can read high for a while.
- Each snapshot directory is a btrfs subvolume too, and a diff snapshot is staged as a subvolume snapshot of its
  parent's directory, keeping only the parent's `memory.bin`, which the diff is then written into
  (`stage_from_parent_subvolume`, by the same ioctl). A memory file written by in-place diffs fragments: one
  written by eight of them held 11,824,233 extents, a reflink of it took 133 s and removing that copy 52 s, while the subvolume snapshot and
  its delete each finished within a second (2026-10-27). The parent's directory was synced when its own snapshot
  finished, so the flush a subvolume snapshot does first finds little. Snapshot directories are deleted with
  `btrfs subvolume delete` (`remove_snapshot_dir`), which detaches them at once, where `rm -rf` would drop the memory
  file's references one by one first. A parent that is not a subvolume (made before this, or on a store that cannot
  make one) is reflinked as before. An unprivileged user may delete a subvolume only on a filesystem mounted with
  `user_subvol_rm_allowed`; fcvm's own loopback store is mounted with it, and on a btrfs store mounted without it a
  rootless delete falls back to removing the files one by one.
- A disk that goes from one `--memory-dir` snapshot to the next (a potato player's) keeps the extents each life's
  scattered writes made, and counting and reflinking it while the VM is paused costs about 1.1 ms per 100 extents, the
  next wake's reflink nearly as much (#3049). `prepare_snapshot_disk_extents_pinned` therefore rewrites the 8 most
  crowded 256 KiB windows of a staged disk of more than 256 extents (`compact_crowded_windows`), with no sync and so no
  transaction commit. A defrag of the whole image took 63 to 80 ms, the 8 windows 4.7 ms.
- **A deleted subvolume is dropped when fcvm deletes it, not at the next 30 s tick** (#2266,
  `src/storage/cleaner.rs`). The cleaner thread runs when the transaction kthread wakes it, once a commit interval,
  so every generation a host's snapshot creates deleted in 30 s was dropped in one pass. A dead generation costs the
  cleaner one data reference drop per extent of its memory file (the diff written into the next generation copied
  every leaf): 6,008 at the median in `potatobench burst` at 8 wakes and 8 sleeps, about 4 million in 70 trials.
  The pass held btrfs's metadata reservations at their ceiling for 2 to 4 s, and every restore's `mkdir`, xattr and
  reflink waited on a reservation ticket behind it, 0.6 to 1.3 s, together. `remove_snapshot_dir` and a VM's teardown
  (a generation mapped by the VMM is queued only when the VMM exits) count the queued dead subvolumes
  (`BTRFS_IOC_SUBVOL_SYNC_WAIT`) and, when there are some, ask for a commit (`BTRFS_IOC_START_SYNC`), on whose pass the
  transaction kthread wakes the cleaner. The request is made by a helper, `fcvm __btrfs-kick` (comm
  `fcvm-btrfs-kick`), never by the deleting process: the request waits for its transaction to start committing, and
  one made while the kthread is in a commit of its own waits the kthread's whole 30 s interval. The helper is exec'd
  (none of the caller's mappings), moves itself to the cgroup its caller left for its VM scope before the exec (the
  scope's `rmdir` does not meet it), keeps none of the caller's descriptors but the lock, and is reaped by a thread
  of the caller. At most one is in flight per filesystem and data directory: it holds an exclusive `flock` on
  `<data_dir>/btrfs-kick-<filesystem uuid>.lock` (0600; the uuid from `BTRFS_IOC_FS_INFO`, which every subvolume
  shares; a symlink, a non-file or a file of two links at that path is refused, since root hands the file to the
  store's owner), and a caller that finds it held asks nothing. Only the fcvm binary starts it (`cleaner::enable`),
  not a library caller, and not with `FCVM_CGROUP_PARENT=none`: a harness that placed fcvm removes its cgroup once
  fcvm exits, and the helper would still be in it. It holds two descriptors on the store until it exits, so an `umount` of the store within one
  commit interval of a deletion can fail with EBUSY. The stray-VM checks (`scripts/lib/vm-evidence.sh`,
  `bench/chromium/corpus_mem.py`) leave it out. Made in the deleting process (#2277), teardowns waited 30.0 s in
  `btrfs_commit_transaction_async < btrfs_ioctl_start_sync`, and a bulk `snapshots prune --all` of 447 snapshots ran
  over 86 minutes on CI (#2307). Remounting the store with `commit=1` (a commit and a cleaner pass every
  second) measured worse: p50 142 ms and p99 354 ms, against 130 and 172 on the default in the same session.
- Each write into an in-place diff's memory file costs about the same whatever its length (0.2 to 0.4 ms on a
  file shared with its parent), so the save time follows the number of writes, and a diff of a 128 GiB guest is
  millions of runs of one or two pages. The Firecracker fork therefore writes clean gaps of up to 4 pages with the
  runs around them (in a userfaultfd-restored VM every clean page; elsewhere only pages the VM has mapped or, for
  file-backed memory, pages in the page cache). Measured on the v1.17.0-based pin and not repeated since: one
  15.7 GB diff of 2,025,511 runs, replayed into a copy of its parent's memory file, took 810 s as written and
  302 s bridged (839,660 writes, 25.5 GB), and a paused guest compared page by page with the file its diff wrote
  matched in all 3,608,512 mapped pages. In a userfaultfd-restored VM a bridged page the guest never touched is
  read through the memory server, so in copy mode it becomes private to the paused VM, and a save inside the
  clone's recording window adds it to the snapshot's working set, which later clones then replay.
- A snapshot's memory file is nodatacow (`chattr +C`, `create_memory_file_nodatacow`), so it is stored
  uncompressed even on a store mounted with `compress-force`: btrfs compresses only copy-on-write data. A
  compressed memory file makes every scattered 4 KiB read decompress its whole 128 KiB extent; replaying a
  72 GiB working set took 64 to 83 s compressed and 32 s uncompressed (128 GiB www guest, 2026-11-04). It costs
  disk: that file took 47 GiB compressed and takes 128 GiB uncompressed. A Full snapshot gets a new nodatacow
  file; a diff, in place or merged, keeps its parent's flag (so its copy of the parent can share extents), and a
  chain made before this stays compressed until its next Full snapshot.
- A diff written into a file that shares its parent's extents lands in new extents, and btrfs frees an extent
  only when no block of it is referenced, so once the parent is deleted the diff snapshot keeps the whole of
  every parent extent it still references: 189 GiB on disk for a 126 GiB memory file (#1810). `snapshots delete`
  and `snapshots prune` then rewrite each surviving snapshot linked to the deleted one by `parent_snapshot` as
  one sequential copy renamed over its memory file (`src/storage/compact.rs`), when the file shares no extent
  with another (a copy of shared data would take its space again; a sibling is rewritten once it is the last)
  and keeps at least one byte in eight more than it references. The copy keeps bytes, holes, owner, nodatacow
  flag and nanosecond mtime, so the recorded working set stays valid, and is not published if it cannot keep the
  file's owner and group. The copy and the rename run under the snapshot's generation lock shared and its
  `<tag>.stage-lock` exclusively, which every create holds shared on its parent: a create staging from the
  snapshot or replacing it meanwhile would carry the copy where its reclaim record does not follow, so it waits.
  The rename runs only after checking the file is the one copied and still shares nothing.
  `deleting_the_parent_frees_the_extents_its_diff_replaced` (tests/test_snapshot_memory_rewrite.rs) measures it.
- Initrd: `/mnt/fcvm-btrfs/initrd/fc-agent-{sha}.initrd` (injects fc-agent at boot)

**Per-VM Disk Sizing (`--rootfs-size`):**
- Default: `10G` — ensures at least 10G free space on root filesystem
- After btrfs reflink copy, `ensure_free_space()` auto-detects filesystem type: ext4 uses `dumpe2fs` + `truncate` + `resize2fs`; btrfs uses `btrfs dump-super` + `truncate` (guest resizes btrfs at boot)
- Sparse files: only written blocks use real disk space (50G file with 2G content uses ~2G)
- Included in `FirecrackerConfig.rootfs_size` → affects snapshot cache key (different sizes = different snapshots)
- Clones inherit parent's disk size naturally (reflink copies the already-resized file)
- Implementation: `src/storage/disk.rs::ensure_free_space()`, called from `src/commands/podman/vm_config.rs`

**Layer System:**
The rootfs is named after the SHA of a combined script that includes:
- Init script (embeds install script + setup script)
- Kernel URL
- Download script (packages + Ubuntu codename)

This ensures automatic cache invalidation when:
- The init logic, install script, or setup script changes
- The kernel URL changes (different kernel version)
- The package list or target Ubuntu version changes

**Package Download:**
Packages are downloaded using `podman run ubuntu:{codename}` with `apt-get install --download-only`.
This ensures packages match the target Ubuntu version (Noble/24.04), not the host OS.
The `codename` is specified in `rootfs-config.toml`.

**Setup Verification:**
Layer 2 setup writes a marker file `/etc/fcvm-setup-complete` and prints `FCVM_SETUP_COMPLETE` to serial console on successful completion.
After the setup VM exits, fcvm checks the serial console output for the completion marker.
If missing, setup fails with a clear error.

The initrd contains a statically-linked busybox and fc-agent binary, injected at boot before systemd.

**Setup**: Run `make setup-fcvm` before tests (called automatically by `make test-root` or `make container-test-all`).

**Content-Addressed Caching**

All assets are content-addressed - changing the input automatically creates new output:
- **Kernel**: Cached by URL hash. Different URL = new kernel.
- **Rootfs**: Cached by setup script SHA. Change script = new rootfs.
- **Initrd**: Cached by fc-agent binary SHA. Rebuild fc-agent = new initrd.

**NEVER manually delete cached assets.** Just rebuild and run `make setup-fcvm`:
```bash
# Change fc-agent code, then:
cargo build --release -p fc-agent
make setup-fcvm  # Creates new initrd with new SHA

# Change rootfs-config.toml, then:
make setup-fcvm  # Creates new rootfs with new SHA
```

**Custom Kernel (Nested Virtualization)**

Use `--kernel-profile` flag for named kernel configurations:
```bash
# Build nested kernel with CONFIG_KVM=y
fcvm setup --kernel-profile nested --build-kernels

# Run VM with nested kernel profile
sudo fcvm podman run --name my-vm --network bridged \
    --kernel-profile nested \
    nginx:alpine
```

**Kernel Build Architecture:**
- **Config is source of truth**: All kernel versions and build settings flow from `rootfs-config.toml`
- **No hardcoded versions**: Version numbers like `6.18.3` are ONLY in config, never in Rust code
- **Dynamic build scripts**: Rust generates build scripts on-the-fly (no `build.sh` or `build-host.sh` in source)
- **Config sync**: `make build` automatically syncs embedded config to `~/.config/fcvm/` via `fcvm setup --generate-config --force`
- **Content-addressed**: Kernel SHA computed from `build_inputs` patterns (config + patches)

Key config fields in `[kernel_profiles.nested.arm64]`:
```toml
kernel_version = "6.18.3"              # Version to download/build
kernel_repo = "ejc3/fcvm"           # GitHub repo for releases
build_inputs = ["kernel/nested.conf", "kernel/patches/*.patch"]  # Files for SHA
kernel_config = "kernel/nested.conf"   # Kernel .config
patches_dir = "kernel/patches"         # Directory with patches
```

**Creating/Editing Kernel Patches:**
```bash
make kernel-patch-create PROFILE=nested NAME=0004-my-fix FILE=fs/fuse/dir.c
make kernel-patch-edit PROFILE=nested PATCH=0002
make kernel-patch-validate PROFILE=nested
```

NEVER hand-write patches - the hunk counts will be wrong. Always use the helper script which generates proper `git format-patch` output.

When a patch change doesn't fix the issue, the bug is incomplete root cause analysis - not "needs a workaround". Adding workarounds (env vars, flags) masks bugs. Find and fix ALL causes.

### NEVER Assume - Always Investigate

**Disabling tests is NEVER acceptable.** When a test fails:
1. **Don't assume** the test is wrong or the limitation is fundamental
2. **Don't assume** someone else's workaround (like #[ignore]) was correct
3. **Investigate** the actual code path - read the library source
4. **Find the root cause** - there's usually a missing initialization or config

**Example anti-pattern (O_WRONLY + writeback cache):**
```
❌ WRONG: "O_WRONLY is fundamentally incompatible with writeback cache"
   → Added #[ignore] to test
   → Assumed the limitation was in FUSE kernel design

✅ CORRECT: Read fuse-backend-rs source code
   → Found get_writeback_open_flags() exists and promotes O_WRONLY → O_RDWR
   → But init() wasn't being called to enable the writeback flag
   → Fixed by calling inner.init(FsOptions::WRITEBACK_CACHE)
   → Test passes, no workaround needed
```

**The fix is almost always in the code, not in disabling tests.**

NEVER manually edit rootfs files. The setup script in `rootfs-config.toml` and `src/setup/rootfs.rs` control what gets installed.

### Memory Sharing (UFFD)

**Workflow:**
```bash
# 1. Start baseline VM
fcvm podman run --name baseline --network bridged nginx:alpine

# 2. Create snapshot from running VM
fcvm snapshot create --pid <baseline_pid> --tag my-snapshot

# 3. Start memory server (serves pages via UFFD)
fcvm snapshot serve my-snapshot    # Creates /mnt/fcvm-btrfs/uffd-my-snapshot-<pid>-<pid_start_time>.sock

# 4. Spawn clones from the memory server
fcvm snapshot run --pid <serve_pid> --name clone1
```

**How it works:**
- Two modes, chosen by `--uffd-mode` / `FCVM_UFFD_MODE` (default `copy`; an NV2
  snapshot is always served in copy mode):
  - `copy`: the server maps the snapshot file read-only, so the page cache holds one
    copy. Guest RAM is anonymous memory, and each fault is filled with `UFFDIO_COPY`,
    a private per-clone copy of the page. Once it has bound its socket, the server maps
    the file's holes (`SEEK_HOLE`) on a thread of its own and publishes the map when it is
    whole (`published the hole map` with `hole_mib` and `build_ms`). Until then every
    fault is served from the file, which reads a hole as zeros. The memory file is
    flushed first, on that thread, with FIEMAP's sync flag, because `fdatasync` does
    nothing on an overlay mounted `volatile`, as podman mounts a container's root with
    `--rm`; with `fdatasync` where there is no FIEMAP. fuse-pipe with the writeback cache in a
    nested L1 answers `SEEK_HOLE` from what it has written back. btrfs looks at every
    dirty run of the file for each seek and holds a lock meanwhile that page reads and
    the writeback need: a restore right after an import, with 13 GB of the memory file
    still dirty, served its clone nothing for 15 minutes. Once the map is published, a
    fault on a hole, or on a page the clone's balloon gave back, is answered with zeros
    and the file is not read. Long holes leave the userfaultfd at that moment
    (`src/uffd/handover.rs`), so the kernel answers a touch of them, with 2 MiB pages
    for a clone without dirty tracking. In what stays, a read fault gets
    `UFFDIO_ZEROPAGE`: the kernel's shared zero page, read-only, so it costs the clone
    no memory until the guest writes it, and that write is a copy-on-write fault the
    server never sees. A write fault gets a private copy of zeros, mapped writable, so
    the write does not fault again. So does every fault of an NV2 clone, because on
    arm64 that copy-on-write drops every nested stage-2 mapping (see "Copy-on-write on
    the File backend"), and every fault on hugetlb memory, which
    refuses `UFFDIO_ZEROPAGE`.
  - `minor`: at startup the server copies the snapshot into one memfd (all-zero 4 KiB
    pages stay holes), seals it, and passes a read-only descriptor to every clone's
    Firecracker over the handshake socket. Guest RAM maps it `MAP_PRIVATE`, and each
    minor fault is resolved with `UFFDIO_CONTINUE`, which maps the shared page
    read-only. Clean pages have one physical copy across all clones; a page a clone
    writes becomes private to it.
  - Copy mode answers demand faults on fault workers (`FCVM_UFFD_FAULT_WORKERS`, 0 for
    none; #1050): one pool per memory server, started when its first copy-mode clone
    connects and shared by every clone, the host's core count (at least 16, at most 256) by
    default. Each clone queues on a lane of its own (its userfaultfd, its gate, where its
    returns go), and a clone that ends stops its lane, waits for the fills a worker is in, and
    leaves its queued faults to be skipped unread. Sixteen threads started and joined for
    every clone cost the serve its `mmap_lock` and the host's `tasklist_lock` with hundreds
    of clones restoring at once. The handler reads events up to 64 at a time with one
    `read()` and decides each fault's answer. A fault whose answer is the snapshot's bytes,
    whose source page is in the host page cache (one `mincore`), and whose read held at most
    4 events (`HANDLER_COPY_MAX_READ`) is copied on the handler: handing it over cost more
    than the copy. That needs `mincore` to answer for the memory file, which it does only
    when the server owns the file, may write it, or is root (`may_ask_residency`); for
    another user's snapshot it reports every page cached, so there every fault is handed
    over. A burst of 2000 one-vCPU clones at 512 ran at 61 to 63 clones/s with every
    fault handed over and 153 to 157 with cached faults copied on the handler, and none of
    its reads held more than 4 events. From a larger read a cached fault goes to a worker, so
    a guest with many faulting vCPUs has its copies made in parallel. With every cached fault
    copied on the handler, a 32-vCPU guest faulting 6.5 M pages from an evicted memory file
    queued 3.29 M copies behind it, 97 percent from reads of 9 to 32 events, and took 17.3
    to 19.1 s against 14.1 to 15.1 s with every fault handed over; with the read-size limit
    it took 14.3 to 15.8 s against 14.5 to 14.9 s (another session). Each clone's exit
    logs a `fault routing` line: the faults copied on the handler, the faults handed to a
    worker, and every fault, each by the size of the read that returned it. Every other
    fault a free worker answers: it reads the source page, which is where a page that is
    not in the host page cache waits on the disk, and fills it. A read
    held up by the disk holds up one worker instead of every fault behind it, and the
    copies run on several threads. A worker takes the replay gate from its generation check
    through one fill, after the source read, so a REMOVE read after the answer was decided
    sends the job back to the handler, which decides it again as it does a parked fault's
    retry, and every REMOVE of a read is recorded before any fault of that read is
    answered. Faults on pages the balloon gave back, parked faults, fault-around (which
    turns the workers off), minor mode and every fault while working-set replay runs stay
    on the handler (#1694): replay copies from the handler's task between drains, so a fault
    answered there goes ahead of it, while one handed to a worker waited behind the replay
    workers' copies and reads. Measured in one session against handing them over, on the
    same 32 GiB guest: under page cache pressure with reads limited to 200 MiB/s, healthy in
    7.5 to 8.0 s against 91.8 s; with 16 processes allocating 1 GiB each during replay, 8.4 to
    8.5 s against 9.8 to 10.0 s; with no recorded set (no replay) unchanged, 12.6 to 13.2 s
    against 12.6 to 12.9 s. Sending only faults on uncached sources to the workers during
    replay won the allocation case (8.4 to 8.5 s) but not the pressure case (91.8 s). Measured on a 32 GiB,
    32-vCPU guest whose first heavy allocation after a restore reclaimed its page cache
    (6.5 M faults, memory file evicted, 1 ms read latency): 21.0 to 21.5 s with one event
    per read and no workers, 12.7 to 13.1 s with 8 to 32 workers; the same work run again
    in that guest took 1.0 s. With one event per read the workers gained 5 percent: the
    handler spent about 28 s of CPU per run in the kernel's read and wake paths.
- Server uses tokio AsyncFd to handle UFFD events non-blocking
- tokio::select! multiplexes: accept new VMs + monitor VM exits
- Each VM gets dedicated async task (JoinSet) for page faults
- All clone tasks share one `Arc<PageSource>`: the copy-mode mapping or the
  minor-mode memfd.
- A call that a page fault of the guest can wait for is logged as a warning once it has
  taken a second, and again each time it has taken twice as long (`src/uffd/stall.rs`): a
  read of the memory file, a copy into the guest, and the handler's wait for the copies in
  flight. A walk of the memory file's holes that takes so long is logged the same way, as
  information. Each call is marked where it is made, because its thread is inside the kernel
  and logs nothing. The server's thread `fcvm-stalls` looks at the marks.
- The serve runs until SIGTERM, or SIGINT when none of its clones is running (with
  clones running, a second SIGINT within 3 s), or until the server task fails.
  Shutdown stops this serve's clones first (SIGTERM, then SIGKILL after a timeout)
  and then cancels the server. The server stops accepting and keeps serving any
  still-connected clone until its Firecracker exit is seen through its pidfd.

**Memory efficiency:**
- UFFD path, copy mode: every page a clone faults, and with prefetch on (the
  default) every page of the replayed recorded set, is a private copy in that
  clone. Minor mode: faulted and replayed clean pages map the one shared memfd,
  and only pages a clone writes become private to it.
- File-backend restores (`snapshot run --snapshot`): clones genuinely share
  clean pages via the page cache (MAP_PRIVATE) — measured 3x 1GiB clones
  ≈ 230MiB total PSS, with or without dirty tracking (#632). Hugepage and NV2
  snapshots never take this path: `snapshot run --snapshot` restores them through
  an implicit UFFD server (`direct_restore_memory`)

### Working-Set Replay (`--uffd-prefetch`, default on)

Demand paging is the UFFD path's latency tax. Commit 86a05b9a (not on main) reports,
from a 2026-08-08 Chromium run that is not committed, ~56,300 faults per clone and
316 ms more request latency than a file-backed restore of the same image. Its ~5.6 us
per fault equals 316 ms divided by 56,300. The same message gives a pairwise page-set
Jaccard median of 0.927 across 8 clones, 82.2% of the union faulted by all 8, and 8.6%
of faults on the page after the previous fault. The only committed fault record is
`bench/chromium/results/faultbench-0813-073507-690998`. It used 2 GiB guests with
prefetch at its unrecorded default, and its trace holds demand faults only, so replayed
pages are absent from it. It gives a mean pairwise Jaccard of 0.69 in copy mode and
0.65 in minor mode (lowest pair 0.54), and 49% and 42% of the union faulted by every
restore. It also shows 1.9 to 5.0% of faults on the next page, and 45 to 59% of faults
per request in runs of 4 or more consecutive pages. Clones fault an overlapping set of
pages in a different order each time, so the server records the SET and replays it. On
the synthetic page, replay cut the request median from 762.6 to 477.9 ms on one golden
(`results/reqbench-134b408e1a3d42feb866bb4c5fed774c` off,
`results/reqbench-9c23e9d7da424351a390b5c1ddfd8e1d` on; commit e78350c5 names which run
had prefetch on). Fault-around (below) covers neighbouring pages and is measured
separately.

- **Record**: every demand fault within the clone's recording window marks its snapshot
  file offset in a 4 KiB-granular bitmap (32 KiB per GiB of guest RAM). A fault that is
  on a page the clone's balloon gave back when it is first read is the exception: it is
  answered with zeros and not recorded. A fault on a hole in the memory file (copy mode)
  is answered with zeros and recorded like any other. The window starts
  at the clone's UFFD handshake and defaults to 300 s (`--uffd-prefetch-record-window` /
  `FCVM_UFFD_PREFETCH_RECORD_WINDOW`; 0 records nothing; issue #858). Later faults are
  served but not recorded. Only a few clones record (#955; before, every clone's window was
  unioned in, so the set grew with every clone of a snapshot): at most
  `RECORDING_CLONES` (4) clones of a server record at once, and each of the 11 first-touch
  tiers freezes once four recordings have covered it. A recording covers a bounded tier when
  its fault service ran with the window open through that tier's upper bound (elapsed
  fault-service time, not workload success), and covers every tier when its window closed.
  An empty recording on an empty store does not count; once the store holds pages to replay,
  a covering recording with zero misses still counts so a complete set freezes at four. The
  sidecar carries per-tier counts (format version 4: a v3 sidecar is dropped with a warning
  and re-recorded on upgrade, and a v3 archive imports without a set under the existing
  version warning; an older serve sharing the snapshot rewrites v3 over it, which loses the
  hint and corrupts nothing). Under the sidecar flock, each publication checks the freshly
  read disk copy for frozen tiers, drops granules and stamp moves into any tier already
  frozen on disk, replaces its local copy of frozen tiers with the disk's, and adds its
  unpublished per-tier counts capped at four, so servers recording at once sum their counts
  and a wave passing four together is kept whole per tier. A serve stops admitting recorders
  once all 11 tiers are frozen. A publication the busy sidecar skipped is retried on the
  fault handler's 10 s progress tick, when the clone exits, and once more at shutdown, after
  the stopping server's writer has drained. The server logs `froze the recorded working set`
  once when every tier freezes; to re-record, stop the serve, delete the sidecar and start
  it again. A recording clone's
  bitmap is unioned into the serve process's in-memory set when its window closes, while the
  clone keeps running, or when it exits first, and scheduled onto one bounded, coalescing
  background writer. The writer publishes `<memory.bin>.working-set` (or `@NAME`, below) beside the snapshot under
  an `flock` + atomic rename, and only writes when the union or the count changed. Persistence is a performance hint: sidecar lock contention skips that
  publication attempt without delaying clone teardown or admission slots; the in-memory union
  remains available for the next request. A stopping server waits up to 10 s for publications
  already scheduled, after its last clone has gone: without the wait a serve stopped right
  after its clone exited published nothing, and four restores of a 128 GiB guest in a row
  replayed no set. `podman prepare` records a set for a snapshot that has none: it restores
  the snapshot once with `snapshot run --exec true` through a memory server and tears the
  clone down (`--no-record-working-set` skips it), so the first restore after a prepare
  replays a set (#955). Publication also takes the
  snapshot generation lock shared from the final image-identity check through the atomic
  rename. Snapshot replacement takes that lock exclusively, so it either finishes before the
  check (the old clone declines to publish) or waits until an active publication completes; it
  cannot land in between.
- **One set per workload (`--working-set-key NAME`)**: the server cannot tell what a clone will
  do or how long it will live, so without a key every serve of a snapshot shares one set, and a
  workload whose clones are held for minutes adds pages that every short clone then replays.
  Measured on a 256 MiB guest: a set of 8,883 pages grew to 17,249 (recordings 4, frozen) after
  1,000 long-held clones, 7,082 of the added pages first touched after 2 s (clusters at 2.8 to
  2.9 s and about 91.8 s), and the 1 s clones replaying it at 500 starts/s went into direct
  reclaim (329 healthy/s, an OOM kill, 0.50 CPU-s per start against 0.17).
  `snapshot serve --working-set-key NAME` (`FCVM_UFFD_WORKING_SET_KEY`, also the only way to
  key the implicit server inside `snapshot run`) records and replays `memory.bin.working-set@NAME`
  with its own `.lock`, under the same image key, generation lock, flock protocol, freeze count,
  byte cap and warm-up as the unkeyed set. NAME is `[a-z0-9][a-z0-9-]{0,62}`; anything else
  refuses the serve (or fails the restore at setup). A new key starts empty and is not seeded
  from the unkeyed set: its first clones demand-fault and record. Without a key the files and
  behaviour are what they were, including the growth above. Keyed sets are host-local: `snapshot
  export` leaves them behind like lock files, and `--inherit-working-set`, import, `podman
  prepare`'s recording and `snapshot create`'s probe use the unkeyed set only. The serve's
  working-set log lines carry `working_set_key` (`(none)` when unkeyed). Per-tier freezing
  applies inside each key, so a short-lived workload freezes the early tiers its clones cover
  instead of growing its own sidecar indefinitely.
- **First-touch order**: each recorded granule also keeps when it was first touched, in tenths
  of a second after its clone's handshake (`FirstTouch`, 2 bytes per granule; the sidecar is
  format version 2, and a version 1 file is dropped and re-recorded). Merging keeps the earlier
  time, so the set converges on when the guest first needs each page, and a merge that only
  makes a time earlier is published like one that adds granules. Replay and the warm-up walk the
  set in 11 tiers (the first half second, then doubling: 1 s, 2 s, 4 s and so on, the last also
  holding granules with no known time), ascending offset within a tier (`OrderedRuns`), so the
  pages the restore path and the first requests touch are mapped first rather than wherever
  their offset falls in a replay of tens of GiB.
- **Replay**: at handshake the recorded set is coalesced into runs, mapped into that clone's
  regions, aligned to its page size, and populated in 2 MiB `UFFDIO_COPY`/`UFFDIO_CONTINUE`
  chunks. Replay starts during the snapshot load, when Firecracker hands the server its
  userfaultfd (fcvm loads with `resume_vm: false`), but nothing waits for it: fcvm patches
  the root drive and resumes the guest as soon as the load returns, and replay continues
  while the guest runs. The handler drains pending demand faults before every populate
  call it makes itself, so a demand fault waits behind at most one of the handler's calls.
  Replay yields to the runtime once per batch (one 2 MiB chunk, or 32 populate calls when the
  runs are small), because a yield after every small copy cost more than the copy. In copy
  mode the copies of plain runs go to the server's replay pool (`--uffd-replay-threads`,
  `FCVM_UFFD_REPLAY_THREADS`; `snapshot serve` defaults to the host's core count up to 64, a
  restore's implicit server to 8 or the core count if lower): a large guest's
  set is millions of runs a few pages long (one 128 GiB guest: 2.36 M pages in 1.00 M runs,
  and merging runs across gaps of up to 4 pages would have cost 39 percent more pages), so
  replay is bound by `UFFDIO_COPY` calls, about 15 us each, and one thread took 15.3 s for
  that set while the guest demand-faulted 479,129 pages replay had not reached. The handler
  still plans the segments, steps over given-back pages and holes, copies zeros itself, and
  keeps serving demand faults, also while it waits for room in the workers' queue and for
  their last outcomes; the workers' copies run beside the handler's fault service, never ahead
  of it in the queue. A job is a batch of up to 64 runs, or one 2 MiB chunk of bytes, through
  a bounded queue: one queue slot, one wake of the handler and one outcome per batch, not per
  run. The pool is started once, when the server's first clone replays, and every clone
  copies on it through a lane of its own: the lane holds the clone's queue (the pool's
  threads times 4 jobs), a duplicate of its userfaultfd and its gate, and the pool's threads
  take jobs from the lanes round-robin, so a clone that queues one job waits behind one job
  of each other clone, not behind their whole sets. Starting eight threads per clone cost the
  serve 1035 ms of lock wait per clone (`mmap_lock` for the threads' stacks, `tasklist_lock`
  for their creation and exit) with 512 clones restoring at once. A clone whose replay ends,
  finished or not, takes its lane out of the pool with its queued jobs, and a thread inside
  one of its jobs stops at its next copy; a thread that finds a clone's VMM gone reports it on
  that clone's lane and keeps serving, and a job that panics is reported refused. A copy the
  kernel refuses
  while a REMOVE is queued and unread is retried a millisecond apart until it lands or the
  generation moves; if the retries do not clear the refusal within 2 s, the rest of the job
  falls back to demand paging. A clone on 2 MiB hugetlb pages copies one page per piece,
  since `UFFDIO_COPY` takes nothing smaller than the registered page. A balloon REMOVE the handler
  reads lets the kernel zap the range and accept copies into it again, so a run planned
  before it must not be copied after it: every job carries the generation it was planned
  under, the handler moves the generation when it records a REMOVE, a worker checks it before
  each copy, and a stale job goes back to the handler, which plans it again against the
  given-back pages, as it does with a job it still held when the generation moved. The check
  and the copy are kept apart from the read by a futex-backed gate (`ReplayGate`): the handler holds
  it across each event read and waits for the copies in flight first, a worker holds it from
  its check through one copy (at most 64 KiB on 4 KiB pages, one page on 2 MiB hugetlb
  pages), and a worker that finds the handler reading parks until the read ends. The uncontended
  fast path is one atomic CAS with zero syscalls; contended callers park on separate reader and
  copier bitsets (`FUTEX_WAIT_BITSET` / `FUTEX_WAKE_BITSET`, private) instead of spinning across
  blocking `UFFDIO_COPY` / `read_events` syscalls or preemptions (spinning burned 25 to 28 CPU-ms
  per start at 700 to 775 starts/s on 192 cores). The handler takes the gate only when the queue is
  readable (one `poll` before each chunk it plans). The runs of a planned range come out of a
  cursor (`PlainRuns`) one at a time, so a dense 128 GiB set, 2 M runs of 64 KiB, costs the
  fault server no list. A
  pool that cannot start means the handler copies alone, as it does in minor mode, and the
  next clone tries to start it again. The runs of a job that a REMOVE read while the workers are finished turned
  stale are left to demand paging, as a refused copy's are. The replay line carries `replay_threads`, `worker_jobs`,
  `worker_runs`, `worker_populated_mib` and `worker_jobs_replanned`. Every recorded run is
  planned. The plan is an iterator over the recorded bitmap, so planning costs no memory, its
  work is bounded by the image size, and no cap drops part of a large guest's set when it
  fragments into millions of runs. A recorded page the clone's balloon has given back
  by the time replay reaches it is stepped over. In copy mode a recorded page that is a
  hole in the memory file is filled with zeros without reading the file. A hole the
  snapshot generation's write set names (`storage::write_set`: the pages a clone writes
  soon after restore) gets a private copy of zeros. `snapshot create` records both sets
  for a cold snapshot with one probe clone, restored through a copy-mode server that
  records the working set and tracks the clone's writes with userfaultfd write-protection
  (`uffd::WriteTracker`); write-protection is registered for that probe only. Any
  other recorded hole is mapped to the kernel's shared zero page with one
  `UFFDIO_ZEROPAGE`, as a read fault on a hole is, so a replaying clone holds no memory
  for zeros it only reads. A write to the zero page is a copy-on-write fault, and on arm64
  its MMU-notifier invalidate unmaps the page from stage 2 and flushes the VM's TLB, in the
  vCPU or in the VMM thread whose block read lands there. Replaying one recorded set of a
  256 MiB guest at 2000 clones, 512 at once, on a c9gd.metal-48xl with main's host kernel,
  in two rounds, with the zero page for every hole: 717 and 756 clones a second, 0.202 and
  0.180 CPU-s a start. With the write set's holes private: 886 and 908 a second, 0.157 and
  0.144 CPU-s, and 9,550 and 9,292 private pages a clone against 9,554 and 9,311; the set
  named 208 of the 231 and 122 of the 135 holes a clone wrote. A generation with no write
  set (one from before the create's probe, or one whose create recorded none) gives every
  recorded hole the zero page. An NV2 clone, and hugetlb memory, get private copies of zeros
  for every hole.
  `hole_zero_filled_pages` on the replay line counts the recorded holes filled with zeros
  either way (also in `prefetched_pages`), `hole_written_private_pages` those of them the
  write set named, given private zeros, `hole_map_at_start` says
  whether the hole map was published when replay started (before it is, a recorded hole
  is replayed from the file), and the faults on holes are `hole_zero_filled` on the `VM
  exited` line, `holes_before_hand_over` those of them answered while the long holes were still
  being given to the kernel. In minor mode on shmem the backing memfd
  leaves the snapshot's all-zero pages unwritten (a hugetlb backing is written in full), and
  each stays a hole until a clone touches it, which fills it in the memfd with no fault
  reaching the server. `UFFDIO_CONTINUE` refuses a hole, and a refusal would give up the rest
  of the run, so for a recorded run of those pages replay asks the memfd (`mincore`) which are
  filled now, maps them, and steps over the rest. A later clone's MINOR fault on a filled hole
  is recorded like any other fault.
- **Page cache warm-up (copy mode)**: replay and demand faults both read the image through the
  serve's mapping, so with a cold page cache every source page is a synchronous major fault in
  the serve, ahead of the guest. One detached thread (`fcvm-ws-warm`, `src/uffd/warmup.rs`)
  calls `posix_fadvise(POSIX_FADV_WILLNEED)` on the recorded runs in ascending file offset,
  which is the order replay plans them in. A warm-up starts when the serve starts, and again
  when a clone is admitted while none is running, because the kernel evicts the image as
  clones grow under a long-lived serve. Measured on a 128 GiB guest (41.4 GiB recorded in
  3.39M runs, memory file evicted before every run): replay took 94.5 s and 87.7 s on main,
  32.3 s and 32.9 s with the warm-up when the clone connected as soon as the serve was ready,
  and 22.3 s when it connected after the warm-up had logged. Demand faults during replay fell
  from 992,535 to 562,321. The warm-up at serve start issued 3.49M requests in 18.4 s, and
  the one at clone admission, over an already cached set, took 0.8 s. A request for a page
  that is still cached measured 0.1 to 0.7 us, so walking a cached set of 3M runs costs that
  one thread between 0.3 and two seconds. Runs are never merged across a gap, so the warm-up
  requests exactly the recorded runs. What the kernel reads for a request is up to the
  filesystem: on btrfs with `compress-force=zstd`, a request for one 4 KiB page inside a
  compressed extent left 27 pages resident, the 128 KiB extent it sits in, and exactly 1 with
  incompressible data. A read fault on that page, with read-around off, left the same 27 and
  1, so replay's own reads bring in the same extents. A run longer than 128 KiB takes several
  calls, because the kernel truncates one readahead request to `max(io_pages, ra_pages)` and
  still returns 0: one call over a 64 MiB range left 1,024 of its 16,384 pages resident on
  btrfs with a 4 MiB window, and the same range in 128 KiB calls left all of them. A request
  returns when its read is queued, not when it completes, so whether a clone that connects
  during a warm-up finds its pages cached is a race, not a guarantee. Nothing waits for the
  thread: the ready record, clone admission, fault service and shutdown do not depend on it,
  and a refused request is counted with only the first logged. Cancelling the serve sets a
  flag the thread reads before every request, so at most one further request starts after
  the stop returns. Every warm-up logs one line: `asked the kernel to read the recorded
  working set into the page cache` with `trigger`, `runs`, `pages`, `failures` and
  `elapsed_ms`, or, for a fresh snapshot, that no working set is recorded yet. Minor mode
  reads the whole image into its memfd at startup, so it has nothing to warm, and
  `--uffd-prefetch off` starts no warm-up. Once its requests pass the free memory it started
  with (less a sixteenth of the host), the warm-up issues each one only within 1 GiB of the
  furthest point a running replay has reached, which replay reports after every chunk it
  copies, and waits while no replay runs (#1066). Without that, a warm-up far ahead of replay read pages the kernel evicted again
  before replay copied them: under a 200 MiB/s disk with 30 GiB of other active file pages
  and 3 GiB free, replay of an 18 GiB set read 29.6 to 32.3 GiB and took 150.5 to 164.0 s,
  against 18.0 GiB and 91.1 to 91.3 s paced. It also keeps at most 8 MiB of readahead
  outstanding (`IN_FLIGHT_BYTES`), so on a cold cache a running clone's major fault waits
  behind at most that much (#986, #1069). Known limits, with numbers, are in the module doc:
  a minor-mode server starting on the same image drops what it loaded.
- **Idle snapshots leave the page cache when a server starts** (`src/uffd/release.rs`, #1066):
  a server that starts asks the kernel to drop the memory file of every other snapshot that
  nothing is reading (`posix_fadvise(POSIX_FADV_DONTNEED)`, on a detached thread).
  Without it, a restore that follows restores of another snapshot reads its recorded set
  several times over: the kernel keeps the other snapshot's recently used pages and evicts
  the ones the new restore has just read. Measured on a 236 GB host with two snapshots of a
  128 GiB guest and recorded sets of 40 to 42 GiB: 180 s to guest ACK, 7m20s to healthy and
  465 GiB read with the other snapshot's file cached, against 65 s, 2m02s and 112 GiB with
  it dropped first. The reverse switch took 58 s, 4m20s and 254 GiB against 59 s, 1m51s and
  87 GiB. A dropped memory file costs its own next restore about 40 s to guest ACK (60 s
  cold against 24 s warm). In use is a shared `flock` on the memory file, held by a memory
  server from before it maps the file until it is dropped. A pass takes the lock
  exclusively, without waiting, around each drop, so two servers that start together cannot
  drop each other's file, and the lock goes when its holder dies. fcvm's state is not asked:
  a server writes its state after it has started reading, and a running VM also names the
  snapshots it was created from. A `snapshot run --snapshot` restore through Firecracker's
  File backend starts no server and releases nothing; its VM manager holds the mark, on a
  descriptor it owns, for as long as that VMM process runs (`VmManager::mark_memory_in_use`),
  so it ends when the VMM exits, is killed, or is replaced by a relaunch after a guest reboot,
  and a rejected load that the cache path follows with a delete and a cold boot keeps neither
  the mark nor the file open. A memory server keeps the descriptor it marked for its whole
  life, so its mark depends on no duplicate. A create works in `<tag>.creating` (the next
  generation, and after the exchange the one it replaces; an earlier fcvm moved that to `<tag>.old`) while it holds `<tag>.lock` exclusively,
  and a tag may itself end in `.creating` or `.old`, so a pass tells them apart by the lock,
  not the name: it holds `<tag>.lock` shared, without waiting, while it works on such a
  directory, and leaves the directory alone when a create holds it.
- **Invalidation**: keyed by the exact `config.json` digest plus the memory image's
  (`len`, nanosecond `mtime`) identity, not a memory-image content hash — SHA-256 of a 2 GiB
  image measures 1.4 s at 1.5 GB/s here, which costs more than the mis-prefetch it would
  prevent. The config digest makes atomically installed generations distinct even under
  timestamp granularity. The inode and device are not in the key, so a store restored from a
  tar archive (`--format=posix`, which keeps nanosecond mtimes) keeps its sets. Safe because a working set only says WHICH offsets to copy; the BYTES always come
  from the file being served, so a stale set wastes a copy and can never corrupt a guest.
- **Inheritance (`snapshot create --inherit-working-set`)**: a new snapshot starts with no set,
  so its first restore faults in on demand every page the guest touches, and a recording pass
  has to run before restores are fast. With the flag, a Firecracker memory snapshot whose VM
  has a parent (the snapshot it was restored from or last snapshotted to) gets the parent's
  recorded set as its own sidecar. A snapshot of a restored clone is the parent's image with
  the clone's writes merged at the same offsets, so the parent's offsets name the same guest
  pages. The parent's set is read while the create still pins the parent's generation, and
  written into the new snapshot's sidecar before the create gives back that snapshot's
  generation lock, so a serve waiting on the lock loads the set when it starts. The write
  takes only the sidecar's own lock, because the create already holds the generation lock
  exclusively. A parent that is the target itself, a different image length, or any read or
  write failure logs a warning and leaves the snapshot without a set. The inherited
  set is a hint like any other, and it carries the parent's count of complete recordings
  (#955): a set the parent froze is replayed as it is, so a snapshot whose workload differs
  from its parent's keeps the parent's set until its sidecar is deleted, and a set with fewer
  than four takes recordings on top. Inheriting skips the recording pass; when the parent's
  set holds more than the child's workload touches, every clone pays for it in memory
  (#955), and deleting the sidecar makes the next serve record the snapshot's own set.
- **Import (`snapshot import`)**: an import writes a `config.json` with a new generation id and
  a memory image with a new mtime, so the archived sidecar's key is the key of nothing on the
  importing host. When the import reaches the sidecar's entry it compares the staged memory
  image's length with the manifest's, and holds the sidecar's bytes in memory only if they
  agree and the sidecar is no longer than a set of that length can be. Once the archive's
  trailer has verified, it decodes the held bytes under the exporting host's key, built from
  the digest of the archived `config.json` and the manifest's
  `memory {len, mtime_sec, mtime_nsec}` (`ImageKey::from_parts`). A set that decodes is
  written into the staging directory under the key of the staged config and memory image
  (`WorkingSetStore::seed_staged_generation`), after the config is written and before the
  directory is synced and renamed, so it needs no sidecar lock and a serve never sees the
  snapshot without it. The first clone restored through a memory server then replays it. A
  sidecar the import cannot use leaves the snapshot without a set and one warning with the
  reason, and the import still succeeds; DESIGN.md (`fcvm snapshot import`) lists the
  reasons. An archive with no sidecar is logged at info level.
- **Isolation**: replay touches pages the guest never asked for, so it must stay private.
  `UFFDIO_COPY` writes into the clone's own anonymous memory, and `UFFDIO_CONTINUE` installs a
  read-only PTE that copies on write. Proven by `prefetched_pages_are_private_to_each_clone`
  (mechanism level, milliseconds) and `test_snapshot_clone_working_set_replay` (two clones,
  cross-write invisibility, `memory.bin` byte-identical).
- **Measuring it**: the memory server logs `replayed recorded working set` with
  `prefetched_pages`, and `VM exited` with `fault_count`. Compare a recording clone against a
  replaying one; `--uffd-prefetch off` (or `FCVM_UFFD_PREFETCH=off`) gives an inert baseline
  arm — no recording, no replay, no files. In minor mode the replay line's
  `filled_holes_mapped` counts the pages replay mapped at holes earlier clones filled. On a
  host whose `transparent_hugepage/shmem_enabled` is not `never`, one touch of a hole fills up
  to 2 MiB of the memfd, so a recording clone's later touches there are faults it records and
  the count is above zero from the second clone on.
- **Replay trades memory for latency.** A replaying clone materialises the recorded set at
  restore instead of faulting it in as it runs. The set is a union over the recording
  windows of a generation's first few clones (above). With the guest's 120 s boot burst gone
  (#2052), clones of one workload record the same pages, so there the bound changes nothing;
  it bounds the set's growth where the clones' windows differ, and there it holds the set.
  In copy mode every replayed page is a private copy, so a clone also holds pages it would
  never have touched, including a clone that is created and destroyed at once (#955, #956).
  Turn replay off for workloads that spawn many clones which never run, or
  bound what each clone replays with `--uffd-prefetch-max-mib` (`FCVM_UFFD_PREFETCH_MAX_MIB`
  for the implicit server): replay stops planning once it has passed that much of the set,
  and the rest faults on demand (#955). Unbounded by default.

**End of clone (`PeerVmm`)**: a userfaultfd reports nothing when the process that created it
dies — measured on this kernel, `poll` returns 0/revents=0 forever and `read` returns EAGAIN —
because the server still holds its own reference. The server therefore obtains the connecting
Firecracker's pidfd atomically from the accepted socket with `SO_PEERPIDFD`, before handshake
or admission, and selects that exact handle alongside UFFD readiness. PIDs are never
re-resolved, so process reuse cannot redirect observation or the fail-closed SIGKILL. The pidfd
edge ends a normal handler and schedules the working-set union for best-effort background
publication. Handshake and page-fault service failures follow the existing fail-closed path and
terminate the pinned VMM rather than leaving its guest wedged on an unserved fault; hint load,
speculative-population, and persistence failures degrade to ordinary demand paging because they
do not stop fault service.

### Fault-Around (`--uffd-fault-around <BYTES>`, default off, experimental)

Replay covers the pages every clone touches. It cannot cover a clone that does fresh work right
after restore, because the memory that work allocates lands on different pages in every clone.
Measured on a 128 GiB guest before this option existed: the first real page render in a fresh
clone took 541 s while the clone demand-faulted 3.3 million pages (12.4 GiB), one userfaultfd
round trip each. The same render took 305 s in a clone whose recorded set already held those
pages (110 MiB faulted).

Fault-around trades memory for those round trips. The one measurement so far is mixed, which
is why the option is experimental. One snapshot of a 128 GiB guest, 64 KiB granules, a host
whose page cache cannot hold the memory file, and a fresh clone restored through a recording
of 4.07 million pages that covers the path to healthy and nothing else:

| | off | `--uffd-fault-around 65536` |
|---|---|---|
| restore to healthy | 2m23s | 4m07s |
| first real page, last byte | 518.4 s | 336.2 s |
| pages installed beyond the demanded ones | none | 17,545,557, 14.5 per fault |
| clone private memory during the first page | 14.5 to 27.0 GiB (earlier run) | 52.2 to 75.8 GiB |

The first page got 35 percent shorter, and the restore itself got slower and much larger.
Almost every granule held one demanded page. A locality projection made earlier, from a clone
that had run for a long time, put the cost at 2.1 times the memory for 7.6 times fewer faults
at 64 KiB. Touched pages are dense in such a clone and sparse right after a restore, so that
projection does not describe this period. The extra copies also sit in the fault loop while
the guest is recovering. On this workload a recorded set that already covered the first page
did better on both time and memory (304.7 s). Not measured: granules under 64 KiB,
fault-around held back until replay has finished, and a host whose page cache holds the
memory file.

One run with 2 MiB granules on the same host cost the restore more: 114.5 s to guest ACK and
4m44s to healthy, against 27.6 s and 2m23s with the option off. The cost to the restore grows
with the granule.

- **What it does**: copy mode only. On a demand fault the server copies the faulting page and
  wakes its vCPU exactly as it does without the option, so that fault's latency is unchanged.
  It then populates the rest of the granule that holds the page: the pages after it first,
  then the pages before it. The granule is `BYTES` aligned in snapshot file offsets and
  clipped to the memory region that took the fault. Pages that are already present are
  stepped over, and so are pages the clone's balloon gave back.
- **The trade is density**: every fault privately materialises the rest of its granule, bar
  pages the balloon gave back, whether or not the guest touches it. At 64 KiB that measured 14.5 extra pages per fault
  right after a restore. Idle clones are unaffected, because a clone that does not fault
  populates nothing.
- **When to use it**: as an experiment, on large guests whose clones do real work right after
  restore, where the time goes to round trips for pages no earlier clone touched and the
  memory is available. A recorded working set that covers the work is the better fix when
  one can exist. Leave it off for hosts packed for density.
- **Values**: 0 (off), or a power of two above the host page size through 2097152 (2 MiB).
  One host page is refused: it is the page a demand fault already serves, so the option
  would be on and do nothing. Anything else is a usage error, and so is a non-zero value
  with `--uffd-mode minor`, where it is not implemented: minor faults are resolved with
  `UFFDIO_CONTINUE` onto shared pages and have no populate step to extend. A hugepage
  clone's own page is already 2 MiB, so the option does nothing for it and the server logs
  that. `FCVM_UFFD_FAULT_AROUND` carries the same value to the implicit server inside
  `snapshot run`.
- **It is speculation, under replay's rule**: it goes through the chunk population replay
  uses (`prefetch::populate_chunk_counted`), and a refused copy, which includes the
  zero-progress `EAGAIN` while `mmap_changing` is raised, abandons that granule to demand
  paging. It never fails a clone. A vCPU that faults inside the granule meanwhile is woken by
  the populate itself, because `UFFDIO_COPY` wakes every sleeper in the range it installs.
  It stands down in four cases. While working-set replay runs it populates nothing: the
  recorded set is the better prediction, and with the memory file evicted, 64 KiB granules
  kept a 128 GiB guest's replay from finishing within 150 s, against 11.3 s without the
  option (#978). While any fault is parked it serves demanded pages only: a
  parked fault is retried between batches and fails the clone if it is still refused 2 s
  after it was parked or after the last REMOVE event read, so nothing optional may lengthen a
  batch. After a demand copy that found its page
  already present it populates nothing, because another populator owns that range. After a
  fault on a page the clone's balloon gave back, which is answered with zeros, it
  populates nothing either. A fault on a hole in the memory file is answered with zeros
  and gets fault-around like any other. A page of the granule that the balloon gave back,
  or that is a hole, is stepped over, and so is one whose source page is not in the host
  page cache (`mincore`), so fault-around never waits on the disk inside the handler.
- **Limitation: recording under the option is thin, and replay does not make up for it**:
  only the demanded page is recorded, and a page that fault-around installed is never
  recorded, because the guest never faults on it. So with the option on the recorded working
  set holds about one demanded page per granule: clone 1 faults on A and records A,
  clone 2 replays A alone, faults on B and records B, and so on, until four complete
  recordings freeze the set. Replay restores the
  recorded pages and nothing more, so it never restores what fault-around would have
  installed. That is a reason to record with the option off: a set recorded that way holds
  every page the guest faulted on, not one per granule.
- **Why replay does not expand recorded runs to their granules**: it would hide the
  limitation above, at a cost the measurement argues against. Right after a restore the
  demanded pages are sparse: at 64 KiB, 14.5 of the 16 pages of a granule were installed
  beyond demand. Expanding every recorded run would multiply the replayed memory by up to
  the granule factor, in a restore the option already slows. Not expanding costs one extra
  fault per missing page in every clone.
  `replay_populates_only_the_recorded_pages_with_fault_around_on` pins it.
- **What the option leaves behind**: the sidecar stays a record of demand, so it is still
  valid with the option off or with a smaller granule. It is thinner than a record made
  without the option, and each page missing from it costs one demand fault, once, after
  which it is recorded.
- **Measuring it**: at handler exit the serve logs `fault-around populated pages beyond the
  demanded ones` with `granules`, `extra_pages`, `extra_mib` and `refused_granules`, next to
  the existing `VM exited` line and its `fault_count`. Compare `fault_count` between an arm
  with the option and an arm without it, and read the memory cost from `extra_mib`.

### FUSE Parallelism (fuse-pipe)

**Kernel clone fd model (`FUSE_DEV_IOC_CLONE`):**

Each cloned fd is a complete request-response pipeline. A request dequeued from clone_fd_A is pinned to that fd — the response **must** be written back to clone_fd_A (`fuse_request_find()` searches only per-fd `fpq->processing`, not a global list).

| What | Serialized | Parallel |
|------|-----------|----------|
| Dequeue from `fiq->pending` | Yes — brief `fiq->lock` spinlock shared across ALL fds | N/A (one request dequeued at a time) |
| Copy request to userspace | No lock held | Yes — each fd copies independently |
| Process request | N/A | Yes — each thread processes its own request |
| Write response | Per-fd `fpq->lock` (no cross-fd contention) | Yes — each fd writes independently |
| FORGET/BATCH_FORGET | Fire-and-forget, no response written | Dequeued from shared `fiq->forget_list` |

Without clone fd, all threads share one fd and contend on both `fiq->lock` and the single `fpq->lock`.

**fuse-pipe layers:**

| Layer | Serialized | Parallel |
|-------|-----------|----------|
| Client reader threads (`mount.rs`) | Dequeue briefly serialized (kernel `fiq->lock`) | N threads with N cloned fds read/write independently |
| Multiplexer (socket) | Socket write serialized by channel | Request submission lock-free; responses routed by unique ID |
| Server socket reader (`pipelined.rs`) | Reads requests sequentially from socket | — |
| Server handler dispatch | — | Each request dispatched via `tokio::spawn` + `spawn_blocking`; concurrent on tokio blocking pool |

**Implication:** `FilesystemHandler` implementations (including `RemapFs`) must be thread-safe. Shared state requires atomic operations or lock-free data structures (e.g., `DashMap::entry()` for atomic check-and-insert).

### FUSE Passthrough Performance (fuse-pipe)

`make bench`; the numbers are in [PERFORMANCE.md](../../PERFORMANCE.md#parallel-io-throughput).
Parallel 4 KiB reads were fastest at 16 readers; fsynced writes gain almost nothing past 64, the default.
