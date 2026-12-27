# Blood Browser and Chromium, a fresh browser for every page

Measures the time from starting a browser to holding its screenshot, for [Blood Browser](https://github.com/context-dot-dev/blood-browser)
and Chromium, each started on the host and each restored in an fcvm clone.

```bash
make build setup-default
make bench-blood-browser OUT=/path/to/results
```

That needs a machine with KVM that does nothing else, sudo, podman, 28 GiB of memory for the 2 MiB page pool, and
ports 53, 80 and 443 of `127.0.0.1` and `127.0.0.2` free. `bench/blood-browser/run.sh` without arguments lists the steps, which also run
one at a time (`make bench-blood-browser STEP=run OUT=...`).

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

One boot of a c8gd.metal-24xl (96 arm64 CPUs, 192 GiB) on fcvm's host kernel for each table, Blood Browser v0.1.2,
`chrome-headless-shell` 161.0.8219.4. 10 passes, no failed screenshot. Clones: 8 vCPUs, 1 GiB, 2 MiB pages, copy mode, TUN
stack, pooled namespaces. Times are the median (90th percentile) in ms from starting the process to a complete PNG. `VM ready` is
the median time to an open connection to the browser in the clone. The last column counts the pages whose picture agrees with
host Chromium's to 0.99 or more.

The 14 recorded sites, 2026-12-27, fcvm at `666827475`:

| arm | ms | VM ready | pictures that agree |
|---|---|---|---|
| `blood-host` | 63.3 (757) | | 12 |
| `blood-fcvm` | 92.1 (810) | 27.5 | 12 |
| `chromium-fcvm` | 177.6 (743) | 31.5 | 13 |
| `chromium-host` | 207.5 (921) | | 14 |
| `kitesurf`, 2026-12-18 (`8ff319c88`) | 447.6 (3352) | | 2 |
| `kitesurf-nov` (`f964846eb`) | 504.5 (1608) | | 2 |

`chromium-fcvm` misses one: a news site whose video had not drawn yet at the load event. Kitesurf's engine was already running and its
clock starts at the connection, so its times hold no start. Its older commit is quicker on one news site because it leaves out the
photographs, which is where the two 90th percentiles part.

Blood Browser's 40 benchmark pages, 2026-12-26, fcvm at `e77ebc30f`:

| arm | ms | VM ready | pictures that agree |
|---|---|---|---|
| `blood-host` | 14.1 (34.1) | | 32 |
| `blood-fcvm` | 42.4 (54.2) | 27.6 | |
| `chromium-fcvm` | 91.7 (132.6) | 28.0 | 40 |
| `chromium-host` | 119.0 (172.1) | | 40 |

With its default wait Blood Browser agrees on 39 of those 40, at a median of 13.8 ms (one pass).

Memory each added clone takes, from 1 to 16 clones holding en.wikipedia.org:

| clone | settings timed above | 4 KiB pages, memory shared with the snapshot |
|---|---|---|
| Chromium | 877 MiB of 2 MiB pages | 211 MiB |
| Blood Browser | 685 MiB of 2 MiB pages | 146 MiB |

The timed settings copy the recorded working set into each clone's own 2 MiB pages: they are the fast end of that trade.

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
- `tune` compares fcvm's settings in runs of its own. It chooses nothing: `TUNED` holds the ones both VM arms use, its default
  is the fastest of the recorded comparison, and another machine's is passed in (`TUNED="8 huge copy tun"`). They are vCPUs, 2 MiB or
  4 KiB guest pages, the memory server's mode (or `held`), and the network stack. Two passes over the pages before each
  measured run record the pages of memory the clones touch, which later clones get up front.
- Pictures are compared with host Chromium's by Blood Browser's own scorer (`tests/lab/score.mjs`). `reference again` is a second
  picture by the same Chromium, which is how much a page differs from itself. Blood Browser's
  command waits for a page to settle by default, so its picture with that default is scored too (`blood-default-wait`).
- `memory` reports the largest process's peak for the host arms, and for the VM arms what each added clone takes from the host, from
  1 to 16 clones that have all drawn the same page. A clone on 2 MiB pages also reserves its whole guest size
  from the pool, so arms on 4 KiB pages that share the snapshot's memory (`--uffd-mode minor`) are listed beside them:
  slower to restore, and smaller.

Chromium is the same build on the host and in the VM, Playwright's `chrome-headless-shell`. `tune` also has an arm with Debian's full Chromium in the VM. Clones on the
TUN stack take their network namespace from a pool built ahead of time (`fcvm netpool serve`), and clones on pasta build their own.
`run` fails if a TUN clone did not get one.

`run.sh setup` pins Blood Browser, Node.js and Playwright by version and checks the downloads' published hashes.
