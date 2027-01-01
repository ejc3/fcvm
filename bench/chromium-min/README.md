# Chromium with less memory

Settings and small patches that lower the memory of `chrome-headless-shell`, on a host and in the fresh microVM fcvm restores for each page. Over 14 recorded pages our build draws in 5.0% less time on the host and 10.7% less in clones, and one browser's PSS falls by 32 to 50%. The one switch that needs no build costs 1.7% in time on the host. All 28 pictures compared matched stock's at 0.99 or better in the main campaign, 26 of 28 in a later one. Measured in December 2026 with Chromium 161.0.8219.4 for arm64 Linux, stock and built here, on a c8g.metal-24xl that ran nothing else.

**What we changed**, with a link to each change. The first four are in the browser itself, the last two apply to VMs restored from a snapshot.

- **Code laid out by what pages run most.** We recorded which functions 14 pages use, and the linker puts those next to each other, the ones most pages use first. Loading a page then touches fewer parts of the browser's file. [Build switch](patches/0003-Let-headless_shell-be-linked-with-a-symbol-ordering-.patch), [how the functions are recorded](functions.sh), [how they are ordered](build/order.py).
- **Screenshots skip a copy.** When a page is composited in software, as it is here, the picture is read straight into shared memory. Before, it was read into a buffer and then copied there, 3.9 MiB each for a 1280x800 page. [Patch](patches/0002-Read-a-picture-of-a-software-composited-page-straigh.patch).
- **A smaller relocation table.** It was 12.5 MB, and the loader reads the whole table in every process that is started with `exec`. It is now packed. [Patch](patches/0001-Pack-relative-relocations-as-RELR-on-Linux.patch).
- **Relative vtables**, a build argument: the tables of C++ methods hold offsets, which each process does not have to rewrite. [Details](#the-steps).
- **Code and fonts cached in the snapshot.** The guest reads the parts of these files that the recorded pages use before its snapshot is taken. Every clone finds them in memory and shares them. [Loader](chromium.sh), [how the list is recorded](touched.sh).
- **VM settings.** 4 CPUs in place of 8, a balloon device that holds no memory, and free memory reported to the host in 4 KiB blocks.

**Isolation.** On the host, Chromium's sandbox and site isolation flags are left alone. `min.sh isolation` lists each process's seccomp filters, no-new-privileges bit, capabilities, namespaces and `--no-sandbox` flag, on the first page selected only. In clones every Chromium here, stock included, runs with `--no-sandbox`, as fcvm's Chromium guests do. Nothing in the guest then separates a renderer that a page has taken over from the browser process, its other open pages and the VM's network. The VM is the only boundary, so each page gets a fresh clone. No clone configuration below is safe for logins, several sites or reuse: that needs Chromium's sandbox on, which was not measured.

**Features.** The build gives stock's answers to the 25 probes in `features.mjs` (WebAssembly, compiled JavaScript, image and video formats, audio, fonts, workers, storage and others). WebGL gives no context in either browser with the flags measured here. With `--enable-unsafe-swiftshader` it works in both.

**Terms.** An *arm* is one configuration under test. A *clone* is a microVM restored from a snapshot in which the browser already runs; its *own memory* is the guest memory it no longer shares with the snapshot. *PSS* counts a page shared by several processes in equal parts, and *private dirty* is memory written by one process and shared with none. *Function order* is a linker input that puts the functions a render runs side by side. The *preload list* names the pages of the browser's files that a render touches; a guest reads them before its snapshot, so that clones share them. *ms* runs from starting the browser, or `fcvm snapshot run`, to the whole PNG. *CPU* is the CPU time of the browser or clone up to then, the VMM included. A *picture score* compares a picture with stock's first one of that page, by Blood Browser's `score.mjs`; 1 is identical. The first two rounds are compared, 28 pictures an arm. *Setting only* is stock with the semi-space switch, on the host. *Settings only* is stock with the VM settings, in clones. *Final build* is our build with the same switch or the same VM settings.

## Results

One browser on the host, 2 s after its picture, MiB, median of 3: PSS of all its processes / private dirty.

| page | stock | setting only | final build | final build, pages not seen by the function order | Blood Browser v0.1.2 |
|---|---|---|---|---|---|
| no page yet | 179 / 32 | 179 / 32 | 75 / 27 | 75 / 27 | 19 / 4 |
| example.com | 199.5 / 42.9 | 195.8 / 39.1 | 98.9 / 37.4 | 92.8 / 33.6 | 33.4 / 12.3 |
| en.wikipedia.org | 257.5 / 76.1 | 257.3 / 75.6 | 159.5 / 70.3 | 188.9 / 70.1 | 107.7 / 85.4 |
| www.theguardian.com | 276.0 / 90.2 | 275.2 / 89.3 | 173.1 / 84.5 | 204.5 / 80.5 | 85.2 / 63.0 |
| www.elmundo.es | 428.2 / 228.5 | 396.1 / 197.7 | 291.4 / 192.7 | 346.2 / 191.7 | 354.7 / 332.3 |

Most of the PSS drop is clean pages of the browser's file. Private dirty falls much less, and moves by 4 to 5 MiB between runs of one arm on example.com and www.theguardian.com.

Each added clone's own memory, MiB: the slope over 1, 4 and 8 open clones, 8 s after the last picture at each count, median of 3.

| page | stock | settings only | final build | final build, pages not seen | single process | Blood Browser |
|---|---|---|---|---|---|---|
| example.com | 91.9 | 71.4 | 66.6 | 68.3 | 59.9 | 53.4 |
| en.wikipedia.org | 174.6 | 128.3 | 125.3 | 144.7 | 115.3 | 106.1 |
| www.theguardian.com | 187.4 | 145.2 | 137.3 | 166.5 | 130.0 | 143.6 |
| www.elmundo.es | 312.6 | 256.2 | 270.0 | 299.6 | 255.3 | 313.5 |

- The settings give most of the memory saved in clones, and the build most of the time.
- On www.elmundo.es the three builds with a function order took 14 to 17 MiB more than the settings alone, in both campaigns that compared them. It is not explained.
- "Settings only" used a preload list that had seen these pages. Compare it with "final build", not with "pages not seen".
- "Single process" is the final build with the switches given below, from a later run in the same boot. The final build read 66.6, 124.0, 139.9 and 272.0 there.

Speed against stock in the same boot, over 14 recorded URLs on 10 host names (5 are TodoMVC apps): the geometric mean over pages of the ratio of medians, with 95% intervals from resampling runs.

| arm | where | runs | failed | ms | CPU | own memory at the picture | pictures at 0.99 or better |
|---|---|---|---|---|---|---|---|
| setting only | host | 140 | 0 | +1.7% [+0.1, +3.1] | +0.2% [-0.1, +0.7] | | 28 of 28 |
| final build | host | 140 | 0 | -5.0% [-6.5, -3.8] | -9.1% [-9.5, -8.8] | | 28 of 28 |
| settings only | clones | 112 | 0 | -2.0% [-4.7, +1.2] | -21.4% [-22.2, -20.8] | -18.2% [-18.8, -17.7] | 28 of 28 |
| final build | clones | 112 | 0 | -10.7% [-13.6, -7.8] | -28.5% [-29.3, -28.0] | -21.3% [-21.7, -20.7] | 28 of 28 |
| Blood Browser | host | 140 | 0 | -56.8% [-57.8, -56.1] | -79.8% [-79.9, -79.5] | | 24 of 28 |
| Blood Browser | clones | 112 | 0 | -41.8% [-43.4, -39.5] | -64.9% [-65.2, -64.0] | -43.1% [-43.4, -42.3] | 24 of 28 |

In the later host campaign the two pictures under 0.99 were both of rtp.pt, at 0.987 and 0.989. Stock against itself goes down to 0.993 there.

The function order and the preload list were recorded on these same 14 pages. A second build and list were recorded without the four pages of the memory tables. On those four pages, against stock:

| arm | where | ms | CPU | own memory at the picture |
|---|---|---|---|---|
| final build, pages not seen | host | -4.7% [-8.7, -3.1] | -7.6% [-8.9, -7.2] | |
| final build, pages not seen | clones | -8.7% [-11.4, -6.5] | -23.7% [-25.2, -22.7] | -8.2% [-9.2, -6.7] |
| final build, pages seen | clones | -10.1% [-12.7, -8.7] | -26.7% [-27.8, -25.9] | -19.4% [-20.3, -18.2] |
| settings only, pages seen | clones | +0.1% [-2.8, +2.9] | -18.6% [-20.3, -17.7] | -16.0% [-17.4, -15.0] |

So on these four pages a clone saves 8.2% of its own memory at the picture when they were not recorded, against 19.4% when they were. The function order and the preload list changed together, so this does not say which of them matters. The settings alone were not measured with a list that had not seen the pages.

## The steps

PSS saved on the host by each step against the arm before it, MiB, in an earlier campaign. A minus is an increase.

| step | needs | example.com | en.wikipedia.org | www.theguardian.com | www.elmundo.es |
|---|---|---|---|---|---|
| `--js-flags=--max-semi-space-size=1` | nothing | -0.1 | 0.9 | 1.3 | 31.4 |
| compact relocations (0001) | build | 11.5 | 11.2 | 13.1 | 11.7 |
| picture written straight to shared memory (0002) | build | 0.3 | -0.2 | 0.3 | -1.9 |
| functions and constants ordered by what a render uses (0003) | build | 65.0 | 64.5 | 73.1 | 69.9 |

These add up to 76 to 111 MiB, and the first table shows 98 to 137. The final build came later. It adds relative vtables, and its order was recorded from a build that already had them, on the host as well as in a container. It draws the same pages in 17 to 26 MiB less than the last row's build.

- **0001** costs time. In the final build it adds 0.9% CPU [+0.5, +1.4] and 0.5% ms [-0.5, +2.6]. It saves 5 MiB there before a page is drawn, not 11 to 13.
- **0002** saves 3 to 7 MiB in each clone and nothing on the host.
- **`use_relative_vtables_abi = true`** is a GN argument. It saves 9 to 13 MiB for each further browser on a host. With an order recorded before it was set, one browser alone took 5 to 10 MiB more.
- **VM settings,** clones only: the preload list (`CM_PRELOAD=touched`), 4 CPUs in place of 8, and `--balloon 0 --free-page-reporting --free-page-reporting-kib 4`. The clones measured here do not use the semi-space switch.

Not in the final build:

- **0004, unsandboxed utility processes forked from the unsandboxed zygote.** A zygote is a process Chromium starts early and forks its children from. The patch applies to every utility process that runs without a sandbox, the network service among them. It saves another 4 to 8 MiB PSS on the host. The forked processes have the zygote's address layout, so an address leaked from one of them tells the layout of the zygote, the GPU process and the network service.
- **Single process.** `--single-process --no-zygote --in-process-gpu --enable-features=NetworkServiceInProcess2 --disable-site-isolation-trials --disable-features=IsolateOrigins,site-per-process`, with the guest's `--no-sandbox`. The page, the network stack, cookies and DevTools share one process, and so do cross-site frames on the page. The flag exists, but Chromium's documentation calls the mode purely for test and debugging. In a soak of 560 renders an arm against the final build it had 0 failures, own memory at the picture -14.8%, CPU -12.7%, ms -1.8% and p90 +5.5%. 558 of 560 pictures matched, and 544 of 546 of the final build's own, whose other 14 are the reference. The two misses in each arm were an advert on MDN. Use it only in a VM that draws one page without a login and is then thrown away.
- **Rejected:** no HTTP cache, no spare renderer, one zygote, small allocator thread caches, 2 CPUs, other raster tile sizes, 16 KiB free page reports, preloading whole files, an 8 MiB initial old space.
- **Not settled:** `--js-flags=--optimize-for-size` in place of the semi-space switch. On the host it took www.elmundo.es from 192 to 178 MiB private dirty in one campaign and left the other pages, ms and CPU level. It was not measured in clones.

`pages-image.sh SHELL_DIR` builds the image Pages mode's clones run (`fleet/ami/renders`) from a directory that holds the
build's files, its licences and `touched.list`.

## Run it

Use a machine that does nothing else: an arm64 host with KVM, cgroup v2, podman, gcc, sudo without a password, and what [Blood Browser's benchmark](../blood-browser/README.md) needs except its 2 MiB page pool. Run `make build setup-default` first. These scripts change the host:

- `setup` installs packages and fonts.
- `start` makes the whole system trust a test CA, sets `vm.nr_hugepages` to 0 and makes the cgroup `/sys/fs/cgroup/cm`.
- Each measurement drops the page cache and waits for a load below 1.
- `stop` ends the servers and removes the CA. Run it after a failed run too. The packages, fonts, cgroup, images and snapshots stay, and the page pool is not put back.

Everything below is bash, from `bench/chromium-min`. It is put together from the scripts that made these results, and was not run again as one sequence. The settings alone, with stock's browser:

```bash
./min.sh setup && ./min.sh start        # start also names the variant "stock"
FOUR='en.wikipedia|www.elmundo|www.theguardian|example'; SEMI=--js-flags=--max-semi-space-size=1
VM=(env="CM_PRELOAD=touched" cpus=4 run="--balloon 0 --free-page-reporting --free-page-reporting-kib 4")
listed() { # VARIANT DIR: a copy of the variant's browser in DIR, with the preload list of that very binary
  ./touched.sh "$(./min.sh image "$1")" "$2.lists"; cp -r "$(jq -r .dir "${WORK:-$HOME/bb}/variants/$1.json")" "$2"
  python3 -I touched.py join "$2".lists/*.list > "$2/touched.list"; }
listed stock ~/stock-vm
./min.sh variant small flags="$SEMI"
./min.sh variant small-vm shell="$HOME/stock-vm" "${VM[@]}"
```

The build runs in a container without a network and needs Linux 6.7 or later. By default it uses 80 CPUs (`JOBS`) and up to 220 GiB of memory (`MEM`). An order fits only the build it was recorded from, so build, record, and link again with the same patches and arguments:

```bash
B=/path/to/an/empty/directory; mkdir -p "$B"/{home,tmp,logs,orders}
build/fetch.sh "$B"; build/image.sh "$B"; build/box.sh "$B" /s/build/clang.sh; build/box.sh "$B" /s/build/prep.sh
P=($(ls patches/000[123]* | sed 's,^,/s/,')); GN='use_relative_vtables_abi = true'
build/box.sh "$B" /s/build/build.sh first "$GN" "${P[@]}"
cp "$B/cr/src/out/r/headless_shell" "$B/first.unstripped"     # the next link overwrites it
PAIR=("$B/out/first/chrome-headless-shell" "$B/first.unstripped" --readelf "$B/cr/src/third_party/llvm-build/Release+Asserts/bin/llvm-readelf")
python3 build/order.py --table "${PAIR[@]}" > "$B/first.table"

./min.sh variant first shell="$B/out/first"; I="$(./min.sh image first)"
./functions.sh "$I" "$B/first.table" "$B/hits" 2
for w in four rest; do [ $w = four ] && p="^($FOUR)" || p="^(?!$FOUR)"
  ./min.sh variant "first-$w" shell="$B/out/first" flags="$SEMI" env="LD_PRELOAD=$B/hits/fnrec.so FNREC=$B/first.table FNREC_HITS=$B/hits/host-$w.hits FNREC_NAME=chrome-headless-shell"
  ./min.sh guard "$B/record-$w" "host:first-$w" -- --reps 1 --pages "$p"; done
./touched.sh "$I" "$B/first.lists"; python3 -I touched.py join "$B"/first.lists/*.list > "$B/first.list"
python3 build/order.py --hits "$B/hits" --touched "$B/first.list" "${PAIR[@]}" > "$B/orders/final.order"

build/box.sh "$B" /s/build/build.sh final "$GN headless_orderfile_path = \"/b/orders/final.order\"" "${P[@]}"
./min.sh variant final shell="$B/out/final" flags="$SEMI"
listed final "$B/final-vm"               # recorded again: the link moved every page
./min.sh variant final-vm shell="$B/final-vm" "${VM[@]}"
```

The first build of ours already had an order, from an earlier round of the same steps. For the build that had not seen the four pages, leave their files out of `hits` (and `host-four.hits`) and out of `first.lists` before `order.py`, and out of `final-vm.lists` before `touched.py join`.

The tables:

```bash
./min.sh alone out/alone host:stock host:small host:final blood -- --reps 3 --pages "^($FOUR)"
./min.sh guard out/host host:stock host:small host:final blood -- --reps 10 --pictures
./min.sh guard out/clones vm:stock vm:small-vm vm:final-vm bloodvm -- --reps 8 --pictures
./min.sh clones out/each vm:stock vm:small-vm vm:final-vm bloodvm -- --reps 3 --counts 1,4,8 --settle 8000 --pages "^($FOUR)"
python3 table.py alone out/alone         # the "drawn PSS" column and the "dirty" after it
python3 table.py guard out/host; python3 table.py guard out/clones
python3 table.py clones out/each         # the own_each column
./min.sh stop
```

The soak is `guard` with `--reps 40 --keep 40 --pictures`. `stack` opens several browsers on the host, `isolation` is described above, and `dump` gives Chromium's own account of its allocators.
