# fleet/ami

The fleet's machine images: the GPU host and the EC2 tile, built and published as a pair, and
pages mode's arm64 renders host, built and published on a track of its own, whose image also runs
a host of the Starts demo alone ("The Starts role"). They are built in the
fcvm-fleet account in us-west-2 (the factory, and `build-ami.sh` by default) and copied to
us-east-1, the staging fleet's region, when published. This README also covers
`fleet/tools/gpubox.sh`, which leases a GPU host for one task's work. Every G instance that is
not the staging fleet's own runs in us-west-2, off staging's quota.

```
request.py          asks the factory for a build of a main commit (fleet-ami-pipeline.yml)
pipeline.py         the factory's build of one track, run in AWS CodeBuild through the image broker
pipeline_guest.py   the proofs run on the builders and validators
release_gate.py     the release gate's client (fleet-release-gate.yml)
lambda_call.py      the `aws lambda invoke` both make, tried again and logged by error code only
build-ami.sh        the builder commands by hand (launch, push, env, start, wait, image, ...)
measure-boot.sh     an image's boot, from the launch request, as the coordinator sees it
check.sh            offline checks of the recipes
common/             shared by every recipe: step times, fcvm install, IP options, kernel purge,
                    an interim CVE mitigation
host/ tile/ renders/  each image's build.sh, units and boot scripts
test_*.py           unit tests of the factory, the release gate and the recipes (CI runs them)
```

## Continuous image factory

`Fleet image build request` (`.github/workflows/fleet-ami-pipeline.yml`) runs `request.py`
for a commit on `main` whose CI succeeded, for the weekly refresh (Mondays 02:17 UTC), or on a
manual dispatch from `main`. It refuses a source without ENA built into the host kernel
(`kernel/host-x86.conf`) or without the launch-path acceptance (`launch_path_proof` in
`pipeline_guest.py`), the two fixes for ejc3/aws#823. A merged pull request labelled
`critical`, `security:critical`, `priority:critical`, `priority:p0` or `p0`, or a manual
`critical` request, is a critical request (`CRITICAL_LABELS`, `request.py`). Batching is
the AWS side's (ejc3/aws): normal requests batch for six hours, at most one routine build
starts per UTC day, a critical request bypasses the batch delay and may preempt a routine
build once its exact builders have been terminated.

GitHub's short-lived role can only request work and read its status. The AWS factory
owns the build: one job, a 360-minute deadline, at most one GPU host and one tile
running together (the tile builder starts beside the host builder and waits only for
its renderer export), and four instance slots, `host-build`, `tile-build`, `host-verify` and
`tile-verify` (`SLOTS`, `pipeline.py`). It does not retry uncertain launches or replace failed builders. An
independent expiry reaper handles a lost or cancelled job. The compute envelope is
bounded separately from EBS, snapshot storage and transfer charges.

After every phase whose end is known, success or failure, the factory attempts to save the
phase's whole log under the exact builder prefix at `diagnostics/<kind>-<phase>.log` in private,
versioned, encrypted staging storage with seven-day retention. A log over 1 GiB loses its start:
the last 1 GiB is saved. Beside it, `diagnostics/<kind>-<phase>.steps` holds the phase's step
times, which `common/steps.sh` writes: one `STEP <name> start=<unix s> seconds=<n>` line per step
the phase reached, the step open at a failure marked ` failed`, then `PHASE <phase> start=<unix s>
seconds=<n> exit=<n>`. The step names are fixed in each `build.sh` (`step <name>`; each case arm
opens with one, so the steps add up to the phase), and the builder refuses to upload a file with
any other line or name (`pipeline_guest.py` `PHASE_STEPS`). SSM and CI receive only the archives'
metadata: `phaseDiagnostics` for a failed phase's log, the row the factory's failure report reads,
`phaseLog` for a successful one's, and `phaseSteps`. A failed archive is printed as
`"archived": false` and fails nothing: cleanup still runs and a failed phase's own error is
preserved. Each archive command runs and is waited for at most `ARCHIVE_SECONDS` (300 s,
`pipeline.py`), not the rest of the build's deadline, and a successful phase with no more than
that left archives nothing, so archiving never takes the time a later step needs. An
unreachable builder or uncertain command delivery may leave no archive. A failed
phase's last line is `PHASE <phase> FAILED (exit <n>) at line <n>`, the line of its `build.sh`,
and the executor names the slot and the step a build failed at (`factoryStepFailed`): both are
words and numbers the public tree fixes, so the factory can report them without any text of the
log.

The executor also times its own stages: each builder's launch, install, security update, reboots,
phases, archives, exports and staging copies, the wait for the renderer export, the guest seal,
the stop and the image creation, each validation boot, and the build's own (the wait for the
broker, the source upload, the TLS canaries, cleanup and the manifest). Each prints one
`{"factoryStage": {"slot", "stage", "start", "seconds", "ok"}}` row as it ends, under a fixed
name (`STAGES`, `pipeline.py`; slot `factory` for the build's own); a stage a failure ended is
printed with `"ok": false` once the build has stopped, after its `factoryStepFailed` row. The
manifest carries the list (`stages`, `[slot, stage, start, seconds]` of each stage that ended
before it was written) unless it would pass the publisher's 32 KiB bound, which a
`factoryStagesOmitted` row then says. The copies to other regions and the release are the
publisher's, in ejc3/aws.

The factory uses isolated build/test certificates and its own instance profile.
Production images and warm caches that may contain production TLS material are not
CI build inputs. A pair publishes only after real GPU frames, a restored phone, every mode's
tiles answering a viewer over IPv4 and IPv6 (`fleet/tools/viewer-acceptance.sh`, on the host's
cold boot),
the running kernel and `nft` taking the agent's own rules for its VMs (`fcvm fleet guest-rules`,
`guest_rules_proof`; prep has already checked that the next kernel has their module),
certificate rotation, the exact firewall/boot-unit proofs, and cold boot, reboot and
stop/start checks. Both images must use the same renderer. Working artifacts are
private and temporary; the publisher copies the version-pinned validated store into
the Fleet's existing asset bucket before activating the pair.

The executor saves the complete validation manifest before requesting final cleanup.
It can finish while EC2 reports `shutting-down`; the publisher waits for all four
actual termination receipts before promotion. This metadata wait uses the separate
publication lease and cannot authorize new compute or commands after 360 minutes.

The coordinator consumes `$Default`, so creating a candidate version cannot deploy
it. The fixed publisher changes only the four template image fields and their
defaults under the Terraform backend lock, retaining the previous pair. Terraform
reads the versioned release pointer and rejects a saved plan if it changed after
planning; it still owns every other template field. Critical publication retires
only the old-image Fleet instances, so streams may briefly reconnect. Routine
publication leaves active machines running and applies on later starts or idle
recycling. No administration or Next.js machine is restarted by the factory.

An accepted request is not a published release. Check the request's AWS status and the release
manifest for validation and promotion results. Infrastructure, the main-only GitHub environment
and the bootstrap enable sequence are owned by [`ejc3/aws`](https://github.com/ejc3/aws); no
Terraform credentials belong in CI.

After a promotion, `Fleet image release gate` (`.github/workflows/fleet-release-gate.yml`, run
by the publisher's `fleet-release-promoted` dispatch and every 5 minutes as a fallback) runs
the staging viewer smoke on IPv4 and IPv6 for the wall, phones, windows, minecraft and potato
modes (`MODES`, `release_gate.py`). The check (`fleet-release-check.yml`) is one turn in the
queue every staging deploy and smoke waits in (the concurrency group `fleet-viewer-smoke`): the
placement, both viewers and the decision run with no deploy and no other smoke between them. While
the IPv6 viewer waits for its self-hosted runner and sets up, the check joins staging as a viewer
every 4 minutes, for 30 minutes at most, so the fleet does not fall asleep under the placement it
read. It stops once no join succeeded for 10 minutes, since it must not wake a sleeping fleet. A
placement that changes all the same decides nothing. Both families passing verifies the
release; a probe that a changed image answered with invalid application data, with no
inconclusive probe in either family, rolls it back to the previous release. Transport,
credential, runner and coordinator failures fail the smoke and decide nothing. The rules are in
`release_gate.py`'s docstring.

A release can find staging asleep, with no host to check. The gate then starts a run whose
smoke wakes the fleet as a viewer does, and the run after it checks the release. It wakes
staging at most three times for a generation (`WAKE_TRIES`), and its own runs end two hours
after the first wake. Then one run fails with the reason, later scheduled runs warn, and the
release waits for a visit or a deploy that wakes staging; the scheduled checks are then at
least 20 minutes apart, so they do not keep the fleet up themselves. One
wake starts what any viewer's does (one GPU host and the wall's eight EC2 tiles on 2026-12-20),
and the fleet sleeps 10 minutes after the last check.

### The renders track

Pages mode's host image is a build of its own: `pipeline.py` with `FLEET_AMI_TRACK=renders` (the
pair's build sets nothing and stays the pair). It has its own broker journal with two slots,
`renders-build` and `renders-verify` (`RENDERS_SLOTS`, `pipeline.py`; m8gd.metal-24xl, Ubuntu
24.04 arm64), its own lease, and a
manifest with `"track": "renders"` and one image, `renders`, whose `build` record names the fcvm
commit, Kitesurf's commit (`RENDERS_KITESURF_REV` in `renders/renders.conf`: the recorded
campaign's, which `test_pipeline.py` reads from `bench/chromium/results/renders-*-summary.json`
together with the pool, the most renders in flight, the instance type, the kernel version and every
run's boot line), the engine bundle's sha256, the kernel release and the boot line. The image runs
the reference's Kitesurf commit and its boot line ("The boot line", below);
a change of either means measuring the reference again. The module's clones run `RENDERS_IMAGE`, which the build makes from
`bench/chromium-min`'s Chromium: a release asset (`RENDERS_CHROMIUM_URL`) checked against `RENDERS_CHROMIUM_SHA256`, the
archive the recorded campaign drew with. It shares no renderer, slot, candidate or manifest field with the pair, so neither
track's failure publishes or holds the other, and a Kitesurf re-pin can publish a renders image
without new GPU images. Its store goes to `factory/<input>/renders/store/`. It publishes to a
release pointer of its own; the publisher, the pointer and the dispatcher's slots are
ejc3/aws's.

**The boot line.** The image boots `kvm-arm.mode=nested arm64.nv2`, the line the recorded campaign ran
on, and `test_pipeline.py` fails when the two differ. `numa=off` stays out for the Starts role: its hosts
have two NUMA nodes, and with `numa=off` a start there cost 0.398 CPU-s against 0.174 (`d69c3c2bd`).

The NIC driver (ENA) is a module of the arm64 host kernel, whose config is the running Ubuntu
kernel's (`=m` there; `kernel/host-arm64.conf` does not pin it), and the image boots without an
initramfs, as Ubuntu's image and the campaign's host do. `systemd-modules-load.service` loads ENA
(`/etc/modules-load.d/fcvm-fleet-nic.conf`), which binds the NIC during the load, and a drop-in
orders `cloud-init-local.service` after it, so the NIC is bound before cloud-init-local looks for
one (`renders/build.sh` prep). `host-check.py boot` checks both files, that
`systemd-modules-load.service` ran, and the order systemd resolved, and the launch-path proof
checks the order the boot took on each of the three validation boots.

The broker launches `renders-build` from the released renders image when there is one (ejc3/aws
`dispatch.py`, `renders_base_image`), else from Canonical's. A builder from a renders image
already runs fcvm's host kernel with the reference's boot line, and a reboot reboots into that
same boot when nothing changed it, so `build_renders` asks the builder
(`pipeline_guest.py renders-boot-state`) instead of rebooting blind:

- Before the security update, `renders-boot-state booted` says whether this boot is one a reboot
  repeats: the running kernel is an `-fcvm` kernel and the one `/etc/fcvm-fleet/renders-kernel`
  names, grub.cfg's one literal default is prep's `GRUB_DEFAULT` for it and was written before
  this boot started, one `linux` line of that entry is this boot's `/proc/cmdline`, and grubenv
  holds no one-shot or fallback state (`next_entry`, `initrdfail`,
  `initrdless_boot_fallback_triggered`). The default must be one double-quoted literal (GRUB's
  `${next_entry}` one-shot aside), and the `linux` line compared is the one GRUB runs: Ubuntu's
  initrdless branch, any other conditional matching nothing. The upgrade always runs;
  `renders-boot-state next` then checks that a reboot would still make this boot, on this boot.
  If both hold, the upgrade's reboot does not run (the packages are on the root the image is
  made from either way); otherwise both reboots run as before, which is every build from
  Canonical's image.
- After prep, `renders-boot-state next` checks the same, on the same boot, and compares a
  digest of the boot set: the default entry's text, the kernel's files and modules lists, and
  everything prep writes that acts at boot (`RENDERS_BOOT_PATHS`: `/etc/systemd/system` but
  snapd's own units, `/etc/fcvm-fleet`, `/usr/local/lib/fcvm-fleet`, the guard, sysctl, modules,
  modprobe, udev, limits, `fuse.conf`, linger, and `ubuntu`'s groups). A new host kernel, a
  regenerated initrd or any changed unit, script or `renders.conf` takes the reboot.
- With the same boot set, `renders-store-reset` does to the store what the reboot does:
  unmounts `/mnt/fcvm-btrfs` and runs `store.sh`, which formats the instance-store NVMe and
  restores the base image's store, as at boot. It formats nothing while a file on the store is
  open, the store is still mounted, or any mount namespace still has it, and it requires a new
  filesystem id after (`store.sh` exits 0 on a store already mounted); a reset that fails takes
  the reboot.

A query or reset that fails, or whose receipt is not JSON or not whole (a boot id, a digest,
the reasons, the verdict), takes the reboot. The GRUB checks read what Ubuntu 24.04's
`update-grub` writes (`GRUB_ENTRY_LINES`, `pipeline_guest.py`) and take the reboot on anything
else; they keep a build from running on a boot the image will not make. What keeps a wrong boot
out of a published image is unchanged: the build phase's `host-check.py boot` and the three
validation boots. The build phase starts with
`host-check.py boot` as before, and validation boots the image three times. One
`{"rendersBoot": {"reuse", "security_reboot", "prep_reboot", "reasons"}}` row says which path the
build took, its reasons from `RENDERS_BOOT_REASONS` (`pipeline.py`). The GPU host keeps the
reboot after prep: its build phase records what that boot read (`tile/resident.py`), and prep's
host kernel, IOMMU and `init=` boot line act there. It does not reboot after the security update:
its prep builds nothing against the running kernel, and the reboot after prep boots the upgraded
root before the build phase. On a g4dn.metal that reboot took 15.6 min (the image build of
45dfe573b).

Validation: the cold boot, the reboot and the stop/start each run the security proofs every image
carries, the pool and store units up in order after the guard, the launch path, and
`renders/host-check.py host` (the running kernel is the `-fcvm` kernel the build installed, the
boot line holds each of `RENDERS_BOOT_PARAMS` and nothing but them and the base image's
parameters, `RENDERS_BOOT_BASE_KEYS`, 34,000 pages of 2 MiB reserved, `/dev/kvm`, the units
enabled, the agent's environment, Kitesurf's sealed tree, the bundle, the snapshot, and the Starts
role's environment and guest image). The cold
boot also runs `make test-fleet-renders-agent` with every case the check defines, and the agent
unit's own words: `systemd-analyze verify` on the installed unit, then the check's running case
(hello, renders on both sides, an overlay, frames, frames while serving, a stop with nothing
left: `AGENT_CHECK_RUNNING_CASES`, `pipeline_guest.py`) on a transient unit with the
installed unit's `[Service]` settings and `ExecStart`, the image's `renders.env`, and a validation
`agent.env` whose only argument is `--stdio`. Last it runs the Starts unit's own words the same way
(`starts_unit_proof`), with the coordinator's side played by the proof: the hello must say
`starts_only` and offer nothing of the wall's, the agent must report the board served, a viewer of
it must get `STARTS_RECEIPTS` (128) verified receipts, and the agent must end with its connection
and leave no VM. The validator has 96 CPUs and the role's host 192, so this proves that the role
works and says nothing of its rate. Each verdict is decided from the proof's raw result
(exit status, problem or case list); the record carries each failure (a fixed sentence where its
text cannot be kept) and their count, a pass without its count does not publish, and no manifest
is written on a failure.

## The images

### GPU host: `fcvm-fleet-host-x86_64-<commit>-<date>` (g4dn.metal)

Built by `host/build.sh` phases prep, build and bake. At boot:

- The kernel starts `host/boot-init.c` as `init=` (the host boots without an initramfs), which
  starts the static prefetch (`tile/prefetch.c`, 64 pieces at a time) on
  `/etc/fcvm-fleet/boot-prefetch.list` and execs systemd as PID 1. The list is what the boot
  after prep read from the root volume (`tile/resident.py` at the build phase's start: systemd
  and its generators, cloud-init, networkd, the store's restore and its tools, put in boot order
  by `host/boot-list.py`), then every file a slot's VM launch reads (`host/warm-root.sh`, which
  launches one VM as root exactly as the agent launches a slot and so also leaves the pre-start
  snapshot the agent's restores hit). Bake assembles it and refuses a boot list without the
  store's tools.
- `fcvm-fleet-vfio.service` binds every NVIDIA function to vfio-pci and fails unless each is
  passable.
- `fcvm-fleet-store.service` formats the instance-store NVMe as btrfs at `/mnt/fcvm-btrfs` and
  restores the store from the asset bucket (`/etc/fcvm-fleet/store.env`), falling back to the
  image's copy (`/var/lib/fcvm-fleet/store/`: the parts `host/store-pack.py` packs at bake,
  extracted at once). It starts with networkd and waits until S3's name resolves, not for
  cloud-init's network stage nor for the uplink's IPv6 duplicate address detection.
  A restore that fails fails the unit, and the agent, which requires it, does not start; a
  later run restores the store again instead of using what the failed one left mounted.
  What the store carries is this build's: the build phase empties `image-cache`, and bake
  removes the guest root disks and NVIDIA driver images that this build's `make setup-gpu` and
  `make setup-phone` did not name (`host/store-prune.sh`), so the store does not grow with every
  image built from the one before.
- `fcvm-fleet-agent.service` is enabled and runs, after the store, where the host's boot wrote
  `/etc/fcvm-fleet/agent.env` (ejc3/aws `fcvm_fleet_host_agent_args`). The agent dials the
  coordinator and serves every place's IPv4 path on 443 of the host (its IPv4 front, routed by
  TLS server name to each place's own port; fleet/PROTOCOL.md, "The IPv4 front").
- `fcvm-fleet-log-ship.service` (`host/log-ship.py`) ships the boot's journal and
  `/var/log/cloud-init-output.log` to CloudWatch Logs, streams `<instance-id>/journal` and
  `<instance-id>/cloud-init` in the log group the launch names in `/etc/fcvm-fleet/log.env`
  (`FLEET_LOG_GROUP`, `FLEET_LOG_REGION`, written by the user data in ejc3/aws), so a host that
  never says hello leaves its reason readable after it is terminated. It keeps its place in
  `/var/lib/fcvm-fleet/log-ship.json` and does not run without `log.env`.
- Phones (`?mode=phones`): the build also makes the phone profile, the emulator and system image
  built from source, Robot Park, the web browser (`scripts/phone/browser.sh`) and the phone
  image, and `host/warm-phone.sh` takes the warm snapshot of a running phone (`phone-warm`) that
  every phone of a host is a clone of, after checking one clone streams. It writes the agent's
  phone arguments to `/etc/fcvm-fleet/phone.env`, which the agent unit adds to the host's own
  (the host's own `--phones N` turns phones on). Robot Park is built with the AOSP build's
  tools; nothing of the Android SDK is on a host.
- Units a host does not use (podman's own, apport, fwupd and others) are disabled in prep.

### EC2 tile: `fcvm-fleet-tile-x86_64-<commit>-<date>` (g4dn.xlarge)

Built by `tile/build.sh` phases prep, image and bake; `units` and bake revise an image launched
with `BASE_AMI`, and `trace` writes the prefetch list. At boot, none of these waits for
cloud-init's network stage:

- nvidia-persistenced, the certificate from `fcvm-fleet/tls-wildcard`, the renderer
  (`localhost/fcvm-renderer:fleet`) on 127.0.0.1:8080 behind nginx on 443
  (`fcvm-fleet-nginx.service`).
- `fcvm-fleet-prefetch.service` (wanted by `sysinit.target`, ordered after nothing) reads, 256 at
  a time, the pieces of root volume files that a first boot read (`/etc/fcvm-fleet/prefetch.list`,
  2,825 pieces of 2,422 files, 421 MiB, of which 190 MiB are the NVIDIA modules), with the static
  `prefetch` binary built from `tile/prefetch.c`. `tile/build.sh trace` writes the list
  (`tile/resident.py`: the page cache of a tile that served its first frame, mincore per file),
  run on a tile launched from the image being revised. Bake refuses an image without it unless
  `NO_PREFETCH_LIST=1` (a lineage's first image).

### Renders host: `fcvm-factory-<build>-renders` (m8gd.metal-24xl, arm64)

Built by `renders/build.sh` phases prep, build and bake. At boot:

- `fcvm-fleet-hugepages.service` (before `sysinit.target`, `DefaultDependencies=no`) reserves
  `RENDERS_HUGEPAGES` 2 MiB pages through sysfs and fails when the kernel gives fewer.
- `fcvm-fleet-store.service` (the GPU host's unit and `store.sh`) restores the store onto the
  instance-store NVMe: `make setup-default`'s kernel, rootfs, initrd and Firecracker, the bench
  image's export, the module's snapshot (`renders-golden`, made at build by the module under the
  agent check) and Kitesurf (`/mnt/fcvm-btrfs/kitesurf`: its checkout at `RENDERS_KITESURF_REV`
  with its npm graph, the pinned node, and Bazel's output root, which holds the production
  bundle that `dist-default` links to). Of the guest root disks and container image exports it
  carries only this build's: the build phase empties `image-cache`, and bake removes the root
  disks that this build's `make setup-default` did not name (`prune_root_disks`).
- `fcvm-fleet-renders-address.service` writes the frame socket's addresses for the agent;
  `fcvm-fleet-renders-nic.service` puts the NIC's interrupts on the harness's CPUs, and a timer
  re-checks them once a minute (`fcvm-fleet-renders-nic-check.timer`).
- `fcvm-fleet-starts-agent.service` is enabled and runs only where the host's boot wrote
  `/etc/fcvm-fleet/starts-agent.env` ("The Starts role", below).
- `fcvm-fleet-renders-agent.service` is enabled and runs `fcvm fleet agent $FLEET_AGENT_ARGS
  $RENDERS_AGENT_ARGS $RENDERS_FRAME_ARGS $RENDERS_ADDRESS_ARGS` as `ubuntu` where the host's
  boot wrote `/etc/fcvm-fleet/agent.env`, with `renders_bench.sh`'s unit properties.
- The root carries fcvm's arm64 host kernel (GRUB's default, `kvm-arm.mode=nested
  arm64.nv2`), `/usr/local/bin/fcvm`, the checkout at the build's commit (the module's `--bench`
  and `--corpus`), the Starts guest image in root's podman store, and
  `/etc/fcvm-fleet/renders.conf`, `renders.env`, `starts.env` and `renders-build.json`.

`renders/renders.conf` holds every value the renders image's build, units and check share: the
boot line, the pool, the CPU sets (0-39, 40-79, 80-95), the most renders in flight per side (40
and 48), the frame socket's options (`RENDERS_FRAME_ARGS`), the paths and the snapshot tag.
`renders/host-check.py agent-env` writes the agent's `renders.env` from it.

#### The Starts role

The same image runs a host that serves only the Starts demo (`fcvm fleet agent --starts-only`,
fleet/PROTOCOL.md, "Starts mode"). The file the host's user data writes chooses the role, and
neither role's agent runs on the other's host:

| user data writes | units that run |
|---|---|
| `/etc/fcvm-fleet/agent.env` | `fcvm-fleet-renders-address.service`, `fcvm-fleet-renders-agent.service` |
| `/etc/fcvm-fleet/starts-agent.env` | `fcvm-fleet-starts-agent.service` |
| neither (a validation boot) | none of the three |

- With both files the host is pages mode's.
- Either file holds one line, `FLEET_AGENT_ARGS=`, with what names the stack: `--dial`,
  `--access-secret`, `--tls-secret`, `--secret-region`, `--spot-notice-url` and
  `--store-ready-file`. Each unit refuses any other option (`host-check.py user-data`,
  `starts-user-data`). As for pages mode, the user data starts the unit after writing the file.
- `starts.env` holds the rest, written at build by `host-check.py starts-env` from `renders.conf`.
  `STARTS_RATE` there is the only place that sets the role's rate.
- The host needs what the agent reads from the metadata service: a delegated IPv6 prefix (the demo
  is served on 443 of `<prefix>::2000`, which the agent adds) and a public IPv4 address (the front
  on 443).
- The agent runs as root in a delegated cgroup: the demo spreads its clones over cgroups of its
  own, and the guest image is in root's podman store.
- The demo makes its base snapshots when it starts, on the host's own CPU. The image carries none:
  its builder is a Graviton4, a Starts host may be a Graviton5, and nothing checks that a snapshot
  restores on another CPU model.
- The 2 MiB pool stays reserved, which the demo does not use, and the NIC stays pinned to CPUs 80 to
  95, as for pages mode.

## Building by hand

Images are built by the image factory only. The hand build below is kept as the reference for the
`host/build.sh` and `tile/build.sh` phases the factory runs; a development machine's
`fcvm-fleet-terraform` role no longer launches builders, creates images or runs `measure-boot.sh`
(ejc3/aws#922), because those ran under the fleet's certificate-reading host and tile roles.

```bash
H=$(fleet/ami/build-ami.sh launch host)                  # BASE_AMI=<ami> revises an earlier image, in its own region (REGION=)
fleet/ami/build-ami.sh push $H
fleet/ami/build-ami.sh env $H FCVM_COMMIT=<commit>        # a commit GitHub signed: see below
fleet/ami/build-ami.sh start $H host/build.sh prep && fleet/ami/build-ami.sh wait $H prep
fleet/ami/build-ami.sh reboot $H                         # IOMMU on
fleet/ami/build-ami.sh start $H host/build.sh build && fleet/ami/build-ami.sh wait $H build
fleet/ami/build-ami.sh env $H STORE_S3_REGION=us-east-2 STORE_S3_BUCKET=<assets bucket> STORE_S3_PREFIX=store/<name>/
fleet/ami/build-ami.sh start $H host/build.sh bake && fleet/ami/build-ami.sh wait $H bake
for f in $(fleet/ami/build-ami.sh sh $H 'cd /var/lib/fcvm-fleet/store && ls *.tar.zst'); do   # each part, under STORE_S3_PREFIX
  U=$(fleet/ami/build-ami.sh put-url store/<name>/$f)
  fleet/ami/build-ami.sh sh $H "curl -sS -o /dev/null -w '%{http_code}\n' -X PUT -T /var/lib/fcvm-fleet/store/$f '$U'"   # must print 200
done
fleet/ami/build-ami.sh image $H fcvm-fleet-host-x86_64-<commit>-<date>
fleet/ami/measure-boot.sh host <ami>                    # and: measure-boot.sh tile <ami>
```

`<commit>` must carry a valid GitHub signature: ejc3/aws's image publisher refuses a reviewed
host whose source commit is not verified. GitHub signs the merge commits it creates (`gh pr merge
--merge`); a rebase merge, which is how `gh stack merge --rebase` lands a stack, leaves the
commits unsigned (`gh api repos/ejc3/fcvm/commits/<commit> --jq .commit.verification.reason` reads
`unsigned`). Bake from a merge commit on main that contains the change.

Measured from the launch request (`measure-boot.sh`, on demand): a tile serves its first
frame over HTTPS at 67.7 s and 83.0 s; a host is ready for the agent at 117.9 s, of which
47.5 s is the store fetched from S3 (from the image's own volume it took 419 s).

Tile boot, launch request to first frame over HTTPS (`measure-boot.sh tile`, on demand,
us-east-1, g4dn.xlarge, 2026-10-27/28): 84.2, 45.5 and 58.6 s on the 728be8c3 image (one spot
launch: 86.1 s); 36.6, 32.0 and 33.5 s with the prefetch. On the 728be8c3 image's first boot,
`systemd-modules-load` took 35.4 s (190 MiB of NVIDIA modules, read from a volume whose blocks
are fetched from S3 on first read) and `fcvm-fleet-renderer.service` 8.7 s, with 14 s from
podman's image pull to the container's init; with the prefetch they took 4.0 s and 2.9 s
(`systemd-analyze blame`). The root volume's settings were measured by reading the same 421 MiB
from a volume made from the image's snapshot (`gp3`, 256 readers): 2.8 to 6.2 s at the default
125 MiB/s and 3000 IOPS, 1.8 s at 500 MiB/s, 0.55 s at 1000 MiB/s and 4000 IOPS, 0.42 s at
1000 MiB/s and 16000 IOPS. A volume initialization rate of 300 MiB/s read it in 6.2 s, no
faster than the default. Tile launches with the volume at 1000 MiB/s and 4000 IOPS reached the
first frame in 19.5 s, and at 500 MiB/s and 3000 IOPS in 24.9 s, against 32.0 to 36.6 s at the
default. `measure-boot.sh` takes `VOLUME=Throughput=...,Iops=...` for this.

The wildcard certificate in `fcvm-fleet/tls-wildcard` is issued by
`fleet/tools/issue-cert.sh`, whose header documents the secret's format.

## Checks and tests

CI's `fleet-renderer` job (`.github/workflows/ci.yml`) runs the Python tests here
(`test_ip_options.py`, `test_tile_nginx.py`, `test_log_ship.py`, `test_pipeline.py`,
`test_request.py`, `test_release_gate.py`) on a change under `fleet/` other than `fleet/web`, and
on a change to a file its tests read (`scripts/ci-pr-scope.sh` lists them). CI does not run
`bash fleet/ami/check.sh`, the offline checks of the recipes (`bash -n`, shellcheck, the
phase-marker, security, factory and tile-readiness contracts); run it before changing a recipe.

## A GPU box for testing: `fleet/tools/gpubox.sh`

One g4dn.metal from the released GPU host image: eight T4 on vfio-pci, fcvm built with the gpu
profile set up, the renderer image warmed in the store. The image carries no Rust toolchain, so
`up` and `wait` install the checkout's pinned one for `ubuntu`: the rustup bootstrap is skipped
when `~/.cargo/bin/cargo` exists, `rustup toolchain install` always runs (a no-op when the
toolchain is there), and a failed install fails the command. Ready about 165 s after `up`
(measured 2026-10-23, before `up` waited for the toolchain install: SSM online at 113 s, store
restored and GPUs bound at 159 s); a GPU VM then restores to the renderer's first frame in about
9 s.

```bash
id=$(fleet/tools/gpubox.sh up --hours 4 --owner my-task | cut -d' ' -f1)   # prints "<id> us-west-2"
fleet/tools/gpubox.sh run $id 'cat /run/fcvm-fleet/gpus'                   # as root
fleet/tools/gpubox.sh run $id -u 'cd /tmp && fcvm podman run --kernel-profile gpu --gpu 0000:18:00.0 ...'   # as ubuntu
fleet/tools/gpubox.sh copy ./work.tgz $id:/tmp/work.tgz
fleet/tools/gpubox.sh copy $id:/tmp/results.json ./results.json
fleet/tools/gpubox.sh extend $id 2      # lease ends 2 h from now
fleet/tools/gpubox.sh down $id us-west-2   # the region is optional; without it both regions are searched
fleet/tools/gpubox.sh list              # every gpubox in both regions, owner, lease end
```

- It assumes `fcvm-fleet-terraform` (the role named in SSM `/infra/fcvm-fleet`) from a development
  machine whose instance role may assume it; nothing else to set up. That role drives gpuboxes and
  nothing else, and a box runs as `fcvm-fleet-gpubox`, which reads no secret (ejc3/aws#922).
- Access is SSM Run Command only. The fleet's security group admits TCP 443 and nothing
  else, and stays that way: no SSH. One `run` returns at most 24,000 characters of output;
  write more to a file and `copy` it. `-u` runs as `ubuntu` (fcvm's rootless user) with
  VFIO's memlock limit lifted. A command's limit is `GPUBOX_TIMEOUT` seconds (default 3600).
- The lease is enforced on the box: a systemd timer powers it off at the lease end (default
  4 h, at most 24), and powering off terminates it. Tested by moving a lease end 90 s ahead:
  the instance shut itself down (`Client.InstanceInitiatedShutdown`).
- Region: us-west-2 unless `GPUBOX_REGION` says otherwise. The staging fleet runs in us-east-1,
  and a box there takes the quota its GPU host and tiles need, so other users of `gpubox.sh`
  default to us-west-2, where the image factory builds every host image (ejc3/aws
  `fcvm-fleet-ami-pipeline.tf`; the release's ids in both regions are in SSM
  `/fcvm-fleet/ami-release-copies`, us-east-1). `up` launches the release's host image for its
  region from that record (in us-east-1 also from the release itself), and refuses when neither
  names an available image there: it never picks an image by name or tag, which could be a
  candidate the factory has not released. `GPUBOX_AMI` names an image explicitly.
- Spot first in every zone of the region that offers g4dn.metal (or `GPUBOX_AZS`), then on
  demand. Quota per region: G spot 192 vCPU (two g4dn.metal at once), G on demand 384 vCPU
  (four). Only in us-east-1 does `up` go through the wall's reserve and admission lock
  (`fleet/tools/g-admission.sh`, which `build-ami.sh` and `measure-boot.sh` source too); us-west-2
  has no fleet host to leave room for.
- It acts only on instances tagged `Purpose=fcvm-fleet-gpubox`; the fleet's hosts, groups and
  services are never touched. The fcvm in the AMI is the commit in its name; build your own commit
  in the box's checkout of this repository (`make build`) when you need another.
