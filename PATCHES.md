# What we patch in Linux and Firecracker

Each entry says what went wrong and what the patch does about it.

Pinned versions, as of 2026-12-26: Linux 7.3.8, and Firecracker's main branch of 2026-12-02
([`9b58cc993`](https://github.com/firecracker-microvm/firecracker/commit/9b58cc993)).

- The kernel patches are files under [`kernel/`](kernel). [kernel/README.md](kernel/README.md) says
  which kernel applies which one, and how each is tested.
- The Firecracker commits are on the branch
  [`fcvm/retired-9b58cc99`](https://github.com/ejc3/firecracker/commits/fcvm/retired-9b58cc99)
  of our fork. [rootfs-config.toml](rootfs-config.toml) pins the commit.

## Linux

An ordinary fcvm guest needs only two of these patches: the
[file attribute fix](#a-file-changed-on-the-host-was-read-cut-short) and the
[socket race](#podman-exec-sometimes-returned-nothing). The others are for the host, or for
special guest kernels (GPUs, btrfs, VMs of their own).

### One lock took 59% of the busy CPU

The kernel keeps lists of the memory pages each control group uses, so that it knows what to reclaim.
One lock guards the lists. Adding a page takes it, and so does removing the page when the VM exits. On a 192-core
host starting 850 VMs a second, that was about 18 million operations a second. The lock took 58.7%
of all busy CPU, and sustained throughput stopped near 725 starts a second.

The patch splits the lock and its lists 16 ways, by the page's address. Adding or removing a page
takes one of the 16. The rare operations that need the whole list take all 16, always in the same
order.

[Patch](kernel/patches-arm64-host/mm-shard-lruvec-lock-and-lists.patch), for the host.

### A lost wakeup froze restored VMs

A virtual CPU waiting for a spinlock checks the lock, then halts until the holder wakes it. KVM
records a wakeup that arrives between the check and the halt. If the host finished loading a page
for that CPU in the same window, KVM cleared the record. The CPU then halted, and if its interrupts
were off, nothing woke it. The rest of the guest soon waited on it.

A VM just restored from a snapshot is still loading its memory, so it runs into this more often. On
an overloaded host, 15 of 900 two-CPU VMs froze this way. The patch keeps the wakeup.

[Patch](kernel/patches-x86-host/0003-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch),
for x86 hosts.

### `podman exec` sometimes returned nothing

A command could run, exit 0 and show no output. Podman reads the output from a Unix socket. If the
other side sent its last message and closed at the wrong moment, the kernel reported the end of the
stream with that message still in the queue. In a test built to hit it, the race came up 14 times
in 100,000 tries. The patch looks at the queue once more before it reports the end.

[Patch](kernel/patches-default-7.3/0002-af_unix-read-a-seqpacket-message-queued-before-the-peer-closed.patch),
for every guest.

### A file changed on the host was read cut short

A guest caches the size of the files it shares with the host. When the host made a file longer, the
guest went on reading it at the old size. The patch trusts the cached size only while the guest has
the file open for writing.

[Patch](kernel/patches-default/0002-fuse-trust-server-attributes-without-writers.patch), for every
guest.

### Smaller fixes for shared files and drivers

- [Instant copies](kernel/patches-arm64/0001-fuse-add-remap_file_range-support.patch) (reflinks)
  through a shared folder.
- [`touch`](kernel/patches/0002-fuse-fix-utimensat-with-default-permissions.patch) works on a shared
  file you may write but do not own.
- [Separate NFSv4.0 identities](kernel/patches-arm64/0006-nfs-give-restored-clients-identities-of-their-own.vm.patch)
  for VMs restored from one snapshot. They used to share one, so when one VM closed a file, another
  VM's write to it failed.
- [A build option](kernel/patches-gpu-7.3/0002-mm-let-MMU_NOTIFIER-be-enabled-without-an-in-tree-user.patch)
  that NVIDIA's driver needs.

### VMs inside VMs, on Arm

Fixes:

- [Show the guest that it can host VMs](kernel/patches-arm64/mmfr4-override.vm.patch). Without this
  setting the guest reads the hardware's answer, not its host's, and the answer is no.
- [Use the right page tables after a restore](kernel/patches-arm64-host/nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch).
  If the snapshot was taken while an inner VM was running, that VM came back on its parent's tables
  and never recovered.
- [Pass a page-table fault on to the VM that has to handle it](kernel/patches-arm64/nv-treat-s1ptw-permission-faults-specially.patch).
  The same fault used to interrupt
  the guest again and again, about 950,000 times a second, without ever being resolved. This is a port of a patch by
  Oliver Upton.

Speed:

- [Drop only the mappings that changed](kernel/patches-arm64/nv2-targeted-shadow-s2-unmap.patch),
  where the host used to drop all of an inner VM's mappings. This is a port of a series by Wei-Lin
  Chang and Marc Zyngier that is in Linux 7.4-rc1.
- [Give a guest hypervisor the debug registers only when it has debugging on, on CPUs without FEAT_FGT](kernel/patches-arm64/nv-debug-ownership-needs-debug-enabled.vm.patch).
  Booting a VM four levels deep caused about 1.2 million register traps a second, 94% of all exits.
- Do less work on each exit from a guest:
  [skip the interrupt controller when nothing is pending](kernel/patches-arm64-host/vgic-v3-keep-hcr-on-quiet-exits.patch),
  [skip register copies that change nothing](kernel/patches-arm64-host/nv-guest-hypervisor-exits-without-calls.patch),
  and [keep small functions inline](kernel/patches-arm64-host/world-switch-helpers-inline.patch).

### Test kernel only

One patch [caches a slow search](kernel/patches-mountinfo/0003-fs-cache-dominating-id-per-peer-group.patch)
in `/proc/<pid>/mountinfo`. With 994 mounts, reading that file took 0.51 s in a service's mount
namespace and 0.0016 s outside it.

## Firecracker

### Starting from a snapshot

The first time a restored VM touches a page, it stops while the host finds that page and maps it. These commits remove most of the waiting and the copying:

- **Share memory between clones that use userfaultfd.** Firecracker already shares clean pages when
  each clone maps the snapshot file itself. With its userfaultfd backend, each clone gets a private
  copy of every page it touches. With our optional `UffdMinor` backend, the server holds one copy, every clone maps it (`UFFDIO_CONTINUE`), and only a write makes a private page
  ([`716291802`](https://github.com/ejc3/firecracker/commit/716291802)).
- **Load what an earlier restore used.** fcvm can record the pages an earlier restore touched. Before the
  next VM runs, Firecracker copies the ones that were written
  ([`28f0c87f2`](https://github.com/ejc3/firecracker/commit/28f0c87f2),
  [`42b8a2aa4`](https://github.com/ejc3/firecracker/commit/42b8a2aa4)) and, on x86, can map all
  of them ([`08c79cd41`](https://github.com/ejc3/firecracker/commit/08c79cd41)).
- **Start before the disk has arrived.** A VM can run while its disk file is still arriving over the
  network. A request waits only for the piece it needs
  ([`feb832c50`](https://github.com/ejc3/firecracker/commit/feb832c50)).
- **Leave a new VM's memory alone.** On a host with two NUMA nodes, NUMA balancing slowed each
  restore by unmapping and moving pages. It can now be held off for a set number of seconds
  ([`f1e4b8c26`](https://github.com/ejc3/firecracker/commit/f1e4b8c26)).

### Taking a snapshot

- **Skip empty memory.** Runs of zeros of 64 KiB or more are left as holes in the file
  ([`73737b210`](https://github.com/ejc3/firecracker/commit/73737b210),
  [`ef968f006`](https://github.com/ejc3/firecracker/commit/ef968f006)).
- **Read untouched pages from the old snapshot,** with up to 8 threads, instead of faulting each one
  into the paused VM ([`aba298cf8`](https://github.com/ejc3/firecracker/commit/aba298cf8)).
- **Save only the pages written since the restore,** without tracking every write
  ([`d05a6bfa4`](https://github.com/ejc3/firecracker/commit/d05a6bfa4)), or save just the CPU and
  device state and let fcvm read the memory itself
  ([`d84e2001f`](https://github.com/ejc3/firecracker/commit/d84e2001f)).

### Coming back exactly as it was

Each of these was a difference between the VM that was saved and the VM that came back.

- **The clock stops while a VM is paused** (Arm). It used to run on, so every timer that came due
  during the pause fired at once ([`8f426e301`](https://github.com/ejc3/firecracker/commit/8f426e301)).
- **A wakeup in flight is not lost** (x86). KVM does not say that one is pending, so every CPU that
  was not asleep gets a spare one after a restore. A snapshot taken at the wrong moment used to freeze a CPU in every
  VM restored from it ([`7dbd99d0b`](https://github.com/ejc3/firecracker/commit/7dbd99d0b)).
- **Interrupts keep their state** (Arm). Disabled ones came back enabled
  ([`4fbc6b230`](https://github.com/ejc3/firecracker/commit/4fbc6b230)), and one that a device had
  raised could vanish ([`55f87f1b4`](https://github.com/ejc3/firecracker/commit/55f87f1b4)).
- **Freed and swapped memory is saved correctly.** A snapshot of changes could keep the older
  snapshot's bytes for pages the guest had given back
  ([`e4b58d379`](https://github.com/ejc3/firecracker/commit/e4b58d379)) or the host had swapped out
  ([`d199127da`](https://github.com/ejc3/firecracker/commit/d199127da)).
- **Snapshots move between more machines** (x86): from a newer kernel to an older one
  ([`78e314e0b`](https://github.com/ejc3/firecracker/commit/78e314e0b)), and from AMD Zen 5 to Zen 4
  ([`48cc5076d`](https://github.com/ejc3/firecracker/commit/48cc5076d)).
- **Memory can be written before the pause.** A snapshot paused the VM while its memory was written.
  Firecracker can now copy it while the VM runs, and write only what changed since in the pause
  ([`dbccde3b3`](https://github.com/ejc3/firecracker/commit/dbccde3b3)).
- **A restored VM gets free memory in 2 MiB pages.** Its first write to each 4 KiB page of memory it
  never used read the snapshot's file and copied the page. Firecracker now maps those parts as fresh
  memory ([`4817a31cd`](https://github.com/ejc3/firecracker/commit/4817a31cd)). The snapshot's
  maker names them once, because a search by each of 100 restores at a time took 183 ms
  ([`bd54833e1`](https://github.com/ejc3/firecracker/commit/bd54833e1)).
- **A snapshot in another build's format is refused** before any of it is read
  ([`f397fb301`](https://github.com/ejc3/firecracker/commit/f397fb301)).

### Many VMs at once

- **A start asks the kernel for its random bytes.** Upstream takes them from aws-lc, which first
  collects entropy from the CPU's timing in every new process. That was 40 ms of CPU time and 38 of
  the 69 ms until a small restored VM answered
  ([`b1c806f11`](https://github.com/ejc3/firecracker/commit/b1c806f11)).
- **Exited VMs avoid a single-worker queue.** Since Linux 6.16, a process with threads gets its own futex
  table. If Firecracker exits soon after that table was replaced, the kernel tears the VM down on one
  worker thread, one VM at a time. At 200 starts a second on 96 CPUs, 13,242 exited VMs had not been
  torn down after 150 seconds. One `prctl`
  call at startup keeps Firecracker on the shared table, which avoids that path
  ([`6dbf78a2e`](https://github.com/ejc3/firecracker/commit/6dbf78a2e)).
- **Network devices are reused.** Attaching one takes a lock shared by the whole host. A VM can now
  be handed a device that is already attached
  ([`a5244c00c`](https://github.com/ejc3/firecracker/commit/a5244c00c)).
- **One system call filter for each process,** where every thread used to compile its own under a
  host-wide lock. This applies to non-musl and debug builds, where every thread has the
  same policy
  ([`ea4745365`](https://github.com/ejc3/firecracker/commit/ea4745365)).
- **16,384 vsock connections for each VM,** up from 1,023. fcvm carries a guest's outbound traffic
  over them ([`8df8bdac9`](https://github.com/ejc3/firecracker/commit/8df8bdac9),
  [`c6f8ea47c`](https://github.com/ejc3/firecracker/commit/c6f8ea47c)).

### Disks

- **Larger requests.** A 128 KiB read into scattered memory was 32 requests and is now one
  ([`1fb5dbb12`](https://github.com/ejc3/firecracker/commit/1fb5dbb12),
  [`38ffc45c8`](https://github.com/ejc3/firecracker/commit/38ffc45c8)).
- **Host read-ahead is left on.** We used to turn it off for drives on a local disk, and dropped
  that patch. With 20 clones per cell from four snapshots and a cold cache, on a 96-core arm64 host
  with local NVMe btrfs, the medians with the patch / without it were 1033/1041 ms (Python imports),
  5064/5052 ms (many small files) and 1128/1150 ms (one large file).

### VMs inside VMs

- **Arm:** a guest can run VMs of its own
  ([`5b06d6642`](https://github.com/ejc3/firecracker/commit/5b06d6642)), and a snapshot keeps the
  inner VM's interrupts ([`a671f93d4`](https://github.com/ejc3/firecracker/commit/a671f93d4)).
- **x86:** a snapshot keeps the state of the inner VMs. Without it, a restored guest could not run
  one ([`62de20a55`](https://github.com/ejc3/firecracker/commit/62de20a55)).

### GPUs

GPU VMs use another branch,
[`fcvm/gpu-phone-9b58cc99-level-info`](https://github.com/ejc3/firecracker/commits/fcvm/gpu-phone-9b58cc99-level-info).
It can attach a GPU while a snapshot loads, so the snapshot is taken without one
([`d566af6d3`](https://github.com/ejc3/firecracker/commit/d566af6d3)).

The branches also hold smaller fixes, tests and version markers that this page leaves out.
