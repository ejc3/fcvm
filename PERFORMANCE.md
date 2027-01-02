# fcvm Performance Guide

This document covers performance characteristics, benchmarks, and tuning for fcvm.

## Test Environment

The FUSE, nested disk and filesystem, clone timing and disk snapshot numbers come from one session on one AWS
c8gd.metal-24xl (bare-metal ARM64) with nothing else running, at commit `23959310f`; its
readings are in
[ejc3/fcvm-bench-records](https://github.com/ejc3/fcvm-bench-records/tree/e71f295d01d7abd7f62582f32d053d8e913af895/bench/performance/results/performance-20261226).
The nested network table and [Memory Shared Between Clones](#memory-shared-between-clones) come
from a second session: the same
instance type and host kernel, one boot, fcvm `6f36db822` plus the commit that adds
`FCVM_NET_BENCH_SECS`, which sets the iperf3 transfer length. Their [readings and driver scripts](https://github.com/ejc3/fcvm-bench-records/tree/3b1e512378408d00a1fd5ba37e3013de8a6e0645/bench/performance/results/performance-20261226-memory-network) are in the same repository. The clock
offset, idle VM memory and many-working-clones sections name their own hosts.

| Component | Specification |
|-----------|--------------|
| CPU | 96× Neoverse-V2 (Graviton4) |
| Architecture | aarch64 |
| Memory | 188 GiB |
| Storage | btrfs on a RAID0 of the local NVMe disks |
| Kernel | 7.3.8 with fcvm's host patches (`make install-host-kernel`), nested virtualization on |

Times are medians unless a table says otherwise. The clone benchmarks sort the samples and
take the one at zero-based index `round((n - 1) × q)`, with `q` 0.5 for p50 and 0.9 for p90.

---

## Quick Reference

### Run Benchmarks
```bash
make bench                    # Full benchmark suite (~5 minutes)
make bench-quick              # Quick iteration (fewer samples)
make bench-throughput         # Parallel I/O throughput only
make bench-operations         # Single-op latency only
make bench-protocol           # Serialization overhead only
```

---

## Parallel I/O Throughput

**Workload**: 256 workers, ten 4 KiB operations each, over 1024 files. Each write ends with
`fsync`.

### Parallel Reads

| FUSE Readers | Time | vs Host | Speedup vs 1 Reader |
|--------------|------|---------|---------------------|
| Host (direct) | 6.1 ms | 1.0× | n/a |
| 1 reader | 339 ms | 55× slower | 1.0× |
| 2 readers | 174 ms | 28× slower | 1.9× |
| 4 readers | 97 ms | 16× slower | 3.5× |
| 8 readers | 66 ms | 11× slower | 5.1× |
| **16 readers** | **62 ms** | **10× slower** | **5.5×** |
| 32 readers | 64 ms | 10× slower | 5.3× |
| 64 readers | 65 ms | 11× slower | 5.2× |
| 128 readers | 66 ms | 11× slower | 5.1× |
| 256 readers | 65 ms | 11× slower | 5.2× |

Reads were fastest at 16 readers; 8 took 4.4 ms longer.

### Parallel Writes (with fsync)

| FUSE Readers | Time | vs Host |
|--------------|------|---------|
| Host (direct) | 39 ms | 1.0× |
| 1 reader | 987 ms | 25× slower |
| 4 readers | 290 ms | 7.4× slower |
| 16 readers | 128 ms | 3.3× slower |
| **64 readers** | **113 ms** | **2.9× slower** |
| 256 readers | 112 ms | 2.9× slower |

Writes gain almost nothing past 64 readers.

### Key Finding: Serialization Bottleneck

With one FUSE reader, every request goes through a single thread: reads are 55× slower
than the host and writes 25×. The default is 64 readers.

---

## Single Operation Latency

Individual FUSE operation overhead (this benchmark mounts with 256 readers, not the default 64):

| Operation | Host | FUSE | Overhead |
|-----------|------|------|----------|
| getattr, attribute-cache hit | 559 ns | 583 ns | 1.04× |
| getattr, forced round trip | 243 ns | 26.8 µs | 110× |
| lookup, dentry-cache hit | 535 ns | 585 ns | 1.09× |
| lookup, miss | 361 ns | 39.6 µs | 110× |
| read 4 KiB | 547 ns | 529 ns | 0.97× |
| write 4 KiB | 1.3 µs | 40.4 µs | 31× |
| open+close | 940 ns | 69 µs | 73× |
| readdir | 4.4 µs | 173 µs | 39× |
| create+unlink | 14.5 µs | 209 µs | 14× |

**Observations**:
- **Cached reads cost about the same as on the host** (529 against 547 ns): the kernel's page
  cache answers them.
- **The two cache-hit rows almost never reach the server.** A FUSE mount defaults to a 1s
  attr_timeout and entry_timeout, so calling `stat` again on one path is answered by the kernel's own
  caches. The forced round trip and miss rows are the cost of fuse-pipe itself; each of
  those benchmarks asserts it reached the server before it measures anything.
- **Each row has its own host baseline**, running the same steps as its FUSE case, so the
  Host column differs between an operation's cache-hit row and its round-trip row.
- **Write, open+close, readdir and create+unlink each need at least one round trip to the
  server** and cost 40 µs or more.

---

## Wire Protocol Performance

Serialization overhead for fuse-pipe protocol:

| Operation | Time | Throughput |
|-----------|------|------------|
| Serialize lookup request | 97 ns | n/a |
| Deserialize lookup request | 79 ns | n/a |
| Serialize attr response | 201 ns | n/a |
| Serialize read response (4 KiB) | 3.5 µs | 1.1 GiB/s |
| Serialize read response (64 KiB) | 48.0 µs | 1.3 GiB/s |
| Serialize read response (128 KiB) | 95.0 µs | 1.3 GiB/s |
| Roundtrip wire request | 233 ns | n/a |
| Roundtrip wire response (4 KiB) | 8.0 µs | 488 MiB/s |

A lookup request takes 0.18 µs to encode and decode, under 1% of the 39.6 µs lookup miss.
A 4 KiB read response takes 8.0 µs to encode and decode.

---

## Nested Virtualization

fcvm supports running VMs inside VMs using ARM64 FEAT_NV2. This creates FUSE-over-FUSE:
- **L1**: Host → VM (one FUSE layer)
- **L2**: Host → L1 → L2 (two FUSE layers)

### L1 vs L2 Benchmark Results

`test_nested_l2_with_benchmarks` (10 MiB `dd` reads and writes, then 100 `stat` and 100
`cat` commands on one small file), median and range of 10 runs:

| Metric | L1 | L2 | L2/L1 Ratio |
|--------|----|----|-------------|
| Local write, one fsync at the end | 9 ms (9 to 40) | 89.5 ms (76 to 109) | 9.9× |
| Local read | 2 ms (2 to 3) | 9 ms (9 to 13) | 4.5× |
| FUSE write, one fsync at the end | 48.5 ms (43 to 142) | 191 ms (179 to 212) | 3.9× |
| FUSE write, no fsync | 42 ms (36 to 67) | 181 ms (167 to 225) | 4.3× |
| FUSE read | 31.5 ms (28 to 81) | 118.5 ms (97 to 128) | 3.8× |
| FUSE `stat` command | 0.91 ms (0.87 to 1.11) | 4.24 ms (4.21 to 4.34) | 4.7× |
| FUSE `cat` command | 1.15 ms (1.10 to 1.31) | 7.20 ms (7.00 to 7.27) | 6.3× |

The longest writes at both levels are from the first run. The last two rows include starting
the command. In L2 the median FUSE write took 191 ms with a final `fsync` and 181 ms without. It passes through both servers before it returns: L2's client, L1's server and
FUSE client, then the host's server and btrfs.

### Network Performance (iperf3)

`test_nested_l2_network_fuse`: `iperf3` between each VM and the host, 1 MiB blocks, 10-second
transfers, median and range (minimum to maximum) of 7 runs of the test, after one unmeasured run that
built the image cache and the pre-start snapshot. Each run starts a new L1, restored from that
snapshot, and cold-boots L2. L1/L2 is the ratio of the medians.

| Direction | Streams | L1 (Gbit/s) | L2 (Gbit/s) | L1/L2 |
|-----------|---------|-----------|-----------|-------|
| **Egress** (VM→Host) | 1 | 68.0 (64.4 to 70.8) | 15.9 (9.5 to 19.3) | 4.3× |
| | 4 | 74.4 (71.7 to 78.2) | 26.6 (23.0 to 29.2) | 2.8× |
| **Ingress** (Host→VM) | 1 | 62.9 (61.4 to 65.9) | 13.7 (12.7 to 15.3) | 4.6× |
| | 4 | 64.6 (56.7 to 65.9) | 15.1 (14.5 to 15.3) | 4.3× |

### Optimizing L2 Workloads

1. **Use local storage**: a 10 MiB write to L2's own disk took half as long as one over FUSE,
   and a read a thirteenth
2. **Batch small operations**: each one the caches do not answer passes through two FUSE layers
3. **Reduce FUSE readers**: saves memory at deeper nesting levels

```bash
# L2 with 8 readers instead of 64: 56 fewer threads per mount
FCVM_FUSE_READERS=8 fcvm podman run ...
```

---

## FUSE Tracing

Enable per-operation tracing to diagnose latency issues:

```bash
# Trace every 100th request (recommended)
FCVM_FUSE_TRACE_RATE=100 fcvm podman run ...

# Trace all requests (high overhead, debugging only)
FCVM_FUSE_TRACE_RATE=1 fcvm podman run ...
```

### Trace Output

```
[TRACE         read] total=8940µs srv=159µs | fs=149 | to_srv=33 to_cli=1974
[TRACE        fsync] total=70000µs srv=3000µs | fs=2900 | to_srv=? to_cli=?
```

| Field | Meaning |
|-------|---------|
| `total` | End-to-end client round-trip (always accurate) |
| `srv` | Server-side processing time (always accurate) |
| `fs` | Filesystem operation time |
| `to_srv` | Network latency client→server (may show `?` if clocks differ) |
| `to_cli` | Network latency server→client (may show `?` if clocks differ) |

---

## Clone Benchmarks

### Clone Spawn → Exec-Ready Latency

`bench/clone-latency.sh <label> <N>` boots a minimal alpine VM, snapshots it,
serves it, and times N `fcvm snapshot run` cycles from process spawn until
fc-agent's exec server is reachable (event-driven: it waits on the debug log's
readiness marker, no polling). It prints p50, p90, min and max plus a stage breakdown
parsed from the `RUST_LOG=fcvm=debug` timeline; results land in
`/tmp/fcvm-clone-latency-<label>/` and are not committed.

```bash
make build
bench/clone-latency.sh mylabel 40
```

40 clones of one snapshot (alpine, rootless networking, `snapshot serve` in copy
mode), started one after another and all left running:

| | p50 | p90 | min | max |
|---|---|---|---|---|
| **spawn → exec-ready** | **34 ms** | 35 ms | 29 ms | 41 ms |

| Stage | p50 | min | max |
|-------|-----|-----|-----|
| outside the in-process time: wall-clock p50 minus in-process p50 | 3.4 ms | n/a | n/a |
| clone request → connecting to the memory server | 0.7 ms | 0.7 ms | 2.2 ms |
| → starting the namespace holder | 0.5 ms | 0.4 ms | 0.5 ms |
| → network ready (namespace and pasta; the disk copy runs beside it) | 14.6 ms | 11.5 ms | 16.1 ms |
| snapshot load and resume | 2.6 ms | 2.4 ms | 10.2 ms |
| resume → exec server ready | 11.6 ms | 9.8 ms | 15.5 ms |

The first row is a difference of two medians, so it has no range.

### Clones Started One at a Time and Ten at a Time

`make bench-start-rate-run` ([bench/start-rate](bench/start-rate/README.md)) times
each clone from process spawn until fcvm reports it healthy. nginx:alpine, 1 vCPU,
256 MiB, rootless networking, `snapshot serve`; every clone stays up until the run
ends, and none failed:

| Clones | Starting at once | spawn → healthy p50 | p90 | max |
|--------|------------------|---------------------|-----|-----|
| 30 | 1 | 36.4 ms | 39.8 ms | 49.6 ms |
| 100 | 10 | 44.5 ms | 55.4 ms | 56.6 ms |

The 100 clones were all healthy 0.48 s after the first was started.

### Clone Clock Offset After Restore

A restored clone's `CLOCK_REALTIME` against the host's, from the restore ACK to
10 s after it (issue #1194, measured after #1301 sent the host clock in
nanoseconds). Each clone's guest ran `date +%s.%N` once per line written to one
`fcvm exec --vm -i` session, every 100 ms from the moment the clone's stdout
summary line (printed after the guest's ACK) appeared. Every guest read is
bracketed by two host reads; the offset is guest minus the bracket's midpoint.

Measured on c8g.metal-24xl, nginx:alpine, rootless networking, UFFD copy mode,
40 sequential clones of one snapshot, 1-minute load average 0.04 to 0.93:

| After the ACK | median offset (guest - host) | p95 \|offset\| | max \|offset\| |
|--------|--------|----------------|----------------|
| 0.1 s | -1.14 ms | 2.32 ms | 2.92 ms |
| 1 s | -1.15 ms | 2.34 ms | 2.92 ms |
| 5 s | -1.15 ms | 2.34 ms | 2.94 ms |
| 10 s | -0.77 ms | 3.25 ms | 4.59 ms |

The first sample, 0.5 ms after the ACK, includes opening the exec session, so its
bracket is 7 to 28 ms wide; the guest's read fell inside it for all 40 clones.
After that the bracket's half-width was 0.22 ms (median). The guest
lands about 1 ms behind the host and stays there: there is no offset to decay.
Within one clone the offset moved by at most 4.6 ms between 0.1 s and 10 s
(median 1.0 ms).
The ACKs fell across the whole second (fraction 0.044 to 0.990). The host stamps
its clock during the restore, under 0.1 s before the ACK here (`ack_ms` 69 to 99 ms
from the start of the restore call), so the stamps spread across the second too;
before #1301 a clone was left behind by the fraction the whole-second stamp
discarded. `clock_ms` (the
guest's step, from the ACK's phases) was 0.58 ms median. The integration test
`test_clone_clock_matches_the_host_to_a_tenth_of_a_second` uses the same bracketing.

---

## Memory Efficiency

### Memory per Idle VM

Measured on one machine in one boot (AMD EPYC 9R45, 96 cores, 375 GiB, kernel 7.3.8) with
`fcvm serve --pull host` and 1 vCPU per VM. The figures are medians of three rounds, with ranges. The
[readings and scripts](https://github.com/ejc3/fcvm-bench-records/tree/42e64f68f87d11310b4bd612620a15be367c981b/bench/performance/results/idle-memory-20270102)
are in ejc3/fcvm-bench-records (fcvm `d36c57968`).

| Workload | Guest memory | Host memory per VM, 100 VMs | Firecracker `Private_Dirty` per VM |
|---|---|---|---|
| `alpine:3.22`, the default sleep loop | 512 MiB | **22.2 MiB** (21.3 to 22.5) | 13.9 MiB |
| `nginx:1.29-alpine` | 512 MiB | **25.1 MiB** (23.5 to 25.3) | 15.4 MiB |
| `nginx:1.29-alpine` | 2048 MiB | **23.1 MiB** (22.5 to 24.8) | 15.4 MiB |
| `python:3.13-alpine`, `python3 -m http.server` | 512 MiB | **26.2 MiB** (25.3 to 26.3) | 17.4 MiB |

- **One round:** two VMs started under a server prepare a fresh snapshot and its write set, and
  that server exits. A new server starts, with its 128 ready network namespaces, and the baseline
  is read. Then 4 VMs are created over the HTTP API and measured, and 96 more are added and
  measured. Each new VM runs a command and, for the web servers, fetches its own page; the reading
  follows 10 s later.
- **Host memory per VM** is the drop in `MemAvailable` since the baseline, divided by the number of
  VMs. The page cache is dropped before every reading. It covers every process and the host
  kernel's memory, and leaves out cached pages of the snapshot that the kernel can reclaim. The drop
  in `MemFree`, which counts those pages too, is 0.5 to 0.7 MiB more per VM.
- **Firecracker `Private_Dirty`** includes the guest's pages that only this VM holds. By the same
  count `fcvm` adds 2.9 MiB per VM, and `fcvm-netns`, the process that holds the VM's network
  namespace, 1.5 MiB.
- With 4 VMs the medians were 43 to 55 MiB per VM (single rounds 30 to 59), while the processes'
  `Private_Dirty` per VM was about the same as with 100.

### Memory Shared Between Clones

This section compares the restore backends with each other, on four clones. For the cost of a VM
with 100 running under `fcvm serve`, see [Memory per Idle VM](#memory-per-idle-vm).

How much memory clones of one snapshot share depends on the restore backend
([DESIGN.md](DESIGN.md#clone-memory-sharing) explains the three). Four idle clones of one
nginx:alpine snapshot (1 vCPU, 1024 MiB), read 10 s after all were healthy, summed over every
process of each clone (fcvm, Firecracker, the namespace holder and pasta) from
`/proc/<pid>/smaps_rollup`. Each of 7 runs took a fresh snapshot of a cold-booted VM and
measured the three backends from it; the figures are medians with ranges (minimum to maximum). `Private_Dirty` is
memory only that clone holds (the mean of the four). PSS splits each shared page between the
processes that map it. Memory that cannot be reclaimed without swap is the `Private_Dirty` of the
clones and the serve process (8.3 MiB in copy mode, 5.0 MiB in minor mode), plus, in minor mode, the
rise in `Shmem` in `/proc/meminfo` from before the serve process started. Each figure is its own
median, so products and sums of the cells can differ by a MiB or so. File's PSS includes the
reclaimable page cache its clones map, so compare backends on that column.

| Backend | `Private_Dirty` per clone | PSS, all four clones | Cannot be reclaimed without swap | Behind the clones |
|---------|------|------|------|------|
| **File** (`snapshot run --snapshot`) | 49 MiB (44 to 49) | 387 MiB (375 to 394) | 195 MiB (177 to 196) | page cache of the memory file |
| **UFFD copy** (the default for `snapshot serve`) | 84 MiB (83 to 88) | 358 MiB (355 to 376) | 344 MiB (341 to 362) | 267 MiB (262 to 272) PSS in the serve process, nearly all clean page cache |
| **UFFD minor** (`--uffd-mode minor`) | 44 MiB (38 to 46) | 239 MiB (219 to 249) | 570 MiB (546 to 580) | 390 MiB (386 to 391) of shared memory, part of it also in the PSS column; 8.3 MiB (8.2 to 8.4) PSS in the serve process |

- **File backend**: clean pages stay in the page cache, one reclaimable copy for all
  clones. A clone's own pages are the ones it writes and the ones Firecracker populates for it
  from the snapshot's recorded write set.
- **UFFD copy mode**: every page a clone faults is a private copy in that clone. With
  working-set replay on (the default, as here), so is every page of the recorded set.
- **UFFD minor mode**: clean pages map one shared, sealed memfd; a page a clone writes
  becomes its own.

Replaying the recorded working set (the pages earlier clones touched, copied into a new clone
ahead of its faults) added 20 MiB per clone here. In the table above each copy serve started with
the set `snapshot create` had recorded, 15,260 to 16,214 pages (60 to 63 MiB). Then the same seven
snapshots were served again with replay on and with `--uffd-prefetch off`, four clones each. The
set had grown by then: the first table's clones recorded into it.

| Copy-mode `snapshot serve` | Recorded set loaded at server start | `Private_Dirty` per clone |
|---|---|---|
| replay on (the default) | 17,855 to 18,695 pages (70 to 73 MiB) | 84 MiB (83 to 89) |
| `--uffd-prefetch off` | none | 64 MiB (61 to 70) |

### btrfs CoW Disk Snapshots

The two `cp` rows copy a 10 GiB rootfs image holding 2.7 GiB of data, already in the page
cache. The subvolume row snapshots a snapshot's `disk/` directory, whose 11.9 GiB image holds
2.6 GiB:

| Method | Time (p50) | Runs | Space |
|--------|------------|------|-------|
| Regular copy (`cp --reflink=never`) | 344 ms | 5 | Full duplicate |
| Reflink copy (`cp --reflink=always`) | **1.7 ms** | 20 | Data shared until modified |
| Subvolume snapshot (`btrfs subvolume snapshot`) | 3.7 ms | 20 | Data shared until modified |

Each time includes starting the `cp` or `btrfs` command; fcvm makes the same system calls
itself. A reflink's time grows with the number of extents in the image; a subvolume
snapshot's does not. So a clone reflinks a disk of at most 128 extents, as in the clone
times above, and normally takes a subvolume snapshot of a larger one.

---

## Many Working Clones on One Host

For 60 to 100 clones of one snapshot that all do CPU work at once, put the data directory on a
local disk. On the ARM host below, 80 clones took 121 s with 49 cores busy while the host wrote out
data to a network disk, and 69.0 s with 85 cores busy when the same store lay on local NVMe. The
network disk also gave 69.0 s when the host had finished writing before the batch started. The AMD
host's 177.5 s at 80 also came straight after 40 uncached builds, but nothing read there shows the
cause.

These are the readings reported in [issue #3292](https://github.com/ejc3/fcvm/issues/3292), not
part of the campaigns above. fcvm `6a0aff46f`, VMs of 2 vCPUs and 8 GiB, one Node build (about 1.2
cores) started in every clone together, rootless networking on the TUN stack
(`--rootless-stack tun --host-loopback-ports ''`), `snapshot run --snapshot`. Each clone started its
build as soon as `fcvm exec` reached it. The issue does not say how the build times of a batch were
combined.

On a 96-core AMD bare-metal host with 192 GB, the store a btrfs file on a network disk:

| Clones | Ready, median / slowest | Build | Memory per clone after it (PSS) |
|--:|--:|--:|--:|
| 1 | 38 to 52 ms | 31.6 s | 870 MB |
| 10 | 68 / 183 ms | 31.8 s | 485 MB |
| 20 | 108 / 221 ms | 33.4 s | 478 MB |
| 40 | 226 / 314 ms | 39.7 s | 468 MB |
| 80 | 307 / 437 ms | 177.5 s | 451 MB |

The AMD host's kernel was not reported. PSS splits each shared page between the processes that map it.

On a 96-core ARM host with 384 GB and the cloud image's stock kernel (`7.0.0-1018-aws`), the store a
btrfs file on a loop device, first on a network disk that writes 125 MB/s and then the same file
copied to local NVMe. To match the first host, `vm.dirty_bytes` was set to 38 GB and
`vm.dirty_background_bytes` to 19 GB. That is a condition of the measurement, not a recommended
setting. The times are the build's, and "cores busy" is of 96.

| Clones | Build, store on the network disk | Build, store on local NVMe |
|--:|--:|--:|
| 1 | 44.5 s | 44.9 s |
| 20 | 51.6 s | 51.5 s |
| 40 | 54.9 s | 54.8 s |
| 60, after 40 uncached builds | | 59.3 s |
| 80, after a pause | 69.0 s, 85 cores busy | |
| 80, after 40 uncached builds (NVMe: then the 60 above) | 121 s, 49 cores busy | 69.0 s, 85 cores busy |
| 96 | | 79.2 s, 95 cores busy |

The uncached builds left many GB of dirty pages, and the next 80 clones waited for the disk to take
them: `iostat` showed the network disk at 125 MB/s and 100% busy, with `btrfs-transaction`, the loop
thread and the flush thread blocked. The same build in plain `podman` containers on that host, 2
cores each and no VM, took 42.4 s alone, 49.6 s with 20, 56.1 s with 40 (32% more than alone) and
85.5 s with 80. The VMs went from 44.5 s to 54.9 s at 40 (23%), so that slowdown also happens
without virtualization. The containers were not run on the AMD host.

### Set-up

- **Store.** btrfs on local NVMe, mounted where `paths.data_dir` points (`/mnt/fcvm-btrfs` by
  default). Each clone's disk is a
  reflink or a subvolume snapshot ([btrfs CoW Disk Snapshots](#btrfs-cow-disk-snapshots)), so what
  costs is the blocks the clones write afterwards. fcvm leaves Firecracker's drive cache at its
  default (`Unsafe`): guest writes, flushes included, stay in the host's page cache until the host
  writes them back, and a host crash loses them. If the store has to be on a network disk, let the
  host finish writing before starting a batch, which helps only while the batch's own writes fit
  under the dirty limits. Local NVMe on a cloud host is often erased by a stop,
  so keep another copy of a snapshot you cannot rebuild.
- **Memory.** `fcvm snapshot run --snapshot TAG`, which maps the snapshot's memory file and shares
  its clean pages ([Memory Shared Between Clones](#memory-shared-between-clones)). A snapshot made
  under `--host-loopback-ports` also needs `--rootless-stack tun` here. A snapshot of a `--hugepages`
  VM cannot be restored by mapping the file: it pages in through a memory server in each clone's
  process, and each clone gets its own copy of the pages it touches. Huge pages were not measured for
  this workload.
- **Snapshot after one run of the job.** On the ARM host a snapshot taken after the build had run once
  gave 407 MB per clone after the job in place of 502 MB, and clones ready in 173 ms in place of about
  300 ms with 40. The build took the same time.
- **Network.** These runs used the TUN stack. `fcvm netpool serve --slots 100 --rootless-stack tun`
  builds namespaces ahead of time and cleans them after use
  ([DESIGN.md](DESIGN.md#recycled-namespaces-fcvm-netpool-serve)). It was not run here.
- **`--no-dirty-tracking`** on `snapshot run` took about 2% off the ARM build times: 43.5 s alone,
  53.8 s with 40 and 67.6 s with 80, against 44.5, 54.9 and 69.0 s. Such a clone can still be
  snapshotted, but not with `snapshot create --copy-ahead`.

### Finding the limit in one run

The clones share the host's page cache, the store's filesystem and its block device. With the
default restore there is no memory server, and podman and its store run inside each guest. While the
batch runs, read:

```bash
grep -H '^' /proc/pressure/{cpu,io,memory}
grep -E '^(Dirty|Writeback):' /proc/meminfo
ps -eLo state,tid,comm | awk '$1 == "D"'  # threads blocked in the kernel
iostat -x -m -y 3 3                       # %util and wMB/s of the store's disk (sysstat)
```

High `io` pressure with idle cores points at storage. The device figures and the blocked threads say
which disk. On the ARM host the `io` `full avg60` line read 12.08% on the network disk and 0.09% on
NVMe.

---

## Configuration Reference

| Variable | Default | Purpose |
|----------|---------|---------|
| `FCVM_FUSE_READERS` | 64 | Number of FUSE reader threads |
| `FCVM_FUSE_TRACE_RATE` | 0 | Trace every Nth request (0=disabled) |

### Memory Usage

```
Memory per FUSE mount ≈ readers × 8MB (thread stack)

64 readers = 512MB virtual (RSS much lower due to lazy allocation)
8 readers = 64MB virtual
```

---

## Reproducing Benchmarks

### 1. fuse-pipe Benchmarks

```bash
# Full benchmark suite
make bench

# Results printed to stdout, graphs in target/criterion/
```

### 2. Nested Virtualization Benchmarks

```bash
# Build nested kernel (first time, ~20 min)
fcvm setup --kernel-profile nested --build-kernels

# Run L2 test with benchmarks (ignored by default)
make test-root FILTER="--run-ignored all -E 'test(=test_nested_l2_with_benchmarks)'" STREAM=1
# the published table: one unmeasured run, then 7
FCVM_NET_BENCH_SECS=10 make test-root FILTER=nested_l2_network_fuse STREAM=1
```

### 3. Clone Benchmarks

```bash
bench/clone-latency.sh mylabel 40

make bench-start-rate-prep OUT=/mnt/fcvm-btrfs/sr/prep NETWORK=rootless UFFD=1
make bench-start-rate-run PREP=/mnt/fcvm-btrfs/sr/prep/prep.json \
    OUT=/mnt/fcvm-btrfs/sr/run-c10 COUNT=100 CONCURRENCY=10
make bench-start-rate-teardown PREP=/mnt/fcvm-btrfs/sr/prep/prep.json
```

The tables under [Memory Shared Between Clones](#memory-shared-between-clones) measure four `fcvm snapshot run` clones per backend (served by `fcvm snapshot
serve` for the two UFFD modes), driven by the scripts linked under
[Test Environment](#test-environment). The disk table times the three commands it names.

### 4. FUSE Latency Tracing

```bash
# Trace L2 operations
FCVM_FUSE_TRACE_RATE=100 make test-root FILTER=nested_l2 STREAM=1 2>&1 | tee trace.log

# Extract traces
grep "TRACE" trace.log
```

---

## Summary

| Scenario | Recommendation |
|----------|----------------|
| General workloads | Use default 64 FUSE readers |
| Read-heavy | 16 readers are enough; more did not help |
| Write-heavy | 64 readers |
| Memory constrained | Reduce to 8-16 readers |
| Nested VMs (L2+) | Use local disk |
| Debug latency | Enable FUSE tracing |
| Many clones | File backend (`snapshot run --snapshot`) or `--uffd-mode minor` |
| Fast disk copies | Keep the data directory on btrfs |
| Many clones doing work at once | Keep the data directory on local NVMe ([numbers](#many-working-clones-on-one-host)) |

---

## Related Documentation

- [README.md](README.md) - Getting started
- [.claude/CLAUDE.md](.claude/CLAUDE.md) - Development notes
- [fuse-pipe/benches/](fuse-pipe/benches/) - Benchmark source code
