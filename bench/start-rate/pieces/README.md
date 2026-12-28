# start-pieces: what one clone start costs, piece by piece

`bench/start-rate` measures whole `fcvm snapshot run` clones reaching healthy per second. This
directory splits that start into its pieces, runs each piece alone N times at concurrency C with
A instances of it already alive, and reports ops/s, latency and CPU per op for each, so each
piece can be measured and changed on its own. Results and the changelog are in `RESULTS.md`, a
historical record measured on a stock host kernel fcvm no longer uses.

## What `fcvm snapshot run` does to start one rootless clone

In order, for `fcvm snapshot run --pid <serve>` (UFFD) or `--snapshot <tag>` (File backend) with
`--network rootless`, the default, with no namespace pool. Functions are named rather than given by
line, since the files move.

| # | piece | what runs | source | sample program |
|---|---|---|---|---|
| 1 | process start | exec of `fcvm`, a current-thread tokio runtime (`VM_COMMAND_WORKERS`, `src/cli/mod.rs`), argument parsing, logging setup | `src/main.rs`, `src/cli/mod.rs` | `noop` (the instance process itself) |
| 2 | snapshot config | the per-snapshot lock taken shared, `config.json` read and parsed | `cmd_snapshot_run_inner`, `src/commands/snapshot.rs` | not split out |
| 3 | reclaim | `reclaim_abandoned` scans what killed VMs left behind | `src/reclaim.rs` | not split out |
| 4 | state claim | the name lock, a scan of every VM's state for the name, the first state write; then the loopback IP allocation under its own lock | `StateManager::claim_name` and `allocate_loopback_ip`, `src/state/manager.rs` | `state` |
| 5 | listeners | volume servers, output listener, status listener, the restore boot-plan and completion listeners on the clone's vsock paths | `cmd_snapshot_run_inner` | not split out |
| 6 | network config | `PastaNetwork::setup`: MAC, addresses, the host's global IPv6 address from one netlink address dump per process (`probe_host_ipv6`) | `src/network/pasta.rs` | `rootless-net` stage `config` |
| 7 | namespace holder | `fcvm __netns-agent` unshares its user and network namespaces, then `newuidmap` and `newgidmap`, then the agent confirms it is ready | `spawn_namespace_holder`, `src/commands/common.rs`; `src/network/netns_agent.rs` | `holder`; `rootless-net` stage `holder` |
| 8 | disk | the clone's disks: a reflink of `disk.raw` into an ordinary directory when the extent count recorded in the snapshot's `config.json` is at most 128 (`CLONE_REFLINK_MAX_EXTENTS`; the source is one of the reflinked copies in `disk-shards/`), otherwise a btrfs subvolume snapshot of the snapshot's `disk/` (a reflink where `disk/` is not a subvolume the clone can own, or the snapshot was refused); runs beside 9 | `VmDiskStore::take`, `src/storage/vm_disks/mod.rs`; `DiskManager::create_cow_disk`, `src/storage/disk.rs` | `disk` (through `VmDiskStore::take`, which passes no extent count, so it measures the subvolume snapshot and never the small-disk reflink) |
| 9 | links | one request to the holder, which makes the VMM's TAP and pasta's (both persistent), `br0` with its MAC and address, and sets the MTUs, over netlink in its own namespace (one request per TAP, four for the bridge); runs beside 8 | `PastaNetwork::build_namespace`, `netns_agent::build`, `src/network/rtnl.rs` | `rootless-net` stage `links` |
| 10 | pasta | pasta spawned in the namespace, where it attaches to its TAP, and waited for through its PID file (ready once pasta has written its PID into it) | `PastaNetwork::post_start`, `start_pasta` | `rootless-net` stage `pasta` |
| 11 | Firecracker spawn | fork/exec of Firecracker with `setns` into the holder's user and net namespaces in `pre_exec` (no `nsenter` hop), then a wait for its API socket | `VmManager::start`, `src/firecracker/vm.rs`; `install_namespace_pre_exec`, `src/utils.rs` | `fc-spawn`; `vmm` stage `spawn` |
| 11a | KVM VM | inside Firecracker: `KVM_CREATE_VM`, the memory slot, the vCPU (`KVM_ARM_VCPU_INIT`), the GICv3 | Firecracker's `vmm` crate | `kvm-vm`: the same ioctls with no VMM process, a floor under 11 and 12 |
| 12 | snapshot load | `PUT /snapshot/load` with the network, vsock and drive overrides, `resume_vm: false`. File backend: Firecracker maps `memory.bin` `MAP_PRIVATE`. UFFD: Firecracker connects to the serve's socket and hands over its userfaultfd; the serve may replay the recorded working set | `restore_from_snapshot`, `src/commands/common.rs`; `src/uffd/server.rs` | `vmm` stage `load` |
| 13 | balloon read | `GET` of the balloon device, when the snapshot has one | `restore_from_snapshot` | not split out |
| 14 | resume | `PATCH /vm Resumed`; the vCPUs run and fault in guest memory | `restore_from_snapshot` | `vmm` stage `resume` |
| 15 | MMDS, state save | the restore epoch into MMDS; the state file saved with the network and PIDs | `restore_from_snapshot` | not split out |
| 16 | guest restore | fc-agent sees the transport reset, fetches the restore document over vsock, pins neighbours, takes the host identity, runs the snapshot network boundary (retires snapshot-time sockets by cookie, opens the gate), steps the clock, restarts chronyd, re-registers exec, publishes | `handle_clone_restore`, `fc-agent/src/restore.rs`; `fc-agent/src/snapshot_network.rs` | none: owned by the end-to-end work (see below) |
| 17 | output connect | the host waits for fc-agent's output connection, which gates the health monitor | `wait_for_restored_output`, `src/commands/snapshot.rs` | none (part of 16) |
| 18 | health check | the monitor polls from 100 ms up; each rootless HTTP probe is one GET from a socket the holder made in its namespace; Healthy is written to the state file, then polls slow to every 10 s | `spawn_health_monitor_full` and `check_http_health_holder`, `src/health.rs` | `health` |
| 19 | steady cost | each held clone: an idle guest (KVM exits, timers), its fcvm process, pasta, the holder, a probe every 10 s | | `vmm` and `health` with ALIVE held, `steady_per_s` |

Pieces 2, 3, 5, 13 and 15 have no sample program. None of them forks; the end-to-end harness's
`pre-log` and `state+listeners` stages (`../startrate.py`) time 1 to 5 together.

Piece 16 belongs to the end-to-end investigation of the resume-to-agent-ready stage and is not
measured here. The `vmm` piece resumes a real guest from a real snapshot, but no fcvm listener
answers it, so its guest waits for a restore document that never comes; its steady cost is
an idle guest's, not a restored clone's.

## The sample programs

One binary, `start-pieces`, through fcvm's own library code (the `fcvm` crate):

```bash
make bench-start-pieces-build
make bench-start-pieces PIECE=rootless-net COUNT=1000 CONCURRENCY=128 ALIVE=1000 OUT=/mnt/fcvm-btrfs/pieces-out/net-c128-a1000
```

`drive` (the parent) spawns one `instance` child process per op, as each clone is one fcvm process.
The instance builds a 2-worker tokio runtime (`bench/start-rate/pieces/src/main.rs`), where
`fcvm snapshot run` builds a current-thread one (piece 1). A child prepares what its piece needs
untimed (a holder for `fc-spawn`; a holder, the rootless network and the disk for `vmm`; a namespace
with an HTTP responder for `health`), says `ready`, runs the piece when told `go`, says `done` with
its own stage times, and then holds what it made until it is told `exit`, when it tears it down and
says `torn`. The driver:

1. makes and starts ALIVE instances (untimed): the "already alive" load;
2. prepares COUNT instances (untimed);
3. samples 3 s of idle: the CPU of the ALIVE and prepared instances, taken off each op;
4. starts the COUNT instances, at most CONCURRENCY in flight (timed);
5. samples 10 s with all ALIVE+COUNT held (`steady_per_s`, `steady_per_instance_per_s`);
6. tears everything down at CONCURRENCY (timed, `teardown`).

| field | meaning |
|---|---|
| `timed.ops_per_s` | ops completed / wall time of phase 4 |
| `timed.latency_ms` | per op, the driver's `go` to `done` (p50, p90, p99, max) |
| `timed.op_ms`, `stages_ms` | the child's own timing of the piece and its stages |
| `timed.per_op.cgroup_cpu_s` | the run's cgroup `usage_usec` delta / ops: every descendant, alive or reaped |
| `timed.cgroup_cpu_s_per_op_net` | the same less the idle CPU, over the window, of everything held before it: the ALIVE instances and the COUNT prepared ones (null without a cgroup of its own) |
| `timed.per_op.host_busy_cpu_s`, `host_cpu_s_per_op_net` | `/proc/stat` busy time / ops, which also counts kernel threads outside the cgroup (netns cleanup, RCU, btrfs commits, kworkers) |
| `timed.per_op.ctxt`, `ipi` | host-wide context switches and IPIs (`/proc/interrupts` IPI rows) per op; `ipi` and `ipi_total` are null when a row's total went down or a row disappeared between the samples (a CPU went offline) |

The run needs a cgroup of its own, so the Makefile target starts it with
`systemd-run --user --scope`; `drive` refuses to run in a cgroup that holds other processes.
`COLD=1` times each op from the instance's spawn, so its process start and preparation are part of
the op; `noop` with `COLD=1` is the cost of an instance process. `--disk-shard-dir DIR` (in `ARGS=`)
makes the disk piece reflink from one of the files in DIR instead of the snapshot's disk.

`matrix.sh OUT_ROOT PIECE[,PIECE...]` runs pieces over a grid of C:COUNT rungs and ALIVE values (the
cells of `RESULTS.md`), waiting for the host to be quiet before each cell and skipping a cell whose
`summary.json` exists.

`attribution.sh` runs one cell per piece under `kernel.bt` (rtnl_mutex hold and wait, RCU syncs and
their stacks, netns cleanup, KVM VM create and destroy, copy-on-write and userfaultfd faults, KVM
exits by class, execs); its timings are not measurements. The tracer stays until the kernel has
destroyed the cell's namespaces, which it does after the driver has exited, and it traces
`rtnl_mutex` as a mutex: a probe on `rtnl_lock()` misses every hold taken inside rtnetlink.c, where
that function is inlined. `rtnl.py CELL.bt OPS` prints the hold per op by holder, with the
`rcu_barrier()` time under it apart.

`kernel.bt` uses fentry and fexit probes, which need the running kernel's BTF. On a kernel without
`/sys/kernel/btf/vmlinux` (fcvm's host kernels built before they set `CONFIG_DEBUG_INFO_BTF`),
`tracer.sh` (which `attribution.sh` and `netpool.sh` call, and which logs its choice) picks `kernel-kprobe.bt`
instead. That file traces only the `rtnl_mutex` part, which is all `rtnl.py` reads; the RCU sync
counts, namespace, KVM, fault and exec maps of `kernel.bt` are absent from its dumps. It matches an
acquisition to its request by thread through a return probe, which the kernel can drop under load;
the dropped return is left visible and `rtnl.py` refuses a dump whose requests and acquisitions
differ by over 0.5%. `FCVM_BTF_PATH` overrides the BTF path `tracer.sh` checks. `attribution.sh`
records the tracer in a cell's `.done` file and reruns a cell traced by the other one (so also a
cell from before the marker named a tracer). `netpool.sh` does not record the tracer of its traced
cells. `attribution.sh` marks a cell done (`CELL.done`) only after the tracer exited cleanly over
it. `perftop.sh` writes each cell's top frames (both reports or neither), and `table.py` prints the
table in `RESULTS.md`.

The `kernel.bt` output of the first table's attribution pass (C=128, 1000 held, one file per piece;
start, steady and teardown in one window) is in `traces/`. Those dumps were taken with the tracer
stopped at the driver's exit and with probes on `rtnl_lock()`. For the pieces that make namespaces,
`traces/rtnl/` holds what `rtnl.py` reads from complete dumps instead: `rootless-net` before and
after changelog step 5 (three runs each), `holder` and `health`.

`PERF_FREQ=99` adds `perf record -a -g` over the timed phase (`perf.data`), and
`PERF_EVENTS=...` adds `perf stat -a` over the timed and steady phases. Host-wide numbers mean
anything only on a quiet box.

| piece | needs |
|---|---|
| `noop`, `state`, `holder`, `rootless-net`, `health`, `kvm-vm` | nothing |
| `disk` | `SNAPSHOT_DIR=` a snapshot directory (`.../snapshots/<tag>`) |
| `fc-spawn` | `FIRECRACKER=` the Firecracker binary fcvm restores with |
| `tap-attach` | nothing; `tap-floor.sh` runs its campaign |
| `netpool` | `ARGS="--netpool-socket <socket>"`, the `socket` that `fcvm netpool stats` prints, of a running `fcvm netpool serve`; `netpool.sh` runs its campaign |
| `vmm` | both; `UFFD_SOCKET=` a `snapshot serve` socket to load through UFFD |

## netpool: a namespace from the pool

`netpool` is the claim a restored clone makes when a pool runs (`fcvm netpool serve`,
`src/netpool/`): one connection to the pool's socket, one request, one reply that carries the
namespace's descriptors. It runs in the instance's own process, as it does in a clone's,
because the connection is the lease and has to be held. The op is the claim and what the
clone's VMM then does with the namespace's TAP: the three ioctls Firecracker makes on the
queue it inherits (`TUNGETIFF`, `TUNSETVNETHDRSZ`, `TUNSETOFFLOAD`; stage `vmm-tap`), where
a VMM in a namespace of its own attaches by name and detaches at its exit (`tap-attach`).
The instance holds the lease through the steady phase and drops it at teardown. The stage
`generation` is the namespace's generation, not a time: 1 for a namespace no lease has used.

The pool resets a namespace after its lease has ended, so the reset is not in the teardown's
latency. The driver reads the pool's counters before the teardown and waits until every
namespace is ready again: `pool.release_to_ready_s` is that wait from the first release,
`pool.resets_per_s` the resets over it, `pool.reset_ms_mean` the pool's own mean time from a
lease's end to its namespace being ready, and `pool.destroys` the namespaces whose
verification failed (0 in a healthy run).

```bash
bash bench/start-rate/pieces/netpool.sh /mnt/fcvm-btrfs/pieces-out/netpool   # 1000 leased, C=1..512
```

## tap-attach: what a reused namespace still costs

`tap-attach` is not a piece of today's start. It measures what would be left of piece 9 and 10
if a clone took a namespace that already had its TAP, pasta and bridge: the VMM's attach to
the TAP when it loads the snapshot and its detach when it exits. Each instance prepares a full
rootless network (untimed), a helper process inside the holder's namespaces, and
`--tap-warm-cycles` attach and detach cycles (1 by default), because a reused namespace's TAP
has had a VMM before and a TAP's first attach costs more (it changes the device's offload
features, and the bridge follows). `--tap-no-pasta` prepares the same namespace with no pasta
(`PastaNetwork::isolated`). The timed op is
one clone life's worth: the helper opens `/dev/net/tun` and makes Firecracker's three ioctls
(`TUNSETIFF`, `TUNSETVNETHDRSZ`, `TUNSETOFFLOAD`), stays attached for `--tap-hold-ms` (20 by
default, so the kernel handles the carrier-on before the carrier-off), and closes the
descriptor. The op's stages are the helper's own timing of each call; `attach+detach` is their
sum, and the op's latency also holds the 20 ms.

Each of the four calls takes `rtnl_mutex`, and the two carrier changes are handled afterwards
by the kernel's link watch worker under the same mutex. `tap.bt` attributes the hold time and
the RCU grace periods to each call and to the link events of TAP devices. The driver runs it
over the timed and steady phases when given `PERF_EVENTS=tap ARGS="--perf-cmd
$PWD/bench/start-rate/pieces/tap-bt.sh"`, and `start-pieces tap-summary CELL` turns its two
dumps into per-cycle numbers. A traced cell's timings are not measurements.

```bash
bash bench/start-rate/pieces/tap-floor.sh /mnt/fcvm-btrfs/pieces-out/tap   # every cell holds 2000 pastas
```
