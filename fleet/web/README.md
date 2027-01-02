# fleet/web: the fleet's page

The page for the fleet in `docs/fleet/ARCHITECTURE.md`. It is a Next.js app built for
Cloudflare Workers with OpenNext. It reads the coordinator's state over one WebSocket
(`fleet/PROTOCOL.md`, `GET /live`), draws it, and sends viewers' intents back. Frames come
straight from each tile's own socket, never through the coordinator.

The page has seven views, chosen by `?mode=` and linked from the same top row on every one
(`app/_wall/ModeSwitch.tsx`):

| view | address | what it shows |
|---|---|---|
| Wall | `/` | one image tiled across every fcvm GPU, and how long they take when every GPU restarts; with the EC2 comparison on, AWS's GPUs (EC2, and Lambda) on the right and the race between the two |
| Phones | `/?mode=phones` | Android phones in GPU VMs, as one picture or apart in bezels, one of them borrowable |
| Starts | `/?mode=starts` (`&scene=new-year` opens it on that scene) | a split-flap board where each flap change is a microVM start, proved by the guest's HMAC over the backend's nonce |
| Potato | `/?mode=potato` | the hot potato game: a ring of CPU-only VMs that sleep and wake as the ball passes |
| Windows | `/?mode=windows` | Windows sandboxes, each desktop from its own stream, reset with a click |
| Minecraft | `/?mode=minecraft` | Minecraft servers drawn in 3D, forked, reset and driven by a viewer |
| Pages | `/?mode=pages` | "One VM per page": the same pages rendered by fcvm and by Kitesurf, side by side |
| Moves | `/?mode=moves` | one VM migrating between two hosts while a connection into it and one out of it stay open, with the steps of a migration; only where `FLEET_MOVES_URL` and `FLEET_MOVES_VM_URL` are set |

The EC2 comparison is switched off. It takes both `EC2_COMPARISON` in `core/flags.ts` (the text
written into the page, `/boot-race`, and the asleep view) and a coordinator with EC2 tiles
(`--ec2-tiles`); awake, the page draws whichever halves the coordinator's state has.

`/boot-race` is separate: a static page of one recorded campaign from `bench/boot-race`
(`app/boot-race/summary.json`), checked when the page is built (`core/boot-race.ts`).

Locally every view runs against a mock fleet (`mock/`).

![The wall with its controls showing](docs/screenshots/wall-desktop.jpg)

| | |
|---|---|
| ![A restart mid-way](docs/screenshots/race-mid.jpg) | ![After the restart](docs/screenshots/race-after.jpg) |
| ![Hovering a tile](docs/screenshots/wall-hover.jpg) | ![The Play drawer](docs/screenshots/play-drawer.jpg) |
| ![An opened VM](docs/screenshots/tile-opened.jpg) | ![A viewer's own GPU](docs/screenshots/own-gpu.jpg) |
| ![The borrowed tile, as another viewer sees it](docs/screenshots/own-gpu-borrowed-tile.jpg) | ![A failed VM and a reclaimed host](docs/screenshots/failure-failed-and-reclaimed.jpg) |
| ![The coordinator offline, the picture still live](docs/screenshots/failure-offline.jpg) | ![What is on the page, and how it's isolated](docs/screenshots/about.jpg) |
| ![Asleep: the video over its first frame](docs/screenshots/asleep.jpg) | ![Waking, mid-way](docs/screenshots/waking.jpg) |

<img src="docs/screenshots/phone.jpg" alt="The wall on a phone" width="260">

## Layout

```
core/      the rules, pure TypeScript: no DOM, no clock, no randomness, no I/O
           (lint and a tsconfig with no DOM types enforce it). Protocol parsing, the
           reducer, pending intents, clock sync, layout, the common-t choice, the
           race and scoreboard (race.ts), each view's model and every visible string.
app/       Next.js (App Router). page.tsx picks the view; the views draw view models and
           send actions:
           _wall/Wall.tsx           the wall: the stage, input handling, the hidden-tab rule
           _wall/PlayDrawer.tsx     the Play drawer
           _wall/OwnGpu.tsx         a viewer's own GPU, full screen
           _wall/FocusPanel.tsx     one VM opened
           _wall/Broadcast.tsx      the IVS player for broadcast viewers
           _wall/Turnstile.tsx      the check before a viewer's first action
           _wall/Phones.tsx         phones view, with mirror/ (the GPU mirror's WebGL2 replay)
           _wall/Potato.tsx         potato view
           _wall/Windows.tsx        Windows view
           _wall/Minecraft.tsx      Minecraft view; minecraft-stage.ts draws the 3D world
           _wall/Pages.tsx          pages view; pages-client.ts is its frame socket
           _wall/Starts.tsx         Starts view; starts-client.ts is its stream (one state for the page's life, moving between the hosts the state lists), starts-gl.ts the board
           _wall/Moves.tsx          moves view; moves-client.ts holds its two sockets, vm-address.ts looks up the VM's address
           _wall/ModeSwitch.tsx     the top row's links to every view
           _wall/frames.worker.ts   frame sockets, WebCodecs decoders, one OffscreenCanvas
           _wall/wall-client.ts     the coordinator socket and the store
           wall.css                 the page's own stylesheet (no component library)
           boot-race/               the recorded boot-race page
mock/      a mock coordinator, renderers and every view's backend, Node only
e2e/       Playwright tests against the mock (Chromium; a tagged subset in WebKit)
scripts/   dev-mock.ts (run the page on the mock), measure.ts (decode and draw cost),
           slow-link.ts (tiles after a race over a throttled link), coordinator-fixture.ts
           (the coordinator's snapshot states for the contract tests), worker-smoke.sh and
           media-check.ts (the deploy checks below)
worker.ts  the Worker entry: OpenNext, plus the coordinator forwarding on staging
```

## Running it

Node 22.18 or later and pnpm (`package.json`, `engines` and `packageManager`).

Ports come from the environment or a gitignored `.env.ports`; nothing uses a framework
default. Pick free ports and write them to `.env.ports` (on a machine with a port registry,
claim a block there first):

```
FLEET_WEB_PORT=<block+0>
FLEET_MOCK_COORD_PORT=<block+1>
FLEET_MOCK_RENDER_PORT=<block+2>
FLEET_MOCK_MINECRAFT_PORT=<block+3>  # the mock Minecraft servers' view sockets, with FLEET_MOCK_MINECRAFT
FLEET_MOCK_RENDERS_PORT=<block+4>    # the mock renders host's frame socket and images, with FLEET_MOCK_RENDERS
FLEET_TEST_BASE_PORT=<block+10>      # the Playwright suites use it and the next four
FLEET_MEASURE_BASE_PORT=<block+15>   # measure.ts uses it and the next two, slow-link.ts the next four
```

```
pnpm install
pnpm dev:mock                    # the page on the mock fleet, next dev
pnpm build && pnpm start:mock    # the same with a production build
pnpm lint && pnpm typecheck && pnpm test     # oxlint, tsc, vitest (core/test, mock/test, app/test)
pnpm build && pnpm test:e2e      # every Playwright config, as the three CI shards run them
pnpm build && pnpm exec playwright test -c playwright.<view>.config.ts   # one view's suite (the wall's: playwright.config.ts)
FLEET_SCREENSHOT_DIR=$PWD/docs/screenshots pnpm test:e2e   # also rewrites the pictures
FLEET_MOCK_EC2_GPUS=0 FLEET_SCREENSHOT_DIR=$PWD/docs/screenshots pnpm exec playwright test --project=screenshots --no-deps   # the wall's, as shipped (EC2 comparison off)
pnpm cf:build && scripts/worker-smoke.sh <port>   # serve the built Worker (uses <port> to <port>+4)
pnpm build && pnpm measure [16 50 100]       # decode and draw cost
```

`pnpm test:e2e` runs three scripts, one per CI shard: `test:e2e:wall` (`playwright.config.ts`:
the wall in Chromium, the `@engines` tests in WebKit, then the screenshots),
`test:e2e:phones-windows` (phones, windows, windows8 and topbar) and
`test:e2e:minecraft-potato-mirror` (minecraft, potato, mirror, starts, the Starts page's moves between hosts, pages, the machine line and moves). Each config
starts its own mock with the view's knobs. `playwright.topbar.config.ts` checks every view's
top row on phone and desktop widths; `playwright.mirror.config.ts` replays a phone's captured
GLES stream on WebGL2 and needs no server.

The mock needs `ffmpeg` with libx264 (`FLEET_FFMPEG` names another binary; CI uses the one in
the `ffmpeg-static` package). On a small machine,
`FLEET_E2E_VIEW=960x600 FLEET_MOCK_FPS=10 FLEET_MOCK_THREADS=3` makes the mock's work fit; CI
uses these on a 4-vCPU runner (`.github/workflows/ci.yml`, job `fleet-web`). The mock's knobs
(`FLEET_MOCK_*`) and their defaults are listed at the top of `mock/main.ts`, but for three:
`FLEET_MOCK_STARTS_RATE` (`mock/coordinator.ts`), `FLEET_MOCK_HOST_V4` (read inline in
`mock/main.ts`) and `FLEET_MOCK_MIRROR_TAP` (`mock/mirror.ts`). By default the mock restarts
every GPU 20 s after start and every 5 minutes after that, holds "restart now" for 60 s after
each restart, and a quarter of races wait 10 to 30 s for EC2 spot capacity. Its fcvm restarts
take 2.6 to 3.4 s and its EC2 restarts 35 to 70 s.

CI runs the `fleet-web` job in `.github/workflows/ci.yml` on a change under `fleet/web`,
`fleet/core` or `fleet/PROTOCOL.md`, among others (`scripts/ci-pr-scope.sh` decides): the three
shards above in Playwright's container, with lint, typecheck, unit tests, `pnpm cf:build` and
`scripts/worker-smoke.sh` in the `phones-windows` shard. `fleet-web-reads` checks that a change
to every file the unit tests and build open runs that job.

## The views

Each view starts with the same top row (the site's name, a link to each view, then the view's
own controls). Wall, Phones, Potato, Windows and Minecraft have a caption at the bottom left
with a "What is this?" panel (`app/_wall/Landing.tsx`, words in `core/landing.ts`); Pages draws
its own line (`app/_wall/Pages.tsx`) and Starts has none. The mock serves a view only when its
knob asks for it, except Starts, which it always serves; the knobs below are in `mock/main.ts`
unless named elsewhere.

**Wall** (the default). Described in detail under "How the wall works" below.

**The machine line.** Every view says what it runs on and how busy that is: "g4dn.metal: 96 CPUs,
384 GiB, 8 Tesla T4 GPUs" and the CPU use now, under the top row (on the wall, under its caption).
It opens a panel with memory, network, load, GPU use and the kernel, one block per machine;
Starts has the panel open in its right column on a wide screen (`core/machine.ts`,
`app/_wall/Machine.tsx`). Nothing is drawn until the fleet says what the machine is. The mock makes
up its machines (`mock/machine.ts`, one report every `FLEET_MOCK_MACHINE_MS`); Starts shows the
line only on the fleet path (`FLEET_MOCK_HOST=127.0.0.2`), as `playwright.machine.config.ts` runs it.
While a GPU host serves Starts in place of the Starts machine, the page says so under that line and
beside the rate (`core/starts-notice.ts`, `app/_wall/StartsNotice.tsx`); the mock takes the state
for it in `POST /mock/starts-hosts`.

**Explainer cards.** The first time a visitor opens a mode, a card over the demo says what is
running there, what to try and what is notable (`core/explainer.ts`, `app/_wall/Explainer.tsx`).
Close or Escape dismisses it, and "About this demo" opens it again. That control is an icon after
the mode links, and a line of text in the "What is this?" panel and in the wall's About drawer.
The wall's desktop row has no room for the icon, and neither has potato's row at 320 px. The
dismissed modes are kept in first-party cookies, one per mode (`fleet_explained_<mode>=1`, `Path=/`,
a year, `SameSite=Lax`, `Secure` over HTTPS), which `page.tsx` reads, so a dismissed card is
never in the server's HTML. Close writes the mode's cookie from script and posts the mode to
`/explained` (`app/explained/route.ts`), whose `Set-Cookie` sets it again: Safari keeps a cookie
written by script for 7 days at most. While a card is open the demo under it is `inert`.
`FLEET_EXPLAINERS=closed` keeps every card closed until its control opens it; the mock suites run
that way, and `playwright.explainer.config.ts` runs the cards as a first visit gets them.

**Phones** (PROTOCOL.md, "Phones mode"; ARCHITECTURE.md, "Phones mode"). The zoom between the
one picture and the phones apart in bezels is the fleet's (`phones_zoom`), so every viewer sees
it move; the phone a viewer has opened is that viewer's own. A viewer who takes a phone over
sees its video, the GPU mirror (the phone's GL commands drawn by the browser's WebGL2;
`app/_wall/mirror/`, `core/mirror/`) or both side by side (`core/phones.ts`). Mock:
`FLEET_MOCK_PHONES=<n>` and the other `FLEET_MOCK_PHONE_*` knobs.

**Windows** (PROTOCOL.md, "Windows mode"; `docs/fleet/windows-sandboxes.md`). Each sandbox's
desktop from its own stream, labelled with its slot and "Desktop in X.XX s" (click to first
desktop frame). A tile whose stream has not drawn says it is connecting, or that it cannot
reach the desktop over the viewer's address family and when it tries again. Clicking a tile
resets that sandbox (`windows_reset`); "Reset all" resets every one. "Take over"
(`claim_windows`) opens a panel of the fixed actions its host lists, plus Reset and Give back.
There is no free input: nothing typed or pointed at reaches Windows. The caption gives the
image's edition, build and age. Mock: `FLEET_MOCK_WINDOWS=<n>` and the
`FLEET_MOCK_WINDOWS_*` knobs (`FLEET_MOCK_WINDOWS_IMAGE_AGE_DAYS`: from 150 the page warns,
from 170 the image is refused).

**Minecraft** (PROTOCOL.md, "Minecraft mode"; `docs/fleet/minecraft.md`). Each tile opens its
own WebSocket to the server's view socket, sends the page's direct token first, and draws the
world in 3D on one WebGL2 canvas under the tiles (`core/minecraft-scene.ts`,
`core/minecraft3d.ts`, `app/_wall/minecraft-stage.ts`): the blocks each column holds, asked
for in the first message (`core/minecraft-blocks.ts`; a server from before them is drawn from its
top blocks), with textures drawn in code by `core/minecraft-textures.ts` (no asset of the game), each player a figure with its name. Without
WebGL2 it draws the map from above and says so. A tile shows its slot, ticks per second,
"Up in X.XX s" and, for a copy, "Forked from mc-N in X.XX s". Reset, Fork and Take over sit on
each tile; "Join" in the top row has the Java Edition version and a server's address. Take
over (`claim_minecraft`) drives the server's first bot with W A S D, the arrow keys or a drag,
space, shift, E and Q (on-screen buttons on a touch screen), and shows the time from a key to
the first change it made. With more than 16 servers the snapshot lists the first 16 as tiles
and names every server in `minecraft.field`, and the page draws the field: every server a
cell, six of them in 3D tiles (`FIELD_TILES`, `core/minecraft-field.ts`). Mock:
`FLEET_MOCK_MINECRAFT=<n>` with `FLEET_MOCK_MINECRAFT_PORT`; `POST /mock/minecraft
{"servers": 512, "per_host": 512}` runs that many in place of the ones there,
`{"status_off": true}` stops the hosts' status rows, `{"failed": [5]}` has them say server
5 failed, and `{"blocks_off": true}` makes them servers from before blocks were sent.

**Potato** (PROTOCOL.md, "Potato mode"; ARCHITECTURE.md, "Potato mode"). A ring of CPU-only
player VMs, each in its colour, bright while awake, dim while asleep and with a bar while it
wakes; the ball arcing from thrower to catcher; the hold against the time it leaves a player
to sleep and wake; the ladder of ring sizes with each size's record and what broke it; the
last drop; and the Faster and Restart buttons. Mock: `FLEET_MOCK_POTATO_PLAYERS=<n>` and the
`FLEET_MOCK_POTATO_*` knobs; `POST /mock/potato {"size": n}` starts it over at a size.

**Pages** (PROTOCOL.md, "Pages mode"; ARCHITECTURE.md, "Pages mode" and "The page"). One tile
per page per side, fcvm on the left and Kitesurf on the right, each with the page's latest
screenshot, how long its last render took, the count and a strip of one mark per render; a
press on a tile zooms in on it (a dialog with the picture at full size, that VM's times and
the other side's time for the page); the centre's figures from the host's report; a text and a transform viewers put on every page; each half's Setup
list; and under the wall the recorded campaign's table (`core/renders-reference.gen.ts`). The
roster, the frame socket's names (`state.renders.frame_url` and `frame_url_v4`), `draining`
and the last report come from `/live`. The page connects to the renders host's frame socket by
its IPv6 name, then its IPv4 one, and fetches a tile's image only when its hash changes, at
most once a second a tile (every 3 s on a phone, which also asks the host for a render a tile
every 2 s instead of every 0.5 s; `core/pages.ts`). Every word is in `core/pages-text.ts`, and
the suite checks every word on the page against it. Mock: `FLEET_MOCK_RENDERS=1` with
`FLEET_MOCK_RENDERS_PORT`; `POST /mock/renders` sets faults: `{"ipv6_down": true}`,
`{"down": true}` (neither name answers), `{"draining": true}`, `{"absent": true}` (no host of
the mode), `{"stopped": "fcvm/<page>"}`, `{"unsupported": "<page>"}`,
`{"shots_fail": "<side>/<page>"}`, `{"shots_slow_ms": n}`, `{"hang": true}` (every handshake
held unanswered), and `{"reset": true}`.

**Starts**. A 40 x 25 split-flap board that opens in Show on the New Year scene, in three sub-modes: Ping (each flip is a microVM
started, pinged and torn down), Remember (36 lineages that keep state across snapshot and
restore) and Show (scenes in which each changed flap runs a microVM). A start counts only once
the guest answers the backend's fresh nonce with an HMAC and the backend verifies it
(`fleet/starts/src/lib.rs`; `next_nonce` and the verification in `src/fleet/starts.rs`). The
backend is `fcvm fleet starts-demo` (`src/fleet/starts.rs`): a 20 Hz binary stream on
`/starts/v1` and the receipts of a recent second as NDJSON on `/starts/audit`, for a grant
given over the stream's socket (fleet/PROTOCOL.md, "Content of an admitted socket"); the page checks each
second's digest against the records it received. On a deployed fleet the view reads the
backend's address from the coordinator's state (`starts.url`, `starts.v4_url`);
`FLEET_STARTS_URL` names one instead: the page sends no admission there, so it must be the
demo's own listener on loopback, or a proxy to it, and not a fleet host's name. The link is hidden when there is neither a
coordinator nor that variable (`app/page.tsx`). The mock always runs a simulated feed, at
`FLEET_MOCK_STARTS_RATE` starts a second (1000, `mock/coordinator.ts`).

**Moves.** The page opens two WebSockets from the browser (docs/fleet/moves.md, "Messages"): the
director's (`FLEET_MOVES_URL`, state and commands) and the VM's (`FLEET_MOVES_VM_URL`, numbered
lines that the browser counts and times itself). Neither goes through the coordinator or the
Worker, and `app/page.tsx` reads both per request. Without both, the row has no link and
`?mode=moves` is the wall. `FLEET_MOCK_MOVES=1 pnpm dev:mock` runs it against `mock/moves.ts`;
`POST /mock/moves` drives the mock's states.

## How it ships

`wrangler.jsonc` has two Workers.

- **Staging** (`fcvm-fleet-stage`, the top level, behind Cloudflare Access) deploys on every
  push to main that touches `fleet/web` (`.github/workflows/fleet-web-deploy.yml`): lint,
  typecheck, `pnpm cf:build`, `scripts/worker-smoke.sh` on the built Worker, then
  `wrangler deploy`. After the deploy it checks that staging still answers an unauthenticated
  request with Access's login redirect, that every `/media` file the page asks for is served
  (`scripts/media-check.ts`), and runs the viewer-path smoke.
- **Production** (`env.production`, `fcvm-fleet`, the page for fcvm.dev) is never deployed
  by hand. `.github/workflows/fleet-prod-promote.yml` promotes the web commit
  staging smoked, together with the coordinator and the host images, once a staging smoke
  covered that set, with `wrangler versions upload` and `versions deploy --env production`.
  `fleet-prod-smoke.yml` then checks it, and a failed release or smoke rolls all three back
  (`fleet-prod-rollback.yml` does the same by hand). `pnpm cf:build && pnpm exec wrangler
  deploy --env production --dry-run --outdir dist` builds it without deploying.
  `FLEET_TURNSTILE_SITE_KEY` holds a placeholder until ejc3/aws creates the widget.

The custom domains, the Access applications and the coordinator's public tunnel are
Terraform's, in ejc3/aws; wrangler owns the code. Neither Worker has a workers.dev or preview
URL.

**The smokes.**

| check | runs | what it requires |
|---|---|---|
| `scripts/worker-smoke.sh` | CI and before each staging deploy | the built Worker, under `wrangler dev --local`, serves the page; it forwards `/live` and `/poster.jpg` to a stand-in coordinator with the service token and without the viewer's cookies; every `/media` file is served |
| `fleet-viewer-smoke.yml` (`fleet/coord/stage-smoke.py`) | after every staging web and coordinator deploy, and daily | from an IPv4-only viewer and an IPv6 viewer, every tile of the wall, phones, Windows, Minecraft, potato and Starts through public DNS and its published port to a real payload (a decoded picture, a map, a catch) |
| `fleet-prod-smoke.yml` | after each promotion | the same against production, the broadcast, an unverified visitor getting no seat, and `fleet/coord/prod-page-check.sh`: the page and its `/media` files over each family; and Pages and Starts on their own hosts, once production has them (ejc3/aws `fcvm-fleet-prod-renders.tf`) |
| `fleet-pages-smoke.yml`, `fleet-starts-smoke.yml` | daily on staging, and before a renders image goes to production | from both viewers, every page's pictures from the Pages host, and the Starts host's stream and rate |

A view is up only when the viewer-path smoke passes for it from both families
(ARCHITECTURE.md, "When a mode counts as working"); tiles the coordinator reports running are
not enough. Pages is not in the viewer smoke's modes: the image release gate reads that smoke,
and Pages' host is not on the image it decides (`fleet-pages-smoke.yml`).

**Reaching the coordinator on staging.** Access gates the page host and the coordinator host as
separate applications, and an Access session cookie belongs to one host, so a browser signed in
to the page gets Access's login redirect on its `/live` upgrade to the coordinator. With the
Worker secrets `FLEET_ACCESS_CLIENT_ID` and `FLEET_ACCESS_CLIENT_SECRET` (a service token the
coordinator's application admits; the deploy uploads them from its environment) `worker.ts`
forwards `/live` and `/poster.jpg`, and nothing else, to `FLEET_COORD_URL`'s host, and
`/starts/v1` and `/starts/audit` to the Starts backend when `FLEET_STARTS_URL` is set or
`FLEET_COORD_URL` is a loopback address (`core/live-proxy.ts`). The page then tries
`FLEET_DIRECT_COORD_URL` first, the coordinator's `/live` on a hostname in the page's own
Access application (the faster path), and its own origin next: a socket that fails before
opening, or has not opened within `LIVE_OPEN_DEADLINE_MS` (2 s, `core/net.ts`), moves on at
once, and a reconnect goes back to the URL that worked. Production has no Access secrets: the
page connects to `FLEET_COORD_URL` itself. The page reads these per request, so one build
serves any fleet.

### The IVS player

The broadcast player is Amazon IVS's web player 1.57.0, served from the
page's own origin (`public/ivs/1.57.0/`), because IVS's host for it, player.live-video.net,
has no IPv6 address. `amazon-ivs-player.min.js` is the file from that host; the two workers
and the wasm are the npm package `amazon-ivs-player@1.57.0`'s `dist/assets` files, the same
bytes as the CDN's. `LICENSE.txt` is the player's licence, and `SHA256SUMS` lists every file;
`core/test/same-origin.test.ts` checks them and that the page's code names no other script
host but Turnstile's. To move to another version, fetch the same five files, write their
checksums, and change `IVS_PLAYER_VERSION` in `core/broadcast.ts`.

## How the wall works

**The race.** A schedule restarts every GPU on a cadence; the countdown to the next one is
shared by every viewer. "Restart all N GPUs" starts one now, under a cooldown the
coordinator sets for everyone; the button shows it ("available again in 0:23"). During a race
each half has one large clock (fcvm stops when its last tile is back, EC2 keeps counting),
every dark tile counts, each tile shows its own time as it relights, and a card gives the
result for 8 s (`END_CARD_MS`, `core/race.ts`) before the strip's line takes it over. A wait
for spot capacity is drawn hatched on EC2's bar, labelled "AWS had no spot GPU", and left out
of EC2's time. At rest the bars are each half's median, with a mark at the last race and how
many GPUs it was measured on. Every figure is the coordinator's (`scoreboard`, `relaunch_all`,
`last_relaunch`); the page computes no timing of its own. When a half is back a polite live
region says so in a sentence.

**The rest of the screen.** The image fills the screen (contain-fit, centred), with the top
row over its top and, over its bottom, the caption and a strip: the one button, the last race
in one line, the next scheduled restart, and what draws the image (resolution, GPUs, frame
rate). Everything over the image fades when the pointer rests and is back when it moves.
Everything else (the camera's next stop, words, lights, how the streams arrive, stream
stats, the counters and recent actions) is in the Play drawer, where the sender of a word
also picks how it is drawn: Lockup (type above the clock), Skywriting (smoke in the sky) or
Landmark (big letters standing on a ridge). The three thumbnails in `public/text-styles/` are
crops of the renderer's `shots/text-styles.jpg`. Each tile asks its renderer for at most
`MAX_TILE_PX` (0.5 M) pixels (`core/layout.ts`), so one viewer on a large screen cannot push
a GPU under one sample per pixel.

**What it has done.** Under the countdown, "GPU VMs restored: N" and how many in the last
hour, from the coordinator's `counters`; the number is highlighted each time it moves. GPU
memory scrubs are counted beside it once `counters.scrubs` is above zero.

**How it's isolated.** A link under the countdown opens the Play drawer at a short panel in
plain words: each square is its own virtual machine with its own Linux kernel; its GPU is
handed to that VM alone by the IOMMU (VFIO passthrough), not shared through a proxy in the
host kernel; a restart restores a fresh VM from a snapshot and attaches the GPU as it
restores; and, once scrubs are counted, GPU memory is cleared before a GPU moves to the next
VM. Each sentence is what `docs/fleet/ARCHITECTURE.md` describes. One link goes to the fcvm
repository; no other product is named.

**Scaled to zero.** With no visible viewer the fleet sleeps, and it wakes when one arrives
(`fleet.power`: asleep, waking, awake). The page tells the coordinator on every
visibilitychange, and on connect, whether its tab is visible (`{"type": "visibility",
"visible": bool}`), so hidden tabs do not count. Asleep or waking, the stage plays a
video (muted, inline, looping, captions from `/media/wall-reel.vtt`), described by
`/media/wall-reel.json`, over a still of that video's first frame (the JSON's `poster`). Asleep or
waking, the page shows this still and not the coordinator's `/poster.jpg`, which may be missing
or show another scene. The still shows
until the video plays and stays if it cannot. With less motion asked for or data
saving on, the still stays with a button ("Play the recording", or "Play the video" for a
rendered one). The badge says what the video is and when it was made: `◉ RECORDING · <date>`
for `kind: "recorded"` (a recording of the real wall), `◉ PRE-RENDERED · <date>` for
`kind: "rendered"`. It sits under the FCVM and EC2 tags at the top of the picture.
Beside it, a card shows a live clock since the wake
began and each phase as every host reports it (instances requested, hosts booted, snapshot
store ready, agents connected, tiles rendering). Restart and the own-GPU button say they work
once the GPUs are awake, and the scores keep their last numbers, labelled with the date they
were measured. Once the fleet is awake and every region of the live image has a frame, the
video fades out over it, so nothing blank is shown. The page reads the media from
`FLEET_MEDIA_URL` (default `/media` on its own origin, the Worker's static assets); the mock
serves a generated test clip. The video in `public/media` is a 21.2 s loop of four camera moves
over the wall's world, drawn ahead of time by the wall's own renderer at 3840x2160 and 128
samples a pixel, with no clock or words in it. `fleet/tools/render-reel.sh` makes it from
`fleet/media/shots`.

**The video's sizes.** `wall-reel.json`, every field required (the shipped one has a 1080 tier too):

```json
{
  "kind": "rendered",
  "recorded_at": 1798145457000,
  "duration_s": 21.2,
  "measured": null,
  "poster": "wall-reel-poster.jpg",
  "tiers": [
    {
      "height": 720,
      "bps": 2173678,
      "files": [
        { "src": "wall-reel-720.av1.mp4", "type": "video/mp4; codecs=\"av01.0.05M.10\"" },
        { "src": "wall-reel-720.h264.mp4", "type": "video/mp4; codecs=\"avc1.64001f\"" }
      ]
    },
    {
      "height": 2160,
      "bps": 7392578,
      "files": [
        { "src": "wall-reel-2160.av1.mp4", "type": "video/mp4; codecs=\"av01.0.12M.10\"" },
        { "src": "wall-reel-1440.h264.mp4", "type": "video/mp4; codecs=\"avc1.640032\"" }
      ]
    }
  ]
}
```

`recorded_at` is when it was recorded or rendered (Unix ms). `measured` is `{gpus, fcvm_ms,
ec2_ms}` for a recording that shows a race, else null. `src` and `poster` are file names
beside the JSON, `type` is the full MIME with codecs, and `bps` is the rate of the tier's
largest file. A tier's H.264 file may have fewer lines than its `height`: the 2160 tier's has 1440.
The page takes the smallest tier that covers the picture in device pixels (two to a CSS pixel at
most, and on a phone the picture as large as it gets with the phone turned), else the tallest;
holds it to 720 when the browser asks to save data; and steps down while
`navigator.connection.downlink` is under the tier's `bps` (Chrome reports 10 Mbit/s at most,
so a reading of 10 or more holds nothing back). Within the tier AV1 is offered first
where the browser says it decodes that size power-efficiently (`mediaCapabilities`), else H.264,
and the browser takes the first it can play, so every tier needs an H.264 file for a browser
without AV1. The tier is chosen when the video starts to load and kept: a resize does not change it.
Every file must be under 25 MiB, Cloudflare's limit for a static asset:
`scripts/media-check.ts` and `core/test/reel.test.ts` refuse one that is not.

**Each side as wide as its GPUs, and re-tiling without a hitch.** The coordinator gives every
tile its rectangle, and the sides are as wide as the GPUs each has live (fcvm 100 against EC2
12 puts the line at 100/112). When GPUs join or leave, the snapshot carries a new
`layout.generation` and the frame (`layout.from_frame`, on the renderers' t = k/30) from which
the renderers draw the new rectangles. The page opens the new generation's streams at once
and keeps drawing the old tiles, from frames before that frame, until every tile of the new
generation has a frame at or after it; then it swaps them all in one draw (after 4 s it swaps
anyway, so a renderer that never answers cannot hold the image). The seams, hover labels,
keyboard grid and dark tiles switch in the same moment; an opened VM and Aggregated mode take
the new rectangles. A side with no GPUs gives the other the full width and says "EC2: no GPUs
live right now" (or fcvm).

**First load.** The page paints the coordinator's `/poster.jpg` (the last whole image) in the
HTML, before any script runs, or the asleep video's first frame once that poster has failed to
load. The canvas then draws the same still (the coordinator's poster, or the video's first frame
while the fleet sleeps or wakes) under every region without a frame yet and
fades each tile in as its stream arrives.

**Failure states.** A VM that did not come back shows its error and when the coordinator
retries it. A host AWS reclaimed shows its tiles as reclaimed, with a banner, while the image
is re-tiled. Once the wake is done (the fleet is awake and every host the wake launched
renders), an fcvm place with no GPU is hatched "AWS had no GPU"; while a host of the wake
still boots, such a place says "no GPU here yet". While the coordinator restarts or is
unreachable the streams keep playing (they come from the VMs), a banner says "Reconnecting to
the coordinator", and the controls are paused until it is back. EC2 places with no instance
are hatched "AWS had no spot GPU". In broadcast mode, after three failed loads of the stream
in a row the player says "The broadcast is unavailable right now. Trying again." and keeps
loading it every 3 s; seated viewers' direct streams do not depend on it. Asleep, a broadcast
viewer gets the video, as every viewer does, and no player.

**Your own GPU.** "Get your own GPU" borrows one of the wall's fcvm GPUs. The page opens a
full-screen private view at once, timing from the click; the coordinator restores a VM on
that GPU and the timer stops at its first frame; a 60 s countdown runs from there
(`OWN_GPU_SECONDS`, `core/view.ts`). Its camera flies the coordinator's autopilot loop until
the viewer pauses it (the Pause button or Space) or drags, scrolls or presses a camera key.
On the wall, the borrowed tile fades out to a backplate, "a visitor's private GPU, back in
0:42", and sits out races. When the minute is up the view returns to the wall, where the
viewer watches their tile restore back in. With every lendable GPU out the button says so and
when to try again.

**Turnstile.** When the coordinator's hello carries a site key, the first action waits for a
Turnstile check (in the Play drawer, or beside the button pressed), then goes. The script
loads only then.

**A hidden tab.** After `HIDDEN_PAUSE_MS` (45 s, `core/store.ts`) hidden, judged from the
visibilitychange time so a throttled timer still decides right, the page closes every frame
stream and stops decoding; the coordinator socket stays. Shown again, the last picture stays
up while the streams reopen, and the live image fades in over it once every region has a
frame at one t. The coordinator gives a hidden tab's place for live video to the next viewer
after 60 s, and the tab takes one again when it is shown.

**No live video.** Phones, Windows and Minecraft have no broadcast to fall back on. A page
there without a place for live video (`fleet/PROTOCOL.md`, `admission`) shows one card over
the dark stage: why, and either "Watch here instead", which moves the live video from another
tab of the same browser (the tabs share a random id in IndexedDB), or that it starts by itself
once there is room.

**Accessibility.** Text is 14 px or larger at 4.5:1 or better against what is behind it (a
test reads every visible text element), controls are at least 44 px, a Pause button holds the
picture, and with reduced motion asked for a tile going dark fades over 0.7 s instead of
flashing.

**Phone.** The image full width, the countdown and the two bars, one button, and in portrait
a hint to turn the phone.

**Two ways to receive the image.** Aggregated is the default: one stream per host, each an
aggregator's joined region, drawn as one big tile with crop and x0/y0 as usual. "See every
VM's own stream" in the Play drawer switches to Direct, one stream per tile from its VM; when
the browser reports a downlink under what Direct needs at the renderer's rate, or more than
10% of tiles ran behind the common t, the drawer says so. The choice is remembered in this
browser. Tile state (dark tiles, outlines, phases, clocks, hover labels) comes from the
snapshot and is drawn the same way in both modes: in Aggregated mode a relaunching tile's
region is painted dark over the aggregator's pixels.

**Switching never hitches.** The page keeps the shown mode's streams and opens the other
mode's in the background. While it waits, the drawn t does not advance past the newest frame
every incoming region holds, and never goes back. Once every incoming region holds a decoded
frame at one t no older than the one on screen, the next draw shows the new mode whole, and
the old streams close after it. After 4 s of waiting (`SWITCH_HOLD_LIMIT_MS`,
`app/_wall/frames.worker.ts`) the image stops holding back for it and keeps playing the old
mode. A test records every draw across a switch both ways and fails on any region drawn
without a frame or any t going back.

**Two kinds of connection.** One WebSocket to the coordinator's `/live` for snapshots,
receipts and clock answers, and one per tile to its renderer for frames. The frame sockets,
decoders and the canvas live in a worker, so the React thread never sits between a frame and
the screen.

**Shared state.** Every intent carries a client UUID and is shown at once as pending (a
relaunched tile goes dark for its viewer before the coordinator answers, a setting shows its
new value). It stays pending until its receipt has arrived and a snapshot at the receipt's
version has been accepted, so the overlay never flickers back. Snapshots older than the last
accepted version are dropped. After a reconnect the page sends the intents that have no
receipt again, with the same ids; the coordinator applies an id once and answers a repeat
with the first receipt.

**Clock.** Pings go out five times 250 ms apart, then every 2 s. The offset comes from the
sample with the smallest round trip of the last eight (`core/clock.ts`). Race clocks,
countdowns and frame age all use the coordinator's time.

**One common t.** Each tile keeps up to 18 decoded frames (`BUFFER_FRAMES`, `core/sync.ts`).
Every draw picks T and draws each tile's frame at exactly T: the latest frame time every
keeping-up tile holds, so the image waits for the slowest of them; failing that, the picture
holds while a keeping-up tile catches up to it; failing that, the frame time the most
keeping-up tiles hold (the latest, on a tie). A tile keeps up while it is at most 0.35 s
behind the newest, 0.55 s if it was in step on the previous draw. A tile that does not keep
up, or whose frames the others no longer hold, is drawn dimmed from its newest frame before
T; a tile that just joined stays dark until the image reaches its first frame; T never goes
back. A decoder holding more than eight undecoded chunks drops input until the next keyframe
(`MAX_DECODE_QUEUE`, `core/stream.ts`). Two different times are never drawn side by side
undimmed. Draws happen only when T or the plan changes, so the canvas redraws at the
renderers' rate, not the display's.

**Standing screens.** A phone screen or a Windows desktop that stands still is sent once a
second (`STILL_RESEND_MS`), so a tile of those modes is dimmed only when its stream has sent no
frame for two of those intervals (`STALLED_MS`, `core/separate.ts`). The desktops, and the
phones apart or opened, are separate pictures: each tile draws its own newest frame, with no
common T. The phones stitched into one picture are drawn at one common T, as the wall is, except
that a phone without a frame at T whose stream still arrives is drawn at its own older t,
undimmed: a lagging stream and a standing screen's repeated stamp look the same to the page.

**Layout.** The image keeps the coordinator's `image_aspect` and is fitted inside the space
the page has. Tile edges are snapped to device pixels from the image's own edges, so
neighbours share an edge exactly. Each tile asks its renderer for the height it occupies in
device pixels, rounded up to one of 72, 90, 108, 144, 180, 216, 270, 360, 432, 540, 720 or
1080 (`STREAM_HEIGHTS`, `core/layout.ts`).

**Seams on demand.** With the pointer over the image every tile boundary fades in as a
1-device-pixel line at 25% white, and the tile under the pointer gets an outline in its
half's colour and a label (VM, kind, GPU, place, last restart). A line with nothing to report
says why: "waiting for EC2 capacity" while the tile is not up, "not reported" or "not
recorded" once it is. The place is `EC2 in <region>`, never the host name. A long press does
the same on a touch screen; keyboard users tab into a grid of the tiles and move with the
arrow keys. All of it is drawn by the page over the frames, never in them.

**An opened VM** fills the screen. The whole image zooms (420 ms, eased; at once with reduced
motion) until that tile fills the stage less a margin, and every other tile stays where its
rectangle of the image puts it, dimmed by a vignette (55% black next to it, 82% at the far
corners). Its stream asks for the height that covers its box, up to the renderer's measured
detail view (`DETAIL_TILE_PX`, 1080 x 1080 at 30 fps): 1080 for a square tile, 720 for a 16:9
one. A sheet over the picture holds the timeline of its last restart as the coordinator
measured it and its GPU's temperature, power and load with two minutes of history. It starts
open: at the right on a wide screen, under the picture on a phone. It folds away (to a handle
on a phone) and comes back. A click on a dimmed tile, or an arrow key, opens that tile
instead.

<img src="docs/screenshots/phone-tile-opened.jpg" alt="An opened VM on a phone" width="260"> <img src="docs/screenshots/phone-tile-folded.jpg" alt="Its details folded on a phone" width="260">

## Measurements

Decode and draw cost in Playwright's headless Chromium 156 on a 96-core Arm Neoverse-V2
server with no GPU, so decoding and canvas drawing are both software. The mock renderers ran
on the same machine. These numbers are indicative only: a laptop or phone decodes in hardware
and composites on its GPU. Mock streams are 30 frames per second, on the renderer's t = k/30
grid.

| tiles | viewport | stream height | decoded frames/s (of 30 x tiles) | draw per frame, p50 / p95 | display frame, p50 / p95 | incoming (mock) | at the renderer's rate | browser CPU | CPU per decoded frame |
|---|---|---|---|---|---|---|---|---|---|
| 16 | 1440x900 | 144 | 480 of 480 | 2.8 / 3.8 ms | 16.7 / 16.8 ms | 3.6 Mbit/s | 18.1 Mbit/s | 0.27 cores | 0.57 ms |
| 50 | 1440x900 | 164 | 1500 of 1500 | 4.9 / 6.4 ms | 16.7 / 16.8 ms | 7.9 Mbit/s | 39.8 Mbit/s | 0.59 cores | 0.39 ms |
| 100 | 1440x900 | 82 | 3000 of 3000 | 7.5 / 9.6 ms | 16.7 / 16.9 ms | 10.3 Mbit/s | 60.0 Mbit/s | 0.97 cores | 0.33 ms |

Direct mode, with the image letterboxed between the race and the button; the tallest stream is
listed, which the encoder's 146 px minimum width (`MIN_STREAM_W`, `core/layout.ts`) can raise
above the twelve heights. Earlier, with the image filling the window, the same machine measured
16 tiles at 216p in 5.9 / 8.0 ms a draw and 100 tiles at 90p in 10.3 / 12.6 ms, and at
2560x1440 the software canvas became the limit (19.5 / 21.6 ms a draw at 100 tiles).

Command: `FLEET_MOCK_THREADS=40 node scripts/measure.ts 16 50 100` (8 s warm-up, 15 s
measured), with the machine's load average at 11 to 13 from other work. "Incoming (mock)" is
what the page received from the mock's libx264 at constant quality; "at the renderer's rate"
is what the same streams cost from the real renderer, which encodes at a constant 0.8 bits per
delivered pixel (overlap included) at 30 fps, at least 0.6 Mbit/s each (`core/bandwidth.ts`).
Every run held all tiles at one t with none behind, and decode latency stayed under 1 ms at
p95. Draw time follows the pixels drawn more than the number of tiles. In the default
Aggregated mode a viewer decodes one stream per host instead of one per tile. The measurement
that should set `max_tiles` (a laptop and a phone, with GPU compositing, Chrome and Safari;
ARCHITECTURE.md, "Measurements to take") has not been taken.

**Bandwidth.** Each tile asks for the device pixels it covers, rounded up to the next of the
twelve heights. In Direct mode the page then keeps the streams within 90 Mbit/s at the
renderer's rate: while the sum is over, every tile asks for `q=mid`, then every tile for
`q=lo`, and then all of them step down one height at a time, so neighbouring tiles never
differ in quality. `?budget=<Mbit/s>` sets another budget for trying it. The page
models each quality as bits per pixel and a floor per stream: `std` 0.8 and 0.6 Mbit/s, `mid`
0.45 and 0.3 Mbit/s, `lo` 0.25 and 0.15 Mbit/s, `hi` 4 and 2 Mbit/s
(`ENC_BPP` and `MIN_STREAM_BPS`, `core/bandwidth.ts`). The budget follows the link (`core/linkbudget.ts`): after 10 s of direct
streams arriving on time it steps up to 160, then 320 Mbit/s, and when frames queue (the
median tile's arrival time 150 ms over its own lowest) or a quarter of the tiles fall behind,
two reports in a row step it back down and hold that rung off for 60 s, doubling to 10
minutes. A browser that asks to save data keeps 90 Mbit/s. A link that does not carry 90
Mbit/s makes the renderers drop the streams' queues and restart them at a keyframe. When more
than half of the streams restart twice within 10 s the budget steps down to 56, 40, 20 and 10
Mbit/s, one step at a time, and comes back up the same way. With a tile opened, the tiles
still on screen around it keep their wall height at `q=lo`, the ones the zoom pushed off
screen keep streaming at the smallest height (72) so closing it is instant, and the opened
tile asks for its detail height and is kept out of the budget's steps. The `std` floor sets
the cost of a large wall: 100 tiles cost 60 Mbit/s at any height. The stats switch shows the
current total.

The phones view follows the link by the same rules from the lowest rung. A phone's stream
always carries its whole 720 x 1280 screen, so only its quality moves, for all phones on
screen together. They start at `lo`, and `std` comes when the budget holds every phone placed
at `std`. An opened phone is the only one streaming. The phones view also draws on an even
schedule (`core/pace.ts`): scene time plus a delay that 95 percent of the last 3 s of frames
arrived within, instead of on the first refresh after a frame arrives. A phone the viewer
holds is drawn as its frames arrive, so that a tap shows as soon as it can.

**Safari.** According to WebKit's release notes, WebCodecs `VideoDecoder` shipped in Safari
16.4 (macOS and iOS), with H.264 among its codecs, as did `OffscreenCanvas` with a 2D context.
Playwright's WebKit build (on Linux, not Apple's Safari) reports H.264 decoding supported, and
it runs the mosaic, seam and hover tests here (the `@engines` tests). If a worker has no
`requestAnimationFrame`, the page ticks it from the main thread. Apple's Safari itself is not
tested here.

**Tiles coming back after a race, over a slow link.** `node scripts/slow-link.ts <mode>
<clean|slow>` puts a TCP proxy in front of the mock coordinator and renderers (connection
setup time, one-way delay, one bandwidth cap shared by every connection, TCP backpressure
kept), presses restart, samples each tile on the canvas every 100 ms, and reports when it
showed a frame against the coordinator's `first_frame_at` for it. 15 tiles, fcvm restarts of
about 5 s, EC2 about 12 s, 1440x900, Chromium on the same machine:

| mode | link | shown after the coordinator says running |
|---|---|---|
| aggregated | none | p50 119 to 163 ms, max 227 ms |
| aggregated | 100 ms RTT, 400 ms setup, 16 Mbit/s | p50 199 to 219 ms, max 318 ms |
| aggregated | the same at 4 Mbit/s | p50 229 ms, max 292 ms |
| direct | none | p50 215 to 221 ms, max 761 ms |
| direct | 100 ms RTT, 400 ms setup, 16 Mbit/s | p50 928 to 974 ms, max 3.4 s |
| direct | the same at 4 Mbit/s | p50 1.0 s, max 3.5 s |
| direct | 100 ms RTT, 1200 ms setup, 16 Mbit/s | p50 8.1 s, max 9.8 s |

The link queue peaked at 22 ms (16 Mbit/s) and 111 ms (4 Mbit/s): bandwidth is not what
delays the direct tiles. In direct mode a restarted tile is a new renderer process, so the
page opens a new socket for it once the coordinator says it runs, and opens them all at once.
The browser connects to one IP and port one WebSocket at a time (RFC 6455, section 4.1), and
the proxy, like a single forwarded port, is one address: the renderers' connections started
exactly one setup time apart (510 to 513 ms at 400 ms setup, 1310 to 1320 ms at 1200 ms), so
the eighth tile of a race waits for seven setups. Aggregated mode keeps one stream per host
open through a race and showed every tile within 0.32 s. Over a tunnel with slow connection
setup, give each renderer its own forwarded address or use aggregated mode.

## Interface notes

The page and the mock follow `fleet/PROTOCOL.md`: tiles are places (`fcvm:3`) with their slot
beside them, the snapshot carries `image_aspect` and `aggregates: [{id, half, host, rect,
frame_url, tiles}]`, the first message is `{"type": "hello", "viewer": "v-17"}`, actions are
`{at, viewer, id, name, args, summary, outcome}`, `gpu` is `{sbdf, name}` with readings in
`gpu_stats`, timings are `<part>_ms`, receipts are `committed` or `refused`, the clock answer
echoes `client_unix_ms`, snapshots may skip versions, frames fall on `t = k/30`, the stream
header carries `full_width`, `full_height`, `x0`, `y0`, `fps` and `crop`, the stream may be
larger than asked, and `{"h": N}` brings a new header and a keyframe. The page draws only a
stream's inner rectangle, placed at `x0, y0` of the full grid, by drawing the whole frame
scaled and clipped, because WebKit ignores a VideoFrame's source rectangle and `visibleRect`.

Names that are easy to get wrong: the race button sends `restart_now` and the race is the
snapshot's `relaunch_all`; a scheduled race is not an intent and so not in `actions` (the
feed's line comes from `relaunch_all.by`). A reclaimed host's tiles leave the tiling in the
same event; the banner reads `failures` (`host_reclaimed`, kept a minute) and
`fleet.hosts[].draining`. "N people watching" is `viewers.active` (visible tabs);
`viewers.count` counts connections. Asleep, `tiles` and `aggregates` are empty. A word is
`word {text, text_style}` with `lockup` (the default), `skywriting` or `landmark`. A dropped
light is `{"pos": [x, altitude, z], "color": [r, g, b]}`, 2 km along the ray through the
clicked pixel on the camera at the drawn t. The renderer's `q=hi|std|lo` goes on the frame URL
only when it is not `std`. `/media/wall-reel.json` (above, "The video's sizes")
is the page's own.

**The coordinator's names, held by a test.** `core/test/contract.test.ts` parses the
coordinator's own snapshot states: the `final_view` of each vector in
`fleet/core/tests/vectors` (47 of them), copied into `core/test/fixtures/coordinator.json` by
`node scripts/coordinator-fixture.ts <vectors dir> <commit>`. It fails when a field the page
keeps is missing from them or holds another value, and when the page sends an intent the
coordinator does not know. `core/test/fixture-current.test.ts` fails when a vector changed
without the fixture being regenerated. `mock/test/mock.test.ts` holds every snapshot the mock
sent during its suite to the same shapes, apart from a short list PROTOCOL.md documents that
no vector ends with (a borrowed tile's `borrowed`, `gpu_stats`, the agent's `ack_ms` and
`total_ms`) and the mock pattern's flat camera (`x`, `y`, `zoom`).

The mock encodes H.264 baseline with libx264 (`q` as constant quality 14, 18, 22 or 26) rather
than High with NVENC, lays each side out in proportion to its GPUs (the fcvm side in one
full-width band per host; `/mock/fault {fcvm_gpus, ec2_gpus}` re-tiles), runs one aggregator
per fcvm host and one for the EC2 side, draws the UTC clock once in each half (once in all with no EC2 GPU), renders a
viewer's own GPU as the whole image from its own camera, and shows `relaunching` for 150 ms
before a tile's first reported phase.
