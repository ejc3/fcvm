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

| arm | what starts for every page |
|---|---|
| `blood-host` | `blood-browser screenshot`, a process on the host |
| `chromium-host` | `chrome-headless-shell --screenshot`, a process on the host |
| `chromium-fcvm` | `fcvm snapshot run`: a clone whose Chromium is running, driven over DevTools |
| `blood-fcvm` | `fcvm snapshot run`: a clone whose Blood Browser HTTP service is running |

Two sets of pages, both served from the host's loopback:

- `blood`: the 40 pages of Blood Browser's own benchmark (`bench/pages.mjs` in its repository).
- `sites`: the 14 recorded sites in `bench/chromium/corpus-live`, over HTTPS under their own names.

## Results

2026-12-26, one boot of a c8gd.metal-24xl (96 arm64 CPUs, 192 GiB) on fcvm's host kernel, fcvm at `e77ebc30f`, Blood
Browser v0.1.2, `chrome-headless-shell` 161.0.8219.4. 10 passes, no failed screenshot. Clones: 8 vCPUs, 1 GiB, 2 MiB pages, copy mode, TUN
stack, pooled namespaces. Median (90th percentile) in ms from starting the process to a complete PNG:

| arm | 40 benchmark pages | 14 recorded sites | VM ready |
|---|---|---|---|
| `blood-host` | 14.1 (34.1) | 65.0 (768.4) | |
| `blood-fcvm` | 42.4 (54.2) | 92.7 (803.6) | 27.6 |
| `chromium-fcvm` | 91.7 (132.6) | 178.0 (727.5) | 28.0 |
| `chromium-host` | 119.0 (172.1) | 212.5 (932.8) | |

`VM ready` is the time to an open connection to the browser in the clone, on the 40 pages. Pages whose picture agrees with
host Chromium's to 0.99 or more:

| picture | 40 benchmark pages | 14 recorded sites |
|---|---|---|
| Blood Browser at the load event | 32 | 12 |
| Blood Browser with its default wait (medians 13.8 and 72.6 ms, one pass) | 39 | 12 |
| `chromium-fcvm` | 40 | 13 |
| the same host Chromium again | 40 | 14 |

`chromium-fcvm` misses one: a news site whose video had not drawn yet at the load event.

Memory each added clone takes, from 1 to 16 clones holding en.wikipedia.org:

| clone | settings timed above | 4 KiB pages, memory shared with the snapshot |
|---|---|---|
| Chromium | 877 MiB of 2 MiB pages | 211 MiB |
| Blood Browser | 685 MiB of 2 MiB pages | 146 MiB |

The timed settings copy the recorded working set into each clone's own 2 MiB pages: they are the fast end of that trade.

## Method

- One page at a time, so these are latencies and not a rate, the arms interleaved, their order rotated. `REPS` passes (default 10) over every page.
- The clock starts before the process is spawned (`blood-browser`, `chrome-headless-shell` or `fcvm`) and stops when the harness holds a complete PNG of the
  asked size. Ending the browser or the clone is not timed.
- Every arm takes the picture at the load event. A VM's snapshot holds a started, warm browser and none of the test pages.
- `tune` picks fcvm's settings in runs of its own, and both VM arms then use the same ones (`TUNED`): vCPUs, 2 MiB or
  4 KiB guest pages, the memory server's mode, and the network stack. Two passes over the pages before each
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
