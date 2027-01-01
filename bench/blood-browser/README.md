# Blood Browser and Chromium, a fresh browser for every page

Measures the time from starting a browser to holding its screenshot, for [Blood Browser](https://github.com/context-dot-dev/blood-browser)
and Chromium, each started on the host and each restored in an fcvm clone.

```bash
make build setup-default
make bench-blood-browser OUT=/path/to/results
```

That needs a machine with KVM that does nothing else, sudo, podman, 28 GiB of memory for the 2 MiB page pool, and
port 53 of `127.0.0.1` and `127.0.0.2` and ports 80 and 443 of `127.0.0.1` free. `bench/blood-browser/run.sh` without arguments lists
the steps. They also run one at a time, after `setup` and `start`
(`make bench-blood-browser STEP=run OUT=...`).

`KITESURF="NAME=DIR ..."` adds an arm for each [Kitesurf](https://github.com/cloudflare/kitesurf) build that
`fleet/ami/renders/kitesurf-dist.sh` made in `DIR`, with its bundle in `DIR/dist-default`. `SUITES=sites` runs one set of pages.

| arm | what starts for every page |
|---|---|
| `blood-host` | `blood-browser screenshot`, a process on the host |
| `chromium-host` | `chrome-headless-shell --screenshot`, a process on the host |
| `chromium-fcvm` | `fcvm snapshot run`: a clone whose Chromium is running, driven over DevTools |
| `blood-fcvm` | `fcvm snapshot run`: a clone whose Blood Browser HTTP service is running |
| each `KITESURF` name | a new session of a Kitesurf engine that stays running on the host |

Two sets of pages, both served from the host's loopback:

- `blood`: the 40 pages of Blood Browser's own benchmark (`bench/pages.mjs` in its repository).
- `sites`: the 14 recorded sites in `bench/chromium/corpus-live`, over HTTPS under their own names.

## Results

One boot of a c8gd.metal-24xl (96 arm64 CPUs, 192 GiB) for the first three tables, 2026-12-27: fcvm at `af850c07e` on
fcvm's host kernel (7.3.8), its data on btrfs across the instance's NVMe disks, Blood Browser v0.1.2,
`chrome-headless-shell` 161.0.8219.4. The two latency tables are 10 passes, with no failed screenshot. Clones: 8 vCPUs,
1 GiB, 2 MiB pages, copy mode, TUN stack, pooled namespaces. Times are the median (90th percentile) over all pages and
passes together, in ms from starting the process to a complete PNG. `VM ready` is the median time from starting `fcvm`
until the clone's browser answers: an open DevTools connection for Chromium, a `/health` response for Blood Browser. The
last column counts the pages whose first-pass picture agrees to 0.99 or more (1 is identical) with a reference picture,
which the same Chromium build takes on the host over DevTools.

The 14 recorded sites:

| arm | ms | VM ready | pictures that agree |
|---|---|---|---|
| `blood-host` | 63.1 (756) | | 12 |
| `blood-fcvm` | 90.2 (773) | 28.0 | 12 |
| `chromium-fcvm` | 172.6 (753) | 32.4 | 13 |
| `chromium-host` | 211.3 (929) | | 14 |
| `kitesurf`, 2026-12-18 (`8ff319c88`) | 437.4 (3348) | | 2 |
| `kitesurf-nov` (`f964846eb`) | 505.0 (1619) | | 2 |

`chromium-fcvm` misses one, rtp.pt/noticias (0.925): its video had not drawn in the picture. Kitesurf's engine was already running,
so its clock starts at the connection and holds no browser start. Its older commit is quicker on elmundo.es (1038 ms against 5808),
where its picture has no photographs, and slower on rtp.pt (5486 against 3346). With 14 sites the 90th percentile falls on the second
slowest: rtp.pt for `kitesurf`, theguardian.com for `kitesurf-nov`.

Blood Browser's 40 benchmark pages:

| arm | ms | VM ready | pictures that agree |
|---|---|---|---|
| `blood-host` | 13.1 (29.0) | | 32 |
| `blood-fcvm` | 39.1 (52.9) | 29.1 | 32 |
| `chromium-fcvm` | 85.5 (118.9) | 28.0 | 40 |
| `chromium-host` | 115.3 (166.8) | | 40 |
| `kitesurf` | 194.6 (301.8) | | 5 |
| `kitesurf-nov` | 209.0 (307.6) | | 4 |

With its default wait, in place of the load event, the `blood-browser` command on the host agrees on 39 of those 40 at a median of
13.3 ms, and on 12 of the 14 sites at a median of 104.9 ms (one pass each).

The 14 recorded sites again on 2026-12-31, with [bench/chromium-min](../chromium-min)'s build of `chrome-headless-shell` as a
further arm (`chromium-min-fcvm`, `MIN_SHELL=DIR`, its preload list recorded by `bench/chromium-min/touched.sh`) and Kitesurf at
`e743efc4c`. One boot of an m8gd.metal-24xl, fcvm's host kernel (7.3.8), 10 passes, no failed screenshot, clone settings as above:

| arm | ms | VM ready | pictures that agree |
|---|---|---|---|
| `blood-host` | 62.3 (761) | | 12 |
| `blood-fcvm` | 92.9 (799) | 27.7 | 12 |
| `chromium-min-fcvm` | 174.8 (698) | 29.8 | 13 |
| `chromium-fcvm` | 194.6 (778) | 27.5 | 13 |
| `chromium-host` | 205.4 (921) | | 14 |
| `kitesurf`, 2026-12-30 (`e743efc4c`) | 439.2 (3361) | | 2 |

`chromium-min-fcvm` has a lower median than `chromium-fcvm` on each of the 14 sites. The rows are in fcvm-bench-records, listed in
`results/records-blood-browser-20261231.json`; `results/blood-browser-20261231/` here holds `box.txt` and `report.txt`.

Memory each added clone takes from the host, from 1 to 16 clones holding en.wikipedia.org:

| clone | settings timed above | 4 KiB pages, memory shared with the snapshot |
|---|---|---|
| Chromium | 844 MiB | 186 MiB |
| Blood Browser | 670 MiB | 136 MiB |

The first column is the 2 MiB pages each added clone took from the pool (873 MiB with Chromium, 663 with Blood Browser) plus the
change in memory in use outside the pool (29 MiB less, 7 MiB more). The two columns replay different working sets: the first what the
timed run over the 14 sites had recorded, the second what one clone recorded while drawing en.wikipedia.org.

The timed settings copy the recorded working set into each clone's own 2 MiB pages, trading memory for time. `tune` timed 4 KiB pages
(223.0 ms) and `minor` mode (194.8 ms) one at a time against 171.1 ms; it did not time the two together, as in the second column.

The rows and their settings are in
[fcvm-bench-records](https://github.com/ejc3/fcvm-bench-records/tree/main/bench/blood-browser/results/blood-browser-20261227), listed
with their hashes in `results/records-blood-browser-20261227.json`, with the pictures of rtp.pt and elmundo.es.
`results/blood-browser-20261227/` here holds the versions (`box.txt`) and the tables `report.py` prints from the rows (`report.txt`).

### Small pages that start with the pages a clone writes

`held` is `fcvm snapshot hold` with `snapshot run --memory-base`: 4 KiB pages shared with the snapshot, and no memory server. One clone
draws the pages `LIST` names (default en.wikipedia.org) and `fcvm snapshot prefault-list` writes down which pages of memory it wrote. Every
later clone has its copies of those before it runs. The 14 recorded sites, 2026-12-27, one boot of a c8g.metal-24xl, fcvm at `2471c2fd1`,
10 passes, no failed screenshot. Times and memory are measured as above:

| clone | memory | ms | each added clone |
|---|---|---|---|
| Chromium | 2 MiB pages, copied | 167.5 (722) | 674 MiB |
| | 4 KiB pages, shared | 296.5 (1038) | 183 MiB |
| | 4 KiB pages, `held` | 240.2 (878) | 198 MiB |
| Blood Browser | 2 MiB pages, copied | 91.2 (779) | 481 MiB |
| | 4 KiB pages, shared | 160.2 (1082) | 115 MiB |
| | 4 KiB pages, `held` | 128.2 (925) | 129 MiB |

A list from example.com gave the same times in the run before it, on the same boot (238.9 and 124.6 ms). A list from all 14 sites is
refused: that clone had written 362 MiB of its 1 GiB, and fcvm lists at most a quarter. The clone still maps the pages it only reads one at
a time, at first use. `--prefault-map`, which has KVM map them before the VM runs, needs x86.

The rows of these runs, and of the same runs on the commit before (`d21f8ace3`), are in
[fcvm-bench-records](https://github.com/ejc3/fcvm-bench-records/tree/main/bench/blood-browser/results/held-memory-20261227).

## Method

- One page at a time, so these are latencies and not a rate, the arms interleaved, their order rotated. `REPS` passes (default 10) over every page.
- The clock starts before the process is spawned (`blood-browser`, `chrome-headless-shell` or `fcvm`) and stops when the harness holds a complete PNG of the
  asked size. Ending the browser or the clone is not timed.
- Every arm takes the picture at the load event. A VM's snapshot holds a started, warm browser and none of the test pages.
- `tune` compares fcvm's settings in runs of its own, with Chromium over the 14 sites for 4 passes. It chooses nothing: both VM arms use
  the ones in `TUNED` (vCPUs, `huge` or `4k` guest pages, the memory server's mode (or `held`), the network stack; pass another machine's as
  `TUNED="..."`). Medians in this campaign: 170.3 ms with 16 vCPUs, 171.1 with the default, 173.0 with 4, and 190 ms or more for each
  other setting.
- Two passes over the pages before each measured run record the pages of memory the clones touch, which later clones get up front.
- Pictures are compared with host Chromium's by Blood Browser's own scorer (`tests/lab/score.mjs`). `reference again` is a second
  picture by the same Chromium, which is how much a page differs from itself. Blood Browser's
  command waits for a page to settle by default, so its picture with that default is scored too (`blood-default-wait`).
- `memory` reports the largest process's peak for the host arms, and for the VM arms what each added clone takes from the host, from
  1 to 16 clones that have all drawn the same page. Arms on 4 KiB pages that share the snapshot's memory
  (`--uffd-mode minor`) are listed beside the timed ones: each added clone takes less.

Chromium is the same build on the host and in the VM, Playwright's `chrome-headless-shell`. `tune` also has an arm with Debian's full Chromium in the VM. Clones on the
TUN stack take their network namespace from a pool built ahead of time (`fcvm netpool serve`), and clones on pasta build their own.
`tune`, `run` and `memory` each fail if a TUN clone did not get one.

`run.sh setup` pins Blood Browser (release and commit), Node.js and Playwright by version. It checks the Blood Browser and Node.js
downloads against the hashes published with them. Playwright downloads its own browser.
