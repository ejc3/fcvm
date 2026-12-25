# Minecraft servers: `?mode=minecraft`

Status: **built** (`?mode=minecraft`). The owner, 2026-11-08: "Research
Minecraft port to rust. A lot of these demos are Minecraft, look those up and let's write / use
a more efficient implementation if available so more than one per core possibly and create a
similar demo as others."

Other sandbox demos use a Minecraft server because a world is state a viewer can see: someone
builds something, the VM is copied, and the building is on the copy. CodeSandbox clones a running
Minecraft VM; PandaStack forks a booted game server per match. This mode shows many servers per
core, each in its own fcvm VM restored from one snapshot with its world loaded, and a live fork
of a running server next to its source.

## What a viewer sees

- `?mode=minecraft` opens it; without the parameter the wall is unchanged.
- **The tiles.** Every server is a tile showing its world in 3D, drawn by the page from the top
  block of each column: textured blocks, trees, water and sky, with each player as a figure
  that walks and its name. Each tile's camera flies through its own world, cutting every 10 s
  between a bot, something the bots built and the whole region, and to a column that just
  changed. A fork's picture flies from its source to the tile taking the copy for as long as the
  fork runs, and the copy then outlines and counts the columns that differ from its source. A
  browser with no WebGL2 gets the map from above, and the tile says so ("The page in 3D" below).
  Three bots walk about each world's dry land and build a village on it: cottages,
  watchtowers, wells, fences, paths and farm plots, each marked with a little wool of its
  bot's colour. A tile is
  labelled with its slot (`mc-3`), its ticks per second, and "Up in X.XX s": the time from the
  click that asked for a fresh server to the first chunk its bots received.
- **The header.** Servers up, the server's name and version, the median and slowest time to
  first chunk of the last restore of each, the last fork with its time, and the servers'
  address for Java players.
- **Reset.** Clicking a tile's reset throws its server away and restores a new one from the
  snapshot; "Reset all" does every server at once.
- **Take over.** A viewer borrows one server (`claim_minecraft`) and drives its first bot from
  the keyboard: W A S D to walk, the arrows or the mouse to turn, space to jump, shift to
  sprint, E to place a block, Q to break one. The panel shows the time from each key press to
  the first change the page drew from it. When the borrow ends the server is reset.
- **Fork.** "Fork" on a tile snapshots its running server and restores the copy into the tile
  next to it (the next one on the same host that is running and not lent), so both worlds hold
  the same buildings and then diverge. The target tile shows "Forked from mc-2 in X.XX s": the
  click to the copy's first chunk, split into the snapshot and the restore.
- **Join.** People who own Minecraft Java Edition can join any tile's server at its address
  (`mc-3.<zone>`, port 25565, version 26.3) and build next to the bots.

## The server: Pumpkin

[Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) is a Minecraft Java Edition server written in
Rust, GPL-3.0, pushed to daily. It is built from a pinned commit of the ejc3/Pumpkin fork
(`PUMPKIN_COMMIT` in the Makefile, `1aa35ecc`): upstream `3ea7d281` of 2026-11-08, which speaks
Java Edition 26.3, protocol 777, and only that, plus one commit that closes a connection which
does not finish logging in within `login_timeout` (upstream holds it for as long as the client
keeps it open; "Public joins" below). Its README now lists world saving, lighting and world borders as
done; chunk generation, redstone, combat and commands are partly done. The demo needs what it has:
world generation from a seed, chunk sending, movement, block placing and breaking, the tab list
and creative mode.

The other Rust servers were looked at and not used: Valence is a framework for minigame
servers with no vanilla mechanics (last push June 2026), and Feather has been stalled since
2024. Writing our own server would be a recreation of the game.

Pumpkin's configuration (`fleet/minecraft/src/pumpkin.rs`): offline mode (no account checks,
so the bots need no accounts; see Licensing), creative mode for everyone, no spawn protection,
a view distance of 6 chunks, a fixed seed (`fcvm5`, which spawns in a meadow with acacias, a
beach and a low rise) so every tile is the same world, and nothing that reaches out: Pumpkin's telemetry heartbeat (on by
default), the Bedrock listener, LAN discovery and plugins are off.

## The tile program: `mctile`

`fleet/minecraft` is one Rust program beside Pumpkin in each tile's image. It starts Pumpkin as
its child and ends when Pumpkin ends, so the VM fails and the agent relaunches it. It is its
own Cargo workspace: its bot client needs nightly Rust, and its dependency tree stays out of
fcvm's lockfile.

- **Bots.** [azalea](https://github.com/azalea-rs/azalea), an MIT-licensed Rust bot client, from
  its 26.3 branch with two fixes (`ejc3/azalea`, branch `fcvm-26.3`). The swing animation
  packet's entity id is a VarInt; without the fix every swing breaks the packet stream. The level
  particles packet is read in 26.3's field order (the particle first, a max speed per axis, a
  VarInt count and a randomization type); without the fix the bots read the particle id as a
  boolean and log "Boolean value was not 0 or 1" for every bubble particle. Both bugs are
  reported upstream in [azalea-rs/azalea#404](https://github.com/azalea-rs/azalea/issues/404),
  the swing bug in the issue and the particles bug in
  [a comment](https://github.com/azalea-rs/azalea/issues/404#issuecomment-6841991366); once
  upstream fixes both, the pin moves back to azalea-rs/azalea. Three bots join over
  the guest's loopback. A bot that nobody drives takes a
  job and carries it out block by block, or walks to a column of dry land that has dry land all
  round it when there is none (`plan.rs`). A job is planned as data (`village.rs`): a cottage (a
  cobblestone footing, plank walls between log corners, a door, glass windows, a stepped or flat
  roof, a chimney), a watchtower, a well (blue ice for its water), a fence line, a path of gravel
  or trodden earth, or a farm plot, in natural blocks. One or two blocks of each are the bot's
  wool. A build takes dry ground that is level to within a block (a path and a farm take level
  ground), stays two columns clear of water, trees and other builds, and is raised from the
  ground up, each block against one that is there, from a column outside its footprint and
  within reach, so no bot stands inside a wall. A block the server refuses is tried three times
  and then left, and the job is gone over once more at its end. A site the bot cannot get to is
  given up after three blocks in a row, and so is one the server has sent no chunk for. A site given up is passed over until nothing else is left to build. A tile
  keeps at most 24 builds: past that, or with no room left, the oldest is taken down, the ground
  it lay in (and any snow on it) put back, and another of its footprint built. A search for room
  that found none is not repeated until the map or the builds change, and then no sooner than a
  wait that doubles from 2 s to 60 s. Visitors build in the same
  world, so a take-down digs a block only while it is still the one the build put there, and a bot
  makes way for a block only through terrain, plants and its own lot's blocks, leaving anything
  else in place. A bot places or breaks at most one block per 2.3 s, which
  keeps its share of the CPU where the walls and towers it replaced had it. It walks round a
  footprint in straight legs and uses the pathfinder only for longer walks, with mining off. A
  bot's targets and standing places are dry columns, and one that is in water, or on top of a
  tree (the spawn point can be), makes for the nearest land before anything else. After a restore
  or a new scene a bot first builds something small of its own within 24 columns (a full village
  may hold up to 6 more lots for these), or with no room redoes a build near it that is not the next one due, and then takes its job up again, so a
  copy starts building, and differs from its source, within seconds. A restore keeps
  the bots connected: their connections to Pumpkin are loopback inside the guest, which fcvm's
  restore keeps (it retires only sockets whose peer is outside the guest). When the agent posts
  the copy's scene, the program reseeds its choices from the guest's random pool, the tile's
  name and its generation, so a fork and its source do not walk the same paths.
- **The map.** The bots share one view of the world. Every 200 ms the program reads the top
  block of every column of a 128 x 128 region around the spawn (the chunk heightmaps the server
  sends, then the block below the first empty one) and turns its registry name into one of 48
  materials of our own (`palette.rs`: water, grass, sand, wood, leaves, the 16 dye colours and
  so on). The page draws them with textures and colours of its own. No texture, colour table,
  sound or other asset of the game is used anywhere. Beside each top block the map carries the column's ground: the highest block
  that is not leaves, a plant or water, up to 48 blocks down, so the page draws the forest floor
  under a canopy and a lake's bed from what is there. A column whose top block has not changed
  keeps the ground it had; one row in 16 is read again each time, so a block another bot places
  under a canopy shows within 3.2 s. While a viewer drives, the columns within 6 blocks of
  their bot are read every 100 ms, ground included, and sent when they change.
- **The blocks under the top one**, for the page's 3D view alone. A view socket that asks
  (`"blocks": true` in its first message) gets each column's runs of blocks from the top down to
  a little below the ground (`blocks.rs`), and the runs of a column again when one of its blocks
  changes. They are read from the world the bots already hold, first when such a socket opens
  and then where the server says a block changed; with no such socket open nothing is read or
  held. A column whose chunk the bots have all walked away from keeps what was last read of it.
  On the real world of 128 x 128 the map is 87 KB with blocks and without (its `blocks` are 44 KB,
  and the 43 KB of `ground` are left out; a forest's was 105 KB), and a minute's changes, over two
  runs of six minutes, were 6.8 to 10.8 KB against 4.5 to 5.8 KB. The page's sweep over a field does not ask, so its reads are as they were. On a shared
  development host the program used 142 to 147 ms of CPU a second with one viewer of blocks and
  146 with four, against 129 to 149 for the program before it; its resident memory, 133 to 173 MB
  in both, differed more from run to run than between the two.
- **Ticks per second**, as a client measures them: the server's game time in its `set_time`
  packets against the program's own clock over 10 s.
- **The view socket** (`GET /view`, fleet/PROTOCOL.md "Minecraft tile"): the page's only route to
  the tile. Its first message is the viewer's direct token, checked as a renderer checks one;
  then the tile sends the whole map, the changed columns, and 10 times a second the players and
  the ticks per second.
- **The take-over** is on the same socket. Only the viewer the agent named as the tile's driver
  (`POST /scene`, from the coordinator's borrow) may send drive messages, and the socket's
  viewer is the one its direct token names, so no other page can drive. A message names the keys
  held, where the bot looks and at most one action (place or break); the keys are a lease that
  ends 1 s after the last message, so a lost key-up never leaves a bot walking. No message
  carries text or a command. The tile says what each place or break did (the `action` message),
  and the panel says so when the map shows no change for it: nothing in reach, a block the
  server gave no new state for within 1 s, or one the map does not show (under the column's top
  block, outside the map or above y 191).

## The wall mode

### Components

- **The agent** (`fcvm fleet agent --minecraft N`): runs N servers on a host, named in its hello
  (`minecraft`), each an fcvm VM of the `fleet/minecraft` image in routed mode with its own
  public IPv6 address. With `--tls-publish-base` and the host's public IPv4 address, each server's
  view socket (443 in the VM) also listens on the host at the base plus the Minecraft range's
  offset plus its index (`fleet/published-ports.json`), behind the host's IPv4 front on 443,
  which routes `mc-<n>-<token>-v4` there by TLS server name: a viewer with no IPv6 reaches the
  tile on 443, as it reaches a GPU slot or a sandbox. The range is not published (no security
  group admits it) and holds 1024 servers, so the front is the only IPv4 path to a server and
  the port count does not bound how many a host runs. The game port (25565) is IPv6 only and
  not part of the front. At start it boots one gold VM (`mc-gold`), waits until its `/health`
  says ready (the server listens, every bot spawned, every column of the map known) and the tick
  rate has read 20 for 5 s, and puts it to sleep with `fcvm snapshot create --stop`. Every server
  is a `fcvm snapshot run` of that snapshot at its own address. At most one server for every
  eight of the host's CPUs restores at a time, and at least four (`restores_at_once`): a host's
  servers all restore together once the gold is made, on a reset of all and at the 30-minute
  reset, and the wall's GPU slots draw on the same CPUs. A server waiting for its turn keeps its
  old VM. A server relaunches when its desired generation moves (a reset, a borrow ending), and
  after a failure with a backoff of 1 s doubling to 30 s. A fork (the generation moves with
  `fork` set) is `fcvm snapshot create` of the source's running VM (the source is not paused for
  longer than the snapshot's own pause and is never stopped), then the target's VM stopped and
  the fork restored at the target's address. The fork's snapshot stays while it is the last one
  of its source or of the copy, because the next fork of either then writes only the memory that
  server changed since (about 0.5 s, against 3.5 to 4.7 s for the whole 1 GiB). It is removed
  when both have been snapshotted again, reset or stopped. The agent posts
  each server's scene (its slot, its generation, the admission keys, its driver) and reports
  `restoring`, `forking`, `running` or `failed` with the restore's timings and the time to the
  first chunk.
- **The coordinator.** `state.minecraft` mirrors `state.windows`: tiles with `frame_url` (the
  view socket), `join`, `phase`, `last_relaunch` (click to first chunk), the borrow, and the last
  fork. Intents: `minecraft_reset` (one, or all), `claim_minecraft`, `release_minecraft`,
  `minecraft_fork`. The borrow rules are `claim_windows`'s. Every event goes through
  `fleet_core::apply`, so it replays. Driving is not an intent: it goes from the page to the tile.
- **The page.** A view model in `fleet/web/core` from the snapshot's `minecraft` section, the
  tile renderer (3D on one WebGL2 canvas from the tiles' view sockets), the take-over panel with its key
  handling and timer, the mock coordinator's servers and a mock tile, and Playwright tests on
  desktop and phone layouts.

### Without an IPv6 prefix

An agent started without `--ipv6-prefix` runs its servers in fcvm's rootless mode, so it needs
neither root nor an IPv6 prefix. The gold VM and every server publish their tile's HTTP port (8080
in the VM) on the host. A server's port is `--base-port` plus the number of GPUs and sandboxes
plus its index, on `--publish-ip`, and its `frame_url` is `ws://<frame host>:<port>/view`. The gold
takes the port after the last server's, on loopback. A restore can move a port its snapshot
published but cannot add one, so a rootless gold and a routed one are different snapshots with
different keys.

The servers' HTTP ports run up from `--base-port` and every TLS port from `--tls-publish-base`,
so keep the two further apart than the number of GPUs, sandboxes and servers plus one. With 20100
and 20200, 100 servers beside 8 GPUs would take the GPUs' TLS ports. The agent refuses to start
when any two of its listeners would share a host port, and names both.

With `--frame-zone` and `--tls-publish-base` the `frame_url` is
`wss://<server>.<zone>:<TLS port>/view` instead. A coordinator that publishes DNS names shows a
view only for a server that reports an address, as it does for every tile. A rootless server
reports one when the agent has `--public-ipv4-from-imds` and `--tls-publish-base`.

Three things a routed host has are absent. A server's game port (25565) is not published, so
nobody joins from the Java Edition client. The join limits are therefore not installed. The
neighbour-table check does not run: its allowances were counted on routed servers, and a rootless
agent may run in a container where the limits cannot be read.

### A gold snapshot made elsewhere

`--minecraft-snapshot <tag>` names a gold snapshot an agent made before, on this host or on one
with the same CPU. The agent then makes no gold and asks podman for nothing, so the host needs
neither podman nor the tile image. It reads `<tag>/` and `<tag>.minecraft.json` in fcvm's
snapshot directory. `fcvm snapshot export` carries the snapshot without that record, so copy the
record next to an imported snapshot. The record names the server for the page's header and says
how the gold's network and TLS were set up. The agent refuses to start when its servers would
run in the other mode, when only one of the two publishes a TLS port, and when its TLS
certificate is not where the gold's was (`--tls-dir`, or none): the tile opens its TLS port at
its start or never, and every restore reads the certificate from the gold's directory.

### Many servers on one host

A host can run hundreds of servers, far more than a page draws. The snapshot would grow with
them (512 servers listed whole are 271,732 bytes, 525 a server, and every restore sends it
again), so past 16 servers it lists 16 as tiles and names every server in `minecraft.field`
(15,810 bytes at 512; `make fleet-snapshot-size`). What each server is doing travels outside
the snapshot: the agent reads every server's `/health` once a second (64 at a time, 400 ms
each) and sends one row of 8 bytes a server with the host's own CPU and memory readings; the
coordinator keeps each host's latest rows, in no state and at no version, and passes them to
the pages that asked (PROTOCOL.md, "Many servers: the field and the status rows"). A server
whose `/health` did not answer has a row that says so. A host that stops reporting leaves its
servers unreported, not at zero and not as they last were: the coordinator stamps each report
with when it came and sends rows older than 5 s to no page, and a host whose last server is
unassigned says so in one last report. A lent server is always one of the tiles, whatever its
number: its holder's page needs its borrow, its join address and its own view.

**Measured through that path**, 2026-11-24, on one boot of one bare-metal arm64 host
(c8g.metal-48xl: 192 vCPUs, 377 GiB, no local disk), kernel 7.0.0-1018-aws, fcvm from main at
`2f89b1c97` with this change: one coordinator, its local agent with `--minecraft N` (each server
a VM of 1 vCPU and 1024 MiB with its three bots, routed networking) and a client that reads the
status rows as a page does (`fleet/minecraft/bench/fleetfield.sh`). The records are in
`fleet/minecraft/bench/results/2026-11-24-fleet-path-c8g-metal-48xl/`, one directory a run, and
every number in the table is from a run's `summary.json` (the run that never had every server
running also keeps its `samples.jsonl`, whose last line is its row). The store was a btrfs image: on the host's
30 GiB root volume (network storage) for the first three runs, in RAM for the last two. The
IPv6 neighbour limit was Ubuntu's 1024 for the first two runs and 16384 after.

| run | all N up, from the first restore's start | busy CPUs a server, minute 1 / 5 / 29 | MiB a server at 5 / 30 min | readings under 19.5 TPS or unanswered |
|---|---|---|---|---|
| 256, root volume | 24.6 s | 0.195 / 0.206 / 0.165 | 412 / 441 | 327 of 89,344, all between 5.2 and 6.5 min |
| 512, root volume, limit 1024 | never: at 347 s, 500 ran, 2 were restoring and 10 had failed | | | 325 of the 500 running unanswered at 347 s |
| 512, root volume | 73.7 s | 0.193 / 0.193 / stalled | 432 / stalled | stalled at 14.6 min (below) |
| 512, RAM | 29.9 s | 0.262 / 0.245 / 0.199 | 492 / 543 | 43 of 179,200, all in the first 18 s |
| 256, RAM (100 s) | 6.9 s | 0.201 | | 0 of 5,120 |

- **All N up** is from the coordinator's own log (`all_up_s` in a run's summary; a run keeps
  the lines it is read from as `coord-up.log`, and a test derives it from them again): from the gold
  snapshot being made (the 512 RAM run made it) or, where it was already there, from the agent's
  hello, to the last server's first "server up". The client's own figure (`restore_all_s`)
  starts at its first sample that shows a restoring server (it samples every 5 s once rows
  come), and in the 512 RAM run that sample came about 20 s after the gold was made: it read
  12.2 s there.
- **A reading** is one server's tick rate in its status row, read every 5 s from when every
  server ran until the run's reset of all; a running server whose row has no rate is
  unanswered. Busy CPUs are the host's (`/proc/stat`), and memory is the VMMs' proportional
  anonymous memory (`smaps_rollup` `Pss_Anon`). The snapshot's memory image is shared and not
  in it: a VMM's resident memory was 730 MiB at 5 minutes with 512 in RAM.
- **512 servers held 20 TPS for half an hour** with the store in RAM: after the first 18 s the
  lowest of 177,152 readings was 19.5. A third of the host's CPUs were idle (129 of 192 busy at
  5 minutes, 100 at 30), and 56 GiB of memory were available at 30 minutes, with 35 GiB of the
  rest holding the store and the build tree in RAM.
- **Reset all.** 512 servers were back 64.8 s after the click: none at 10 s, 2 at 20 s, 55 at
  30 s, 184 at 40 s, 364 at 50 s, 479 at 60 s. 256 took 16.0 s.
- **The store.** On the root volume the worlds' first saves
  showed in the tick rate (256 servers: every low or unanswered reading fell in two windows at
  5.2 and 6.4 minutes; outside them the lowest was 19.8), restores took four to six times as
  long, and 512 servers stalled: 14.6 minutes in, status reads began to go unanswered, and at
  15.3 minutes 499 of 512 were. 513 of the host's processes were then in uninterruptible sleep
  (`states-at-stall.txt`), 505 of them VMMs; the kernel stacks of 398 of 400 read were in
  btrfs's space reservation (`btrfs_delalloc_reserve_metadata`), with 17.6 GiB of data in the
  24 GiB image. A server wrote 29 MiB to its disk in half an hour on the root volume and 38 MiB
  in RAM. Servers on the faster store also used more CPU and memory at the same age.
- **What bounds N**, in the order the runs met them:
  1. The IPv6 neighbour table (`net.ipv6.neigh.default.gc_thresh3`, 1024 on Ubuntu): 512 routed
     servers overflowed it and did not all start. A server costs about 16.5 entries ("What the
     host needs for hundreds of servers", below).
  2. The store's size and speed, as above.
  3. Memory: 543 MiB a server at 30 minutes, when the coordinator resets it. This host's
     377 GiB hold about 610 with the store in RAM and about 660 with it on a disk.
  4. CPU: 0.26 of a CPU a server in its first minutes, 0.20 at 30. 192 CPUs give about 730 at
     the first figure.
  5. On a fleet host, Minecraft's range of `fleet/published-ports.json`: 1024 host-local view
     socket listeners, behind the host's IPv4 front on 443, so more than the other bounds allow.
     Until #2119 it declared 4 published ports and the agent with `--tls-publish-base` refused a
     fifth server. This run gave the agent no base.
  Addresses do not bound it: a server takes one of the host's /80.
- **On the fleet's own hosts**, the viewer smoke's soak measures a count while the other modes run
  (ARCHITECTURE.md, "When a mode counts as working").
- **Not measured:** a local NVMe store, an x86 host, the fleet's GPU host with its other modes
  running, and more than 512 servers through this path.

### What the host needs for hundreds of servers

Every routed VM adds entries to the kernel's neighbour tables: one IPv6 table and one IPv4
table for every network namespace on the host. A table's hard limit is
`net.ipv6.neigh.default.gc_thresh3` (`net.ipv4...` for IPv4), 1024 in the kernel for both;
Ubuntu's cloud image raises the IPv4 one to 16384 and leaves IPv6. At the limit the kernel
drops packets ("neighbor table overflow"). With IPv6 at 1024, 512 servers did not all start
(the "limit 1024" row above; its record's `neigh-overflow-count.txt` and `samples.jsonl`).

How many entries a server costs, by the kernel's own count over every namespace
(`/proc/net/stat/ndisc_cache` and `arp_cache`, first field, read every 5 s). A c8g.metal-48xl,
kernel 7.0.0-1018-aws, 2026-11-24, a coordinator and its agent as above, the store in RAM, both
limits at 16384; a later boot than the table above. The records are in
`fleet/minecraft/bench/results/2026-11-24-neighbour-entries-c8g-metal-48xl/` (a run's
`disk.log` has the kernel's counts as `ndisc` and `arp`, its `neigh-host.log` the host's own
namespace's):

| servers | run | IPv6 entries, the most seen (a server) | of them in the host's own namespace | IPv4 entries, the most seen (a server) |
|---|---|---|---|---|
| 256 | 200 s | 4,141 (16.2) | 1,172 | 514 (2.0) |
| 512 | 200 s | 8,427 (16.5) | 2,561 | 1,026 (2.0) |
| 512 | 30 min | 8,513 (16.6) | 2,561 | 1,026 (2.0) |

- **It does not grow with a server's age.** Over the 30 minutes the IPv6 count peaked while the
  servers were restored (8,513, 26 s in) and then stayed at 8,066 to 8,069. The IPv4 entries
  age out to a handful and return (to 514) when the servers are next spoken to.
- These runs were made back to back for the neighbour counts (each began 16 to 20 s after
  the one before it ended): their start-up times and tick rates are records of nothing.
- The count includes permanent entries, which the limit does not count, so it is an upper
  bound on what the limit must hold.
- 512 servers hold more IPv4 entries (1,026) than the kernel's default limit (1024). Ubuntu's
  image hides that; a host that leaves the default would overflow the IPv4 table too.
- **The agent's check.** `fcvm fleet agent --minecraft N` stops at start-up unless both limits
  leave room for the Minecraft fleet's own need: 24 IPv6 and 4 IPv4 entries for each of the N
  servers and their gold VM, and 64 for the host itself (an idle host held 25 and 4)
  (`check_neighbour_room`, `src/fleet/agent/minecraft.rs`). The error names the value the limit
  needs. On the kernel's limits that is 39 servers.
- **A host's other VMs**, counted the same way every 2 s on another boot of that instance type
  the same day, kernel 7.0.0-1018-aws (the records are in
  `fleet/minecraft/bench/results/2026-11-24-neighbour-entries-other-vms-c8g-metal-48xl/`):
  - **A routed VM that stays up holds less than a Minecraft server.** 32 of them, each started
    with a wall slot's network arguments (its own address in the host's prefix and a published
    port; no GPU, which this host does not have), held 492 IPv6 and 66 IPv4 entries over the idle
    host's 5 and 1: 15.2 and 2.0 each. All were gone within 2 s of the VMs' stop
    (`routed-vms/`).
  - **A potato ring's entries rise with its wakes, not with its players.**
    `--potato-players 64 --potato-cpus 32` never had more than 32 player VMs running. In 15
    minutes and 10,704 wakes at the host image's limits the count reached 1,656 IPv6 and 3,644
    IPv4 entries and levelled off (the most IPv4 seen in each third of the run: 3,330, 3,574,
    3,644); nothing was refused (`potato-ring-15min/`). The count includes entries the kernel
    has not freed yet: it falls when the ring stops (2,991 IPv4 entries to 1,975 in the 29 s
    the five-minute record `potato-ring/` runs on).
  - **At the kernel's own limits (1024, both families) that ring overflowed the IPv4 table**
    239 s after it started: 398 entries were refused in its last minute ("arp_cache: neighbor
    table overflow!" in the kernel's log), while the IPv6 count stayed under 650 with none
    refused (`potato-ring-limit-1024/`). Ubuntu's cloud image has the IPv4 limit at 16384, and
    the host image both at 32768.
  - Phones and Windows sandboxes were not counted.
- **They refuse nothing.** If each of a host's other VMs held what a Minecraft server is
  allowed and a table would then be over its limit, the agent logs a warning and starts. A
  host with 4 servers beside 64 potato players on the kernel's limits still starts its agent.
- **The host image** sets `gc_thresh1`, `gc_thresh2` and `gc_thresh3` to 8192, 28672 and 32768
  for both families (`fleet/ami/host/build.sh`): room for about 1,300 Minecraft servers by that
  allowance. The agent's unit keeps systemd's default dependencies, so it starts after
  `systemd-sysctl` has applied them (`fleet/ami/test_pipeline.py` pins both).
- **Order of arrival.** A fleet host gets the agent and the limits together: the same image
  build installs `fcvm` and writes `/etc/sysctl.d/99-fcvm.conf`, and a host is launched from
  the image by its launch template (docs/fleet/ARCHITECTURE.md, "AMI" and "Hosts"), never
  given a new agent in place. Were an agent with this check to reach a host with the old
  limits all the same, today's 4 servers need 184 of the 1024 and it starts.
- **Outside the host's first network namespace** the limits cannot be read: the kernel shows
  no `neigh/default/gc_thresh3` and no `/proc/net/stat/ndisc_cache` in any other (checked on
  that host in a namespace made by `ip netns add` and in one made by `unshare -Urn`). An
  agent started there with `--minecraft` stops with an error that says so. The limit that
  applies is the host's, whichever namespace a VM is in.

### The page in 3D

In `fleet/web/core`, pure and unit-tested: `minecraft-scene.ts` (a tile's columns to blocks),
`minecraft-blocks.ts` (the runs a tile sends), `minecraft-mesh.ts` (blocks to faces), `minecraft-textures.ts` (the pictures), `minecraft-gait.ts`
(figures between two messages) and `minecraft3d.ts` (figures, cameras, sky, the fork's flight, the
frame guard). In `fleet/web/app/_wall`: `minecraft-gl.ts` and `minecraft-stage.ts` (WebGL2, no
library).

- **One context.** One WebGL2 canvas the size of the stage sits under the tiles. Each world is
  drawn into its tile's rectangle with viewport and scissor: the solid blocks nearest first, the
  figures, what has holes (leaves, plants, glass) with the logs, the sky behind them, the
  figures' shadows, the water. The canvas is held to 2.5 M device pixels.
- **A world on the GPU** is sections of 32 x 32 columns. A section is a list of faces of 8 bytes:
  place, direction, texture, how closed in each corner is and how much sky it sees, and how many
  equal faces in a row this one stands for. Faces between two solid blocks are left out. The
  faces are in a texture the vertex shader reads by the corner's number; one instance a face
  cost a software renderer more than all the pixels. A section the camera cannot see is not
  drawn. A changed column is meshed and uploaded with its section and the ones it touches, the
  rest stay; of a tile that sends its blocks, only the columns whose runs changed are read again. This is done when the world, its fork's source or its glowing columns change, at most
  every 200 ms a tile (`REBUILD_MIN_MS`; a new launch, and the held server while its viewer acts,
  are built at once). A new level of detail means every world is meshed again, on a device that
  is already late, so one tile takes it a frame and the rest keep their last scene until then. The page takes a grid of at most 262,144 columns,
  1,024 a side, which is the largest region a tile serves (512 x 512). No fleet asks for more than the 128 x 128
  it serves unasked (`--region` is an operator's flag). In node, on a shared development host, one
  changed block took 4 ms for the tile's 128 x 128, 10 ms for 256 x 256 and 37 ms for 512 x 512; a
  whole world with its blocks, as after a launch, took 20, 73 and 282 ms, and decoding its blocks
  0.4, 0.3 and 1.1 ms. The page before it drew real blocks, measured in turn with it on its own
  test world (62,000 faces, not 75,000), took 5, 14 and 49 ms and 15, 55 and 213 ms.
- **The textures** are 91 pictures of 16 x 16 pixels, in one texture array with smaller copies for
  the distance. Every block the tile can send has one for its top, its sides and its underside,
  which differ where they do in the game (`BLOCK_FACES`). Up close a pixel has a sharp edge.
- **Real blocks where the tile sends them** (`map.blocks`): trees with the trunks and crowns they
  have, overhangs, and houses with roofs, rooms, windows and doorways. A fence, a pane and a door
  are thin sheets that join what stands beside them. Only what is under a column's last run is
  filled in, with soil and stone.
- **Where a tile sends one block per column the rest is guessed**: a grass column is three or four blocks of
  dirt on stone; the ground under leaves and builds is taken from the columns beside them,
  spreading inward; leaves are up to four blocks thick over open air, with a trunk under each
  crown's top; a lake's bed deepens up to 4 blocks from its shore; a plant is two crossed
  cut-outs on the block under it; a build is solid from its top to the ground, so a house has no
  door. The optional `map.ground` (fleet/PROTOCOL.md, "Minecraft tile") replaces the guesses of
  the ground, the trunks and the lake beds; the rest stay.
- **The camera** stands by a bot: 7 blocks behind it and 3.5 over its feet, or circling it 9 to
  15 blocks off. In woods (leaves over 30 percent of the columns round it) it is under the crowns,
  6 blocks behind or 7 to 9 round, and 3 up. With a slope at the bot's back it comes closer rather than climb. Each tile
  of a world takes another bot, and the bots take turns. With the region's edge within 24 blocks
  ahead it turns towards the middle, so it never looks out past a bot at an empty sky, and it turns
  at most 90 degrees a second within a shot, also where a bot faces straight out. It looks over the region from above only
  when nobody is in it and nothing is built. The camera keeps above the ground, leaves out the leaves and logs between it and what it
  looks at, and circles from a side its subject can be seen from when a hill is in the way. With
  real blocks it knows the land from what was put up on it: a tower or a house that hides the
  player it follows, or stands within 3 blocks of the eye, is drawn cut open there, and the
  camera goes under a roof with its bot instead of over it.
- **The figures** have a head with a face, arms and legs, and a shirt of the player's colour.
  They move smoothly between two messages, and their limbs swing as far as they walk.
- **The sky** is the world's time of day when the tile sends `status.day_time`, else mid-morning:
  a square sun or moon, clouds, stars, and a fog of the sky's own colour in the distance.
- **Within a device's means.** On an Apple M5 Pro, with other work running on it, six tiles at
  full detail in a 2253 x 1110 canvas drew at the page's 30 frames a second in Chrome and in
  Playwright's WebKit: over 20 s the time between animation frames was 16 to 17 ms at the median
  and 24 to 29 ms at the 95th percentile, and a frame with a pixel read back from the GPU took 7
  to 9 ms. In WebKit on an iPhone 14 Pro Max (1197 x 2089) the page drew 28 frames a second and
  such a frame took 26 ms. The flat boxes drawn before the textures, measured in turn with it,
  took 6 to 8 ms and 35 ms. With real blocks, in turn with the page before them, the Mac still
  drew 29 to 30 frames a second in both browsers (such a frame took 5 to 9 ms, before them 5 to 7).
  The phone drew 27.2 and 27.8 in two runs of 20 s against 27.5 and 28.4, and such a frame took 35
  and 31 ms against 27 and 22. The page draws no frame while the GPU is still drawing the last (a fence sync), so a slow renderer
  is never queued behind, and it carries a guard (`FrameBudget`): each frame's time until the GPU
  had drawn it is sampled, and when the median of 20 is over 40 ms, or three in a row are over
  160 ms, the page
  gives up a level: first detail (one column for every 2 x 2 blocks), then frames (10 a second),
  then the flight (one picture a second, each from behind a bot, and a column for every 4 x 4 blocks). With less than full
  detail there are no plants, leaves have no holes, and light is worked out at a face's corners,
  not at each pixel. A reduced view says
  "Reduced detail" on its tile, and a coarse column is outlined when any column it stands for
  differs from the fork's source, so the outline agrees with the count. Whatever the level,
  on the tile the viewer drives or has opened the squares round the bot the camera follows (two each
  way) are drawn block for block (on all of six tiles they would be most of the meshing: 40,000 to
  60,000 vertices a second against 16,000 to 20,000 with one such tile), and while the
  viewer holds a key, and for 1.5 s after it is let go, the page draws up to 10 times a second,
  so what they place or break shows when the tile sends it; with reduced motion it is up to 4
  times a second. After 20 s of frames
  that keep up with the display (done by its next tick, whatever its rate) the page tries one
  level up; a recovery that fails doubles the wait before the next, to 320 s, and one that holds
  starts it over. A frame the GPU never reports done is drawn past after 5 s and counted. A
  software renderer starts at the last level. The floor, measured on Chromium's software renderer
  (the kind CI has) on a shared development host: four tiles in a 1232 x 584 canvas took 0.09 s a
  frame at full detail and 0.03 s at the last level (the flat boxes drawn before the textures,
  measured in turn with it, took 1.9 s and 0.15 s). With real blocks the same four tiles took 0.12 s
  and 0.033 s, and in turn with that, the same worlds sent as top blocks alone, 0.10 s and 0.030 s.
- **What it holds.** A tile off the screen and a hidden tab hold no buffers on the GPU; they are
  uploaded again when next drawn. No WebGL2 is the flat map with "Flat map: no WebGL2 in this
  browser." on each tile; a lost context is the flat map with "3D view lost; showing the flat
  map.", and the 3D view returns when the browser restores the context.
- **What is drawn from data and what is filled in** is said once in "What is this?": "The 3D view
  is drawn from the blocks each server sends, down to a little below the ground; where a server
  sends only the top one of each column, the rest is filled in." The sky does not move until a server sends its clock.
- **Reduced motion:** one still view per tile, from behind a bot, drawn again (at most
  four times a second) only when its world or its players change. The camera stays where it is
  until its bot has left the picture, 4 s at least, and is then set behind a bot again; no flight for a fork. A bot
  another viewer drives does not move the tile; the viewer who drives it keeps the view from
  behind it.
- **A column that just changed** takes a tile's next cut, chosen when the cut begins and kept
  for it, and never two cuts in a row: bots that build without pause do not hold the camera.
- **Opening a tile** (a click, or Enter on it) gives one server the whole stage; Escape or "All
  servers" brings the wall back, and focus goes to "All servers" and back to the tile. The other
  servers keep their sockets.
- **A fork's flight** is drawn only when it can be: in 3D, with motion, both tiles on the stage
  and the source's world in. Otherwise, and when the copy fails, the tile keeps its own timer or
  error.

### A field of servers

A snapshot that carries `minecraft.field` (PROTOCOL.md, "Many servers: the field and the status
rows") names more servers than the page can draw. The page then shows two things side by side
(the field above the tiles on a phone):

- **The field:** every server a cell on one canvas, with no element per cell, coloured by what
  its host's last status row says: running at 19.5 TPS or more, running slower, restoring,
  forking, failed, or waiting for its turn to be restored. A server whose host has sent no row,
  or none for 5 s, is an outline with "No report" in it where the words fit: not reported, never
  zero and never running. Hovering, tapping or the arrow keys give one cell's
  line: its state, TPS, players, time since its restore and how long the restore took. A cell
  is lighter for the first minute after its server's restore. The cells shrink to 9 px to fit;
  under that the field scrolls.
- **Six 3D tiles**, each a real view socket to one server. They cut to other running servers
  every 12 s; a click or Enter on a cell brings that server into the first tile for a minute.
  Only the six servers in tiles, and any lent one, keep a socket and have a world on the GPU.
- **Each cell's picture** is its server's own world from above, read over a view socket that is
  closed once the map has come, up to eight at a time (`SWEEP_SOCKETS`). A server that cannot be
  read is left alone for 5 s, then twice as long each time up to a minute, has
  at most two of the eight sockets with others like it (`SWEEP_RETRIES`), and is read when no
  other server's turn is due or it has waited twice its time. First pictures come in an order that
  keeps neighbours apart, so one host's silent servers are not all tried before the others. Measured on a host of 128 servers: 8 at a time read 96
  worlds in 2.6 s, 32 at a time took 10.2 s and 3 failed. Once every cell has its picture, each is
  read again about once a minute.
- **The headline** counts the servers that are up and the states of the others from the rows,
  and gives the CPU and the memory per server from the hosts' own readings (`busy`,
  `mem_used_mib`). With a host
  silent, or a reading absent, that part is not shown.
- **Reset all** is counted as it comes back: "Reset all: 212 of 512 back · 31.8 a second ·
  6.7 s", then the whole time once every server the reset was sent to is back. A reset is over
  then, or 180 s after its click (`WAVE_END_S`), whichever comes first: a reset that ends short
  reads "509 of 512 back after 36 s". Before its end, with nothing being restored and none back
  for 10 s the count reads as stopped, and runs again if more come back. The line goes a minute
  after the reset is over. The count and the time are the coordinator's when the snapshot's
  `last_reset_all` carries them (`back`, `took_ms`), and otherwise read from the rows, which do
  not say which servers a reset was sent to. A cell flashes when its server returns.

The page asks for the rows by sending `"minecraft": true` with its visibility; the other pages do
not get them. The field's canvas is painted only when a cell, the cursor or the tiles change, or
while a flash runs.

### Invariants (each becomes a test)

1. Only the viewer the scene names as driver can move a bot; every other socket's drive is
   refused, and none is accepted before a scene.
2. A drive message carries keys from a fixed set, a direction and at most one of two actions;
   anything else is refused, and the keys stop 1 s after the last message.
3. The view socket needs a direct token valid under the scene's keys, as a renderer's frames do.
4. A fork never stops or restarts its source: the source's server keeps its players and its
   world, and its game time keeps increasing across the fork.
5. A fork's copy holds the source's world at the snapshot: a cottage built before the fork is on
   both.
6. A reset or a returned borrow restores the gold snapshot, never a fork.
7. Pumpkin's configuration turns off telemetry, Bedrock, LAN discovery and plugins.
8. No Mojang asset is in the image, the repository or the page: the block and figure textures
   are drawn by the page's own code.

### Failure states

| failure | what happens |
|---|---|
| the gold VM is not ready within 300 s | the gold flow fails with its last `/health`; every server reports failed with that reason, and the flow runs again after 60 s |
| a restore's `/health` is not ready within 60 s | the server is failed and relaunched with backoff (1 s, doubling, capped at 30 s) |
| Pumpkin exits | mctile exits, the container and the VM end, the agent reports failed and relaunches |
| a fork's snapshot fails | the target is left as it was and reports the error; the source keeps running |
| a fork's restore fails | the target is failed and relaunched from the gold snapshot |
| the agent disconnects | every server's VM is stopped, as slots are |
| a world is griefed or wedged, and nobody holds it | the coordinator resets the server to its gold snapshot 30 min after its launch (`fleet_core::minecraft::AUTO_RESET_MS`), with no viewer; a borrowed server is reset when its borrow ends |

## Licensing

- **Pumpkin** is GPL-3.0. The image carries its licence and a notice naming the repository and
  commit it was built from, and the build fetches that exact commit, so the source of every
  binary is public. The one change from upstream, the login timeout, is public in ejc3/Pumpkin.
- **azalea** is MIT. Both fixes are public in `ejc3/azalea`; both bugs are reported upstream in
  azalea-rs/azalea#404.
- **No Mojang asset.** The page's textures are drawn at load by small seeded generators in
  `fleet/web/core/minecraft-textures.ts`, in the 16 x 16 pixel style many block games share.
  There is no image file, and nothing is copied, traced or converted from the game or from a
  texture pack. The image holds no client or server jar, texture, sound or language file.
- **Offline mode** means the servers check no Minecraft account, so anyone with a Java Edition
  client can join under any name. The owner chose open joins in offline mode (2026-11-08), with
  the servers reset from their snapshot: on the schedule above, on Reset, and when a borrow
  ends. Virginia's dedicated Java security group admits IPv6 TCP/25565 through approved GPU hosts
  to the Minecraft guests. Viewer sockets use separate rules. Pumpkin's query, management, proxy,
  LAN and Bedrock services are disabled. The page and the coordinator stay behind Cloudflare Access.
- **The density comparison** runs Mojang's vanilla server and Paper beside Pumpkin, on the
  bench box only, with Mojang's EULA accepted there by the owner's decision (2026-11-08,
  "Compare is fine for research"). The jars are downloaded on that box and are never in git, a
  published image, a staging tile or the page.

## Public joins (TCP 25565)

Virginia's `fcvm-fleet-minecraft-java` security group admits TCP/25565 over IPv6. Clients
running Java Edition 26.3 can use the tile's current join hostname. The group is separate from
the shared viewer group and attaches only to the Virginia x86 GPU host template for the AMI
approved in [AWS Terraform](https://github.com/ejc3/aws/blob/main/fcvm-fleet.tf)
(`minecraft_java_access.host_ami`). Before each agent start, the host verifies the actual boot
AMI, delegated IPv6 prefix and guest layout. The host forwards Java traffic only to the Minecraft
slots, leaving its own address, other guests and the gold VM closed on that port. An unapproved
boot AMI or missing metadata leaves Java closed.

**What answers.** Pumpkin, at the pinned commit of the ejc3/Pumpkin fork (upstream plus the login
timeout below), in offline mode, speaking Java Edition 26.3 and nothing else, on the Minecraft VMs
only. Nothing else in a Minecraft VM or on a host listens on 25565, and Pumpkin's query,
management, proxy, LAN and Bedrock services are off by name
(`the_config_is_offline_creative_and_reaches_nowhere`). Every other port of a VM is closed to the
internet by the security group, except the tile's view socket (443 over IPv6 on the server's
own address, and over IPv4 the host's front on 443, which relays it by TLS server name to the
server's host-local listener).

**Limits**, each enforced by code and covered by a test that fails without it:

| Limit | Value | Where | Test |
|---|---|---|---|
| Open connections per source /64 | 4 | the host's `FCVM-MC-JOIN` chain (`ip6tables` connlimit), reached from `FORWARD` for TCP 25565 | `one_source_holds_at_most_the_open_connection_cap` |
| New connections per source /64 | a burst of 6, then 12 a minute | the same chain (hashlimit) | `one_source_opens_at_most_its_burst_of_new_connections_at_once` |
| Players per server | 20, the tile's three bots among them | Pumpkin's `max_players` | `the_tile_caps_its_players_and_closes_a_login_that_does_not_finish` |
| Login (handshake, login and configuration) | 15 s, then the connection is closed | Pumpkin's `login_timeout` (the fork's; upstream has none) | the same, and the fork's `pumpkin-tester` check `login timeout` |
| Packets per connection | Pumpkin's packet limiter, on | Pumpkin | `the_config_is_offline_creative_and_reaches_nowhere` |

A source is counted by its /64 because an IPv6 subscriber usually holds a whole /64. The agent
installs the chain at every start, before any server, and does not start when it cannot
(`src/fleet/agent/joinguard.rs`). Over the limits a connection is reset, not dropped, so a client
sees the refusal at once.

**Blast radius.** A player who gets past Pumpkin's protocol handling is inside one Minecraft VM:
- The VM is its own fcvm microVM in routed mode. A Windows sandbox's network namespace has no
  route out (`an_isolated_namespace_has_no_way_out`), and the cross-VM check found no Minecraft
  VM port reachable from a sandbox. Minecraft VMs are reachable from the host and from other
  routed VMs on 22, 111 and 8080 (the guest's own services and the tile's plain port), which the
  security group does not admit from outside.
- Every server is restored from the gold snapshot on Reset, when a borrow ends, and on the
  schedule (`AUTO_RESET_MS`, 30 minutes), so nothing a player builds or breaks survives long.
- The guest holds no credential: no instance role is reachable from it (routed VMs have no route to
  the metadata service), and the only file the host maps in is the fleet's TLS certificate for the
  tile's view socket, read-only.

**Closing public joins.** In `ejc3/aws`, restore `minecraft_java_access.source_cidr` in
Virginia's `fcvm_fleet_east1` configuration from `::/0` to the administration jumpbox's
IPv6 `/128`. Use the [canary configuration](https://github.com/ejc3/aws/pull/866) to derive
the address from Terraform. Review and apply that ingress change through the AWS repository.
New public joins stop without a host restart or a viewer change; [tracked connections can
remain open](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/security-group-connection-tracking.html).

**Checking it.** Read back the Virginia group's IPv6 rule and the host template's approved AMI.
From an allowed source, check Java status on a live tile and confirm the fifth open connection
and seventh new connection in a burst are refused. Verify Java is closed to a serving
non-Minecraft guest, the host and the gold VM. After narrowing the rule, use a different IPv6
source to check that the tile's viewer socket still responds and TCP/25565 is closed.

## Density

How many servers one host runs. A table that stood here (2026-11-08: servers per vCPU for
Pumpkin, Mojang's vanilla server and Paper, with the VMs held to 4 vCPUs and the bots outside
them) was measured on kernel 7.0.0-1013-aws, which has a known defect. It and its records are
removed, and the section below supersedes it. The harness for that shape
(`fleet/minecraft/bench/mcbench.py`, `summarize.py`) remains; the three-server comparison has not
been run on a kernel with the fix.

### Servers on one host

How many servers one host runs in the fleet's own shape, from one boot of one bare-metal arm64
host (c8g.metal-48xl: 192 vCPUs, 377 GiB, no local disk) on kernel 7.0.0-1018-aws, 2026-11-24.
Each server is a VM of 1 vCPU and 1024 MiB with its three bots inside it, as
`fcvm fleet agent --minecraft N` starts them. fcvm and the tile image were built from this
branch at `86b7414e8` (main at `c083d7ec6` with this harness), and the steps run with
`fleet/minecraft/bench/hostramp.py`; the records are in
`fleet/minecraft/bench/results/2026-11-24-c8g-metal-48xl/` (`host.txt` names the kernel, the
store and the tree). The world was the seed before this one, `fcvm1`, a forest. Two things differ from the fleet: networking was bridged (the fleet's is
routed), and the store was a btrfs image in RAM (the host's only disk is a 30 GiB network
volume), so the store's speed bounds nothing here and its contents come out of the host's
memory.

- **A step** restores K servers from one gold snapshot (taken once the tile is ready and ten
  readings a second apart are each 19.5 TPS or more, with `snapshot create --stop`) with 16
  restores in flight, gives each its own scene (so its bots are reseeded), waits 30 s, then
  reads every tile's `/health` every 5 s for 60 s. A reading counts only with three bots online
  and a game time under 3 s old, else it is 0. A step holds when every reading is 19.5 or more
  and every server took its scene.

The steps in the order they ran, each torn down before the next. The first five ran back to
back; the last ran half an hour later, after the 48-core steps and the first of the two steps
without bots below (and after the same host had run other VMs from 21:35 to 21:47 UTC, for
the counts of a host's other VMs in "What the host needs for hundreds of servers"):

| servers | lowest reading, TPS | host cores busy (per server) | K restores | one more restore, to ready | anonymous MiB per server after the step |
|---|---|---|---|---|---|
| 8 | 19.89 | 1.3 (0.159) | 0.8 s | 345 to 365 ms | 265 |
| 64 | 19.86 | 11.6 (0.182) | 3.6 s | 433 to 436 ms | 264 |
| 256 | 19.88 | 48.9 (0.191) | 16.8 s | 621 to 673 ms | 271 |
| 512 | 19.86 | 103.0 (0.201) | 90.4 s | 969 to 1037 ms | 350 |
| 768 | 0.00 | 153.6 (0.200) | 179.4 s | 1485 to 1640 ms | 362 |
| 512, again at the end | 19.76 | 98.6 (0.193) | 55.0 s | 880 to 967 ms | 310 |

- **512 held its tick rate both times, and by the step's rule held once.** In the first run
  every one of the 6,144 readings was 19.86 or more, but 66 of the 512 scene posts timed out, so
  those servers' bots kept the gold snapshot's seed and the step does not count as held. That
  count is the harness's rule and not the servers' doing: it gave a post 3 s and did not send
  it again, where the fleet's agent offers a scene again to a tile that did not take it. The
  harness sends a post that times out again now, three sends at most; these records were taken
  before that. The first run's restores were the slowest of the two as well (90.4 s, the
  slowest single one 13.4 s, against 55.0 s and 3.1 s). It began the moment the 256 step's
  teardown returned; the second run began on a host that had run no VM for a minute, and held,
  every scene set. What made the first run's restores slower was not measured.
- **768 did not hold:** 5 servers had a reading under 19.5 (the 1st percentile of the 9,216
  readings was 19.89), with 154 of the 192 cores busy and 68 GiB of memory available
  afterwards. No count between 512 and 768 was run.
- **Cores.** With the VMs' cgroup held to 48 cores (`MC_CORES=48`), 192 and 240 servers held
  (lowest readings 19.87 and 19.59, 43.8 cores busy at 240) and 288 did not (232 of the 288 had a
  reading under 19.5): between 5.0 and 6.0 servers a core.
- **Without bots** (`MCTILE_BOTS=0`, an empty server; a bot measures the tick rate, so there is
  none to read): 256 servers used 1.2 cores, 0.005 each, and 84 MiB of anonymous memory each.
  The record holds this step twice. The first ran straight after the 48-core steps and was
  itself held to those 48 cores (`vm_cores_allowed` 48; 1.3 cores busy): the harness's reset of
  the cgroup wrote no bytes, which the kernel never sees. With that fixed the step ran again at
  the end of the boot on all 192 (`host.txt` has the cgroup's CPUs after each).
  Bots connected but standing still were not measured.
- **Start rate.** With 16 restores in flight: 17.8 servers a second at 64, 15.2 at 256, 5.7 and
  9.3 at 512 (the two runs), 4.3 at 768. The "one more restore" column is `fcvm snapshot run` to
  a ready `/health`, polled every 20 ms, three times; at the high counts it includes the
  harness's own `fcvm ls --json` over every VM. Each of the three stays up until the step is
  torn down, so they were restored with K, K+1 and K+2 servers running.
- **Memory** is read once, about 90 s after the step's last server came up (the 30 s wait and the
  60 s of readings), so the servers' ages at the reading differ by the time the restores took:
  3.6 s at 64, 179.4 s at 768, where the first servers were four and a half minutes old. A server
  grows after that. Memory against a server's age was not measured with this harness.

## Stack of PRs

1. This design, `fleet/minecraft` (mctile, the image, its tests) and the density bench.
2. Coordinator: `state.minecraft`, the intents and their test vectors, fleet/PROTOCOL.md.
3. Agent: `--minecraft N`, the gold flow, restores, forks, scenes, reports.
4. Web: `?mode=minecraft`, the tile renderer, the take-over, the mock and the e2e tests.
5. The host image with the tile image (`fleet/ami/host/build.sh`), then ejc3/aws: the image pin
   and the agent's `--minecraft`.
6. Staging behind Cloudflare Access, checked from a browser.
