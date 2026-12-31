# fcvm kernels

This directory holds the inputs of every kernel fcvm builds: the guest kernel config fragments
(`*.conf`), the build recipes of the published guest kernels (`*.build.toml`), the patch
directories (`patches*`), and the config fragments of the two host kernels (`host-*.conf`).
`rootfs-config.toml` (`[kernel_profiles.<profile>.<arch>]`) ties them together. Each guest
kernel is a pinned Linux release, Firecracker's microVM base config at a pinned commit, the
profile's fragment on top, and the profile's patches. `fcvm setup` downloads a published
profile's content-addressed release; `--build-kernels` builds the selected profile locally.

## Profiles

| Profile | Arches | Linux | Fragment | Patches | Published |
|---|---|---|---|---|---|
| `default` | arm64, amd64 | 7.3.8 | `default.conf`, `default-x86.conf` | `patches-default-7.3` | yes |
| `nested` (the guest runs KVM) | arm64, amd64 | 7.3.8 | `nested.conf`, `nested-x86.conf` | `patches-arm64`, `patches-x86` | yes |
| `btrfs` | arm64, amd64 | 7.3.8 | `btrfs.conf`, `btrfs-x86.conf` | `patches-7.3` | yes |
| `gpu` | arm64, amd64 | 7.3.8 | `gpu.conf`, `gpu-x86.conf` | `patches-gpu-7.3` | no: `make setup-gpu` |
| `phone` (gpu plus KVM) | amd64 | 7.3.8 | `phone-x86.conf` | `patches-phone-7.3` | no: `make setup-phone` |
| `mountinfo-base`, `mountinfo-fix` (an A/B pair) | amd64 | 6.16.1 | `mountinfo.conf` | `patches-mountinfo-base`, `patches-mountinfo` | no: `./target/release/fcvm setup --kernel-profile mountinfo-base --build-kernels` (and the same with `mountinfo-fix`) |
| `nested.<arch>.host_kernel` (the host) | arm64, amd64 | 7.3.8 | `host-arm64.conf`, `host-x86.conf` | `patches-arm64-host`, `patches-x86-host` | no: `make install-host-kernel` |

## What every guest config must enable

Snapshot correctness depends on these options. `every_guest_kernel_fragment_supports_snapshot_socket_cleanup`
(`tests/test_default_kernel_release.rs`) asserts each of them in every guest `kernel/*.conf`:

- `CONFIG_INET_DIAG=y` and `CONFIG_INET_DIAG_DESTROY=y`, to enumerate sockets by kernel cookie
  and retire exactly that set with `SOCK_DESTROY`;
- `CONFIG_PACKET=y`, for the gateway ARP probe and the IPv6 announcement a restored clone sends;
- the directional NEW-flow REJECT gate that holds the boundary shut while cookies are captured
  and retired: `CONFIG_NETFILTER_XTABLES=y`, `CONFIG_NF_TABLES=y`, `CONFIG_NFT_COMPAT=y`,
  `CONFIG_NF_CONNTRACK=y`, `CONFIG_NETFILTER_XT_MATCH_CONNTRACK=y`, and both address families
  (`CONFIG_IP_NF_IPTABLES=y`, `CONFIG_IP_NF_TARGET_REJECT=y`, `CONFIG_IP6_NF_IPTABLES=y`,
  `CONFIG_IP6_NF_TARGET_REJECT=y`). The guest runs iptables and ip6tables, so with a family
  missing the gate cannot install and snapshot creation fails closed.

The same test refuses a fragment that unsets `CONFIG_MEMBARRIER` or sets `CONFIG_NO_HZ_FULL=y`:
the receive barrier waits its grace period with `membarrier(MEMBARRIER_CMD_GLOBAL)`
(`membarrier_grace_period`, `fc-agent/src/snapshot_network.rs`). Every guest fragment also sets
`CONFIG_FUSE_FS=y` for host-backed volumes.

The capture runs at snapshot time, before memory is persisted: the guest holds the boundary
shut, enumerates its sockets, and retires them. The restore destroys the captured sockets again
before the clone is published, because the restored memory image still contains them.

## BTF

Every kernel fcvm builds sets `CONFIG_DEBUG_INFO_BTF=y`, so `/sys/kernel/btf/vmlinux` exists on
fcvm hosts and in fcvm guests and CO-RE eBPF programs load without extra files. pahole (package
`dwarves`) generates BTF from DWARF, so building a kernel needs it: both generated build scripts
stop before downloading anything when it is missing, and before compiling when the final `.config`
lacks the option, which Kconfig drops silently for a pahole older than it requires. DWARF does
not ship: the x86_64 guest `vmlinux` and the NVIDIA modules are stripped of it, the arm64 `Image`
and the host packages' modules never carry it, and the host build makes no `-dbg` package.

Cost, measured on 7.3.8 (arm64 / x86_64):

- The default guest image grows 4.6 MB / 6.2 MB, and a default guest reports 4.4 MiB / 4.5 MiB
  less MemTotal. Median boot time to the container differed by 30 ms or less over ten boots,
  inside the spread of either kernel.
- The host image package grows 15 MB / 14 MB, the installed modules 83 MB / 79 MB and the host
  initrd 6 MB / 5 MB.
- A host kernel build tree grows from 6.5 GB to 33 GB of DWARF before it is removed.

## Patches

[PATCHES.md](../PATCHES.md) says in plain words what each patch is for.

A patch file lives in one directory; every other directory that applies it holds a symlink.
A guest build applies every `*.patch` of its `patches_dir`, `*.vm.patch` included; a host
build skips `*.vm.patch` (`src/setup/kernel.rs`, the host build script). A table without
`patches_dir` applies `kernel/patches`, so every shipped table names its directory
(`patches_dir_or_default`, `src/setup/kernel.rs`). `every_kernel_patch_is_applied_by_some_kernel`
(`tests/test_kernel_patch_invariants.rs`) fails for a patch file that no kernel applies.
The patch tests named in this file, the C harness tests such as
`a_page_ready_completion_keeps_a_pending_pv_kick` among them, are in
`tests/test_kernel_patch_invariants.rs`; the config and release tests are in
`tests/test_default_kernel_release.rs`. Run them with:

```bash
make test-unit FILTER="-E 'binary(test_kernel_patch_invariants)'"
make test-unit FILTER="-E 'binary(test_default_kernel_release)'"
```

Create, edit and check a patch with `make kernel-patch-create`, `make kernel-patch-edit` and
`make kernel-patch-validate` (`PROFILE=nested` by default), which run `scripts/kernel-patch.sh`.
A host patch is edited with `scripts/kernel-patch.sh edit nested.host_kernel <patch>`. Drop a
backport once the pinned release contains it: the build then fails when the patch no longer
applies.

| Patch (where the file lives) | What it does | Applied by |
|---|---|---|
| `patches-arm64/0001-fuse-add-remap_file_range-support.patch` | FICLONE (reflink) through FUSE, which fuse-pipe volumes use. Its opcode is 0xfc54, in the fuser fork too: Linux 7.5 took 54, the number it had, for `FUSE_OPEN_ATOMIC` (#3246) | nested, btrfs, both hosts |
| `patches/0002-fuse-fix-utimensat-with-default-permissions.patch` | with the writeback cache, `utimensat(UTIME_NOW)` sends "set mtime to now", so a non-owner with write permission can touch a file | nested, btrfs, both hosts |
| `patches-default/0002-fuse-trust-server-attributes-without-writers.patch` | below | every guest profile but mountinfo |
| `patches-arm64/0006-nfs-give-restored-clients-identities-of-their-own.vm.patch` | below | nested |
| `patches-default-7.3/0002-af_unix-read-a-seqpacket-message-queued-before-the-peer-closed.patch` | a SEQPACKET receive that finds the queue empty and the socket shut down reads a message the peer queued after the look and before closing, where it returned the end of the stream with the message still queued; podman exec lost a command's output that way (#2447; `a_seqpacket_message_queued_before_the_peer_closes_is_read_before_the_end`) | every 7.3 guest profile (`.vm.patch` in the nested sets) |
| `patches-arm64/mmfr4-override.vm.patch` | the `arm64.nv2` boot parameter sets `ID_AA64MMFR4_EL1.NV_frac` to 1 (NV2_ONLY), so L1's KVM sees the NV2 support its host emulates and can run L2 (`the_nv2_boot_parameter_claims_nv2_only`) | nested arm64 |
| `patches-arm64/nv-debug-ownership-needs-debug-enabled.vm.patch` | on a CPU without FEAT_FGT, a guest hypervisor's trapped debug-register access hands it the debug registers only while it has debug enabled: its accesses trap whoever owns them, and the hand-over made every level above save and restore them on each world switch. Any other guest gets them at its first access, as upstream (#3250; `a_trapped_debug_access_hands_the_registers_over_unless_it_traps_anyway`) | nested arm64 |
| `patches-arm64/nv-treat-s1ptw-permission-faults-specially.patch` | port of a patch posted to kvmarm: a stage-1 walk permission fault goes to the guest hypervisor when its stage-2 forbids the walk, where L2 used to refault without end (#2476; `an_s1ptw_permission_fault_goes_to_the_guest_hypervisor_when_its_stage_2_forbids_the_walk`) | nested arm64, arm64 host |
| `patches-arm64/nv2-targeted-shadow-s2-unmap.patch` | port of the v7.4-rc1 series that unmaps only the shadow stage-2 ranges an invalidation covers, instead of every shadow stage-2 of the VM (#1264, #1274; `nv2_invalidation_unmaps_only_the_shadow_mappings_of_the_invalidated_range`) | nested arm64, arm64 host |
| `patches-arm64-host/vgic-v3-keep-hcr-on-quiet-exits.patch` | below | arm64 host |
| `patches-arm64-host/nv-guest-hypervisor-exits-without-calls.patch` | below | arm64 host |
| `patches-arm64-host/world-switch-helpers-inline.patch` | `__always_inline` on the VHE world switch helpers that GCC stopped inlining on 7.3 (#659; `the_world_switch_inlines_the_helpers_it_runs_on_every_exit`) | arm64 host |
| `patches-arm64-host/nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch` | below | arm64 host |
| `patches-arm64-host/mm-shard-lruvec-lock-and-lists.patch` | below | both hosts |
| `patches-x86-host/0003-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch` | below | x86 host, nested amd64, phone; mountinfo carries its own 6.16.1 port |
| `patches-gpu-7.3/0002-mm-let-MMU_NOTIFIER-be-enabled-without-an-in-tree-user.patch` | below | gpu, phone |
| `patches-mountinfo/0003-fs-cache-dominating-id-per-peer-group.patch` | caches the peer-group scan of `/proc/<pid>/mountinfo` per group; the patch under test in the mountinfo A/B | mountinfo-fix |
| `patches-mountinfo/0004-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch` | the 6.16.1 port of the x86 host's PV kick patch ("The PV kick across a page-ready completion (x86)") | mountinfo-base, mountinfo-fix |

`kernel/patches-default` is also where an upstream fix the pinned release lacks goes. It holds
no backport today: the 6.18 guests carried Linux commit 0d0eff39ceb3 from it, without which
about one guest shutdown in 200 spun forever in `virtnet_poll_cleantx()` (#990), and 7.3 has
that commit. The x86 default set likewise held a fix for an async page fault taken inside an
NMI until upstream took it as 81d99abe2bd8 (6.18.59 and later).

### FUSE attributes without writers

`kernel/patches-default/0002-fuse-trust-server-attributes-without-writers.patch` is not in
Linux. With the FUSE writeback cache, upstream keeps the kernel's own size and times of a cached
regular file for the life of the inode, so a file the host changed under a read-write `--map`
was read cut off at the old size (#1041). The patch keeps them only while the file is open for
writing. A reply asked for before the last writer closed the file leaves the inode alone, and the
`stat()` that asked gets the inode's size, not the reply's (#3262;
`a_stat_that_overlaps_the_last_writers_close_returns_the_written_size`). The nested directories link it as a `.vm.patch`.

### NFS client identities after a restore

The nested profiles apply
`kernel/patches-arm64/0006-nfs-give-restored-clients-identities-of-their-own.vm.patch`
(linked from `kernel/patches-x86`). They are the shipped profiles with an NFS client; the
mountinfo pair also builds one and carries no FUSE or NFS patch. Two clones restored from one
snapshot hold the snapshot's NFSv4 clients, identity and server state included, and the server
keeps one copy of that state: when one clone closed a file it held across the snapshot, the
other's next write to it failed with EIO (#1737). Writing a salt in hex to
`/sys/fs/nfs/net/nfs_client/renew_identities` gives each NFSv4.0 client the salt (the next
values for further clients) on its owner identifier, a new client ID, and its opens and locks
again under it. fc-agent writes it in every restore of a guest with NFS shares, with a salt
from the restore epoch the host makes for that restore, since twin clones resume with the same
random state. A renewal that fails or runs past 10 s (`NFS_RENEW_LIMIT`,
`fc-agent/src/restore.rs`) leaves the clients on the snapshot's identity; the restore's
`guest_phases` then carry `"nfs_renew_failed":true` beside `nfs_renew_ms`, and the host logs a
warning. Linux has no such interface.

### The PV kick across a page-ready completion (x86)

`kernel/patches-x86-host/0003-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch`
keeps a paravirtual spinlock kick that KVM erased (#2125). A PV spinlock waiter checks the lock
and then executes HLT, with interrupts off when the lock is taken from interrupt context; a kick
(`KVM_HC_KICK_CPU`) that arrives between the two sets `pv_unhalted`, and the HLT must then not
block. Since Linux 6.15 (e9cb61055fee) `kvm_set_mp_state()` clears `pv_unhalted` on every move
to runnable, and `kvm_arch_async_page_present()` goes through it for a vCPU that is already
runnable, so a page-ready completion in that window erased the kick: the HLT blocked, only an
NMI could wake the vCPU, and every CPU that sent it an IPI and waited spun for ever. On an
oversubscribed x86_64 host 15 of 900 two-vCPU guests restored through userfaultfd hung that way;
the trace of each showed the kick hypercall, its `kvm_apic_accept_irq`, a `kvm_async_pf_ready`
for the kicked vCPU 40 to 104 us later and then its HLT with no wakeup. Guest `no-kvmapf` does
not avoid it: without the guest interface KVM halts the vCPU artificially and completes through
the same function. The patch sets the run state directly in that one function, as 6.14 did.
Upstream has the same code today (7.4-rc4); there is no upstream commit to take. arm64 KVM has
no async page faults, so the arm64 host does not carry it.

The kick a snapshot load gives the runnable vCPUs (#2131, DESIGN.md "A Restore Gives Runnable
vCPUs a PV Kick") needs this patch as well: a restored vCPU's first `KVM_RUN` completes the
page-ready wake-up that restoring `MSR_KVM_ASYNC_PF_EN` queued, through the same function,
before the guest runs an instruction (#2132). The guest kernels that run KVM themselves carry
the change too, for the VMs that run and are restored inside them: nested amd64 and phone link
the host's patch, and the mountinfo pair applies its own port
(`kernel/patches-mountinfo/0004-...`, linked from `kernel/patches-mountinfo-base`). The
function is the same in 6.16.1 and 7.3.8 but for one `WRITE_ONCE`.

`every_x86_kernel_that_builds_kvm_carries_the_pv_kick_patch` takes the kernels from
`rootfs-config.toml` (every x86_64 host kernel, and every x86_64 guest kernel whose config sets
`CONFIG_KVM`, on 6.15 or later) and fails for one whose patch set lacks the change.
`a_page_ready_completion_keeps_a_pending_pv_kick` runs each release's two functions, with its
own port, in a C harness and fails without the patch. The model in `verify/` (`verify/README.md`)
covers the same path.

### arm64 host KVM exits (#659)

`kernel/patches-arm64-host/vgic-v3-keep-hcr-on-quiet-exits.patch` gives back most of what 6.19's
vgic rework added to every KVM exit. Since Linux 6.19 (the vgic-lr-overflow series) every entry
and exit runs the vgic flush and sync in full when no interrupt is in flight: the empty ap_list
is walked under its lock to fill and prune it, ICH_HCR_EL2 is cleared and ICH_MISR_EL2 read on
exit, and ICH_HCR_EL2 is written again on entry. The patch skips the walk and the lock for an
empty ap_list, as 6.18 did, and on VHE leaves ICH_HCR_EL2 programmed across an exit when no LR
is in use and the value cannot raise a maintenance interrupt before the next entry.
`quiet_vgic_exits_leave_ich_hcr_el2_programmed_without_a_host_maintenance_interrupt` runs the
release's flush, sync, load and put against a model of the CPU interface: it fails without the
patch on the work a quiet exit does, and fails any change that leaves the host holding a
register state that raises a maintenance interrupt.

`kernel/patches-arm64-host/nv-guest-hypervisor-exits-without-calls.patch` takes back what 7.3
added to every exit of a guest hypervisor's vCPU. 3fc7867a95c0 moved HCR_EL2 out of the VNCR
page and copies it to the page's NVHCR_EL2 slot and back around every run in hyp context, each
copy a masked read and a masked write. 62ed180231f4 grew the VHE world switch until GCC stopped
inlining `___ctxt_sys_reg()`, so every exit calls out-of-line copies of it, `vcpu_has_nv()`,
`is_hyp_ctxt()` and `vcpu_el2_e2h_is_set()`. On a host without FEAT_NV3 the patch copies HCR_EL2
as stored and copies it back, masked, only when the guest changed it; it makes those accessors
`__always_inline`, and applies the register masks inline in the VHE world switch.
`a_guest_hypervisors_quiet_exit_does_not_mask_its_hcr_el2_copies` runs the release's
`__compute_hcr()` and `fixup_nv_guest_exit()` in a harness and fails without the patch on the
masking; `the_world_switch_inlines_the_nv_accessors_it_calls_on_every_exit` fails without it on
the `static inline` declarations.

### A vCPU restored inside its nested guest (#2179)

`kernel/patches-arm64-host/nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch` gives
a vCPU in its nested guest's context a shadow stage-2 when it holds the VM's canonical one. A
new vCPU starts with the canonical MMU and the load keeps whatever MMU the vCPU holds, so a vCPU
that Firecracker restores inside L2 (an L1 snapshotted while L2 runs) ran L2 on L1's own
stage-2: L2 faulted into its EL1 vector on the first instruction and never answered again.
`a_vcpu_restored_in_its_nested_guests_context_loads_a_shadow_stage_2` runs the release's
`kvm_vcpu_load_hw_mmu()` in a harness and fails without the patch;
`test_nested_clone_of_l1_snapshotted_while_l2_runs_keeps_l2_interrupts` (`tests/test_kvm.rs`)
is the runtime side.

### The LRU lock under dense clone starts

`kernel/patches-arm64-host/mm-shard-lruvec-lock-and-lists.patch` (linked from
`kernel/patches-x86-host`) shards each `lruvec`'s spinlock, classic LRU lists, MGLRU generation
lists and page counts, and memcg zone LRU sizes across 16 cacheline-aligned `struct lru_shard`
entries indexed by `hash_long(folio_pfn(folio) >> MAX_PAGE_ORDER, 4)` (1 shard on
`!CONFIG_SMP`). Its commit message gives the measurement: on a single-node 192-core host running
short-lived VM clones in one memory cgroup, the single `lruvec->lru_lock` serializes
`folio_add_lru()` (`UFFDIO_COPY`) and `folios_put_refs()` (`exit_mmap`), consuming 58.7% of all
busy CPU at 850 starts/s and capping sustained throughput around 725 starts/s. Hot paths take
one shard lock; rare lruvec-wide transitions (`inc_max_seq`, `try_to_inc_min_seq`,
`lru_gen_change_state`, `memcg_reparent_objcgs`) take all 16 in ascending index order.
`tests/test_lru_shard_model.rs` checks deadlock freedom, lock order, list integrity and
accounting conservation with an exhaustive search of a model of the protocol and deterministic
16-shard concurrency fuzzing.

### MMU notifiers for the GPU guests

The gpu profile applies `kernel/patches-gpu-7.3` on both arches: the FUSE attribute patch,
linked, plus a Kconfig patch that gives `CONFIG_MMU_NOTIFIER` a prompt. NVIDIA's nvidia-uvm needs
MMU notifiers, the option has no prompt upstream, and nothing in this kernel selects it. The
phone profile applies `kernel/patches-phone-7.3`: links to those two and, because its guest runs
KVM, to the host's PV kick patch.

## Host kernels

`make install-host-kernel` builds the host kernel of the running architecture from the
`[kernel_profiles.nested.<arch>.host_kernel]` table: the running kernel's config, the Kconfig
lines of the table's `config_fragment` on top, and the patches of its `patches_dir` minus any
`.vm.patch`. The build stops if a fragment line does not hold after `olddefconfig`. Both hosts
pin 7.3.8:

- x86_64: `kernel/patches-x86-host` (the 7.3 FUSE patches, linked, the PV kick patch and the LRU
  shard patch) and `kernel/host-x86.conf` (ENA built in, wireless extensions off);
- arm64: `kernel/patches-arm64-host` (links to the FUSE and NV2 patches it shares with the
  nested guest in `kernel/patches-arm64`, and the host-only KVM and LRU patches) and
  `kernel/host-arm64.conf` (wireless extensions off, #2034).

A host must not be older than its L1 guest kernel: an arm64 guest newer than its host wedges L2
(#659).

The host kernels pin 6.18.60 or a later 6.18 release, or 7.2 or later: the first releases with
Linux commit 25ae123db10b (6.18 stable 39679927fa7a), which removes an `rcu_barrier()` from
`br_multicast_dev_del()`. Each fcvm VM has a bridge in its own network namespace, and the kernel
tears dying namespaces down in batches under one RTNL hold, so the barrier ran once per bridge
inside that hold: with 100 VMs stopping together on 6.18.50, `cleanup_net` held RTNL for 1.9 s
and a namespace creation waited up to 1.86 s; without the barrier no hold passed 50 ms and the
longest creation took 180 ms (#1563). fcvm carried the commit as a patch until the pin reached
6.18.60. `every_host_kernel_pins_a_release_without_the_bridge_rcu_barrier` fails if a host
kernel pins an earlier release, and `scripts/check-bridge-teardown-kernel.sh` applies the same
rule to a `uname -r` release.

### Runner images

Both runner images (`scripts/build-ami.sh`, arm64 and x64) install the host kernel of their
architecture and run that check on the release GRUB will boot (`scripts/grub-boot-kernel.sh`).
The image is then created as a candidate no launcher selects, one bare-metal instance boots from
it and runs the check on its running kernel, and only an image that passes is tagged
`Purpose=github-runner`. The x64 runners ran a stock 6.14 kernel before the x64 image existed:
on 2026-11-24 one of them stalled every network operation for 6.6 s and 5.9 s while namespaces
died, and nine tests lost their namespace holder at its 5 s readiness deadline.

Every job on our runners runs `scripts/check-runner-kernel.py` before it builds anything, except
six listed with their reasons in `tests/test_ci_workflow_coverage.rs` (`NO_RUNNER_KERNEL_CHECK`).
The script computes the host kernel release the checkout's `host_kernel` table gives for the
runner's architecture (`<kernel_version>-fcvm-<hash>`, the hash `fcvm setup` computes from the
table's `kernel_version` and `build_inputs`) and compares it with `uname -r`, so a patch added to
a host set changes what the script expects with no edit to it. An x86-only patch changes the
x86_64 release alone. The job fails on a kernel fcvm did not build, and on an fcvm build that is
neither the checkout's nor one main's inputs gave in the last 24 hours (`ROLLOUT_HOURS`). A check
that cannot evaluate (no readable config, no git, main's history not fetchable, any error the
script does not expect) exits 2. The script needs Python 3.11; reading main's history also needs
3.11.4 and git 2.29, and exits 2 without them.

The 24 hours cover the image that follows a host kernel change: the change starts Build Kernels
(it is under `kernel/` or in `rootfs-config.toml`), which starts Build Runner AMI, which waits
for approval, and runners then boot the new image as they are replaced. That took about 4 h
20 min on 2026-11-25. Inside the window a job on the previous build passes with a warning that
names the commit and the deadline. A checkout whose own inputs differ from main's (a pull request
that changes a host patch, or a branch behind main) passes on main's build with a notice, since
images are built from main only.

What follows for a change to a host kernel input:

- Its pull request runs its VM tests on main's kernel. The notice is the only sign, and no CI job
  of the pull request boots the new kernel.
- After it merges, main's jobs also pass on the previous build, for up to 24 hours. The new
  kernel is first booted by the image build's boot test, and first runs VM tests when replacement
  runners take jobs. A patch that boots and breaks VMs turns lanes red hours after its merge.
- So test it before merge: install the kernel on a box (`make install-host-kernel`, then reboot),
  run the VM lanes there (`make test-root`), and put the result in the pull request. #2130 did
  the equivalent for patch 0003 on one x86_64 bare-metal host: its reproduction of the hang on
  the unpatched build, then the same rounds on the patched one.
- A runner lives at most 13 h 30 min, so the new image has to be published within about 10 h
  30 min of the merge: a runner launched just before it is published can still be on the
  previous build when the 24 hours end. The approval of the Build Runner AMI run is the step that
  can use that time up.
- Rolling the runners back to an older image fails every job on it once 24 hours have passed
  since main stopped giving that image's build. Revert main's inputs too.

`weekly.yml`'s benchmark job passes `--current-only`, which accepts the checkout's build and no
other. The kernel build jobs do not run the check: they build what the next image needs, so they
have to run on whatever image the runners have. They are not free of VMs (`fcvm setup` boots the
Layer 2 setup VM in them when the runner has no rootfs yet); the exemption is for that ordering
alone. `every_self_hosted_job_checks_the_runner_kernel` reads every job of every workflow that is
not on one of GitHub's own runners, and fails for one that neither runs the step first nor is
listed there with a reason.

## Release identity

A published profile (default, nested, btrfs) records `kernel_sha`, the first 12 hexadecimal
digits of the SHA-256 of its `build_inputs` concatenated in order (each glob's matches sorted,
`*.disabled` files left out), and `kernel_artifact_sha256`, the SHA-256 setup requires of the
downloaded file. The inputs are:

1. the profile's build recipe (`<profile>-<arch>.build.toml`): the Firecracker base config URL
   at an immutable commit, the fragment path, the patch directory and `build_spec`;
2. the config fragment;
3. the patches the recipe's `patches_dir` applies, named one by one (default) or by a glob
   (nested, btrfs).

A source checkout recomputes the SHA and refuses a manifest that does not match it. An installed
binary has no `kernel/` tree and uses the recorded SHA to find the release. Artifact names are:

```text
vmlinux-{profile}-{kernel_version}-{runtime_arch}-{kernel_sha}.bin
```

Changing a build input requires updating `kernel_sha`; the deterministic tests reject stale
manifests. If the generated kernel build procedure changes in a way that can alter the binary,
bump `build_spec` in the recipe of every profile it affects, which renames the release. The
build does not read `build_spec`. `tests/test_default_kernel_release.rs` pins it to 1 and
requires each recipe's `base_config_url`, `kernel_config` and `patches_dir` to match its
profile table, so a bump updates those tests as well.

`.github/workflows/kernels.yml` builds and publishes the default, nested and btrfs kernels, each
on the self-hosted ARM64 and X64 runners, so each of those profiles has a release for both
architectures. The three build jobs run independently. Setup fetches the default kernel before
it builds a named profile, so a nested or btrfs leg that starts before the default release
exists builds the default kernel locally (`--build-kernels`). `scripts/kernel-release-identity.py`
derives each leg's version, SHA, tag and file name the way `fcvm setup` does. A leg builds when
its tag has no release yet or when a manual run sets `force_build`. The nested and btrfs legs
then always build from source (`--force-build-kernels`) and never reuse a kernel file already on
the runner. Each release's tag is created at the commit that was built. `verify-releases` runs
after the build jobs of every run and fails when a published leg's release asset is missing
(`scripts/verify-kernel-releases.py`). `verify-kernel-releases.yml` runs the same check weekly
and on demand. It is a workflow of its own because `ci.yml` and `build-runner-ami.yml` start on
every completed Build Kernels run on main, and a scheduled run under that name would start them
every week.
