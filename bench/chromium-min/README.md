# Chromium with less memory

Settings and small patches that lower the memory of the `chrome-headless-shell` fcvm restores in a fresh microVM for each page, at the same speed and with the same pictures. Measured in December 2026 with Chromium 161.0.8219.4 for arm64 Linux, stock and built here, on a c8g.metal-24xl that ran nothing else.

"All kept steps" is the build in the table below with its settings. No web feature is removed. On the host the sandbox and site isolation are as shipped, checked for every process with `min.sh isolation`. In clones every Chromium here, stock included, runs with `--no-sandbox` as fcvm's Chromium guests do: the VM is the boundary.

## Results

One browser on the host with a page drawn, MiB, median of 3 runs: PSS of the whole process tree / private dirty.

| page | stock | setting only | all kept steps | same, pages not seen by the function order | Blood Browser v0.1.2 |
|---|---|---|---|---|---|
| no page yet | 179 / 32 | 179 / 32 | 75 / 27 | 75 / 27 | 19 / 4 |
| example.com | 199.5 / 42.9 | 195.8 / 39.1 | 98.9 / 37.4 | 92.8 / 33.6 | 33.4 / 12.3 |
| en.wikipedia.org | 257.5 / 76.1 | 257.3 / 75.6 | 159.5 / 70.3 | 188.9 / 70.1 | 107.7 / 85.4 |
| www.theguardian.com | 276.0 / 90.2 | 275.2 / 89.3 | 173.1 / 84.5 | 204.5 / 80.5 | 85.2 / 63.0 |
| www.elmundo.es | 428.2 / 228.5 | 396.1 / 197.7 | 291.4 / 192.7 | 346.2 / 191.7 | 354.7 / 332.3 |

Most of the PSS drop is clean pages of the browser's file, which the kernel can drop and which further browsers of the same build share. The memory a browser alone keeps, private dirty, falls much less. Private dirty moves by 4 to 5 MiB between runs of one arm on example.com and theguardian.com.

Each added clone, 8 s after its picture, MiB of guest memory of its own (slope over 1, 4 and 8 clones, median of 3):

| page | stock | settings only | all kept steps | same, pages not seen | one page per VM | Blood Browser |
|---|---|---|---|---|---|---|
| example.com | 91.9 | 71.4 | 66.6 | 68.3 | 59.9 | 53.4 |
| en.wikipedia.org | 174.6 | 128.3 | 125.3 | 144.7 | 115.3 | 106.1 |
| www.theguardian.com | 187.4 | 145.2 | 137.3 | 166.5 | 130.0 | 143.6 |
| www.elmundo.es | 312.6 | 256.2 | 270.0 | 299.6 | 255.3 | 313.5 |

The settings do most of the work in clones. On elmundo.es our build takes 14 MiB more than the settings alone, in all three campaigns that measured it: the page runs code after its picture that the preload list does not hold. "Settings only" used a preload list that had seen all four pages, so compare it with "all kept steps", not with "pages not seen". "One page per VM" is our build with the switches described below. It comes from a later run in the same boot, in which "all kept steps" read 66.6, 124.0, 139.9 and 272.0.

Speed over 14 recorded sites against stock in the same boot, geometric mean of the ratio of medians with 95% intervals:

| arm | where | runs | failed | ms | CPU | own memory at the picture | pictures at .99 or better |
|---|---|---|---|---|---|---|---|
| setting only | host | 140 | 0 | +1.7% [+0.1, +3.1] | +0.2% [-0.1, +0.7] | | 28 of 28 |
| all kept steps | host | 140 | 0 | -5.0% [-6.5, -3.8] | -9.1% [-9.5, -8.8] | | 28 of 28 |
| settings only | clones | 112 | 0 | -2.0% [-4.7, +1.2] | -21.4% [-22.2, -20.8] | -18.2% [-18.8, -17.7] | 28 of 28 |
| all kept steps | clones | 112 | 0 | -10.7% [-13.6, -7.8] | -28.5% [-29.3, -28.0] | -21.3% [-21.7, -20.7] | 28 of 28 |
| Blood Browser | host | 140 | 0 | -56.8% | -79.8% | | 24 of 28 |
| Blood Browser | clones | 112 | 0 | -41.8% | -64.9% | -43.1% | 24 of 28 |

In a later campaign all kept steps matched 26 of 28 on the host. Both others were rtp.pt, at .987 and .989, where stock against itself goes down to .993. The function order and the preload list were recorded on these same 14 sites, so the table above describes pages the build was made for. A second build and list were recorded without the four pages of the memory tables. On those four pages, against stock:

| arm | where | ms | CPU | own memory at the picture |
|---|---|---|---|---|
| all kept steps, pages not seen | host | -4.7% [-8.7, -3.1] | -7.6% [-8.9, -7.2] | |
| all kept steps, pages not seen | clones | -8.7% [-11.4, -6.5] | -23.7% [-25.2, -22.7] | -8.2% [-9.2, -6.7] |
| all kept steps, pages seen | clones | -10.1% [-12.7, -8.7] | -26.7% [-27.8, -25.9] | -19.4% [-20.3, -18.2] |
| settings only, pages seen | clones | +0.1% [-2.8, +2.9] | -18.6% [-20.3, -17.7] | -16.0% [-17.4, -15.0] |

For a page outside the recording, expect these. In a clone most of the memory saved depends on the preload list having seen the page, or one like it. The settings alone were not measured with a list that had not seen the pages.

## The steps

PSS saved on the host by each step, against the arm before it, in an earlier campaign. The first is a switch any Chromium takes; the others need the build.

| step | needs | example | wikipedia | guardian | elmundo |
|---|---|---|---|---|---|
| `--js-flags=--max-semi-space-size=1` | nothing | -0.1 | 0.9 | 1.3 | 31.4 |
| compact relocations (0001) | build | 11.5 | 11.2 | 13.1 | 11.7 |
| picture written straight to shared memory (0002) | build | 0.3 | -0.2 | 0.3 | -1.9 |
| code ordered by the functions a render runs (0003) | build | 65.0 | 64.5 | 73.1 | 69.9 |

- 0002 saves 3 to 4 MiB in each clone and nothing on the host.
- `use_relative_vtables_abi = true` is a GN argument and part of the final build. It saves 9 to 13 MiB PSS for each further browser on a host.
- In the final build, leaving out 0001 changes ms and CPU by less than the noise. As the only patch it cost 4 ms at each cold start.
- Settings of the VM, clones only: the browser's touched pages read into the page cache before the snapshot (`CM_PRELOAD=touched`), 4 CPUs in place of 8, and `--balloon 0 --free-page-reporting --free-page-reporting-kib 4`.

Not in "all kept steps":

- **0004, network service forked from the unsandboxed zygote.** Another 4 to 8 MiB PSS on the host. The network service then shares its address layout with the GPU process, which weakens isolation, so it is a separate option.
- **One page per VM.** `--no-sandbox --single-process --no-zygote --in-process-gpu` with the network service in the process and site isolation off. In a soak of 560 renders an arm against all kept steps: 0 failures, own memory at the picture -14.8%, CPU -12.7%, ms -1.8%, but p90 +5.5%. 558 of 560 pictures matched at .99 or better (544 of 546 for all kept steps); the two others in each arm were an advert on MDN. Chromium does not support `--single-process`. Only for a VM that draws one page and is then thrown away: a VM that opens several sites, keeps a login or is reused needs the normal settings. Nothing here changes a default.
- **Rejected:** no HTTP cache, no spare renderer, one zygote, small allocator thread caches, 2 CPUs, other raster tile sizes, 16 KiB free page reports, preloading whole files, an 8 MiB initial old space.
- **Not settled:** `--js-flags=--optimize-for-size` in place of the semi-space switch. On the host it took elmundo.es from 192 to 178 MiB private dirty and left the other pages, ms and CPU level. It was not measured in clones.

A page's features (WebAssembly, compiled JavaScript, WebGL 1 and 2 in software, image and video formats, audio, fonts, workers, storage and others, 25 answers from `features.mjs`) are the same as stock's.

## Run it

`min.sh` lists its commands. The machine needs what `bench/blood-browser/run.sh` needs.

```bash
bench/chromium-min/min.sh setup && bench/chromium-min/min.sh start
bench/chromium-min/min.sh variant stock
bench/chromium-min/min.sh variant small flags="--js-flags=--max-semi-space-size=1"
bench/chromium-min/min.sh alone out/alone host:stock host:small blood -- --reps 3
bench/chromium-min/min.sh guard out/guard host:stock host:small -- --reps 10 --pictures
python3 bench/chromium-min/table.py alone out/alone
```

Modes: `alone` is one browser on the host, `stack` several, `clones` is memory for each added clone, `guard` is ms, CPU and pictures.

`build/` builds Chromium on an arm64 host in a container without a network. An ordering file fits only the build it was recorded from, so make it in this order: build with 0001 to 0003, write that build's function table with `build/order.py --table`, record with `functions.sh` and `touched.sh`, make the order with `build/order.py --hits`, and link again with `headless_orderfile_path` set to it.
