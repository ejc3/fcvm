# fcvm

fcvm runs Podman containers inside microVMs on Linux with KVM. It takes the same images and registries as Podman, and each container gets its own guest kernel, so the isolation boundary is a VM rather than namespaces on the host kernel. The VMM is Firecracker by default, or Cloud Hypervisor with `--hypervisor cloud-hypervisor`.

fcvm is built around snapshots, so that a VM is restored rather than booted. The first run of an image boots cold and saves a snapshot once the image is loaded, and later runs of the same image restore it. A running VM can be snapshotted and restored as many clones, each with a copy-on-write disk and with memory paged in from the snapshot as the guest touches it. `fcvm serve` offers the same over an HTTP API for programs that create sandboxes on demand, and https://fcvm.dev runs it in public (see [Demos](#demos)).

- From the call that asks for compute to a complete HTTP answer from a small workload, the median of 30 rounds was 68.0 ms for an fcvm restore through a memory server and 79.7 ms for a restore from the snapshot's memory file, against 165.0 ms for an AWS Lambda cold start and 8,198 ms for an EC2 launch from an AMI ([boot race](#boot-race), `fleet/web/app/boot-race/summary.json`)
- From spawning `fcvm snapshot run` to the guest accepting `fcvm exec`, a clone took 331 ms at the median, 6 ms of it loading and resuming the snapshot (Graviton3, alpine, rootless networking; [PERFORMANCE.md](PERFORMANCE.md#clone-spawn--exec-ready-latency))
- Clones restored from a snapshot's memory file share its clean pages through the host page cache; four concurrent 1 GiB alpine/nginx clones each held about 40 MiB of written pages of their own ([DESIGN.md](DESIGN.md#clone-memory-sharing))
- Three network modes: rootless (no root required), bridged, and routed (native IPv6 kernel routing, no userspace proxy)
- Interactive containers behave like local ones: `-it`, colors, Ctrl+C, vim

See [PERFORMANCE.md](PERFORMANCE.md) for methodology and more results.

---

## Quick Start

```bash
# Build fcvm and the guest agent, fc-agent
git clone https://github.com/ejc3/fcvm && cd fcvm
make build
ln -s target/release/fcvm fcvm                   # .gitignore keeps this link out of git

# Download the kernel, install the pinned Firecracker, build the rootfs
# (5 to 10 minutes the first time, then cached; sudo creates the btrfs store)
sudo ./fcvm setup

# Run a container in a microVM
./fcvm podman run --name hello alpine:latest -- echo "Hello from microVM"

# Run a long-lived service
./fcvm podman run --name web nginx:alpine
# → VM boots, image loads, nginx starts. Ctrl+C to stop.

# In another terminal:
./fcvm ls                                        # List running VMs
./fcvm exec --name web -- cat /etc/os-release    # Exec into container
```

### Network Modes

```bash
# Rootless (default): no sudo needed
./fcvm podman run --name web nginx:alpine

# Bridged: iptables NAT in a network namespace, requires sudo
sudo ./fcvm podman run --name web --network bridged nginx:alpine

# Routed: native IPv6 kernel routing, requires sudo and a host with a routable IPv6 /64
sudo ./fcvm podman run --name web --network routed nginx:alpine

# Routed at a chosen address in the prefix in use, instead of one derived from the VM id
sudo ./fcvm podman run --name slot-3 --network routed --ipv6-address 2001:db8:0:1::3 nginx:alpine
```

A routed VM's address is derived from its random VM id unless `--ipv6-address` names one.
That address must lie inside the prefix in use (`--ipv6-prefix`, `FCVM_IPV6_PREFIX`, or the
detected /64) and must not be its address 0 or 1. An address another live VM holds is
refused, naming that VM, and so is one the host already routes when no live VM holds it
(a VM that exited without cleanup leaves its route). The flag is refused with any other
network mode.

VM names are unique among running VMs: `podman run --name X` and `snapshot run --name X`
are refused, naming the VM's pid, while a live VM is named X. A VM whose process exited
frees its name, SIGKILL included, so `exec --name X` always finds at most one VM.

| Mode | Flag | Root | How It Works |
|------|------|------|-------------|
| Rootless | `--network rootless` (default) | No | pasta L4 translation with bridge |
| Bridged | `--network bridged` | Yes | iptables NAT, network namespace |
| Routed | `--network routed` | Yes | veth + IPv6 routing, no userspace proxy |

### Common Options

```bash
# Port forwarding (host:guest)
./fcvm podman run --name web --publish 8080:80 nginx:alpine

# Mount host directory
./fcvm podman run --name app --map /host/data:/data alpine:latest

# Custom CPU/memory
./fcvm podman run --name big --cpu 4 --mem 4096 alpine:latest

# Multiple ports and volumes
./fcvm podman run --name full \
  --publish 8080:80,8443:443 \
  --map /tmp/html:/usr/share/nginx/html:ro \
  --env NGINX_HOST=localhost \
  nginx:alpine

# JSON output for scripting
./fcvm ls --json
```

A `--map` with `:ro` is mounted read-only in the guest, for the guest OS and the container alike, and follows the host: a file the host rewrites or replaces shows its new size, mtime and content in the guest about a second later, in a running VM and in a clone restored from a snapshot. A map without `:ro` is read-write and follows the host the same way for every file no guest process has open for writing; a file a guest process has open for writing keeps the guest's own size and mtime until it is closed. [FUSE Volume Cache Coherency](DESIGN.md#fuse-volume-cache-coherency) says what the host may change under each.

---

## Demos

https://fcvm.dev is one page whose view is chosen by `?mode=`; the links at its top switch between Wall, Phones, Potato, Windows, Minecraft, Pages and Starts. Each view has a "What is this?" panel that opens with "fcvm starts virtual machines from saved snapshots instead of booting them." The views below that show VMs need the fleet to be awake (see [How the fleet runs](#how-the-fleet-runs)).

**Wall** (the default view, "Every GPU, live"). A mosaic of tiles, each a VM with its own NVIDIA GPU, that together draw one ray-marched fractal scene. The left half is fcvm: each tile is a Firecracker VM with one GPU passed through by VFIO, restored from the host's gold snapshot with `fcvm snapshot run --snapshot <gold> --gpu <address> --network routed`, running a CUDA renderer that encodes its rectangle of the scene as H.264 with NVENC. The right half is EC2 spot instances with one GPU each (g4dn.xlarge or g5g.xlarge), launched from an AMI with the same renderer already pulled. "Restart all" restarts every tile on both sides, and each side shows how long it took to come back: the comparison is restoring a GPU VM from a snapshot against launching an instance.

**Phones** (`?mode=phones`). Android phones that draw one scene together until "Zoom out" separates them into phones. Each phone is an fcvm VM on the `phone` kernel profile with one GPU passed through and KVM inside, running the Android Emulator (Android 15, x86_64) in a container; the emulator renders on the GPU and the phone's screen streams as H.264. Every phone is a clone of one warm GPU snapshot of a running phone (`fcvm snapshot create --gpu-warm`), on the x86 GPU hosts. A visitor can open a phone to see how long its restore took, or take one over for a fixed set of actions.

**Potato** (`?mode=potato`, "Hot potato"). A ring of players passing a ball. Each player is a CPU-only fcvm VM (one vCPU, 256 MiB) that keeps a colour, a counter and a hash chain in guest memory. After it throws, the host's agent saves it with `fcvm snapshot create --stop` and it holds no CPU; before the ball comes round, `fcvm snapshot run --snapshot` restores it, and the coordinator checks its colour, counter and chain to prove its memory survived. The hold gets a tenth shorter each lap until a player is still waking when the ball arrives, which measures how fast fcvm can put VMs to sleep and wake them.

**Windows** (`?mode=windows`). Windows desktops, one per tile, each labelled with its time to desktop. Each sandbox is a Cloud Hypervisor VM booted from UEFI firmware (Firecracker cannot boot Windows), restored from one gold snapshot of Windows Server 2025 Datacenter Evaluation, with no GPU and no container, on the x86 GPU hosts. A host-side bridge logs on over RDP and streams the desktop as H.264. Clicking a tile throws its sandbox away and restores a new one; "Take over" lends one for a fixed set of actions, after which it is reset.

**Minecraft** (`?mode=minecraft`). Minecraft servers, each drawn in 3D by the page from its world's top blocks. Each tile is an fcvm VM running [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin), a Minecraft Java Edition server in Rust, with three bots that build, all restored from one snapshot taken once the world was loaded and ticking. "Fork" snapshots a running server and restores the copy as the next tile on its host; a visitor can also take over a bot or join a server with a Java Edition client. On one c8g.metal-48xl, 512 such servers (1 vCPU and 1024 MiB each) were all up 29.9 s after the first restore began and held 20 ticks per second for half an hour ([docs/fleet/minecraft.md](docs/fleet/minecraft.md)).

**Pages** (`?mode=pages`, "One VM per page"). The same replayed web pages (the ones Cloudflare published Kitesurf figures for, 14 in the recorded campaign) rendered side by side on one CPU host (an m8gd.metal-24xl), with an equal set of pinned CPUs for each side. On the left, every render restores a new Firecracker VM running unmodified Chromium from one snapshot and discards it afterwards, so the restore is inside every time shown; on the right, Cloudflare's Kitesurf engine renders on workerd, kept warm. Each side raises the renders it has in flight until its CPUs are full or render time spikes, and the page compares renders per second and CPU per render. The page has not served on the live site yet: its host image is being rebuilt.

**Starts** (`?mode=starts`). A 1,000-flap split-flap board in which every flip is a microVM that started and proved it ran. Each flap launches a fresh fcvm clone, sends it a nonce over vsock, checks the HMAC-SHA256 answer, then tears the VM down; the board shows verified starts per second and the start-to-answer latency, and a visitor can click a flap for its receipt. In Remember mode 36 VMs restore their snapshot, show their earlier state on a new process, change it and snapshot again. The host agent runs it (`fcvm fleet starts-demo`) at a target of 200 verified starts a second while someone watches.

<a id="boot-race"></a>**Boot race** (https://fcvm.dev/boot-race). Recorded results, not a live measurement: one campaign of 30 rounds timing each way of getting a small program to answer an HTTP request, from the call that asks for compute until the answer has been read. Both fcvm lanes restore the same snapshot (1 vCPU, 2048 MiB) on one c8gd.metal-24xl.

| Lane | Median | p99 |
|------|--------|-----|
| AWS Lambda, warm | 45.9 ms | 56.6 ms |
| fcvm restore through `snapshot serve` (UFFD) | 68.0 ms | 136.3 ms |
| fcvm restore from the memory file | 79.7 ms | 153.5 ms |
| AWS Lambda, cold start | 165.0 ms | 277.2 ms |
| ECS on EC2, warm host | 1,258.1 ms | 2,565.4 ms |
| EC2 hibernate resume (6 of 30 failed) | 5,944.1 ms | 14,390.0 ms |
| EC2 start of a stopped instance | 7,345.1 ms | 7,568.0 ms |
| EC2 launch from an AMI | 8,198.0 ms | 16,929.1 ms |

The page is built from `fleet/web/app/boot-race/summary.json`; the harness is [bench/boot-race](bench/boot-race/README.md).

### How the fleet runs

A coordinator (`fcvm fleet coord`, one ECS Fargate task) holds the fleet's state, serves the page's WebSocket, and launches and terminates the GPU hosts: bare-metal spot g4dn.metal (eight T4) and g5g.metal (two T4G) instances, on demand when spot is refused. Each host boots an image with its GPUs bound to vfio-pci and runs `fcvm fleet agent`, which dials out to the coordinator and runs one fcvm VM per slot, plus the phones, Windows sandboxes, Minecraft servers, potato players and the Starts board. With no active viewer for 10 minutes, or no new one for an hour, the coordinator terminates every host and EC2 tile and only it keeps running; the next visitor, after a Cloudflare Turnstile check, or the page's Wake button, wakes the fleet. A tile's stream goes straight from the VM to the browser over a WebSocket with TLS ending in the VM: over IPv6 each slot has its own address and an AAAA record, and over IPv4 the host's agent routes each connection by its TLS server name. The page is a Next.js app on Cloudflare Workers. After every staging deploy, and daily, `fleet/coord/stage-smoke.py` checks every running tile of the wall, phones, Windows, Minecraft, potato and Starts modes over IPv4 and IPv6 from public DNS to the first real payload (a decoded frame, a Minecraft map, a verified catch or a verified VM record); Pages is not in it. [docs/fleet/ARCHITECTURE.md](docs/fleet/ARCHITECTURE.md) has the design.

---

## Snapshot & Clone Workflow

Snapshot a running VM and restore clones from it. A clone's memory comes either from a memory server (`snapshot serve`, which pages memory in over userfaultfd and replays the pages earlier clones touched) or straight from the snapshot's memory file (`snapshot run --snapshot`, where clones share clean pages through the host page cache and no server runs).

```bash
# 1. Start a baseline VM
./fcvm podman run --name baseline nginx:alpine

# 2. Snapshot it (pauses briefly, then resumes)
./fcvm snapshot create baseline --tag nginx-warm

# 3. Start memory server (serves pages on demand)
./fcvm snapshot serve nginx-warm

# 4. Clone (PERFORMANCE.md: snapshot load 9.08 ms, full clone cycle 611 ms, on average)
./fcvm snapshot run --pid <serve_pid> --name clone1
./fcvm snapshot run --pid <serve_pid> --name clone2

# Or clone from the snapshot's memory file, with no server
./fcvm snapshot run --snapshot nginx-warm --name clone3

# One-shot: clone, run command, cleanup
./fcvm snapshot run --pid <serve_pid> --exec "curl localhost"
```

A clone's disk is a copy-on-write copy of the snapshot's, and Linux caches a file by its
inode, so the clone's reads start with nothing in memory, even right after a `snapshot
import` has left the whole disk there. `snapshot run --snapshot <TAG> --take-cached-disk`
gives the clone the snapshot's own file and leaves the snapshot the copy. Use it on a host
that restores a snapshot once. The clone keeps a copy, with a warning, while another command
uses the snapshot, when another user owns the disk, or when the snapshot is in a btrfs
subvolume of its own, where fcvm puts it on btrfs when it can. On overlayfs, as in most
containers, there are no subvolumes and the exchange works.

A clone inherits the snapshot's port mappings, host address included. An address and
port belong to one VM at a time, so a clone of a VM published on a host address fails
to start with "Address already in use" while its source or another clone runs.
`snapshot run --publish` replaces the mappings with the ones given, in the grammar of
`podman run --publish`:

```bash
# The baseline publishes guest port 80
./fcvm podman run --name web --publish 8080:80 nginx:alpine
./fcvm snapshot create web --tag web-warm

# Inherits 8080:80, on the clone's own per-VM IP
./fcvm snapshot run --snapshot web-warm --name clone1
# Publishes guest port 80 on 127.0.0.1:9090 and nowhere else
./fcvm snapshot run --snapshot web-warm --name clone2 --publish 127.0.0.1:9090:80
```

Each mapping's guest port and protocol must be one the snapshot published, because a
guest restored from memory keeps the port setup it booted with. Anything else is refused
before the clone starts, with the snapshot's guest ports in the error. A bridged clone
listens on its veth address and ignores an IPv4 HOSTIP, as `podman run` does. `fcvm ls --json` shows the
mappings a clone uses in `config.port_mappings`. The flag is in no snapshot key: with
`--network routed`, one snapshot serves a clone on `--publish '[::]:80:80'` (port 80 on
every host address) and clones on their per-VM IPs.

A routed clone's IPv6 address comes from the host that runs it, as for `podman run`:
from `snapshot run --ipv6-prefix` (also read from `FCVM_IPV6_PREFIX`), in the forms
`podman run --ipv6-prefix` takes, and otherwise from the host's own /64. The prefix the
snapshot was created under is never used, so a clone on another host, or on a host whose
routed prefix changed, gets an address the network routes to it. On a host with no
routable /64 of its own, set the variable. Other network modes ignore it.
`snapshot run --ipv6-address` gives a routed clone that address instead of a derived one,
under the rules `podman run --ipv6-address` follows; fc-agent swaps it in for the
snapshot's address on restore. The address is in no snapshot key.

A clone also takes the restoring host's identity before its `--on-restore` hook runs.
`snapshot run --host-ipv6 <ADDR>` (also read from `FCVM_HOST_IPV6`) replaces the host
identity address the guest was booted with (`podman run --env HOST_IPV6=<ADDR>`) on lo,
and on eth0 outside routed mode; without it the guest holds none. A disk-only snapshot's
cold boot, and the relaunch of a clone whose guest reboots, get the same address as their
`HOST_IPV6`. A `podman run` cache hit passes its own `HOST_IPV6`, which is not in the
pre-start snapshot key, and the container the clone launches is given that value too. A
startup snapshot's container already runs with one, so the startup snapshot's name
carries it. The guest's resolv.conf is rewritten with the resolvers and search domains a
boot on the restoring host would give it, unless the snapshot was made with `--dns`; a
restore that cannot write it fails. A running container that has the guest's list gets the
new one too. A container with a resolv.conf of its own, or with other name servers in it,
keeps what it has.

### Building a Snapshot Without Leaving a VM Behind

`podman prepare` takes the same arguments as `podman run`, boots one disposable VM,
waits for the container to report healthy, installs the startup snapshot, and reaps
every host resource. It prints one JSON line and exits; there is no VM to clean up.

```bash
# Build (or verify) the snapshot, then address it by name
./fcvm podman prepare --name golden --tag nginx-warm nginx:alpine
{"status":"prepared","cache":"created","snapshot_key":"nginx-warm",
 "content_key":"a1b2c3d4e5f6-startup","snapshot_type":"user",
 "generation_id":"...","config_digest":"..."}

./fcvm snapshot serve nginx-warm
./fcvm snapshot run --pid <serve_pid> --name clone1
```

The snapshot is keyed by the content of the arguments. Change the image or the VM
shape and the next `prepare` rebuilds; change the image behind a tag that keeps the
same reference and use `--force`. Without `--tag` the snapshot is installed under its
content key as cache, which `snapshots prune` reclaims; with `--tag` it is a user
snapshot that survives a prune.

Before it prints its record, `prepare` restores a snapshot that has no recorded working
set once through a memory server and tears the clone down, which records the pages a
restore touches. The first restore that follows replays them instead of faulting each one
in. `--no-record-working-set` skips that restore.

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

### Disk-Only (Cold-Boot) Clones

`--disk-only` captures just the disk, with no vCPU pause and no memory image. The guest
filesystem is frozen (`fsfreeze`) for crash consistency, the disk is copied with a btrfs
reflink, and the guest resumes. Clones cold-boot fresh from the captured disk: the
container storage and writable layer are preserved, the container restarts, and
per-machine identity (machine-id, SSH host keys) is regenerated.

```bash
./fcvm snapshot create --pid <vm_pid> --tag my-app --disk-only
./fcvm snapshot run --snapshot my-app --name clone1   # cold boot, no memory restore
```

This is also the stop→start lifecycle: capture, shut the VM down, start again later
from the captured disk. The guest takes the same path as in an in-place reboot: storage preserved, container
restarted, identity regenerated.

### Giving the Parent's Memory Back (`--consume-parent`)

`snapshot create --full --stop --consume-parent` gives the parent snapshot's memory file
back to the store while the new one is written, for a store without room for two memory
files of a large VM. It works only for a VM restored through fcvm's own memory server in
copy mode:

```bash
FCVM_FORCE_UFFD=1 FCVM_UFFD_MODE=copy ./fcvm snapshot run --snapshot big --name big1
./fcvm snapshot create --pid <big1 pid> --tag big2 --full --stop --consume-parent
```

A clone restored the default way (`snapshot run --snapshot TAG`, whose memory maps the
snapshot's file) and a clone of a separate `snapshot serve` are refused, with the reason,
before anything is saved, and the VM is left running.

### In-Place Reboot

A guest `reboot` does not terminate the VM. The host relaunches the configured hypervisor backend
against the same disk, network, and listeners (the fcvm process and its PID stay
the same), and the guest comes back as a disk-only clone's cold boot does:
storage preserved, container restarted, identity regenerated. A guest `poweroff`
still terminates the VM normally.

### Container Image Cache

The first run of an image and VM shape boots cold, loads the image, and saves a pre-start snapshot before the container starts. Later runs with the same key restore that snapshot instead of booting and loading the image again. `--no-snapshot` (or `FCVM_NO_SNAPSHOT=1`) runs without the cache, and `fcvm snapshots ls` and `fcvm snapshots prune` list and remove what it holds.

```bash
./fcvm podman run --name web1 nginx:alpine   # First run: pulls image, creates cache
./fcvm podman run --name web2 nginx:alpine   # Second run: restores from cache
```

### Startup Snapshots

A run can snapshot its running container the first time it is healthy, so the next
identical run (same image, command, environment and volumes; the name and labels may differ)
restores the container already running instead of starting it with `podman run`. A run asks
for this with `--startup-snapshot`, or with `--health-check`, which also decides when it is
healthy. Otherwise healthy is podman's healthcheck for an image that defines one, and the
container's start for one that does not:

```bash
./fcvm podman run --name web1 --startup-snapshot nginx:alpine
# First run: starts the container, then snapshots it running
./fcvm podman run --name web2 --startup-snapshot nginx:alpine
# Second run: restores with the container already running

./fcvm podman run --name web --health-check http://localhost/ nginx:alpine
# Snapshots once the app answers, not just once the container started
```

It is off for a plain `podman run` because every run restored from the snapshot continues
the same container: whatever the app made when it started (keys, IDs, random seeds, a
registration with a server) is shared by all of them, and output written before the snapshot
is not repeated. A run that does not ask also does not restore a startup snapshot that another
run left under the same key. `fcvm serve` passes `--startup-snapshot`, since its sandboxes of
one image are identical by design.

With `--balloon`, the startup snapshot is kept per target, because the app initialized under that target. Runs that differ only in the target still share the pre-start snapshot. A run whose target `fcvm balloon` changed before the app turned healthy saves no startup snapshot, and `podman prepare` fails.

### Working-Set Replay

A memory server (`snapshot serve`) records which pages each clone faults in during its first 300 s (`--uffd-prefetch-record-window`) and keeps the union beside the snapshot's memory file. Every later clone gets those pages copied in from the moment it connects, while its guest already runs, instead of taking one fault per page. The bytes always come from the snapshot itself, so a missing or stale record only means demand paging. In copy mode (the default `--uffd-mode`) each replayed page is a private copy in each clone, so replay trades memory for start-up latency: `--uffd-prefetch-max-mib` bounds it per clone and `--uffd-prefetch off` turns it off. `--uffd-mode minor` instead maps clean pages from one shared memory file that every clone of the server uses. `snapshot create --inherit-working-set` gives a snapshot of a restored clone its parent's recorded set.

---

## Interactive Mode & TTY

fcvm supports `-i` and `-t` flags just like docker/podman:

```bash
./fcvm podman run --name shell -it alpine:latest sh          # Interactive shell
./fcvm podman run --name editor -it alpine:latest vi /tmp/x   # Full-screen apps work
./fcvm exec --name web -it -- sh                              # Shell in a running container
echo "data" | ./fcvm podman run --name pipe -i alpine:latest cat  # Pipe stdin
```

`fcvm exec` follows `podman exec`: byte-exact output with stdout and stderr kept apart, the command's exit code (128+N for a signal, 127 for a missing command, 126 for one that cannot run, 125 when fcvm itself fails), end of input on `-i`, and a PTY that tracks the terminal's size on `-t`.

```bash
tar c src | ./fcvm exec --name web -i -- tar x -C /tmp         # Pipe into a command; it sees end of input
./fcvm exec --name web -e KEY=value -w /tmp -u nobody -- env     # Environment, directory, user
./fcvm exec --name web --env-file prod.env -- printenv           # KEY=VALUE lines; -e wins over the file
./fcvm exec --name web -d -- long-running-job                    # Start it and return
```

Where fcvm differs on purpose, such as killing a guest command when its `fcvm exec` dies, [DESIGN.md](DESIGN.md#differences-from-podman-exec) lists it.

---

## Nested Virtualization

fcvm supports VMs inside VMs on ARM64 with FEAT_NV2 (Graviton3+).

```bash
# Setup (one-time, from the checkout): builds and installs the host kernel
make install-host-kernel && sudo reboot

# Outer VM with nested kernel
sudo ./fcvm podman run --name outer --network bridged \
    --kernel-profile nested --privileged \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    --map "$(pwd)":/opt/fcvm nginx:alpine

# Inner VM (inside outer)
sudo ./fcvm exec --pid <outer_pid> --vm -- \
    /opt/fcvm/fcvm podman run --name inner --network bridged alpine:latest echo "nested!"
```

A `--kernel-profile nested` VM started with no `--mem` gets 2048 MiB (the profile's
`default_mem_mib`): an inner VM of the default 1024 MiB is anonymous memory in the outer one,
so the outer VM needs room for it and for what it runs itself. Give the outer VM more for a
larger inner VM or several.

L1 through L4 work. FUSE at L2 is 2.2x to 7.0x slower than at L1 (PERFORMANCE.md). See [NESTED.md](NESTED.md) for the host kernel build, the measurements per level and the tests.

---

## ComputeSDK API

`fcvm serve` starts an HTTP server implementing the ComputeSDK gateway protocol:

```bash
./fcvm serve --port 8090
```

```typescript
import { ComputeSDK } from 'computesdk';

const sdk = new ComputeSDK({ provider: 'fcvm', apiKey: 'local', gatewayUrl: 'http://localhost:8090' });
const sandbox = await sdk.sandbox.create({ runtime: 'python' });
const result = await sandbox.runCode('print("hello")');
await sandbox.destroy();
```

<details>
<summary>API endpoints and curl examples</summary>

**Gateway** (sandbox lifecycle):

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/v1/sandboxes` | Create sandbox |
| `GET` | `/v1/sandboxes` | List sandboxes |
| `GET` | `/v1/sandboxes/{id}` | Get sandbox |
| `DELETE` | `/v1/sandboxes/{id}` | Destroy sandbox |

**Sandbox daemon** (per-sandbox):

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/s/{id}/run/code` | Run code |
| `POST` | `/s/{id}/run/command` | Run shell command |
| `GET/POST` | `/s/{id}/files` | List or create files |
| `GET/HEAD/DELETE` | `/s/{id}/files/*` | Read, test or delete a file |
| `GET` | `/s/{id}/health`, `/s/{id}/ready` | Sandbox health and readiness |
| `POST` | `/s/{id}/terminals` | Create terminal |
| `GET` | `/s/{id}` | WebSocket terminal |

```bash
# Create sandbox, run code, destroy
curl -s -X POST localhost:8090/v1/sandboxes -H 'Content-Type: application/json' -d '{"runtime":"python"}' | jq .
curl -s -X POST localhost:8090/s/<id>/run/code -H 'Content-Type: application/json' -d '{"code":"print(42)"}' | jq .
curl -s -X DELETE localhost:8090/v1/sandboxes/<id> | jq .
```

Runtimes: `python` (python:3.12-slim), `node` (node:22-slim), `ruby` (ruby:3.3-slim), `go` (golang:1.23-alpine), or any other image name, which is used as given.

</details>

---

## Network Details

### Rootless Architecture

Uses [pasta](https://passt.top/) (from the passt project) with a Linux bridge for L2 forwarding between pasta and the VM. Pasta uses splice(2) zero-copy L4 translation. IPv6 is enabled automatically when the host has a global IPv6 address (auto-detected; no flag needed).

Host services are reachable from VMs via pasta gateways: `10.0.2.2` (IPv4) and `fd00::2` (IPv6).

#### Without pasta (`--rootless-stack tun`)

`--rootless-stack tun` (or `FCVM_ROOTLESS_STACK=tun`) runs a rootless VM with no pasta process, for hosts where pasta is not available or not wanted:

- Guest TCP goes over vsock to fcvm's egress proxy, as it does under pasta.
- Every other packet the guest sends beyond its namespace is routed to a TUN device in the namespace, which fcvm reads. fcvm carries UDP (DNS included) and ICMP echo, sending each flow from a socket on the host, so the traffic carries the host's own address. It drops and counts every other protocol, IPv4 fragments and IPv6 packets with extension headers.
- The namespace's kernel answers ARP and neighbour solicitations for the gateways with the bridge's pinned MAC, and forwards between the bridge and the TUN. The bridge has a fixed link-local address, `fe80::fc:ff:fe00:201`, added without duplicate detection: a reply from the TUN carries an address the namespace does not have, and the kernel sources its solicitation for the guest from the link-local address, or sends none without one. Nothing outside the VM's user and network namespaces changes: no host netfilter rule, no host sysctl, no root.
- The gateways stand for the host's loopback, as under pasta: TCP to `10.0.2.2` reaches 127.0.0.1, or ::1 when 127.0.0.1 refuses; `fd00::2` reaches ::1, for UDP as well. Gateway TCP goes through the egress proxy, as all other guest TCP does, so a connection to a closed host port is accepted and then closed rather than refused, and an open one ends at `snapshot create` (whose vsock reset ends every proxied connection). Under pasta, pasta carries gateway TCP, and neither applies.
- The guest's addresses, routes and MTU are the same under both stacks, so a snapshot made under one restores under the other, and the stack is not part of the snapshot key.
- The guest's echo requests go out through unprivileged ping sockets, which the host's `net.ipv4.ping_group_range` must allow for the user running fcvm (it covers IPv6 too). A host whose range excludes that user drops them, and fcvm logs one warning naming the sysctl; `sudo sysctl -w net.ipv4.ping_group_range="0 2147483647"` allows every group.
- `--publish` works as under pasta, with fcvm forwarding the ports instead of pasta. fcvm listens on the mapping's host address (the VM's loopback address when it names none) and reaches the guest through sockets the namespace holder makes in the namespace: a connection per TCP client connection, and for UDP a socket per client address, which closes after 180 s with no datagram either way (at most 4,096 a port). The guest sees each client come from the bridge, `10.0.2.1`, or `fd00::1` for a mapping on an IPv6 address. `--publish-limit-per-source` applies to the TCP mappings, as in routed mode.
- The namespace pool (below) lends TUN namespaces when it is started with `--rootless-stack tun` (or `FCVM_ROOTLESS_STACK=tun`). A clone in a pooled namespace runs its own forwarder, as one that built its namespace does.

#### Limiting which host ports a guest reaches (`--host-loopback-ports`)

A rootless guest reaches every service the host runs, on the gateways and on the host's own addresses. `--host-loopback-ports` limits it to the ports you name, for a guest that runs code you do not trust:

```bash
fcvm podman run --name ci --rootless-stack tun --host-loopback-ports 8080,9000 <image>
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

#### Recycled namespaces (`fcvm netpool serve`)

Building and destroying a rootless namespace holds the kernel's `rtnl_mutex`, one lock for the whole host, for milliseconds. A host that starts and stops many clones can keep a pool of namespaces instead: a clone's start then takes a namespace in under a millisecond, and the cleaning happens after the clone has stopped. The pool cleans 114 to 120 namespaces a second (`bench/start-rate/pieces/RESULTS.md`, changelog 7), so that is the rate of starts and stops it sustains; it does not yet raise the rate above building namespaces afresh.

```bash
fcvm netpool serve --slots 2000 &     # one per user and data directory; SIGTERM stops it
fcvm snapshot run --snapshot my-snapshot --name clone1   # takes a pooled namespace when one is free
fcvm netpool stats                    # {"ready":1999,"leased":1,"grants":1,"recycled_grants":0,...}
```

- A restored clone with no published port takes a pooled namespace when a pool runs and one is free, and gives it back when its VMM has exited. The pool has the namespace's pasta drop the VM's flows, removes what the VM left, and checks the namespace against a fingerprint taken when it was built; one that differs is destroyed and built again.
- A pooled namespace's TAP stays attached by the pool, and the clone's Firecracker uses it through a descriptor it inherits, so a start and a stop change no link. That takes the Firecracker `fcvm setup` builds; a snapshot that restores with an older binary, and a Cloud Hypervisor clone, are not pooled.
- A clone with `--publish`, a cold boot (`podman run`), and any clone when no pool runs or none is free build their own namespace, as before.
- `fcvm netpool serve --rootless-stack tun` keeps TUN-stack namespaces, for clones run with `--rootless-stack tun`. The pool runs no forwarder: each clone runs its own over the namespace's TUN and stops it before giving the namespace back. A clone takes a namespace only from a pool on its own stack.
- Every holder and pasta of a pool is the pool's child. If the pool dies they die with it, and the clones in its namespaces exit with an error.
- A clone's state records its namespace as `netpool: {slot, generation}`; a generation of 2 or more is a recycled namespace.

### Routed Architecture

Connects VMs directly to the host via a veth pair with native IPv6 routing and no userspace proxy. Each VM gets a unique IPv6 derived from the host's /64 subnet. Requires a host with a global IPv6 address (e.g., AWS VPC with IPv6 enabled).

```
Host                            Namespace
eth0 (/64 subnet)
  |
veth-host ←──veth pair──→ veth-ns
  (proxy NDP)                 |
                           br0 (10.0.2.1/24, fd00::1/64)
                               |
                           tap-vm → microVM (10.0.2.100, unique IPv6)
```

### Egress Proxy

In rootless mode, outbound IPv4 TCP goes through a transparent egress proxy that multiplexes all connections over a single vsock. No configuration needed. In routed mode, all traffic goes over native IPv6, with no proxy.

fcvm dials at most 64 destinations at once, and further connections wait for their turn, so a guest that opens thousands in a second does not flood the network of a container that fcvm runs in. A dial that gets no answer for 250 ms goes on without its turn, and one that has waited 10 s goes on without waiting for one.

### Host Service Access

VMs can reach host services via gateway addresses (not `127.0.0.1`, which is the VM's own loopback):

| From VM | Reaches Host | Mode |
|---------|-------------|------|
| `10.0.2.2` | `127.0.0.1` (IPv4) | Rootless |
| `fd00::2` | `::1` (IPv6) | Rootless |

fcvm auto-forwards `http_proxy`/`https_proxy` from host to VM as part of the boot plan, delivered via the configured backend's metadata transport (Firecracker: MMDS; Cloud Hypervisor: the host-served vsock boot-plan on port 4995).

### Port Forwarding

`--publish` binds to a per-VM IP, not `0.0.0.0`. Use `./fcvm ls --json` to find the IP:
- **Rootless**: `config.network.loopback_ip` (e.g., `curl 127.0.0.2:8080`)
- **Bridged**: `config.network.host_ip` (e.g., `curl 172.30.0.1:8080`)
- **Routed**: `config.network.loopback_ip` (same as rootless)

A mapping can name the host address to listen on instead: `--publish 127.0.0.1:8080:80`,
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

## Prerequisites

**Hardware:**
- Linux with `/dev/kvm`: bare metal or nested virtualization
- AWS: c6g.metal (ARM64) or c5.metal (x86_64)

**Dependencies:**
- Rust 1.100.1 (pinned by `rust-toolchain.toml`, which also adds the musl targets fc-agent is built for)
- Firecracker: `fcvm setup` installs the build of the commit that `[firecracker]` in `rootfs-config.toml` pins (a branch of ejc3/firecracker), from a published build or from source. PATH is never searched; `FCVM_FIRECRACKER_BIN` names another binary instead
- Cloud Hypervisor (only if using `--hypervisor cloud-hypervisor`): `fcvm setup --cloud-hypervisor` builds the commit that `[cloud_hypervisor]` in `rootfs-config.toml` pins (upstream main with two patches, on a branch of ejc3/cloud-hypervisor), and fcvm runs that build and no other. `FCVM_CLOUD_HYPERVISOR_BIN` names another binary instead; it has to take the restore options fcvm passes (`memory_restore_mode=copyonwrite`, in releases from v54.0, and `clock_restore_mode=preserve`, on upstream's main since 2026-11-23 and in no release up to v55.0). `cloud-hypervisor` on PATH is used only with a config that has no `[cloud_hypervisor]` section. A snapshot restores only on the Cloud Hypervisor build that wrote it
- For rootless: nothing to install. `fcvm setup` builds the pasta (passt) commit `[pasta]` pins, with fcvm's patches, and rootless VMs use that binary
- For bridged: sudo, iptables, iproute2
- For routed: sudo, iproute2, host with global IPv6 /64 (ip6tables also needed unless `--ipv6-prefix` is set), and `net.ipv6.conf.all.forwarding=1` (fcvm refuses routed mode without it)
- For setup: qemu-utils, e2fsprogs, btrfs-progs (the store), busybox-static and cpio (the initrd), and podman and skopeo, which also export a run's container image unless the image is given as a file (see [Image Delivery Modes](#image-delivery-modes))
- `fcvm setup` builds the static libseccomp pinned in `[libseccomp]` for the Firecracker build to link, into the assets directory; nothing is installed on the host

**Storage:** btrfs at `/mnt/fcvm-btrfs`. `sudo fcvm setup` uses the host's btrfs when `/mnt/fcvm-btrfs` or its parent is on one, and otherwise creates a sparse loopback image as large as the filesystem that holds it

<details>
<summary>Full setup for Ubuntu/Debian</summary>

```bash
# Install dependencies
sudo apt-get update && sudo apt-get install -y \
    fuse3 libfuse3-dev libclang-dev clang musl-tools \
    iproute2 iptables qemu-utils e2fsprogs btrfs-progs \
    podman skopeo busybox-static cpio zstd uidmap jq \
    flex bison bc libelf-dev libssl-dev   # a local kernel build, when a release is absent

# Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# System configuration
sudo usermod -aG kvm $USER                 # takes effect at the next login
sudo sysctl -w vm.unprivileged_userfaultfd=1
sudo chmod 666 /dev/userfaultfd            # rootless snapshot restores open it
echo "user_allow_other" | sudo tee -a /etc/fuse.conf
sudo sysctl -w kernel.unprivileged_userns_clone=1
sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0  # Ubuntu 24.04+; host-wide, so use a dedicated host
sudo sysctl -w net.ipv4.ping_group_range="0 2147483647"  # guest ping through the TUN forwarder
sudo sysctl -w net.ipv4.conf.all.forwarding=1
# Routed networking. If the kernel itself takes the uplink's IPv6 default route from
# router advertisements (accept_ra=1), turning forwarding on makes it ignore them and
# the route expires, so set accept_ra=2 on the uplink first:
#   sudo sysctl -w net.ipv6.conf.<uplink>.accept_ra=2
# systemd-networkd handles advertisements itself (the kernel's accept_ra is 0) and keeps
# its route either way.
sudo sysctl -w net.ipv6.conf.all.forwarding=1

# For bridged networking only:
sudo mkdir -p /var/run/netns
sudo iptables -P FORWARD ACCEPT
```

See [`Containerfile`](Containerfile) for the complete dependency list used in CI.

</details>

---

## CLI Reference

| Command | Description |
|---------|-------------|
| `fcvm setup` | Download the kernel, install the pinned Firecracker and pasta, and create the rootfs (5 to 10 minutes the first run, then cached) |
| `fcvm setup --cloud-hypervisor` | Build the Cloud Hypervisor backend binary (content-addressed, on demand) |
| `fcvm podman run` | Run container in a microVM (backend selected with `--hypervisor`, default `firecracker`) |
| `fcvm podman prepare` | Build and verify a startup snapshot, then reap the VM that produced it (`--tag`, `--force`) |
| `fcvm exec` | Execute command in running VM/container |
| `fcvm balloon` | Print a VM's balloon target and size as one JSON line; with a MIB argument, set the target first |
| `fcvm ls` | List running VMs (`--json` for JSON) |
| `fcvm paths` | Print the state and data directories this binary uses (`--json`: one JSON object, `state_dir` and `data_dir`) |
| `fcvm snapshot create` | Snapshot a running VM (a clone only once its restore is acknowledged; `--await-restore` waits for that). `--overlay` saves only what a clone changed in its snapshot, packed, for a host that has that snapshot |
| `fcvm snapshot serve` | Start a memory server (userfaultfd) that clones restore through, with working-set replay |
| `fcvm snapshot hold` | Keep the memory of an imported snapshot on this host, with no VM running, for `snapshot run --memory-base` |
| `fcvm snapshot run` | Clone from snapshot (`--publish` chooses where its ports listen, `--memory-from <SOCK>` takes the memory from a socket while the VM runs, `--memory-base <FILE>` runs on memory that `snapshot hold` keeps, `--record-disk-reads <FILE>` lists which parts of its disks the VM uses) |
| `fcvm snapshot export` | Write a Firecracker snapshot as one archive, with the image disk and the pmem images it reads, to stdout or `--output <FILE>` |
| `fcvm snapshot check` | Say whether this fcvm can restore a snapshot, from its `config.json` alone (`--config <FILE>`, or `-` for stdin), before anything else of it is fetched |
| `fcvm snapshot import` | Install the snapshot in an archive that `snapshot export` wrote, and the image disk and pmem images this host lacks, from stdin, `--input <FILE>`, `--input-socket <SOCKET>`, or an unpacked copy in `--input-dir <DIR>`, whose memory can follow later (`--memory-arrives`). `--overlay <DIR> --on <SNAPSHOT> --tag <NAME>` installs what `snapshot create --overlay` saved |
| `fcvm snapshot ls` | List running memory servers |
| `fcvm snapshots ls`, `delete`, `prune` | List stored snapshots, delete one, or delete the cache's (`prune --all` deletes user snapshots too) |
| `fcvm serve` | Start the ComputeSDK HTTP API server (`--port`, default 8090) |
| `fcvm netpool serve` | Keep `--slots` rootless network namespaces and lend them to restored clones, one after another |
| `fcvm netpool stats` | Print the running pool's namespaces by state and its counters as one JSON line |
| `fcvm vm run` | Boot a raw VM with no container and no fc-agent from UEFI firmware and a disk image, on Cloud Hypervisor (`--guest windows`, x86_64 only); Remote Desktop is reached through the VM's `rdp.sock` |
| `fcvm gpu scrub`, `status`, `spares` | Clear a GPU's memory between VMs, show each GPU's scrubs and quarantine, manage the hugepage files GPU restores use |
| `fcvm fleet` | The control plane of the [demos](#demos): `coord`, `agent`, `aggregate`, `starts-demo` and others |
| `fcvm completions <SHELL>` | Print shell completions |

**Key `podman run` flags:**
```
--name <NAME>         VM name (required; unique among running VMs)
--network <MODE>      rootless (default), bridged, or routed
--publish <[IP:]H:G>  Port forward (e.g., 8080:80, '[::]:80:80')
--map <H:G[:ro]>      Volume mount (e.g., /data:/data:ro); :ro is read-only in the guest and follows the host
--env <K=V>           Environment variable
-i / -t / -it         Interactive / TTY / both
--setup               Auto-setup if assets missing (rootless only)
--health-check <URL>  Plain http:// URL that decides healthy; also asks for a startup snapshot once it passes
--startup-snapshot    Snapshot the running container at its first Healthy (off by default)
--cpu <N> --mem <MB>  vCPUs (default 2, at most 32) and MiB (default 1024; 2048 with --kernel-profile nested); "unlimited" takes the host's
--hugepages           Use 2MB hugepages (pre-allocate pool first)
--guest-thp <MODE>    Guest transparent huge pages: always, madvise or never (default: the guest kernel's); applied at boot and at every restore, not in the snapshot key, inherited by `snapshot run`
--balloon <MIB>       Balloon device target; runs that differ only in the target share the pre-start snapshot
--free-page-reporting Guest reports freed memory and the host takes it back (needs --balloon, Firecracker only, not with --hugepages; the run fails if the guest refuses it; in the snapshot key)
--drive-queues <N>    Queues of each drive, each served by a host thread (default: one per vCPU; at most --cpu; Firecracker only, 1 elsewhere; in the snapshot key)
--privileged          Allow device access and mknod in container
--image-mode <MODE>   overlay (default; btrfs with a btrfs kernel profile), btrfs, or archive
--portable-volumes    Path-hash inode numbers in the guest (snapshots restore held inodes by path either way)
--rootfs-size <SIZE>  Minimum free space on rootfs (default: 10G)
--no-snapshot         Disable automatic snapshot creation
--hypervisor <VMM>    firecracker (default) or cloud-hypervisor
--kernel-profile <P>  A kernel profile from rootfs-config.toml: nested, btrfs, gpu, phone
--disk <H:G[:ro]>     Extra raw disk image; read-write disks block snapshots
--disk-dir <D:G[:ro]> Extra disk built as ext4 from a host directory
--pmem <IMG:G:ro>     Read-only ext4 image over virtio-pmem with DAX, shared by clones through the page cache (Firecracker only)
--nfs <H:G[:ro]>      Share a host directory over NFS
--gpu <PCI_ADDRESS>   Pass a vfio-pci bound device, such as a GPU, through (needs --kernel-profile gpu; attached at restore, so GPU and non-GPU runs share a snapshot)
--confine             Run the VMM with no capabilities and a syscall allowlist (see Confining the VMM)
--no-swap             memory.swap.max=0 on the VM's cgroup
--ipv6-prefix <PREFIX>  Routed mode's prefix, a CIDR up to /120 or a bare /64 (skips auto-detect and MASQUERADE; also read from FCVM_IPV6_PREFIX)
--ipv6-address <ADDR>   Routed mode only: the VM's address, inside the prefix in use, instead of a derived one
--publish-limit-per-source <N>  Routed mode only: close a published port's client, without a byte, while its source (IPv4 address or IPv6 /64) holds N connections on the VM's published ports; the host's loopback, private and link-local sources are not counted (also `snapshot run`)
```

Run `fcvm --help` or `fcvm <command> --help` for full options.

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `FCVM_DATA_DIR` | `/mnt/fcvm-btrfs` | Base directory for all data |
| `FCVM_RUNTIME_DIR` | `/run/fcvm-<uid>` if it exists or as root, else `<data_dir>/run` | Base directory under which each data directory keeps its VM states and namespace pool, in a subdirectory named from the data directory's path (`paths.runtime_dir` in the config). `sudo fcvm setup --runtime-dir` makes `/run/fcvm-<uid>` (tmpfs: faster starts) and installs `/etc/tmpfiles.d/fcvm-<uid>.conf`, which makes it at every boot; remove that file to undo. Every process that uses a data directory must see the same directory: a container with its own `/run` needs a base named here, and fcvm refuses a data directory whose runtime directory it cannot see. `fcvm ls --runtime-dir` prints where a data directory's states are |
| `FCVM_NO_SNAPSHOT` | unset | `1` to disable snapshot creation (same as `--no-snapshot`) |
| `FCVM_NO_WRITEBACK_CACHE` | unset | `1` to mount read-write `--map` volumes without the FUSE writeback cache, so every write goes to the host as it is made and the guest takes a file's size and mtime from the host even while a guest process has it open for writing. Read-only maps never use that cache, and a run with no read-write map is the same run with or without it |
| `FCVM_SNAPSHOT_CONCURRENCY` | `10` | Max concurrent snapshot creations |
| `FCVM_UFFD_MAX_CLONES` | `256` | Clones one `fcvm snapshot serve` will accept. They share that server's failure and fairness domain, so raising it widens the blast radius. Running two serve processes with half the clones each halves what one crashed or overloaded handler takes down |
| `FCVM_SWEEP_EVERY_MS` | unset | How often a start sweeps for what killed fcvm processes left, as `name=milliseconds` pairs separated by commas. The sweeps are `state` (VM states, 60 s), `reclaim` (owner records, 1 s), `cgroup-scopes` (per-VM cgroups, 5 s) and `routed-leases` (routed IPv6 address leases, 5 s); `*` names every sweep not named. `0` makes every start sweep, which costs each start a pass over every VM running |
| `FCVM_CGROUP_PARENT` | `fcvm.slice` | Parent, below the cgroup2 root, of the cgroup each VM and memory server runs in; `none` keeps fcvm in the cgroup it was started in. Unset, an unprivileged fcvm puts `fcvm.slice` inside the cgroup delegated to it. See [A VM's own cgroup](#a-vms-own-cgroup) |
| `FCVM_CLOUD_HYPERVISOR_BIN` | unset | Path to a `cloud-hypervisor` binary to run instead of the build `[cloud_hypervisor]` pins |
| `FCVM_FIRECRACKER_LOG_LEVEL` | `Info` | Level of Firecracker's own per-VM `firecracker.log`: `Error`, `Warning`, `Info` or `Debug`. Below `Debug` the log is in the VM's runtime directory (tmpfs) and fcvm keeps its last 1 MiB. `Debug` adds one line per vsock packet, which is gigabytes an hour under FUSE-over-vsock volumes, so at `Debug` the log is in the VM's disk directory on the store and kept whole. With `FCVM_KEEP_FIRECRACKER_LOG` set, teardown copies the log's last 16 MiB to `/tmp/fcvm-firecracker-<vm_id>.log`; unset, it copies nothing |
| `FCVM_FIRECRACKER_RESOLVE_TTL_SECS` | `3600` | How long a cached firecracker-fork resolution stays valid before a launch re-queries the remote; `0` forces a query every launch |
| `FCVM_CONFINE` | config | `required` confines every VMM this host starts (see [Confining the VMM](#confining-the-vmm---confine)); it can tighten the config's `[confine] mode`, never loosen it |
| `FCVM_CONFINE_SECCOMP` | `enforce` | `log` allows a confined VMM the syscalls its allowlist does not list and has the kernel record each one, to check a workload before enforcing. It restricts nothing, so `fcvm ls` shows the layer as `seccomp-log`, every such start warns, and a host whose config has `[confine] mode = "required"` refuses it unless the config also has `allow_seccomp_log = true` |
| `RUST_LOG` | `warn` | Logging level (`info`, `debug` for verbose) |

**Firecracker branch resolution.** A Firecracker that `[firecracker]` or a kernel profile
pins by `commit` (the default config does) is found with no network access. One that names
only a branch is built from the branch's head, which a launch resolves with `git ls-remote`
at most once per `FCVM_FIRECRACKER_RESOLVE_TTL_SECS`, caching the answer in
`<assets_dir>/firecracker/<profile>-<identity>.resolved.json`. `fcvm setup` always queries
the remote and rewrites that file, so a rebuilt branch takes effect at once. `<binary>
--version` probes are cached by the binary's path, mtime and size, so a rebuilt binary is
checked again.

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

### A VM's own cgroup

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

### Image Delivery Modes

| Mode | Flag | Description |
|------|------|-------------|
| **Overlay** (default) | `--image-mode overlay` | Pre-built ext4 image, mounted as `additionalImageStore` |
| **Btrfs** | `--image-mode btrfs` | Native btrfs subvolumes, reflink-copied per VM |
| **Archive** | `--image-mode archive` | Docker tar archive, `podman load` at boot (slowest) |

An image can also be given as a file, and then the host needs no podman. `docker-archive:FILE`
is what `podman save` writes; the guest loads it at boot. `podman-store:FILE` is an ext4 image of
a podman store (`overlay/`, `overlay-images/`, `overlay-layers/`) that holds one image; the guest
mounts it, as in overlay mode, and loads nothing. Its files must have the ids they have in the
container, which they have when root or `podman unshare mkfs.ext4 -d` writes the image.

Btrfs mode requires a btrfs kernel profile: `./fcvm setup --kernel-profile btrfs --build-kernels`

### Guest OS and Kernel

Guest VMs run Ubuntu 24.04 LTS with Podman and crun built from upstream (`scripts/container-runtime-build.sh`). fcvm publishes its default kernel (Linux 7.3.8, `rootfs-config.toml`) for arm64 and amd64 with FUSE plus the socket-diagnostic options required for safe snapshot cleanup. `fcvm setup` downloads the content-addressed artifact; release jobs build it from the pinned profile recipe. The release workflow also builds and publishes the `nested` and `btrfs` profiles for both architectures. The config also defines `gpu` and `phone` profiles for GPU passthrough (`make setup-gpu`, `make setup-phone`). Custom kernels use `--kernel-profile`; see [DESIGN.md](DESIGN.md#kernel-profiles) and, for GPU guests, [DESIGN.md](DESIGN.md#gpu-passthrough-guest-side).

---

## Testing

```bash
make test-root                       # All tests (requires sudo + KVM)
make test-root FILTER=sanity         # Filter by name
make test-root FILTER=exec STREAM=1  # Live output
make container-test                  # Unprivileged VM tests in a container (needs podman + KVM)
```

<details>
<summary>Test tiers and CI details</summary>

```bash
make test-unit       # Unit tests (no VMs, no sudo)
make test-fast       # + quick VM tests (rootless)
make test-all        # + slow VM tests (rootless)
make test-root       # + privileged tests (bridged, pjdfstest, sudo)
make test-fc-mock    # Container mode tests (no KVM, uses fc-mock)
```

A pull request runs every arm64 job and one x64 job (`Host-Root-x64-SnapshotEnabled`); a push to main runs the jobs not already proven for its tree (`.github/workflows/ci.yml`). The host suites run in two modes: SnapshotDisabled (`FCVM_NO_SNAPSHOT=1`) and SnapshotEnabled, which runs the suite twice on one runner so the second run restores the snapshots the first made. Tests include POSIX compliance (pjdfstest), VM lifecycle, networking, snapshot/clone workflows, and egress connectivity.

**Pooled CI:** pull requests are tested together as a pool read from their bases: `scripts/ci-pool/ci_pool.py` builds and publishes pools, finds what broke a red one, lands a tested one and accounts for CI cost. See [docs/ci-pool.md](docs/ci-pool.md).

</details>

---

## Project Structure

```
fcvm/
├── src/           # Host CLI (fcvm binary), including the demo fleet's coordinator and agent (src/fleet/)
├── fc-agent/      # Guest agent (runs inside VM)
├── fuse-pipe/     # FUSE passthrough library
├── tests/         # Integration tests
├── fleet/         # The fcvm.dev demos: web page, workload images, host images
├── bench/         # Benchmark harnesses and their committed results
├── kernel/        # Kernel configs and patches
└── docs/          # Design notes, including docs/fleet/ for the demos
```

## Documentation

| Document | Content |
|----------|---------|
| [DESIGN.md](DESIGN.md) | Architecture, internals, configuration reference |
| [Durable remote workloads](docs/durable-workloads.md) | Proposed persistent, cell-based remote execution architecture |
| [Pooled CI](docs/ci-pool.md) | Pools read from pull request bases, and what CI costs and why it fails |
| [PERFORMANCE.md](PERFORMANCE.md) | Benchmarks, tuning, tracing |
| [NESTED.md](NESTED.md) | Nested virtualization setup |
| [docs/fleet/ARCHITECTURE.md](docs/fleet/ARCHITECTURE.md) | The demo fleet behind https://fcvm.dev, with [Minecraft](docs/fleet/minecraft.md) and [Windows sandboxes](docs/fleet/windows-sandboxes.md) |

---

## Troubleshooting

**VM won't start?** Run it again with `RUST_LOG=debug`, and check that the data directory `./fcvm paths` prints holds the kernel and rootfs (`sudo ./fcvm setup` makes them).

**Tests hang?** Read what the test is running before killing anything: `ps aux | grep -E 'fcvm|firecracker'` shows the command, such as an exec waiting for input. Each test's debug log is in `/tmp/fcvm-test-logs/`.

**KVM not available?** Both Firecracker and Cloud Hypervisor require bare-metal KVM or nested virtualization. On AWS, use `.metal` instances.

**"holds N running VM(s) started by an older fcvm"?** A new fcvm keeps VM state in another layout than the build that started those VMs, and refuses every command, `fcvm ls` included, while one of them runs. It changes nothing in the state directory and leaves the VMs running. List and stop them with the fcvm binary that started them (its `ls` shows them; the new one's does not), then run the command again. A VM of the older build that was killed leaves a state file and holds nothing up: the new build does not list it, and its first launch removes what the older layout left.

**Network issues?** Test step by step in the guest OS:
```bash
./fcvm exec --name web --vm -- /usr/bin/ip route                                  # Guest routes
./fcvm exec --name web --vm -- /usr/bin/getent hosts example.com                  # DNS
./fcvm exec --name web --vm -- /usr/bin/curl -sS --max-time 10 http://ifconfig.me # External
```

`fcvm exec` runs in the container unless `--vm` is given. The guest OS has these tools, where a small container image may not, and exec's PATH is minimal, so give absolute paths.

---

## License

MIT or Apache-2.0, at your option: see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
