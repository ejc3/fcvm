# Chromium shared-nothing render benchmark

Measures the cost of a **shared-nothing, per-request Chromium render** on fcvm:
every HTTP-like "request" restores a fresh clone from a golden snapshot of a
warm headless Chromium (renderer, JIT, network service, raster/encode all hot),
drives one CDP render (screenshot + DOM dump), and destroys the clone. Requests
share no writable guest state: each clone's writes are private and are discarded
with it. They do share the read-only snapshot. On the `uffd` arms they also share
one memory server per golden and, with working-set prefetch on (fcvm's default,
which `bench.sh` does not override), that server's record of the pages earlier
clones faulted, kept beside the snapshot and populated into each later clone at
restore.

Axes:

- **Egress path**: all six distinct paths a clone can use to reach the outside
  world (`rootless-proxy`, `rootless-pasta`, `rootless-proxy6`,
  `rootless-pasta6`, `bridged`, `routed`), against a host-served fixture site,
  plus an in-guest control arm that renders the same bytes with no external
  network.
- **Memory restore**: `uffd` (one `fcvm snapshot serve` per golden, in copy or
  minor mode; a page is filled on first touch, except that with working-set
  prefetch on, fcvm's default, which `bench.sh` does not override, the pages
  earlier clones faulted are populated at restore) vs `file` (MAP_PRIVATE
  page-cache sharing). Only minor mode runs on 2MB hugetlbfs pages
  (`uffd-huge-minor`); there is no file-backed hugepage cell, because
  Firecracker rejects the File backend for hugepage snapshots. The 2026-08-08
  run predates prefetch (commit 2bf96f41, 2026-08-10).
- **Baselines**: host-native podman cold and warm-pool renders (the floor),
  and fcvm cold boot (no snapshot).

Outputs per request: `artifact` latency (t(RENDER_OK) - t0, when a reply
could have been sent) and `total` (including destroy), decomposed into
restore / exec / egress-ready / in-guest Navigation Timing / screenshot stages.
Fan-out phases add burst latency and marginal memory per concurrent request.

## Files

| file | role |
|---|---|
| `../../Containerfile.chromium-bench` | the golden image: Debian chromium + python3 driver/pageserver, warm-point `/ready` health endpoint, and the `ENV VK_ICD_FILENAMES` pre-seed (see below) |
| `entry.sh` | container entry: pageserver, then warm Chromium via CDP, touch the ready-file and hold. Carries the full write-up of the ANGLE setenv/getenv crash workaround |
| `pageserver.py` | in-guest fixture server (`Cache-Control: no-store`, `/ready` gate for `--health-check` golden snapshots) |
| `render.py` | per-request CDP driver (stdlib-only WebSocket client); prints one machine-parsable `RENDER_OK` line with per-phase timings |
| `bench.sh` | host-side harness: golden snapshots, egress matrix, fan-out, baselines (see phases below) |
| `reqbench.sh` | the request-optimized path: direct CDP over fcvm's published-port DNAT, `podman prepare` goldens, hop verification on a restored clone, three-arm A/B, one-SIGKILL teardown (see below) |
| `cdpdrive.py` | host-side CDP driver for reqbench (stdlib WebSocket); nothing of ours is resident in the guest |
| `reqbench.py` / `reqanalyze.py` / `reqstages.py` | per-request record schema, analysis, and stage decomposition for reqbench runs |
| `reqscale.py` / `reqscale_analyze.py` / `faulttrace.bt` | concurrency scaling arms over the request path; `faulttrace.bt` is reqscale's optional bpftrace probe of `handle_mm_fault` count and latency in the Firecracker process |
| `wddrive.py` / `entry-webkit.sh` | the WebKit engine's twin of the CDP drivers (W3C WebDriver on port 9515) and its container entry; `ENGINE=webkit` on reqbench, and the `bench-webkit-request-*` make targets |
| `hostcdp.sh` | host-container direct-CDP baseline, no VM: same image, same `cdpdrive.py` (`make bench-chromium-hostcdp`) |
| `corpus_capture.py` / `corpus_serve.py` / `corpus-live/` | the 14-URL corpus: a capture of every response body a live render fetched, and the replay server (DNS, HTTP, HTTPS) the guest renders it from |
| `corpus_campaign.sh` / `corpus_extra.sh` / `campaign_summary.py` | the corpus campaign (`make bench-chromium-corpus`), its memory, `hostcdp` and Kitesurf phases (`make bench-chromium-corpus-extra PHASES=...`), and the campaign index |
| `restore_ack.py` | reads fcvm's restore acknowledgement (ACK time, fc-agent's restore phases) out of a run's clone logs |
| `analyze.py` / `charts.py` | statistics and SVG charts for a `bench.sh` run (`corrected.json`, `charts/*.svg`) |
| `faultbench.py` / `faultanalyze.py` | guest page faults per render request for each memory backend: fault counts (userfaultfd events, the Firecracker process's minor faults, resident guest pages), faulted-page locality and overlap between clones, and the median UFFDIO ioctl time and memory-server CPU per fault, neither of which is the whole cost of a fault |
| `hostserver.py` | host-side "simulated external site": dual-stack bind, optional self-signed TLS, same `pages/` bytes as the image |
| `report.py` | `sample` (host memory + per-clone PSS one-liner) and `finalize` (requests and samples to `raw.json` + `report.md`) |
| `gen_images.py` | regenerates the deterministic PNG fixtures in `pages/` (stdlib only) |
| `pages/` | fixture site: `minimal` / `medium` / `heavy` / `warmup` HTML + CSS + JS + five PNGs (`imgw.png` only for `warmup`), byte-identical whether served in-guest or from the host |
| `kitesurf.sh` / `kitesurf_measure.py` | the Kitesurf arm (corpus_extra.sh `PHASES=kitesurf`): engine under `wrangler dev`, measured loop, summary; see "The Kitesurf arm" below |
| `kitesurf_build.sh` / `kitesurf_pins.sh` / `kitesurf_seal.py` | pinned Kitesurf build outside the checkout and its seal |
| `render_check.py` | untimed per-page correctness pass over any CDP engine: PNG screenshot, HTML, blank detection |
| `browserrun.py` / `live_campaign.sh` | Cloudflare's hosted Browser Run as measured arms, and the live-site campaign; see "The hosted arms" |
| `renders_*.py` / `renders_bench.sh` | the fleet's pages-mode host module (`fcvm fleet renders-bench`) run as a systemd unit, with its teardown and agent checks (`make fleet-renders-bench`, `test-fleet-renders-teardown`, `test-fleet-renders-agent`) |
| `report/` | the published report page and its source-of-record notes (`report/README.md`) |
| `AGENTS.md` / `REVIEW.md` | how to run and change the harness without repeating past mistakes; the ledger of which results hold |
| `upstream/` | ready-to-file upstream report + patch for the ANGLE `setenv(VK_ICD_FILENAMES)` vs `getenv()` startup SIGSEGV (see `upstream/ANGLE-setenv-race.md`) |

## Build the golden image

```bash
# From the repo root (.dockerignore excludes target/).
# --format docker is required: podman's default OCI format drops the image's
# HEALTHCHECK with only a warning, and fcvm treats a missing healthcheck as a
# pass (src/health.rs), so the golden snapshot would be taken of a cold browser.
podman build --format docker -t localhost/chromium-bench -f Containerfile.chromium-bench .

# Fails (exit 1) if the HEALTHCHECK was dropped. `bench.sh`, which
# `make bench-chromium` runs, has no build step and does not check this, so on
# that route this line is the only check. (`reqbench.sh build` builds the image
# itself.)
podman image inspect localhost/chromium-bench --format '{{json .HealthCheck}}' \
  | grep -q health_state || { echo 'FATAL: image has no HEALTHCHECK (OCI format drop?)'; exit 1; }

# host smoke test, no VM:
podman run -d --name cb localhost/chromium-bench
podman logs -f cb          # wait for CHROMIUM_BENCH_READY
podman exec cb python3 /opt/bench/render.py http://127.0.0.1:8000/medium.html \
    --out-prefix /tmp/medium
```

The image pre-seeds `VK_ICD_FILENAMES` in its environment (and `entry.sh`
re-exports it): without it, ANGLE's in-process-GPU `setenv()` races glibc's
`getenv()` in the async fontconfig init and Chromium SIGSEGVs at ~7% under
launch concurrency. The full analysis, measurements, and the upstream report
live in `entry.sh`'s comment block and `upstream/ANGLE-setenv-race.md`. Do not
remove the pre-seed until the upstream bug is fixed in the shipped Chromium.

## Run

```bash
make bench-chromium          # everything: build fcvm, then bench.sh run
# or directly:
bench/chromium/bench.sh run
```

Phases (each runnable alone; `phase1`, `phase3`, `phase4`, `phase4b` and `phase5`
re-run `phase0` first; reuse one results dir across invocations with
`RESULTS=bench/chromium/results/<stamp>`; there is no phase 2):

| command | what it does |
|---|---|
| `bench.sh phase0` | probe mode availability (sudo, host IPv6, hugepage pool), write `hostinfo.json` / `availability.json`, sync the image into root podman for sudo modes |
| `bench.sh phase1` | boot + warm golden VMs and take the golden snapshots (rootless, REDIRECT-flushed "noredir" for the pasta arms, site isolation off, bridged/routed, hugepages) |
| `bench.sh phase3` | per-request matrix: every egress mode x every fixture page, UFFD arm + file-backed arm + in-guest control |
| `bench.sh phase4` | memory density and burst latency in cells `file-4k`, `uffd-4k-copy`, `uffd-4k-minor` and, when the hugepage golden exists, `uffd-huge-minor` |
| `bench.sh phase4b` | sustained request rates (`SUST_RATES`, `SUST_SECS` each) in cells `file-4k` and `uffd-4k-minor` |
| `bench.sh phase5` | baselines: host podman cold/warm, fcvm cold boot, warm host-native pool contrast |
| `bench.sh phase6` | `report.py finalize`, which writes `raw.json` + `report.md` in the results dir |

Env knobs (the header comment and the variable block at the top of `bench.sh` list
them): `R` (reps, default 12), `R_CONTROL`, `R_COLD`, `REBUILD=1` (rebuild the image),
`SKIP_SUDO=1`, `FANOUT_MODE`, `BURST_NS`, `SUST_RATES`, `SUST_SECS`, `HUGEPAGE_POOL`,
`FCVM=` (the binary to measure). fcvm runs with `FCVM_LOG`, default `fcvm=debug`,
because stage attribution needs the exec client's debug lines; serve and restore logs
land in `results/<stamp>/logs/`.

## The request-optimized path (`reqbench.sh`)

`bench.sh` measures the egress matrix with an in-guest driver started by `fcvm exec`
per request. Its `exec up` stage (252 ms median, 95% CI 245-259, n=12; the
"exec up" row of `results/20260808-corrected/tables.md`, raw records in
`corrected.json`) runs from the restored clone to the driver's first output:
the fcvm exec handshake (28.0 ms median) and the driver's start inside the
container (224.5 ms median). Python start-up is 26.4 ms of it, the difference
between the run's interleaved Python and shell-only controls (280.5 against
254.1 ms artifact), and `results/20260808-corrected/summary.md` attributes
about 173 ms to fcvm's `--exec` podman entry. `reqbench.sh`'s CDP arms drive
Chromium from the host with no exec, the request path a service would run:

- **Direct CDP from the host.** Chromium binds CDP to guest loopback `127.0.0.1:9222`
  only (it ignores `--remote-debugging-address`; evidence in `entry.sh`), and fcvm
  DNATs each eligible published TCP port to guest loopback
  (`fc-agent/src/network.rs::publish_to_loopback`, DESIGN.md "Eligible published TCP
  ports reach guest loopback"), so `--publish 9222:9222` reaches it with no relay,
  no exec, and no benchmark-owned process in the byte path. The former per-clone
  `socat` relay is deleted; the socat-era availability A/B was withdrawn as
  non-comparable and is not evidence about the relay.
- **Goldens via `fcvm podman prepare`**, snapshotted at the image health gate,
  which requires both the warm marker file and a live CDP round trip that finds
  a page target (`entry.sh` + `cdp_health.py`; rootless guests must have
  healthcheck scheduling active for the gate to fire). Clones inherit
  `port_mappings` from snapshot metadata, which is why `verify` proves every hop
  **on a restored clone** before `run` measures anything.
- **Each request's timing includes the wait for a page target and the CDP
  connection.** `cdpdrive.py` records the target wait (`resolve_ms`: it polls
  `/json/list` every 5 ms (`RESOLVE_POLL_MS=`; 50 ms before 2026-11) until the
  restored guest's Chromium lists a page target, so up to one poll step of it is
  poll granularity and the rest is
  time the guest was not yet serving a target), TCP connect (`tcp_ms`,
  successor of the obsolete `port_wait_ms`, whose old numbers measured a
  state-discovery boundary, not the network), WebSocket upgrade
  (`upgrade_ms`), and `Page.enable` (`enable_ms`), rolled up as
  `connect_total_ms`. These stages run serially within a request, and no
  connection is reused across requests, so every request proves the whole path.
  `PREWIRE=1` looks the page target up once, on the first successful `cdp` rep,
  and passes its WebSocket URL to every later request (`cdpdrive.py --ws-url`),
  skipping the lookup; `verify` checks that the target id is the same on two
  clones.
- **Teardown differs per arm, deliberately**: `cdp-fast`, `html-fast` and
  `noop-fast` use the one-SIGKILL teardown (the kernel fans it out to
  Firecracker, the namespace holder and pasta via `PR_SET_PDEATHSIG`), which
  reads each clone child's CPU and gives the arm a `request_cpu_ms`; the `cdp`,
  `html`, `noop`, and `exec` arms keep the normal SIGTERM-and-wait path so the
  A/B isolates exactly that change. `noop-fast` renders nothing, so its CPU is
  that of a restore.
- **Sealed provenance.** Each run records content hashes of the harness, of `fcvm`
  and of the runtime bundle holding `fcvm` and `fc-agent`, the snapshot
  generation UUID, the exact config digest, the container image id and the fcvm
  source revision. Runs from `5b94b566` on also record the host (EC2 instance
  type, CPU model, vCPUs, memory, OS), the memory server's prefetch setting,
  hugepage backing, the browser build the golden's image reports
  (`browser_version`) and the Firecracker binary with its sha256 and the commit
  `rootfs-config.toml` pins, set only when the binary's name is the one `fcvm
  setup` gives a build of that commit (`firecracker`). Runs from `19b9c21c`
  on record fcvm's restored record per request (`restore_ack`: the ACK time and
  fc-agent's restore phases); `restore_ack.py` reads it out of an earlier run's
  clone logs. Earlier records carry
  none of these: only the 2026-09-02 ladder's hand-written `hostinfo.json`
  files record a Firecracker binary hash, and no earlier record keeps the
  Chromium version or the Firecracker commit.

Drive it through make, which holds the dependency graph (the golden needs the
fcvm build, the image and `setup-default`; the measured phases have no build
dependency, so a rebuild cannot swap the binary under a golden):

```bash
make bench-chromium-request-golden       # fcvm build -> image build -> setup-default -> golden
make bench-chromium-request-verify       # every hop on a restored clone
make bench-chromium-request-diag DIAG_EXPECT_IPS=127.0.0.1 DIAG_MAX_LOAD_MS=15000
make bench-chromium-request-run BACKEND=uffd REPS=200 RESULTS=/mnt/fcvm-btrfs/reqbench-uffd-200
```

`make bench-chromium-request-all` runs build, golden, verify and run under one seal.
`AGENTS.md` ("Running the gated request benchmark end to end") lists the knobs
(`TAG=`, `HUGEPAGES=1`, `NETMODE=`, `UFFD_MODE=`, `UFFD_PREFETCH=`, `ARMS=`,
`RESOLVE_POLL_MS=` and others) and the seal rules. Arms are `cdp`, `cdp-fast`, `html`,
`html-fast`, `noop`, `noop-fast` and `exec` (default `exec,cdp,cdp-fast,noop`). The
WebKit twins (`make bench-webkit-request-*`) run the same harness with
`ENGINE=webkit`, whose default arms are `cdp,noop`. `make bench-chromium-corpus` runs
golden, verify, diag and the measured run over the 14-URL corpus replay, which is what
the report publishes; `make bench-chromium-scale` measures open-loop throughput over
the same path.

The measured run refuses to start when the 1-minute load is above 2.0 or a
firecracker, fcvm or cloud-hypervisor process is running. `SETTLE_WAIT_SECS=N`
re-samples for up to N seconds before refusing (`-all` defaults it to 120). The
check is made only at start: the three
2026-09-02 ladder runs passed it and then reached a 1-minute load of 2.62, 18.3
and 16.97 (`load_max_1min` in
`results/campaign-20260902-box2-ladder-summary.json`). Every request record
carries the 1-minute load at its start (`loadavg1`), so a run's load can be set
against its requests. `ALLOW_BUSY=1` overrides
the refusal and is recorded in the run. An overridden run is contaminated and
must be excluded from comparisons or rerun before publication.

## The Kitesurf arm (`kitesurf.sh`)

Cloudflare's Kitesurf (github.com/cloudflare/kitesurf) is a browser engine that runs
in V8 isolates on Workers and speaks CDP. The arm runs it on the campaign's own box,
over the same corpus replay and through the same `cdpdrive.py` as the fcvm arm, so
the report can set measured Kitesurf beside measured fcvm.

```bash
make bench-kitesurf-build                     # once per box; KITESURF_DIR= (default /mnt/fcvm-btrfs/kitesurf)
make bench-chromium-corpus-extra PHASES=kitesurf STAMP=ks REPS=202 WARMUP=28
```

- **Build.** `kitesurf_build.sh` clones the commit `kitesurf_pins.sh` names, installs
  the pinned Node.js, pnpm and Bazelisk (sha256-checked), runs `pnpm install
  --frozen-lockfile` and `bazel run //packages/engine:dev_build`, all under
  `KITESURF_DIR`, outside this checkout. `kitesurf_seal.py` hashes every file `wrangler dev` reads (the staged
  WebAssembly and bundles, the npm graph, workerd's binary) into `BUILD.json`; the
  run refuses a tree that differs from it, before the engine starts and after the
  last request. Nothing in the build needs x86; arm64 builds and runs it.
- **Engine.** The command `pnpm run dev` runs after its Bazel prebuild, `wrangler dev
  --env local`, over workerd, CDP on 127.0.0.1, in a systemd user scope of its own.
  Names resolve from a namespace `/etc/hosts` that maps every host the capture holds
  to the replay on 127.0.0.1, with no DNS, so nothing reaches the live web. The
  replay for this phase serves a certificate naming those hosts, signed by a CA it
  writes for the run (`corpus_serve.py --tls-ca-out`, trusted through
  `NODE_EXTRA_CA_CERTS`), and sends `Connection: close` (`--connection-close`):
  workerd reuses the replay's HTTP/1.0 connections, and pages failed to complete
  without it. The phase therefore runs alone.
- **Requests.** Arms `cdp` (navigate + JPEG q80 screenshot) and `html` (navigate +
  outerHTML), both with navigation timing, as the fcvm arm's driver arguments are.
  Rep r renders `urls[r % 14]`, with the arm order shuffled per rep from
  `KITESURF_SEED`; each request opens its own CDP connection. Failed requests are recorded and the run continues.
- **Correctness.** Before the measured reps, `render_check.py` renders every page once
  on Kitesurf and once on the bench image's Chromium (a host container, the image
  fcvm's arm restores), keeps each PNG screenshot and HTML document under
  `kitesurf/correctness/<engine>/`, and marks a page blank when one colour covers
  99.8% of its pixels. A measured request counts as a success only if its driver
  call succeeded and its page completed in that check, so a fast blank render is a
  failure. `summary.json` gives per-arm and per-page success, medians over
  successful requests, cgroup and workerd CPU per request, the scope's anon memory
  per request (memory.current also counts the page cache wrangler's file reads leave
  there) and `memory.peak`, which includes start-up.
- **What it is not.** This is `wrangler dev` on one host: no network hop between client
  and engine, subresources from the local replay, every page isolate on this host's
  cores, and the open-source workerd that wrangler ships. Cloudflare's published
  Kitesurf figures come from its hosted Browser Run, which places isolates across
  its network and fetches the live sites. The two are not the same measurement.

## The hosted arms (`browserrun.py`)

Cloudflare's Browser Run serves both its Chromium and Kitesurf (`?browser=kitesurf`)
through the same Quick Actions its published Kitesurf table measured. The runner
drives `/screenshot` (JPEG q80, as the fcvm arm's driver asks) and `/content` against
both, over the corpus's 14 URLs, one request at a time.

~~~bash
python3 bench/chromium/browserrun.py \
  --out "/tmp/browserrun-$(date -u +%Y%m%d-%H%M%S)" --reps 28 --warmup 1
~~~

The runner reads a Browser Run credential from AWS Secrets Manager through the host's
instance role, or takes `CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID` from the
environment (both or neither). With the environment credentials the runner refuses to
start without `--client-location`. Otherwise the region label defaults to `us-east-2`
on the benchmark worker and `us-west-1` elsewhere; it is a label, not a measurement,
and `--client-location` overrides it. Cloudflare accepts each token only from the
addresses it is pinned to, so run it on a host that holds one, and run the hosted and
local trials from the same host. The client's load is recorded. Each trial needs a new
`--out`: the runner refuses an existing directory.

- **Live sites, not the replay.** Browser Run fetches each URL with Cloudflare's DNS;
  a Quick Action takes no resolver or proxy, so these arms cannot read the byte replay.
  Each record keeps the reply's status, size and digest, so content drift shows per page.
- **Match the viewport.** Both hosted operations request the same explicit CSS viewport
  and scale (default 1280×600 at 1×, measured from the current local Chromium CDP screenshot).
  A flag such as `--window-size=1280,800` reports the outer window and is not proof of the
  screenshot size. Check the local trial's returned width and height before comparing a
  different Chromium build; use `--viewport WIDTHxHEIGHT` to match it. `run.json` records
  the actual request setting.
- **Watch network drift.** Each repetition interleaves one unauthenticated GET to the same
  Cloudflare API hostname without starting a browser. `drift.jsonl` records time, status
  and colo, with a separate summary. This isolates the client-to-edge path only; it
  neither measures browser backend contention nor corrects the results automatically.
- **The network path is part of wall time.** wall_ms runs from this host's POST to the last
  byte of the reply; the colo that answered is on every record (from `cf-ray`), and any
  browser-time header Cloudflare sends is kept.
- **Correctness** is checked as in the local arm: one untimed PNG screenshot and one
  `/content` per page and engine, kept under `correctness/<engine>/`, blank at 99.8% of one
  colour, and a measured request on a page that did not complete counts as a failure.

## The live-site campaign (`live_campaign.sh`)

The hosted arms read the live web, so `make bench-live-campaign` puts an fcvm arm on the
same live pages in the same window, on the same host: a golden whose guest resolves with
1.1.1.1 (`LIVE_DNS`, baked as `GUEST_DNS`, so reqanalyze can name the resolver), reqbench's `cdp`, `html-fast` and
`noop` arms over the 14 corpus URLs, and Browser Run batches (`browserrun.py`) running
beside it until reqbench finishes. The two streams overlap in time; they are not
interleaved request by request. `live.json` records each stream's window. Run it on a
host whose Browser Run credential is pinned to its own addresses, so both arms leave
from one network location.

## Results conventions

Run output goes to `results/<name>/`. `.gitignore` ignores everything there except the
curated records it lists. What this tree holds is the `records-*.json` manifests,
`run.json` and `summary.json` files, the DNS evidence, campaign summaries, and seven
scale runs' `analysis.json`; the raw `analysis.json` and `reqbench.jsonl` of the
request runs are in `ejc3/fcvm-bench-records`. A `bench.sh` run writes
`hostinfo.json`, `availability.json`, `requests/*.log` (timestamped harness lines;
filenames encode `phase__mode__arm__url__rN`), `samples/*.jsonl`, `logs/`, then
`raw.json` + `report.md` from phase6. Large raw records are kept in the repository
`ejc3/fcvm-bench-records`, each listed with its size and sha256 in
`results/records-<campaign>.json` (`records.py`).

A publishable `bench.sh` run commits a written `summary.md`, `charts/*.svg`
(rendered from the run's json), the json itself, and the review verdicts against
its numbers in `REVIEW.md`: what survived, what was refuted, and what a rerun must
change. Never publish a number whose review verdict was refuted.

## Current status

The **2026-08-08 corrected run** is the current record for the exec-path harness, `bench.sh`:
`results/20260808-corrected/` (`summary.md`, `charts/*.svg`, `corrected.json`). It fixes the six methodology defects (AGENTS.md defects 1 to 6) that
failed the first run: matched per-clone cgroup accounting plus an independent whole-machine
`MemAvailable` basis, one seeded interleaved schedule with two control arms, the burst as the
experimental unit with bootstrap CIs, `RUST_LOG=fcvm=debug` stage attribution, slopes reported
with intercepts and req/GiB at concrete N, and uncertainty on every figure.

Headlines: artifact **730 ms** (95% CI 708-741) end to end against a host-native warm
floor of **218 ms** (202-229); `--uffd-mode minor` with hugepages at **34.7 plus or
minus 0.4 MiB per concurrent request of non-hugetlb memory** (this host's cgroup2
mounts without `memory_hugetlb_accounting` and exposes no hugetlb controller, so
neither the cgroup nor MemAvailable can see the guest's 2 MiB pages at all; the pool
was pre-allocated before the sample, so MemAvailable cannot move either). It is not
the per-clone memory cost, and no basis in this run counts the guest's 2 MiB pages. A
later pool-consumption measurement that did count them is not retained and is no
longer current evidence (REVIEW.md). Do not quote 34.7 as a memory win. The memory
cells were measured at low load: the density phases' load record
(results/20260808-corrected/corrected.json, load.by_phase dens1-dens16, 287-288
samples per phase over a request window of about 31 minutes, about 9 per minute) reads
a 1-minute load average of median 0.56-0.64, p90 2.21, max 6.32 on 64 cores. The
record holds load average only, which also counts tasks in uninterruptible sleep, so
it gives no CPU utilization. The latency-vs-load regression (load.latency_vs_load)
covers the 426 matrix requests, not the memory cells, and is flat (-27.9 plus or minus
25.7 ms per load unit, not significant). Routed's 1 s first-egress stall gone (3.0 ms
on every mode). Two previously published Chromium figures are **refuted** by this run:
JPEG q80 is -8.3% per request (not -21%), and site-isolation-off saves 3.6% on PSS
(not 23% - that number was an RSS artifact).

`REVIEW.md` is the ledger of what holds, what was refuted, and what remains
unmeasured. Read it before quoting anything from this directory. The published report,
`report/shared-nothing-renders.html`, quotes one `reqbench.sh` corpus campaign,
`f3324aa0` (2026-11-14 to 2026-11-15), and, in its live-site section, one run outside
it (`results/live-w3`), plus Cloudflare's published figures; `report/README.md` lists
the records.

The corrected run measured the **exec-path** request flow; its `exec up` stage does not exist on
the `reqbench.sh` direct-CDP path above. A `reqbench.sh` run is publishable only when
`reqanalyze.py`, which the harness runs last and which exits 5 otherwise, passes every gate:
at least 200 measured non-warmup attempts per CDP arm; zero failures over every attempt of
every arm, warmups included, quoted with exact per-arm denominators and two-sided
Clopper-Pearson intervals for any reliability claim; the drift gate, which requires the 95%
confidence interval of the no-render arm's shift between its first and second halves to lie
within 10 ms either way; confirmed teardown and on-disk cleanup of every clone; metadata that
assigns every record to one complete cell; and, when `STALL_MAX_MS` arms it, the stall gate.
Seven fixture runs passed the sample and failure gates and failed the drift gate, none with
a significant shift: `reqbench-182aaea3710b4d7e83ca59b08efb67b6`,
`reqbench-20260813-234548-uffd`, `reqbench-20260813-235446-uffd`,
`reqbench-20260814-014504-uffd`, `reqbench-20260814-020246-uffd`,
`reqbench-20260814-021258-uffd` and `reqbench-20260814-022254-uffd`, each with `publishable`,
`drift.passed` and `drift.significant` false and `n_failed` 0 in its `analysis.json`. Their
records are in `ejc3/fcvm-bench-records` under `bench/chromium/results/`, indexed by
`results/records-20260813.json`, `records-20260814.json` and `records-undated.json`.

### Running it reproducibly

Pin the binary: on a shared host another workload rebuilding `target/release/fcvm` from its
own uncommitted changes swaps the binary under test without any error.

```bash
git worktree add /tmp/pristine --detach origin/main && (cd /tmp/pristine && make build)
FCVM=/tmp/pristine/target/release/fcvm RESULTS=bench/chromium/results/<stamp> \
  bench/chromium/bench.sh run
python3 bench/chromium/analyze.py bench/chromium/results/<stamp>
python3 bench/chromium/charts.py  bench/chromium/results/<stamp>
```

`hostinfo.json` records the binary sha256, git commit, image id, and the load average at start;
`samples/loadavg.jsonl` records load every 5 s so every phase can be reported with the
contention it ran under.
