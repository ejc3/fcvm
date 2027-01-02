# fcvm

fcvm runs Podman containers inside microVMs on Linux with KVM. It takes the same images and registries as Podman, and each container gets its own guest kernel, so the isolation boundary is a VM rather than namespaces on the host kernel. The VMM is Firecracker by default, or Cloud Hypervisor with `--hypervisor cloud-hypervisor`.

fcvm is built around snapshots, so that a VM is restored rather than booted. The first run of an image boots cold and saves a snapshot once the image is loaded, and later runs of the same image restore it. A running VM can be snapshotted and restored as many clones, each with a copy-on-write disk and with memory paged in from the snapshot as the guest touches it. `fcvm serve` offers the same over an HTTP API for programs that create sandboxes on demand. https://fcvm.dev runs live demos built on fcvm (see [Demos](#demos)).

- From the call that asks for compute to a complete HTTP answer from a small workload, the median of 30 rounds was 37.1 ms for an fcvm clone served by `fcvm snapshot serve` and 49.0 ms for one restored from the snapshot's memory file, on a bare-metal host that was already running and sent the requests itself. Over the network from that host, AWS Lambda took 45.9 ms warm and 154.3 ms from a cold start, and an EC2 launch from an AMI took 7,922 ms ([boot race](#boot-race), `fleet/web/app/boot-race/summary.json`)
- From spawning `fcvm snapshot run` to its guest's exec server being ready, the median of 40 clones was 34 ms and the fastest 29 ms; loading and resuming the snapshot took 2.6 ms at the median (Graviton4, alpine, rootless networking, `snapshot serve`; [PERFORMANCE.md](PERFORMANCE.md#clone-spawn--exec-ready-latency))
- With 100 idle VMs restored from one snapshot, each added 22 MiB of host memory for an alpine container, 25 MiB for nginx and 26 MiB for a Python web server, fcvm's own processes included. That is with 512 MiB guests; nginx in a 2 GiB guest was about the same, 23 MiB ([PERFORMANCE.md](PERFORMANCE.md#memory-per-idle-vm))
- Three network modes: rootless (no root required), bridged, and routed (native IPv6 kernel routing, no userspace proxy)
- Interactive containers behave like local ones: `-it`, colors, Ctrl+C, vim

See [PERFORMANCE.md](PERFORMANCE.md) for methodology and more results.

---

## Quick Start

fcvm needs Linux with `/dev/kvm` and the packages and system settings listed in [Prerequisites](#prerequisites). On Ubuntu or Debian, run its "Full setup for Ubuntu/Debian" block first.

```bash
# Build fcvm and the guest agent, fc-agent
git clone https://github.com/ejc3/fcvm && cd fcvm
make build
ln -s target/release/fcvm fcvm                   # .gitignore keeps this link out of git

# Download the kernel, install the pinned Firecracker, build the rootfs
# (5 to 10 minutes the first time, then cached). Run it with sudo: that makes the
# btrfs store, and the directory in memory where running VMs keep their state
sudo ./fcvm setup

# Run a container in a microVM
./fcvm podman run --name hello alpine:latest -- echo "Hello from microVM"

# Run a long-lived service: the VM boots, the image loads and nginx starts.
# It runs in the foreground; Ctrl+C stops it.
./fcvm podman run --name web nginx:alpine

# In another terminal:
./fcvm ls                                        # List running VMs
./fcvm exec --name web -- cat /etc/os-release    # Exec into container
```

If setup ran without root, the state of running VMs may be kept on disk, where starts are slower; fcvm logs a warning when it is. `sudo ./fcvm setup --runtime-dir` fixes that: it makes `/run/fcvm-<uid>` (`<uid>` owns the data directory) now and at every boot, and does nothing else. If a VM has already started since the last boot, the change takes effect at the next one.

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

| Mode | Flag | Root | How It Works |
|------|------|------|-------------|
| Rootless | `--network rootless` (default) | No | pasta L4 translation with a bridge, or fcvm's own forwarder with `--rootless-stack tun`, which `fcvm serve` uses |
| Bridged | `--network bridged` | Yes | iptables NAT, network namespace |
| Routed | `--network routed` | Yes | veth + IPv6 routing, no userspace proxy |

VM names are unique among running VMs. A routed VM's address must lie inside the prefix in use; DESIGN.md has the rules for [names](DESIGN.md#vm-names) and [routed addresses](DESIGN.md#choosing-a-routed-vms-address---ipv6-address).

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

A `--map` with `:ro` is mounted read-only in the guest. Both kinds of map follow what the host changes, about a second later; [FUSE Volume Cache Coherency](DESIGN.md#fuse-volume-cache-coherency) says what the host may change under each, and what a guest that has a file open for writing sees.

---

## Snapshot & Clone Workflow

Snapshot a running VM and restore clones from it. A clone's memory comes either from a memory server (`snapshot serve`, which pages memory in over userfaultfd and replays the pages earlier clones touched) or straight from the snapshot's memory file (`snapshot run --snapshot`, where clones share clean pages through the host page cache and no server runs).

```bash
# 1. Start a baseline VM. It runs in the foreground: use another terminal for each step below.
./fcvm podman run --name baseline nginx:alpine

# 2. Snapshot it (pauses briefly, then resumes)
./fcvm snapshot create baseline --tag nginx-warm

# 3. Start a memory server (serves pages on demand). It also runs in the foreground and
#    prints its PID; `./fcvm snapshot ls` lists running servers with theirs.
./fcvm snapshot serve nginx-warm

# 4. Clone (each clone runs in the foreground too, so set this in every terminal you use)
serve_pid=12345   # the PID step 3 printed
./fcvm snapshot run --pid "$serve_pid" --name clone1
./fcvm snapshot run --pid "$serve_pid" --name clone2

# Or clone from the snapshot's memory file, with no server
./fcvm snapshot run --snapshot nginx-warm --name clone3

# One-shot: clone, run command, cleanup
./fcvm snapshot run --pid "$serve_pid" --exec "wget -qO- localhost"
```

A clone inherits the snapshot's port mappings, and `snapshot run --publish` replaces them with the ones given. DESIGN.md covers what else `snapshot run` changes on a clone: [its port mappings](DESIGN.md#a-clones-port-mappings---publish), [a routed clone's address](DESIGN.md#a-routed-clones-address---ipv6-prefix---ipv6-address), [the restoring host's identity and resolvers](DESIGN.md#a-clone-takes-the-restoring-hosts-identity---host-ipv6-resolvconf), and [taking the snapshot's cached disk](DESIGN.md#taking-the-snapshots-cached-disk---take-cached-disk).

### Building a Snapshot Without Leaving a VM Behind

`podman prepare` takes the arguments of `podman run`, except `-i`, `-t`, `--no-snapshot`,
`--vsock-dir` and `--hypervisor cloud-hypervisor`. If the snapshot does not exist yet, it boots one disposable VM,
waits for the container to report healthy, installs the startup snapshot, and reaps
every host resource. It prints one JSON line and exits; there is no VM to clean up.

```bash
# Build (or verify) the snapshot, then address it by name
./fcvm podman prepare --name golden --tag nginx-prepared nginx:alpine
```

It prints:

```json
{"status":"prepared","cache":"created","snapshot_key":"nginx-prepared",
 "content_key":"a1b2c3d4e5f6-startup","snapshot_type":"user",
 "generation_id":"...","config_digest":"..."}
```

```bash
./fcvm snapshot serve nginx-prepared

# In another terminal
serve_pid=12345   # the PID serve printed
./fcvm snapshot run --pid "$serve_pid" --name clone1
```

The snapshot is keyed by the content of the arguments. Change the image or the VM
shape and the next `prepare` rebuilds; change the image behind a tag that keeps the
same reference and use `--force`. Without `--tag` the snapshot is installed under its
content key as cache, which `snapshots prune` reclaims; with `--tag` it is a user
snapshot that survives a prune. A `prepare` whose tag names a snapshot of something else
replaces that snapshot.

Before it prints its record, `prepare` restores a snapshot that has no recorded working
set once through a memory server and tears the clone down, which records the pages a
restore touches. The first restore that follows replays them instead of faulting each one
in. `--no-record-working-set` skips that restore.

The VM a `prepare` boots uses the host's transparent huge pages, `--prefault-memory` maps all
of its memory before the guest starts, and a `prepare` checks for room for its snapshot before
any VM starts: [`fcvm podman prepare`](DESIGN.md#fcvm-podman-prepare) in DESIGN.md.

### Disk-Only (Cold-Boot) Clones

`--disk-only` captures just the disk, with no vCPU pause and no memory image. The guest
filesystem is frozen (`fsfreeze`) for crash consistency, the disk is copied with a btrfs
reflink, and the guest resumes. Clones cold-boot fresh from the captured disk: the
container storage and writable layer are preserved, the container restarts, and
per-machine identity (machine-id, SSH host keys) is regenerated.

```bash
./fcvm snapshot create baseline --tag my-app --disk-only
./fcvm snapshot run --snapshot my-app --name clone1   # cold boot, no memory restore
```

This is also how a VM is stopped and started again: capture, shut the VM down, start again
later from the captured disk. The guest takes the same path as in an in-place reboot: storage
preserved, container restarted, identity regenerated.

`snapshot create --full --stop --consume-parent` gives the parent snapshot's memory file back
to the store while the new one is written; see [`--consume-parent`](DESIGN.md#giving-the-parents-memory-back---consume-parent).

`snapshot create --copy-ahead` writes the memory while the VM runs and pauses it only to write
what changed since; see [`--copy-ahead`](DESIGN.md#copying-memory-while-the-vm-runs---copy-ahead).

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
healthy. Otherwise healthy is the image's HEALTHCHECK for an image that defines one, and the
container's start for one that does not. fc-agent runs that HEALTHCHECK and `fcvm ls`
reports the result; podman in the guest is given no check, so `podman ps` and
`podman inspect` there show no health status:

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

With `--balloon`, the startup snapshot is kept per target ([DESIGN.md](DESIGN.md#fcvm-balloon)).

### Working-Set Replay

A memory server (`snapshot serve`) records which pages each clone faults in during its first 300 s (`--uffd-prefetch-record-window`) and keeps the union beside the snapshot's memory file. Every later clone gets those pages copied in from the moment it connects, while its guest already runs, instead of taking one fault per page. The bytes always come from the snapshot itself, so a missing or stale record only means demand paging. In copy mode (the default `--uffd-mode`) each replayed page is a private copy in each clone, so replay trades memory for start-up latency: `--uffd-prefetch-max-mib` bounds it per clone and `--uffd-prefetch off` turns it off. `--uffd-mode minor` instead maps clean pages from one shared memory file that every clone of the server uses. `snapshot create --inherit-working-set` gives a snapshot of a restored clone its parent's recorded set.

---

## Demos

https://fcvm.dev is one page whose view is chosen by `?mode=`; the links at its top switch between Wall, Phones, Starts, Potato, Windows, Minecraft and Pages. Each view has a card that explains it ("About this demo"), which opens with "fcvm starts virtual machines from saved snapshots instead of booting them." The views that show VMs need the fleet to be awake (see [How the fleet runs](#how-the-fleet-runs)).

**Wall** (the default view, "Every GPU, live"). A mosaic of tiles, each a VM with its own NVIDIA GPU, that together draw one scene: a procedural planet, which each tile path-traces for its own rectangle with CUDA and encodes as H.264 with NVENC ([fleet/renderer](fleet/renderer/README.md)). The left half is fcvm: each tile is a Firecracker VM with one GPU passed through by VFIO, started by the host's agent with `fcvm podman run --kernel-profile gpu --gpu <address> --network routed <renderer image>`, which restores the pre-start snapshot the host's image was built with. The right half is started on AWS the usual way: EC2 spot instances with one GPU each (g4dn.xlarge or g5g.xlarge), launched from an AMI with the same renderer already pulled, and AWS Lambda tiles when the view lists them. "Restart all" restarts every tile on both sides, and each side shows how long it took to come back: the comparison is restoring a GPU VM from a snapshot against launching an instance.

**Phones** (`?mode=phones`). Android phones that draw one scene together until "Zoom out" separates them into phones. Each phone is an fcvm VM on the `phone` kernel profile with one GPU passed through and KVM inside, running the Android Emulator (Android 15, x86_64) in a container; the emulator renders on the GPU and the phone's screen streams as H.264. Every phone is a clone of one warm GPU snapshot of a running phone (`fcvm snapshot create --gpu-warm`), on the x86 GPU hosts. A visitor can open a phone to see how long its restore took, or take one over for a fixed set of actions.

**Starts** (`?mode=starts`). A 1,000-flap split-flap board in which every flip is a microVM that started and proved it ran. Each flap launches a fresh fcvm clone, sends it a nonce over vsock, checks the HMAC-SHA256 answer, then tears the VM down; the board shows verified starts per second and the start-to-answer latency, and a visitor can click a flap for its receipt. The board opens in Show mode on a New Year scene, where only the flaps that change start a VM; its Full board scene changes all 1,000 at every frame. Ping mode flips flaps all the time, at the target rate. In Remember mode 36 VMs restore their snapshot, show their earlier state from a new Firecracker process, change it and snapshot again. The host agent runs the board (`fcvm fleet starts-demo`) while someone watches, at a target of 1,300 verified starts a second on a machine of its own, or 150 on a GPU host it shares with the other demos. In Remember mode at most 12 VMs run at once at the 150 target, and all 36 at 1,300.

**Potato** (`?mode=potato`, "Hot potato"). A ring of players passing a ball. Each player is a CPU-only fcvm VM (one vCPU, 256 MiB) that keeps a colour, a counter and a hash chain in guest memory. After it throws, the host's agent saves it with `fcvm snapshot create --stop` and it holds no CPU; before the ball comes round, `fcvm snapshot run --snapshot` restores it, and the coordinator checks its colour, counter and chain to prove its memory survived. The hold gets a tenth shorter each lap until a player is still waking when the ball arrives, which measures how fast fcvm can put VMs to sleep and wake them.

**Windows** (`?mode=windows`). Windows desktops, one per tile, each labelled with its time to desktop. Each sandbox is a Cloud Hypervisor VM booted from UEFI firmware (Firecracker does not boot Windows), restored from one gold snapshot of Windows Server 2025 Datacenter Evaluation, with no GPU and no container, on the x86 GPU hosts. A host-side bridge logs on over RDP and streams the desktop as H.264. Clicking a tile throws its sandbox away and restores a new one; "Take over" lends one for a fixed set of actions, after which it is reset.

**Minecraft** (`?mode=minecraft`). Minecraft servers, each drawn in 3D by the page from its world's top blocks. Each tile is an fcvm VM running [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin), a Minecraft Java Edition server in Rust, with three bots that build, all restored from one snapshot taken once the world was loaded and ticking. "Fork" snapshots a running server and restores the copy as the next tile on its host; a visitor can also take over a bot or join a server with a Java Edition client. On one c8g.metal-48xl with the snapshot store in RAM, 512 such servers (1 vCPU and 1024 MiB each) were all up 29.9 s after the first restore began, and after the first 18 s held 20 ticks per second for half an hour (the lowest of 177,152 readings was 19.5). With the store on the host's root volume, the same 512 took 73.7 s and stalled at 14.6 minutes ([docs/fleet/minecraft.md](docs/fleet/minecraft.md)).

**Pages** (`?mode=pages`, "One VM per page"). The same replayed web pages (the ones Cloudflare published Kitesurf figures for, 14 in the recorded campaign) rendered side by side on one CPU host (an m8gd.metal-24xl), with an equal set of pinned CPUs for each side. On the left, every render restores a new Firecracker VM running [our Chromium build](bench/chromium-min) from one snapshot and discards it afterwards, so the restore is inside every time shown; on the right, Cloudflare's Kitesurf engine renders on workerd, kept warm. Each side raises the renders it has in flight until its CPUs are full or render time spikes, and the page compares renders per second and CPU per render.

<a id="boot-race"></a>**Boot race** (https://fcvm.dev/boot-race). Recorded results, not a live measurement: one campaign of 30 rounds timing each way of getting a small static Rust program to answer an HTTP request, from the call that asks for compute until the answer has been read. The requests come from one c8gd.metal-24xl in us-east-2, where every lane runs. That host was already up and also runs the fcvm VMs (1 vCPU, 2048 MiB, rootless networking, both fcvm lanes from one snapshot), so an fcvm request stays on the host, while the AWS lanes' requests cross the region's network. The Lambda function has 2048 MB; the EC2 instances are c8g.medium. None of the 240 samples failed.

| Lane | Median | Slowest of 30 |
|------|--------|-----|
| fcvm restore through `snapshot serve` (UFFD) | 37.1 ms | 49.2 ms |
| AWS Lambda, warm | 45.9 ms | 52.6 ms |
| fcvm restore from the memory file | 49.0 ms | 53.0 ms |
| AWS Lambda, cold start | 154.3 ms | 339.0 ms |
| ECS on EC2, warm host | 1,240.7 ms | 2,473.7 ms |
| EC2 hibernate resume | 5,573.0 ms | 6,531.1 ms |
| EC2 start of a stopped instance | 7,075.9 ms | 7,474.1 ms |
| EC2 launch from an AMI | 7,922.1 ms | 17,910.6 ms |

The page is built from `fleet/web/app/boot-race/summary.json`; the harness is [bench/boot-race](bench/boot-race/README.md).

### How the fleet runs

- **Coordinator.** `fcvm fleet coord`, one ECS Fargate task, holds the fleet's state, serves the page's WebSocket, and launches and terminates the hosts.
- **Hosts.** The GPU hosts are bare-metal spot g4dn.metal (eight T4) and g5g.metal (two T4G) instances, on demand when spot is refused; Pages and Starts each have a CPU host of their own. The Pages host runs while the fleet is awake. The Starts host runs only while someone watches Starts and for 2 minutes after, on spot only; until it is up, a GPU host runs the board at its lower rate. Each GPU host boots an image with its GPUs bound to vfio-pci and runs `fcvm fleet agent`, which dials out to the coordinator and runs one fcvm VM per slot, plus the Minecraft servers, potato players and the Starts board, and on the x86 hosts the phones and Windows sandboxes.
- **Sleep and wake.** With no active viewer for 10 minutes, or no new one for an hour, the coordinator terminates every host and EC2 tile and only it keeps running. The next visitor wakes the fleet, after a Cloudflare Turnstile check; so does the page's Wake button.
- **Streams.** A tile's stream goes straight from the VM to the browser over a WebSocket with TLS ending in the VM: over IPv6 each slot has its own address and an AAAA record, and over IPv4 the host's agent routes each connection by its TLS server name. The page is a Next.js app on Cloudflare Workers.
- **Smoke check.** After every staging deploy of the coordinator or the page, and daily, `fleet/coord/stage-smoke.py` checks the wall, phones, Windows, Minecraft, potato and Starts modes over IPv4 and IPv6, from public DNS to the first real payload (a decoded frame, a Minecraft map, a verified catch or a verified VM record). Pages and the Starts host have daily checks of their own.

[docs/fleet/ARCHITECTURE.md](docs/fleet/ARCHITECTURE.md) has the design.

---

## Interactive Mode & TTY

fcvm takes `-i` and `-t` as podman and docker do:

```bash
./fcvm podman run --name shell -it alpine:latest sh          # Interactive shell
./fcvm podman run --name editor -it alpine:latest vi /tmp/x   # Full-screen apps work
./fcvm exec --name web -it -- sh                              # Shell in a running container
echo "data" | ./fcvm podman run --name pipe -i alpine:latest cat  # Pipe stdin
```

`fcvm exec` follows `podman exec`: byte-exact output with stdout and stderr kept apart, the command's exit code (128+N for a signal, 127 for a missing command, 126 for one that cannot run, 125 when fcvm itself fails), end of input on `-i`, and a PTY that tracks the terminal's size on `-t`.

```bash
tar c src | ./fcvm exec --name web -i -- tar x -C /tmp         # Pipe into a command; it sees end of input
./fcvm exec --name web -e KEY=value -w /tmp -u nobody -- printenv KEY   # Environment, directory, user
./fcvm exec --name web --env-file demo.env -- printenv KEY       # KEY=VALUE lines; -e wins over the file
./fcvm exec --name web -d -- long-running-job                    # Start it and return
```

Where fcvm differs on purpose, such as killing a guest command when its `fcvm exec` dies, [DESIGN.md](DESIGN.md#differences-from-podman-exec) lists it.

---

## Nested Virtualization

fcvm supports VMs inside VMs on ARM64 with FEAT_NV2 (Graviton3+). [NESTED.md](NESTED.md#x86_64) says what works on x86_64.

```bash
# One time, from the checkout: build and install the host kernel, then reboot
# (NESTED.md lists the packages the build needs)
make install-host-kernel
sudo reboot

# One time, after the reboot: install the guest kernel that can run VMs
sudo ./fcvm setup --kernel-profile nested

# Outer VM with the nested kernel. It runs in the foreground.
sudo ./fcvm podman run --name outer --network bridged \
    --kernel-profile nested --privileged \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    --map "$(pwd)":/opt/fcvm nginx:alpine

# Inner VM (inside outer), from another terminal
sudo ./fcvm exec --name outer --vm -- /bin/sh -c '
    mkdir -p /mnt/fcvm-btrfs/nd
    FCVM_DATA_DIR=$(mktemp -d /mnt/fcvm-btrfs/nd/XXXXXXXX) || exit 1
    mkdir "$FCVM_DATA_DIR/state" "$FCVM_DATA_DIR/vm-disks"
    export FCVM_DATA_DIR
    /opt/fcvm/fcvm podman run --name inner --network bridged alpine:latest echo "nested!"
    status=$?
    rm -rf "$FCVM_DATA_DIR"
    exit "$status"'
```

Give the fcvm in each outer VM a data directory of its own, as here. File locks do not reach
from a guest to the host through `--map`, so an inner fcvm that shared one with the host or with
another outer VM could take their running VMs for abandoned ones and clean them up.

A `--kernel-profile nested` VM started with no `--mem` gets 2048 MiB (the profile's
`default_mem_mib`): an inner VM of the default 1024 MiB is anonymous memory in the outer one,
so the outer VM needs room for it and for what it runs itself. Give the outer VM more for a
larger inner VM or several.

L1 through L4 work. FUSE at L2 took 3.8 to 6.3 times as long as at L1 ([results](PERFORMANCE.md#l1-vs-l2-benchmark-results)). See [NESTED.md](NESTED.md) for the host kernel build, the measurements per level and the tests.

---

## ComputeSDK API

`fcvm serve` starts an HTTP server implementing the ComputeSDK gateway protocol:

```bash
./fcvm serve --port 8090
```

It listens on `127.0.0.1` and checks no credentials. Run it only where you trust every local user and what the sandboxes run, since a sandbox can reach the host's own services by default.

Unless you ran the full setup with sudo, run `sudo ./fcvm setup --runtime-dir` before the first VM starts, or reboot after it. Otherwise the server's VMs may keep their state on disk, and it logs a warning each time it starts. On one x86 host with 96 hardware threads (2026-12-29), 100 sandboxes created at once had all answered their first command after 338 ms with that state on disk and 219 ms with it in memory (medians over three startup snapshots each way; [records](https://github.com/ejc3/fcvm-bench-records/tree/main/bench/corevelos/20261229)).

The server keeps network namespaces built and free for its restored sandboxes, by default twice the host's CPUs and at most 128. `--ready-networks N` sets the number and 0 turns it off ([details](DESIGN.md#recycled-namespaces-fcvm-netpool-serve)). Its sandboxes run [without pasta](DESIGN.md#without-pasta---rootless-stack-tun); `--rootless-stack pasta` runs them on it.

The first sandbox with a given image, command, environment and size boots and saves a startup snapshot, and later ones like it are restored from that. The first time a running server creates a sandbox from a snapshot with no such record, it also restores that snapshot in a short-lived VM of its own, in the background, to record which memory pages a starting VM writes. That VM resumes your container, so whatever the container does when it resumes happens there too. Later sandboxes get their own copies of those pages before they run. In our measurement, 100 sandboxes created at once were ready about 38 ms sooner, and each held about 2 MiB more ([details](DESIGN.md#a-servers-write-sets-fcvm-serve)). `--no-record-write-sets` turns the background recording off.

`--pull host` runs every sandbox with [the host pulling its image](#image-delivery-modes). The first create of an image then has to pull it, convert it, boot and become healthy within `--create-timeout` (default 120 seconds). If it does not, the server stops that run and returns HTTP 500. For a large image, raise `--create-timeout`, or run `podman pull IMAGE` first as the user that runs the server. A failed pull also returns HTTP 500, and podman's error is in the server's own output.

The client below is the form `tests/test_serve_sdk.ts` uses, with `computesdk` 4.2.2 (the version `tests/package.json` pins). The package's own providers do not include fcvm, so it takes the one in [`tests/fcvm_provider.ts`](tests/fcvm_provider.ts):

```typescript
import { compute } from 'computesdk';
import { fcvm } from './fcvm_provider.ts';

compute.setConfig({ provider: fcvm({ url: 'http://localhost:8090' }) });
const sandbox = await compute.instances.create({ runtime: 'python' });
const result = await sandbox.runCommand('python3 -c "print(40 + 2)"');
console.log(result.stdout);
await sandbox.destroy();
```

`make test-serve-sdk` installs the pinned packages and runs the test, which starts VMs. It needs Node.js 22 or newer.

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
base=http://127.0.0.1:8090
id=$(curl -s "$base/v1/sandboxes" -H 'Content-Type: application/json' -d '{"runtime":"python"}' | jq -er .data.sandboxId)
curl -s "$base/s/$id/run/code" -H 'Content-Type: application/json' -d '{"code":"print(42)"}' | jq .
curl -s -X DELETE "$base/v1/sandboxes/$id" | jq .
```

A sandbox's container idles until it is used. To have a program running in it instead, name its `command`, and a `health_check` URL that answers once it is ready. The first sandbox starts it and is saved as a snapshot; later ones are restored with it already running:

```bash
curl -s -X POST localhost:8090/v1/sandboxes -H 'Content-Type: application/json' \
  -d '{"image":"nginx:alpine","command":"nginx -g \"daemon off;\"","health_check":"http://localhost/"}' | jq .
```

Runtimes: `python` (python:3.12-slim), `node` (node:22-slim), `ruby` (ruby:3.3-slim), `go` (golang:1.23-alpine), or any other image name, which is used as given.

</details>

---

## Playwright in microVMs

[`fcvm-playwright`](sdk/playwright/README.md) is Playwright with each launched browser in a VM of its own, restored from a snapshot in which the browser already runs. Change the import and keep the rest of the test or agent, in JavaScript, TypeScript or Python. The browser reaches only the `localhost` ports you name:

```js
import { chromium } from 'fcvm-playwright';

const browser = await chromium.launch({ fcvm: { localhost: [3000] } });
const page = await browser.newPage();
await page.goto('http://localhost:3000/');
await browser.close();
```

## Network Details

### Rootless Architecture

By default a rootless VM uses [pasta](https://passt.top/) (from the passt project) with a Linux bridge for L2 forwarding between pasta and the VM. Pasta uses splice(2) zero-copy L4 translation. IPv6 is enabled automatically when the host has a global IPv6 address (auto-detected; no flag needed).

Host services are reachable from rootless VMs at the gateway addresses `10.0.2.2` (IPv4) and `fd00::2` (IPv6), on pasta and on the TUN stack.

DESIGN.md covers four rootless options:

- [`--rootless-stack tun`](DESIGN.md#without-pasta---rootless-stack-tun) runs a rootless VM with no pasta process, with fcvm carrying the guest's traffic.
- [`--host-loopback-ports`](DESIGN.md#limiting-which-host-ports-a-guest-reaches---host-loopback-ports) limits the host ports a guest reaches to the ones listed.
- [`--allow-host-metadata`](DESIGN.md#the-hosts-instance-metadata-service---allow-host-metadata) lets a guest connect to the host's cloud metadata service, which fcvm refuses otherwise.
- [`fcvm netpool serve`](DESIGN.md#recycled-namespaces-fcvm-netpool-serve) keeps a pool of rootless namespaces that restored clones take and give back.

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

In rootless mode on pasta, outbound TCP goes through a transparent egress proxy that multiplexes all connections over a single vsock. No configuration needed. On the TUN stack fcvm relays guest TCP itself and uses the proxy only where the namespace cannot take it. In routed mode, external traffic goes over native IPv6, with no proxy; published ports go through a TCP relay on the host. [DESIGN.md](DESIGN.md#egress-proxy-outbound-ipv4-tcp) describes the protocol and how many destinations fcvm dials at once.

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
or `--publish '[::]:80:80'` for every address of the host in routed mode, and every IPv6 address
in rootless mode. Bridged mode always listens on the VM's veth address: [Port Mapping Format](DESIGN.md#port-mapping-format) in DESIGN.md.

---

## Prerequisites

**Hardware:**
- Linux with `/dev/kvm`: bare metal or nested virtualization
- AWS: c6g.metal (ARM64) or c5.metal (x86_64)

**Dependencies:**
- Rust 1.100.1 (pinned by `rust-toolchain.toml`, which also adds the musl targets fc-agent is built for)
- Firecracker: `fcvm setup` installs the build of the commit that `[firecracker]` in `rootfs-config.toml` pins (a branch of ejc3/firecracker), from a published build or from source. PATH is never searched. `FCVM_FIRECRACKER_BIN` names another binary for the setup VM and for a config that names no Firecracker; a clone runs another one with `snapshot run --firecracker-bin`
- Cloud Hypervisor (only if using `--hypervisor cloud-hypervisor`): `fcvm setup --cloud-hypervisor` installs the build of the commit that `[cloud_hypervisor]` in `rootfs-config.toml` pins (upstream main with two patches, on a branch of ejc3/cloud-hypervisor), from a published build or from source, and fcvm runs that build and no other. [DESIGN.md](DESIGN.md#cloud-hypervisor-the-build-and-its-snapshots) covers another binary (`FCVM_CLOUD_HYPERVISOR_BIN`) and which build a snapshot restores on
- For rootless: nothing to install for pasta. `fcvm setup` builds the pasta (passt) commit `[pasta]` pins, with fcvm's patches, and VMs on pasta use that binary. The TUN stack, which `fcvm serve` uses, needs `nft` and the `nft_tproxy` kernel module for guest TCP (without them it goes through the egress proxy), and `net.ipv4.ping_group_range` must cover your group for the guest to ping
- For bridged: sudo, iptables, iproute2, and `net.ipv4.ip_forward=1`
- For routed: sudo, iproute2, host with global IPv6 /64 (ip6tables also needed unless `--ipv6-prefix` is set), and `net.ipv6.conf.all.forwarding=1` (routed mode is an error without it)
- For setup: qemu-utils, e2fsprogs, btrfs-progs (the store), busybox-static and cpio (the initrd), and podman and skopeo, which also export a run's container image unless the image is given as a file (see [Image Delivery Modes](#image-delivery-modes))
- `fcvm setup` builds the static libseccomp pinned in `[libseccomp]` for the Firecracker build to link, into the assets directory; nothing is installed on the host

**Storage:** btrfs at `/mnt/fcvm-btrfs`. `sudo ./fcvm setup` uses the host's btrfs when `/mnt/fcvm-btrfs` or its parent is on one, and otherwise creates a sparse loopback image as large as the filesystem that holds it

<details>
<summary>Full setup for Ubuntu/Debian</summary>

```bash
# Install dependencies
sudo apt-get update && sudo apt-get install -y \
    build-essential git curl xz-utils pkg-config \
    fuse3 libfuse3-dev libclang-dev clang musl-tools \
    iproute2 iptables nftables qemu-utils e2fsprogs btrfs-progs \
    podman skopeo busybox-static cpio zstd uidmap jq passt slirp4netns \
    flex bison bc dwarves libelf-dev libssl-dev   # a local kernel build, when a release is absent

# Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# System configuration. These settings are host-wide and let every local user create user
# namespaces and use userfaultfd, so use a host that only you use. They survive a reboot.
sudo usermod -aG kvm $USER                 # log out and in again for this to take effect
echo 'KERNEL=="userfaultfd", MODE="0666"' | sudo tee /etc/udev/rules.d/70-fcvm.rules
sudo chmod 666 /dev/userfaultfd            # rootless snapshot restores open it
grep -qx user_allow_other /etc/fuse.conf || echo user_allow_other | sudo tee -a /etc/fuse.conf
sudo tee /etc/sysctl.d/99-fcvm.conf > /dev/null <<'EOF'
vm.unprivileged_userfaultfd = 1
# The first name exists on Debian, the second on Ubuntu 24.04 and later
kernel.unprivileged_userns_clone = 1
kernel.apparmor_restrict_unprivileged_userns = 0
# Guest ping through the TUN forwarder
net.ipv4.ping_group_range = 0 2147483647
EOF
sudo sysctl -e -p /etc/sysctl.d/99-fcvm.conf   # -e passes over the name this host does not have
```

Only for bridged networking:

```bash
sudo sysctl -w net.ipv4.ip_forward=1
# Only if `sudo iptables -S FORWARD` starts with "-P FORWARD DROP", as Docker leaves it:
# let replies reach the VMs
sudo iptables -I FORWARD -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```

Only for routed networking. If the kernel itself takes the uplink's IPv6 default route from router
advertisements (`sysctl net.ipv6.conf.<uplink>.accept_ra` prints 1), turning forwarding on makes it ignore
them, the route expires, and the host loses IPv6. Set `accept_ra` to 2 first. systemd-networkd handles
advertisements itself (`accept_ra` is 0) and keeps its route either way.

```bash
uplink=eth0   # the interface with the IPv6 default route
[ "$(sysctl -n "net.ipv6.conf.$uplink.accept_ra")" != 1 ] || sudo sysctl -w "net.ipv6.conf.$uplink.accept_ra=2"
sudo sysctl -w net.ipv6.conf.all.forwarding=1
```

The settings in these last two blocks last until the next reboot.

See [`Containerfile`](Containerfile) for the complete dependency list used in CI.

</details>

---

## CLI Reference

| Command | Description |
|---------|-------------|
| `fcvm setup` | Download the kernel, install the pinned Firecracker and pasta, and create the rootfs (5 to 10 minutes the first run, then cached) |
| `sudo fcvm setup --runtime-dir` | Create only the directory in memory where running VMs keep their state (`/run/fcvm-<uid>`), now and at every boot. Used from the next boot if a VM has already started in this one. A full setup run as root does this too |
| `fcvm setup --cloud-hypervisor` | Install the Cloud Hypervisor backend binary, from a published build or from source (content-addressed, on demand) |
| `fcvm podman run` | Run container in a microVM (backend selected with `--hypervisor`, default `firecracker`) |
| `fcvm podman prepare` | Build and verify a startup snapshot, then reap the VM that produced it (`--tag`, `--force`) |
| `fcvm exec` | Execute command in running VM/container |
| `fcvm balloon` | Print a VM's balloon target and size as one JSON line; with a MIB argument, set the target first |
| `fcvm ls` | List running VMs (`--json` for JSON) |
| `fcvm paths` | Print the state and data directories this binary uses (`--json`: one JSON object, `state_dir` and `data_dir`) |
| `fcvm snapshot create` | Snapshot a running VM, or with `--overlay` only what a clone changed |
| `fcvm snapshot serve` | Start a memory server (userfaultfd) that clones restore through, with working-set replay |
| `fcvm snapshot hold` | Keep the memory of a snapshot on this host, with no VM running, for `snapshot run --memory-base` |
| `fcvm snapshot overlay-ahead` | Write most of an overlay's memory while the VM runs. `snapshot create --overlay --ahead` then saves only the rest, in a shorter pause |
| `fcvm snapshot prefault-list` | Record which pages of its snapshot a VM on held memory used. The next VMs on held memory get their copies of the written ones before they run, and with `snapshot run --prefault-map` the others are mapped too |
| `fcvm snapshot run` | Clone a VM from a snapshot, through a memory server or from its memory file |
| `fcvm snapshot export` | Write a Firecracker snapshot and the disk images it reads as one archive |
| `fcvm snapshot check` | Say whether this fcvm can restore a snapshot, from its `config.json` alone |
| `fcvm snapshot import` | Install a snapshot that `snapshot export` or `snapshot create --overlay` wrote |
| `fcvm snapshot pack` | Write a snapshot as two files, a manifest and its data, for S3 or another HTTP store. Put their URLs in a JSON file and `fcvm snapshot run --from FILE` starts a VM while they are still being fetched |
| `fcvm snapshot ls` | List running memory servers |
| `fcvm snapshots ls`, `delete`, `prune` | List stored snapshots, delete one, or delete the cache's (`prune --all` deletes user snapshots too) |
| `fcvm serve` | Start the ComputeSDK HTTP API server (`--port`, default 8090; `--ready-networks`, `--create-timeout`, `--no-record-write-sets`, `--rootless-stack`, `--pull`) |
| `fcvm netpool serve` | Keep `--slots` rootless network namespaces and lend them to restored clones, one after another |
| `fcvm netpool stats` | Print the running pool's namespaces by state and its counters as one JSON line |
| `fcvm vm run` | Boot a raw VM with no container from UEFI firmware and a disk image, on Cloud Hypervisor (`--guest windows`, x86_64 only) |
| `fcvm gpu scrub`, `status`, `spares` | Clear a GPU's memory between VMs, show GPU state, manage the hugepage files GPU restores use |
| `fcvm fleet` | The control plane of the [demos](#demos): `coord`, `agent`, `aggregate`, `starts-demo` and others |
| `fcvm completions <SHELL>` | Print shell completions |

**Key `podman run` flags:**
```
--name <NAME>           VM name (required; unique among running VMs)
--network <MODE>        rootless (default), bridged, or routed
--publish <[IP:]H:G>    Port forward (e.g., 8080:80, '[::]:80:80')
--map <H:G[:ro]>        Volume mount (e.g., /data:/data:ro); :ro is read-only in the guest
--env <K=V>             Environment variable
-i / -t / -it           Interactive / TTY / both
--cpu <N> --mem <MB>    vCPUs (default 2) and MiB (default 1024; 2048 with --kernel-profile nested)
--health-check <URL>    Plain http:// URL that decides healthy; also takes a startup snapshot
--startup-snapshot      Snapshot the running container at its first Healthy (off by default)
--ready-exec            Keep two crun execs waiting in the container for the next commands (off by default)
--no-snapshot           Disable automatic snapshot creation
--hypervisor <VMM>      firecracker (default) or cloud-hypervisor
--kernel-profile <P>    A kernel profile from rootfs-config.toml, such as nested, btrfs, gpu or phone
--image-mode <MODE>     overlay (default; btrfs with a btrfs kernel profile), btrfs, or archive
--pull <WHO>            Who pulls a registry image: guest (default) or host. Not podman's --pull policy
--disk <H:G[:ro]>       Extra raw disk image; read-write disks block snapshots
--gpu <PCI_ADDRESS>     Pass a vfio-pci bound device, such as a GPU, through (needs --kernel-profile gpu)
--balloon <MIB>         Balloon device target
--confine               Run the VMM with no capabilities and a syscall allowlist
--no-swap               memory.swap.max=0 on the VM's cgroup
--setup                 Auto-setup if assets missing (rootless only)
```

`fcvm podman run --help` lists the rest (huge pages, extra disks and shares, routed addresses and more), and `fcvm <command> --help` the options of every command. DESIGN.md has [Confining the VMM](DESIGN.md#confining-the-vmm---confine) and [Using a VM's own cgroup](DESIGN.md#using-a-vms-own-cgroup), which `--no-swap` needs.

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `FCVM_DATA_DIR` | `/mnt/fcvm-btrfs` | Base directory for all data |
| `FCVM_RUNTIME_DIR` | `/run/fcvm-<uid>` if it exists or as root, else under the data directory | Where each data directory keeps its VM states and namespace pool. `sudo fcvm setup --runtime-dir` makes `/run/fcvm-<uid>`. When root starts VMs in another user's data directory, a base that user does not own must be named by a path without symbolic links |
| `FCVM_NO_SNAPSHOT` | unset | Any value but an empty one disables snapshot creation (same as `--no-snapshot`) |
| `FCVM_NO_WRITEBACK_CACHE` | unset | Set to anything, mounts read-write `--map` volumes without the FUSE writeback cache |
| `FCVM_SNAPSHOT_CONCURRENCY` | `10` | Max concurrent snapshot creations |
| `FCVM_UFFD_MAX_CLONES` | `256` | Clones one `fcvm snapshot serve` will accept |
| `FCVM_UFFD_MODE` | `copy` | `--uffd-mode` of memory servers: `copy` or `minor` |
| `FCVM_FORCE_UFFD` | unset | Set, `snapshot run --snapshot` restores through a memory server of its own |
| `FCVM_SWEEP_EVERY_MS` | unset | How often a start sweeps for what killed fcvm processes left |
| `FCVM_CGROUP_PARENT` | `fcvm.slice` | Parent of the cgroup each VM and memory server runs in; `none` keeps fcvm where it started |
| `FCVM_CGROUP_JOIN` | unset | Existing cgroup, below the cgroup2 root, that a VM's fcvm joins instead of making one; not used with `--no-swap` |
| `FCVM_IPV6_PREFIX` | unset | `--ipv6-prefix`: routed mode's prefix |
| `FCVM_HOST_IPV6` | unset | `--host-ipv6` of `snapshot run`: the host identity address a clone takes |
| `FCVM_ROOTLESS_STACK` | `pasta`, and `tun` for `fcvm serve` | `--rootless-stack`: `pasta` or `tun` |
| `FCVM_FIRECRACKER_BIN` | unset | A Firecracker for the setup VM and for a config that names none |
| `FCVM_CLOUD_HYPERVISOR_BIN` | unset | Path to a `cloud-hypervisor` binary to run instead of the build `[cloud_hypervisor]` pins |
| `FCVM_FIRECRACKER_LOG_LEVEL` | `Info` | Level of Firecracker's own per-VM `firecracker.log` |
| `FCVM_KEEP_FIRECRACKER_LOG` | unset | Set to anything but `0`, teardown copies the end of `firecracker.log` to `/tmp` |
| `FCVM_FIRECRACKER_RESOLVE_TTL_SECS` | `3600` | How long a cached Firecracker branch resolution stays valid |
| `FCVM_CONFINE` | config | `required` confines every VMM this host starts |
| `FCVM_CONFINE_SECCOMP` | `enforce` | `log` records syscalls outside the allowlist instead of killing the VMM |
| `RUST_LOG` | `warn` | Logging level (`info`, `debug` for verbose) |

[Environment Variables](DESIGN.md#environment-variables) in DESIGN.md describes each in full.

### Image Delivery Modes

| Mode | Flag | Description |
|------|------|-------------|
| **Overlay** (default) | `--image-mode overlay` | Pre-built ext4 image, mounted as `additionalImageStore` |
| **Btrfs** | `--image-mode btrfs` | Native btrfs subvolumes, reflink-copied per VM |
| **Archive** | `--image-mode archive` | Docker tar archive, `podman load` at boot (slowest) |

These modes deliver an image that the host's podman has: a `localhost/` image, or a registry image
with `--pull host`.

By default (`--pull guest`) podman in the VM pulls a registry image such as `python:3.12-slim` onto
that VM's own disk. Image files that a clone reads after it is restored then go into its own memory.
With `--pull host` the host's podman pulls the image, and every VM attaches the same read-only copy.
In overlay mode on Firecracker with fcvm's own kernel, the image's files map from the host's page
cache, so VMs share them. A VM gets the copy as an ordinary drive, without that sharing, when it
uses the `gpu` kernel profile or when the image is more than 4 times its `--mem`.

- **Updating a tag.** If the host's podman has the image, fcvm uses it and does not contact the
  registry, also for `:latest`. Run `podman pull IMAGE` on the host to update it. A new digest is
  converted again, and snapshots of the old one are not used for it.
- **Whose podman.** It is the podman of the user that runs fcvm, with that user's images, registry
  logins, proxy settings and short-name rules. Under `sudo` that is root's.
- **Failures.** If the pull fails, the run fails with podman's error before a VM boots. The guest
  does not try instead.
- **Requirements and disk use.** The host needs podman and skopeo. fcvm converts each digest once,
  which took about 8 seconds for a 1.15 GB image on an arm64 host. The image stays in podman's
  store, and fcvm keeps its archive, and in overlay mode the converted copy too, in `image-cache/`.
  `fcvm snapshots prune` removes neither.
- **Names in the guest.** podman in the VM can show another name than the one you gave: another tag
  of the same image, `localhost/fcvm-pull:<id>` for a digest reference, or the image id in btrfs and
  archive modes.

`--pull` has no effect on a `localhost/` image or on the files below.

An image can also be given as a file, and then the host needs no podman. `docker-archive:FILE`
is what `podman save` writes; the guest loads it at boot. `podman-store:FILE` is an ext4 image of
a podman store (`overlay/`, `overlay-images/`, `overlay-layers/`) that holds one image; the guest
mounts it, as in overlay mode, and loads nothing. Its files must have the ids they have in the
container, which they have when root or `podman unshare mkfs.ext4 -d` writes the image.

Btrfs mode requires a btrfs kernel profile: `./fcvm setup --kernel-profile btrfs`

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

These targets use sudo to prepare the disk, `test-unit` included. If `~/.cargo` is an ordinary directory, they
move it to `/mnt/fcvm-btrfs/cargo`, delete what was there, and leave a link in its place.

<details>
<summary>Test tiers and CI details</summary>

```bash
make test-unit       # Unit tests (no VMs)
make test-fast       # + quick VM tests (rootless)
make test-all        # + slow VM tests (rootless)
make test-root       # + privileged tests (bridged, pjdfstest, sudo)
make test-fc-mock    # Tests on fc-mock instead of Firecracker (sudo)
```

A pull request runs `Host-arm64`, `Container-arm64` and `Host-Root` in SnapshotEnabled mode on arm64 and x64. A push to main adds `Host-x64` and `Host-Root` in SnapshotDisabled mode on arm64, less the jobs already proven for its tree (`.github/workflows/ci.yml`). The host suites run in two modes: SnapshotDisabled (`FCVM_NO_SNAPSHOT=1`) and SnapshotEnabled, which runs the suite twice on one runner so the second run restores the snapshots the first made. Tests include POSIX compliance (pjdfstest), VM lifecycle, networking, snapshot/clone workflows, and egress connectivity.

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
| [Moving a VM with its connections](docs/proxy.md) | `fcvm proxy`: a VM changes hosts while its TCP connections stay open |
| [Pooled CI](docs/ci-pool.md) | Pools read from pull request bases, and what CI costs and why it fails |
| [PERFORMANCE.md](PERFORMANCE.md) | Benchmarks, tuning, tracing |
| [PATCHES.md](PATCHES.md) | What we patch in Linux and Firecracker, and why |
| [NESTED.md](NESTED.md) | Nested virtualization setup |
| [docs/fleet/ARCHITECTURE.md](docs/fleet/ARCHITECTURE.md) | The demo fleet behind https://fcvm.dev, with [Minecraft](docs/fleet/minecraft.md) and [Windows sandboxes](docs/fleet/windows-sandboxes.md) |

---

## Troubleshooting

**VM won't start?** Run it again with `RUST_LOG=debug`, and check that the assets directory (`assets_dir` in `rootfs-config.toml`, `/mnt/fcvm-btrfs` by default) holds the kernel, rootfs and initrd (`sudo ./fcvm setup` makes them). `./fcvm paths` prints the state and data directories, not the assets directory.

**Tests hang?** Read what the test is running before killing anything: `ps aux | grep -E 'fcvm|firecracker'` shows the command, such as an exec waiting for input. Each test's debug log is in `/tmp/fcvm-test-logs/`.

**KVM not available?** Both Firecracker and Cloud Hypervisor require bare-metal KVM or nested virtualization. On AWS, use `.metal` instances.

**"holds N running VM(s) started by an older fcvm"?** A new fcvm keeps VM state in another layout than the build that started those VMs, and every command, `fcvm ls` included, is an error while one of them runs. It changes nothing in the state directory and leaves the VMs running. List and stop them with the fcvm binary that started them (its `ls` shows them; the new one's does not), then run the command again. A VM of the older build that was killed leaves a state file and holds nothing up: the new build does not list it, and its first launch removes what the older layout left.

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
