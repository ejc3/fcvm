# fcvm fleet protocol

The wire formats between the browser, the coordinator (`fcvm fleet coord`), the agents
(`fcvm fleet agent`) and the renderers. The design is `docs/fleet/ARCHITECTURE.md`. The Rust
types are in `fleet/core/src/protocol.rs` (wire messages), `fleet/core/src/event.rs`
(intents) and `fleet/core/src/view.rs` (the snapshot state); where this page and those
types disagree, the types are right and this page is the bug.

Conventions:

- Every message is one JSON object with a `type` field.
- Times named `*_at` and `*_unix_ms` are Unix milliseconds. Durations end in `_ms` or
  `_secs`.
- Scene time `t` is seconds since the scene's `epoch_unix_ms`.
- A rectangle `{"x","y","w","h"}` is a fraction of the whole image: `x` and `w` of its
  width, `y` and `h` of its height, origin top left. The fcvm side is on the left and the
  EC2 side on the right, each as wide as its share of the configured tiles (`layout`).
  `image_aspect` is the whole image's width / height (default 16/9, the renderer's; with
  as many tiles configured on each side, each side is 8:9). With `--ec2-tiles 0` there is no
  EC2 side: `layout.ec2` is null, no tile is `ec2` or `lambda`, and the page draws the fcvm
  side alone, at the full width, with nothing of the comparison.
- Camera `pos` is the camera position and `look` the world point it looks at, as
  `[x, altitude, z]` in kilometres (the renderer's world units); `fov_deg` is the vertical
  field of view. `time_of_day` is a fraction of the day in [0, 1) (0.25 sunrise, 0.5 noon,
  0.75 sunset). Light `color` is linear RGB in [0, 1].

## Coordinator

`fcvm fleet coord` serves the browser over one WebSocket and holds the only copy of the
fleet state. Every change is one event through `fleet_core::apply`, which has no clock, no
I/O and no randomness, so every viewer sees the same sequence.

### `GET /live` (WebSocket)

**Server to browser**

```json
{"type": "hello", "viewer": "v-17", "turnstile": "<site key>"}
```

The first message on every connection: the id this connection acts as (`actions[].viewer`
names it, so a page can find its own intents in the shared list), and the Turnstile site
key when the connection must `verify` before it is a viewer (`null` when it need not; see
"Turnstile" below).

```json
{"type": "admission", "seat": "<ticket>", "locked": false, "reason": null,
 "direct": {"value": "v1.1761135000.v-17.<mac>", "expires_at": 1761135000000},
 "broadcast": {"value": "https://<playback host>/<channel>.m3u8?token=<jwt>", "expires_at": 1761134760000},
 "seat_free": false, "movable": false, "capacity": 500, "verify": false}
```

`verify` is true while the connection has not passed Turnstile: it then has no `seat` and no
`direct` token, `locked` is true, `reason` is "One check first, then the live video.", and
it watches the broadcast when the fleet runs one (asleep, the page shows the wake reel). Once
it passes, a new `admission` follows its `verified` and admits it as below.

Second on every connection, then again every 5 minutes with fresh tokens, and whenever the
connection gets a seat, loses it, or what a late page is told changes
(docs/fleet/ARCHITECTURE.md, "Broadcast mode"). A
connection admitted while fewer than `capacity` seats are held gets a `seat` ticket and a
`direct` token, which every frame socket it opens sends as its first message
(`{"admit": "<value>"}`, renderer `GET /frames`); the renderers and aggregators require it
with or without a broadcast (without one every connection is seated). One admitted
with every seat held is late: `locked`, `seat` and `direct` null, and `reason` the sentence the
page shows ("All 500 places for live video are taken."). One client (as counted for the limits
below) holds at most a tenth of the seats, and never fewer than 2: 50 of 500, so that an office
or a carrier's address is served and still ten addresses are needed to take them all. Its
further connections are late too, with `reason` "50 pages on your network are showing live
video, the most one network may have." When `movable`, the sentence "One of them is another tab
of yours." follows. The client's limit is checked before the capacity. Both
apply only while `capacity` is set (there is a broadcast to watch). `seat_free` is true once a
new connection of this page would be seated (the wall offers a reload), and `movable` while
another tab of the same browser holds a seat.

A page sends `{"type": "seat", "ticket": "<ticket>", "returning": false, "browser": "<id>",
"waits": false, "patches": true}` as its first message (`ticket` null without one), so one that reconnects keeps
its seat if the ticket's connection closed less than 60 s before. `returning` is true when the
page had a connection open before (a reconnect, also of a late page, which keeps no ticket). A
first message with a ticket or `returning` true is a reconnect, not an arrival
(`fleet.power`); the viewer joins once the first message is read. The coordinator waits up to 2 s for
that first message; any other first message is admitted without a ticket and handled as
usual. `browser` is a random id (16 to 64 letters, digits and dashes; anything else counts as
none) that every tab of one browser reads from its storage; it says which seats are one
person's, is never logged, and is kept only with the seat. `waits` is true on a page with no
broadcast to show instead (Phones, Starts, Windows, Minecraft, Pages): while it is visible it is seated as soon
as there is room, without a reload. `patches` asks for `patch` messages in place of snapshots
(below); a connection that does not say it is sent snapshots alone.

A seat is given up in three ways. A page that reports `visibility` false gives its seat back as
a closed one does: it is held for the page for 60 s, then anyone's, and the page is admitted
again when it reports true. A seat no visible page holds goes at once to a page of the same
`browser` that would otherwise be late, and the hidden page, which may still be streaming, gets
`{"type": "pause"}`: it closes its direct streams at once. And `{"type": "take_seat"}` ("Watch here instead" on the
page) seats this connection: a free seat, or the one its `browser` has held longest in another
tab, whose page gets an `admission` with `reason` "You moved the live video to another tab." A
seat of another browser is never moved, whatever its address.

A ticket is never read from the URL, which proxies and access logs keep. `broadcast` is the playback URL (signed for a private channel, bound to the page's
`Origin`), null without a broadcast or, on a private channel, for a
connection that sent no `Origin`. A private channel's token starts one playback: it carries
`aws:single-use-uuid` (a new UUID in every token, so IVS refuses it once it has fetched the
playlist), `aws:viewer-id` (a 32-character HMAC of the client key with the coordinator's
admission key, never the address, so one client's sessions can be revoked together), and an
`exp` 6 minutes ahead (IVS allows at most 10 with either claim; IVS checks it only when playback
starts, and the page always holds a token under 5 minutes old). A page whose player must load
again with a token it has used sends `{"type": "playback"}` and gets a fresh `admission` (at
most one every 2 s per connection; sooner is answered with an `error`); `capacity` is null when every viewer is seated (no broadcast).
`claim_gpu` and `resume_claim` from a late connection are refused unrecorded (`version: 0`).

```json
{"type": "snapshot", "version": 42, "state": { ... }}
```

Sent on connect and whenever the version moves. The `state` is the full state, never a
diff. Versions only increase while the coordinator runs; a browser keeps the highest
version it accepted and drops any snapshot older than that. A browser that reconnects
starts again from the first snapshot it receives (a restarted coordinator without a state
file starts counting again, and one that died before it stored its last versions counts
from less). Under load a socket may skip versions; it always receives the latest.

```json
{"type": "patch", "version": 43, "since": 42,
 "set": [[["potato", "round", "seq"], 9], [["tiles", 3, "gpu_stats"], {"power_w": 31.2}]]}
```

To a connection whose `seat` said `patches`, in place of every snapshot after its first: what
changed after version `since`, the last one this connection was sent. Each entry of `set` is a
path into the `state` (object keys and array indexes) and the value that replaces the one
there. Every path is already in the state the page holds. A path has at most three steps: a
change below that sends the value at the third. An object whose keys changed and an array whose
length changed are sent whole at their own path, so a patch never removes anything; when the
state's own keys changed (a mode's part appeared or went), the message is a `snapshot`. A socket
that skipped versions gets one patch over all of them. `set` can be empty: the version moved,
which a receipt may wait for, and nothing a browser is sent did. A number that changes only from
`0.0` to `-0.0` or back counts as unchanged, so the sign of zero is not carried.

A page that is sent a patch whose `since` is not the version it holds, or a path that is not in
its state, closes the socket and connects again. The coordinator and the page deploy
separately: a coordinator that predates `patches` ignores the word and sends snapshots, which
such a page takes as before. A reader that is not the page (the smokes, `fleet/tools`, the
benches) does not ask, and reads snapshots.

On staging with 14 tiles, 128 Minecraft servers and a potato ring playing, a minute of
snapshots was 1.79 MB/s for each page, and the same minute as patches 18 KB/s.

```json
{"type": "receipt", "id": "<client id>", "outcome": "committed", "version": 43}
{"type": "receipt", "id": "<client id>", "outcome": "refused", "reason": "no GPU behind fcvm:9", "version": 44}
{"type": "receipt", "id": "<client id>", "outcome": "refused", "reason": "the text check refused it: ...", "version": 45,
 "check": {"verdict": "refuse", "reason": "...", "sky": ["hello", "world"]}}
```

One per intent. `version` is the state version that first holds the intent's effect (or
its refusal in `actions`). With a state store (`--state-file` or `--state-bucket`), a
`committed` receipt is sent only once a stored state holds that version, so a coordinator
that dies, even by SIGKILL, has acknowledged nothing it would forget; without one, `committed`
means the coordinator's memory holds the change, and a restart starts from an empty state.
One write each store tick (1 s) answers every intent applied before it, so a committed receipt arrives within about a second plus
the write. A receipt the store never holds is never sent: the page sends the intent again
after it reconnects. A refusal changes nothing and is sent at once. Snapshots are not
held back: a snapshot can show a change whose receipt has not come yet, and a coordinator
that dies before storing it comes back without it. An intent id the coordinator has seen
before, from any viewer, returns that id's first receipt again (also once stored) and
changes nothing. `check` is present on `word`
intents that reached the text check: `verdict` is `allow`, `refuse` or `error`, and `sky`
the words the new one was judged together with. A refusal with `version: 0` was not
recorded (`"verify first"`: the connection has not passed Turnstile yet); the same id may
be sent again.

```json
{"type": "verified", "ok": true, "reason": null}
```

The answer to a `verify`. `ok` is false when Cloudflare refused the token and also when
siteverify could not be asked (an error status, no answer within 10 s, no connection);
`reason` says which. The page says it could not verify and offers a retry either way.

```json
{"type": "claim", "claim": {"id": "claim-3", "tile": "fcvm:5", "phase": "running",
 "frame_url": "ws://<host>:<port>/frames", "token": "<secret>",
 "clicked_at": 1761134400000, "first_frame_at": 1761134405400, "expires_at": 1761134465400,
 "gpu": "Tesla T4", "phases": {"teardown_ms": 310, "restore_ms": 4300, "gpu_ms": 3100, "total_ms": 5400},
 "camera": [{"t": 812.0, "pos": [...], "look": [...], "fov_deg": 60, "intent": "<id>"}],
 "autopilot": true, "ended": null}}
```

Sent only to the connection whose `claim_gpu` committed, whenever the claim changes:
first with `phase: "restoring"` (no frame URL yet), then `running` once the private VM
has drawn its first frame (its `frame_url`, `first_frame_at - clicked_at` the click to
first frame, `phases` the agent's timings of the restore), again whenever its camera
keyframes change (`claim_camera`, `claim_autopilot`, and the autopilot's next keyframes
about every 8 s while it flies), and a last time with `phase: "ended"` and `ended` saying why
(`expired`, or `released`: `release_gpu`, the viewer leaving, or the GPU leaving the
fleet). The frame URL and the token appear in no snapshot. A page whose connection drops
while it holds a claim, or has sent a `claim_gpu` and not heard of the claim yet, presents
the token on its new connection (`resume_claim`), under an
intent id of that connection's own and never by resending an earlier connection's resume: a
coordinator answers a repeated id with its first receipt and binds nothing. A
coordinator that restarted carried the claim over and gives it back to that connection,
which is told about it from then on as above (`restoring` until the claim's host is back
and its VM reports running). Otherwise the claim ended when the old connection closed, the
resume is refused, and the page shows the claim ended. A resume must arrive within the
30 s window and before the claim expires, and the claim then counts against the address that
took it back (one GPU per address). A `claim_gpu` resent on the new connection is answered
with its first receipt when the coordinator stored it before restarting, and the resume binds
the claim; when it had not, the resent request makes the claim for this connection with the
same token, and the resume is answered as done. `tile` is the wall tile it
borrowed, null for a standby GPU. `autopilot` is true while the camera flies the
autopilot's loop (below) and false once the viewer has paused it or taken the camera.

```json
{"type": "clock", "server_unix_ms": 1761134400123, "client_unix_ms": 1761134400100.5}
```

The answer to a `ping`, echoing the client's time so the page can take the round trip.

```json
{"type": "error", "reason": "message is not JSON: ..."}
```

A message the coordinator could not read; nothing was applied.

**Browser to server**

```json
{"type": "verify", "token": "<Turnstile token>"}
{"type": "visibility", "visible": false}
{"type": "intent", "id": "<client uuid>", "name": "nudge", "args": {"target": "coast"}}
{"type": "ping", "client_unix_ms": 1761134400100.5}
{"type": "playback"}
{"type": "take_seat"}
```

`take_seat` asks for the live video in this tab (see `admission`). `playback` asks for a fresh `admission` (a new single-use playback token, see `admission`).

`visibility` says whether the page is visible. A connection counts as an active viewer
until it reports `visible: false` (the page sends that when its tab is hidden) and again once it
reports `true`. A hidden page also gives its seat back (see `admission`), and closes its streams
after 45 s, before the seat can go to someone else. A page that shows Minecraft mode or Starts
mode says so in the same message (`"minecraft": true`, `"starts": true`; absent or false on every
other page).

**Turnstile.** With Turnstile configured (`hello.turnstile` is the site key), a connection
is not a viewer until it has sent a token that Cloudflare's siteverify accepts (the answer is
`verified`). Until then it receives snapshots and, when the fleet runs one, the broadcast
(`admission` with `verify` true), but it is not joined: it is not counted in `viewers`, is
never active, is no arrival (so it neither wakes a sleeping fleet nor holds one awake), holds
no seat and no direct token, its `visibility` is ignored, and every intent is refused
(`"verify first"`, not recorded), `wake` included. A siteverify error or timeout fails closed
the same way: the connection stays as it was and may `verify` again with a new token. Once it
passes it joins, as an arrival unless its first message carried a ticket or `returning`, and
is admitted (a seat when one is free, else late). Two things count as verified without a
token: a seat ticket this coordinator still holds (it was given to a connection that had
passed; a ticket it does not hold proves nothing), and a request carrying a Cloudflare Access
JWT that verifies for one of `--access-aud` (the owner, and the fleet's CI and smokes through
the Access-protected hostname). Seat tickets live in the coordinator's memory, so after a
coordinator restart every page checks again. While the day's GPU budget holds the fleet
asleep (`power.reason` `budget`) the page shows no check, since nothing a viewer does wakes it
then. Without Turnstile (staging behind Access, local runs, tests) every connection is
verified.

Intents:

| name | args | effect |
|------|------|--------|
| `restart_now` | `{}` | starts a race now (below); refused while the global cooldown runs (`race.cooldown_until`), and when its EC2 launches (one per EC2 tile) would pass the viewers' EC2 launch budget (below) |
| `relaunch` | `{"tile": "fcvm:3"}` (a tile id) or `{"tile": "slot-3"}` / `{"tile": "ec2-2"}` (a slot id) | bumps that slot's generation; refused for a dark tile, a draining host, a borrowed GPU, or a second relaunch from the client within 2 s; for an EC2 tile also within 90 s of that tile's last launch (anyone's relaunch, a race, or its launch at a wake) and past the viewers' EC2 launch budget (below) |
| `nudge` | `{"target": "<viewpoint>"}` | a vote in the open vote (below), among `nudges.targets`; one vote per client, the latest counts; a pick of the hold just decided (`nudges.next`) is accepted and changes nothing; refused only for a target not offered |
| `word` | `{"text": "hello", "text_style": "skywriting"}` | 1 to 28 characters (the renderer's limit) after collapsing whitespace, under the same character rule as `renders_overlay`, one per client per 5 s; checked together with every word in the sky first (below). `text_style` is how the renderer draws it (#1178): `lockup` (when absent or null), `skywriting` or `landmark`; anything else is refused before the text check |
| `light` | `{"pos": [x, y, z], "color": [r, g, b]}` | one per client per second; each client keeps its latest 3 (its oldest goes); `color` components are clamped to [0, 1], then scaled so they add up to at most 2; the scene keeps the latest 32 |
| `claim_gpu` | `{"token": "<32 to 128 letters, digits, - or _>"}` | a GPU of your own for 60 s (below). `token`, made by the page, becomes the claim's token, so the page knows it before any `claim` message and can take the claim back after a reconnect; a claim without a well-formed token is refused unrecorded. Its args are never in `actions` |
| `release_gpu` | `{"claim": "claim-3"}` (or `{}`) | ends your claim early; a `claim` that is not yours is refused |
| `resume_claim` | `{"token": "<the claim's token>"}` | takes back, on a new connection, a claim a coordinator restart carried over (below, "What a restart keeps"); refused for any other claim, or when this connection already holds one. Its args are never in `actions` |
| `claim_camera` | `{"drag": {"yaw_deg", "pitch_deg", "dive"}}` | turns and moves your claimed GPU's camera (only yours; refused without a claim), easing over 0.3 s; the keyframe it eases to gets `"intent": <id>`. Yaw within 360, pitch within 180, dive within 50. On a camera flying its autopilot it also stops the autopilot: the camera eases to rest along its path over 0.5 s while it turns by the drag |
| `claim_autopilot` | `{"on": false}` or `{"on": true}` | stops your claimed GPU's autopilot (the camera comes to rest along its path over 1 s, on a keyframe with `"intent": <id>`, and stays there) or starts it again (the camera flies from where it is to the nearest point of the loop in 2 to 8 s, that keyframe carrying the intent, and on around it). Refused without a claim; the state it already has commits and changes nothing |
| `claim_phone` | `{"phone": "phone-2"}` (or `{}`: any free phone) | borrows a phone for 120 s (`phone_claim_secs`); see "Phones mode" below |
| `release_phone` | `{"claim": "phone-claim-3"}` (or `{}`) | gives your phone back early; it is restored from its snapshot for the next viewer |
| `phone_action` | `{"action": "rotate", "claim": "phone-claim-3"}` (`claim` optional), or `{"action": "tap", "x": 0.25, "y": 0.9}` | one of the fixed take-over actions on your borrowed phone, or a tap on its screen while Robot Park is in front; see "Phones mode" |
| `phones_zoom` | `{"out": true}` or `{"out": false}` | zooms every viewer's phones out (each phone shows its app's bars) or back in; one change every 2 s per client; see "Phones mode" |
| `wake` | `{}` | an arrival (`fleet.power`): wakes a sleeping fleet and starts `--sleep-without-new-viewer` again; the page's Wake button sends it. Refused when the fleet does not sleep, and while the day's spend ceiling holds it asleep (`fleet.spend`) |

There is no intent to move the wall's camera, set its time of day, relaunch every tile
on a viewer's schedule, or change the race cadence: the director and the owner's
configuration own those. Two names differ from what the page (#1143) assumed:

- The race button's intent is `restart_now`, the owner's name for it in the second
  design review, not `relaunch_all`. The race it starts is still reported as the
  snapshot's `relaunch_all`.
- There is no `time_of_day` intent. The directed camera's day cycle sets the time of day
  (below), so a viewer's setting would be undone within a flight.
- There is no weather intent either. The director sets the scene's `weather` keys per
  stop (`weather_of_step` in `fleet/core/src/director.rs`): cover from a six-stop cycle,
  towering cumulus every fifth stop in daylight, crepuscular rays when the sun is low, and
  a snow line between 0.7 and 2.3 km over 36 stops. The current stop's weather holds from
  its arrival; once the next stop is decided its weather is published at its arrival, and
  the renderer eases into it over the flight. The time of day is published the same way
  (`time_of_day_keys`), with the night's passage as two keys inside its flight.

**Clients and limits.** Every limit counts per client address, not per connection: the
`CF-Connecting-IP` header when the coordinator runs with `--trust-cf-connecting-ip`
(only behind Cloudflare, which sets it), else the peer address. With
`--access-viewer-address`, a request that Cloudflare Access admitted with a service token
(its `Cf-Access-Jwt-Assertion` names a `common_name` and no `email`) is counted by its
`x-fleet-viewer-ip` header instead: the staging page's Worker forwards every viewer's `/live`
with one service token, and its subrequests all arrive with the Worker's own
`CF-Connecting-IP`. With `--access-team-domain` and `--access-aud` the coordinator verifies
that JWT itself (signature, issuer, a `/live` audience, expiry) and honours the header only
for a service token that verifies. Without them it reads the JWT unverified, so the switch
belongs only behind a tunnel connector that requires Access (`access.required`), which does.
An IPv6 address counts as its /64: every address of `2001:db8:1:2::/64` is one client, since one
subscriber or instance is usually given a whole /64. An IPv4 address counts on its own, and an
IPv4-mapped IPv6 address as its IPv4 address. Turnstile's siteverify still gets the full
address. Reconnecting does not reset a limit.

**Races.** A race relaunches every tile at once and times both halves by the
coordinator's clock. The owner sets the cadence (`--race-every <secs>`); `race.next_race_at`
says when the next one starts. Any race starts a global cooldown (`--restart-cooldown`,
default 60 s) during which `restart_now` is refused for everyone; `restart_now` then
starts one at once and the schedule restarts from it. Tiles on a draining host and GPUs
lent to a visitor sit the race out.

**EC2 launches.** Every relaunch of an EC2 tile launches an instance, so viewers' relaunches
of EC2 tiles are bounded. An EC2 tile is not relaunched by a viewer within 90 s of its last
launch (a relaunch, a race, or its launch at a wake, also one that has not reported running
yet): a launch takes 81 to 84 s to its first frame (`--ec2-pool` below), and a relaunch while
it comes up throws away an instance that is billed its 60 s minimum and drew nothing.
The receipt says `ec2-1 launched 1 s ago; it can be relaunched in 89 s`. Across the
fleet, viewers may cause 40 EC2 launches in any 10 minutes, a `relaunch` of an EC2 tile counting
one and a `restart_now` race one per EC2 tile (five races of 8 EC2 tiles, or 40 relaunches).
Past it both are refused with `viewers have used this fleet's EC2 launches for now (40 in 10
minutes); try again in <n> s`. At the g4dn.xlarge on-demand price ($0.526 an hour, us-east-1)
a launch that serves nothing costs at least $0.0088, so the budget bounds that waste to about
$2.10 an hour. The owner's scheduled races (`--race-every`) are not counted. A whole race
must fit the budget, so `--ec2-tiles` above 40 is refused when the coordinator starts.

**Lambda tiles.** The state's `lambda_max` tiles of the AWS half (at most all of them) are
Lambda tiles, each a T4 in a Lambda Managed Instances execution environment, and the rest of
the half's `--ec2-tiles` places stay EC2 tiles: 8 with 4 Lambda tiles are 4 EC2 and 4 Lambda
tiles. `lambda_max` is the coordinator's `--lambda-tiles` with `--lambda aws` (0 otherwise:
every AWS tile an EC2 tile). The half keeps its places, so a race costs one
launch per AWS tile whichever its backing and the budget above is unchanged; a Lambda tile's
relaunch counts one and waits 90 s after its last launch, as an EC2 tile's does
(`lam-1 launched 13 s ago; it can be relaunched in 77 s`). A race times the EC2 tiles and the
Lambda tiles apart, so the scoreboard has a row for each. A Lambda tile's relaunch is a new
published version of its function, so a race times a new environment, and its time ends,
like every tile's, when the coordinator sees the new generation's first frame.

**The directed camera.** The coordinator flies the wall's camera along a program generated
from `--camera-seed`, and the camera never stands still. At each stop (a named viewpoint:
the main peak and the clock in the sky framed across the fcvm/EC2 seam at image centre,
valleys and ridgelines, the lakes, the plains, above and up through the cloud layer, high
above the horizon's curve) it makes a slow move for the stop's stay of 9 to 12 s (an orbit,
a push-in, a crane, a pan or a tracking drift), then flies to the next stop in one of four
styles: a banking glide, an arc over the cloud deck, a dive through the cloud layer into a
stop below it, or a skim low over the ground. A leg over 45 km low down always goes over
the deck. Each leg starts with the velocity the previous one ended with and keeps 250 m
above the ground and water; keyframes are one second apart and no two in a row are equal,
so the renderer's spline ("Camera interpolation and holds" below) never holds. The time of
day follows a cycle of 18 stops (late afternoon, golden hour, sunset, dusk, dawn, then the
day, about every 8 minutes): each stop has its own, and the time moves on to the next
stop's only while the camera flies, a step per coordinator tick. No stop is at night; the
night passes in the middle of the one flight from the last dusk stop to the first dawn
stop. The offered stops are never among the last six visited; they are the stops visited
longest ago, shuffled a little by a draw from the seed, the step and the stop being left,
with any stop that would repeat a run of four stops among the last 48 put last. With no
votes the next stop is the first offered. The same seed gives the same program, and it does
not repeat in a short loop.

Viewers pick the stops by vote, and the vote is always open: it is for the first stop not
yet decided. Two seconds before a stop's stay ends the open vote closes and decides the
next stop: the offered viewpoint with the most `nudge` votes, of tied ones the one picked
first (a client that picks the same viewpoint again keeps its first time), and with no
votes the default (the first offered). The winning nudge's id is stamped on that stop's
keyframes (`camera[].intent`). The decision is when the camera commits: the flight and the
next stop's keyframes are appended then and are never changed afterwards (the path is only
trimmed from the front, keeping 4 s before the current stop), so every renderer has the
flight before it starts and no renderer sees the path move under it. In the same step the
vote for the stop after it opens, so a pick made while the camera finishes a stop or flies
counts for the stop after the one it is heading to; votes are not cleared when the camera
arrives. A viewer's pick therefore always counts, and the camera reaches it at the target's
`arrive_at` when it wins. Ties going to the earlier pick mean one viewer cannot overturn
another's pick within its vote; two viewers who agree outvote one.

**Viewer text** (`word`). Before the event is applied the coordinator asks Claude Haiku on
Amazon Bedrock whether the text may be shown publicly, read together with every word now
in the sky (so words cannot combine into something unacceptable). The model id and region
come from the coordinator's configuration (`--text-check-model`, `--text-check-region`).
Only an explicit allow commits the word; a refusal, an error, a timeout (5 s) or a
coordinator started without a text check (`--text-check none`) refuses it. An error's
reason, in the receipt, its `check` and `actions`, is one of two fixed sentences, "words are
turned off right now" (`--text-check none`) or "couldn't check that word, try again"
(anything else); what went wrong is in the coordinator's log. Across every viewer the
coordinator sends at most 10 checks at once and one a second after that (a token bucket:
about 400 input and 64 output tokens a check bound a flood's cost to about $2.60 an hour at
Claude Haiku 4.5's list price); a word past it is refused with the error "too many words are
being checked right now, try again in a few seconds", which does not mark the coordinator
degraded. An allow or refuse verdict is kept for 10 minutes (at most 1024) by the sky and the
text, so the same text against the same sky is answered from it without a check. A word checked
against a sky that changed meanwhile is refused (send it again). A check that cannot run
marks the coordinator degraded (`failures`) until one runs again. The scene keeps the
latest 16 words. A refused word's text appears nowhere: not in the scene, not in
`actions`.

**System words.** When no viewer's word has been in the sky for a while, the coordinator
writes a short line of GPU history into the scene itself (`--history-idle`, default 60 s;
0 turns it off). The lines are in `fleet/core/data/gpu_history.txt` (about 40, each at most
28 characters, each checked against a published source). The schedule is part of the
state, not of the coordinator's clock: a `Tick` places the next line once a viewer is on
an awake wall and `--history-idle` seconds have passed since the last word left the sky
(a lockup or landmark word holds for 90 s, skywriting for about 45 s), or since the
viewer arrived at an empty wall. The lines come in a seeded shuffle (`--camera-seed`) that
shows every line before any repeats, and the styles rotate lockup, skywriting, landmark.
A system word goes into `scene.words` like a viewer's, with `"system": true`
(absent when false; the renderer ignores it). It skips the text check, creates no receipt
and no `actions` entry, and is not part of the sky a viewer's word is checked against. A
viewer's word is newer, so the renderer draws it instead at once, and the next system word
waits for that word's hold and the gap. At most one system word is in the scene, and it
is not counted among the latest 16 words nor does it push one out.

**Your own GPU** (`claim_gpu`). The claim takes a standby GPU when there is one. Normally
every GPU draws the wall, so the claim borrows one: the last tile in slot order that is
running its current generation (not relaunching, not still racing). The tile keeps its
place in the layout, its `phase` becomes `borrowed` and its frame URL is withheld; its
host's aggregator draws it black. The agent tears the tile's VM down and restores a
private VM on that GPU drawing the whole image with the session's own camera, which only
its viewer can move (`claim_camera`, `claim_autopilot`). The camera waits at the start of
the autopilot's loop and flies it from 0.5 s after the first frame: a 56 s loop
(`fleet/core/src/autopilot.rs`) low over the lake west of the main peak, up the ridge
face, along the peak's flank, up through the cloud layer to 7 km, over the top, down
through the clouds, low over the water and hills to the south, and back onto the lake. Its
keyframes come a second apart and reach at least 8 s ahead (16 s after each batch). It
flies until the viewer pauses it or drags, scrolls or presses a camera key, and does not
start again on its own. The coordinator times the click to that VM's first frame and
sends the viewer, alone, `claim` messages. After 60 s (`claim_secs`), on `release_gpu`, or
when the viewer disconnects, the private VM is destroyed and the tile's VM restores back
into the wall, timed like any relaunch (`last_relaunch.by` is `return:<session>`). Refused:
a second claim from a client that holds one, a claim within 120 s of the client's last one
ending, a claim when `--max-borrowed` tiles are already lent (default 2 or a tenth of the
tiles rounded up, whichever is smaller), and a claim when no tile can be lent.

**Snapshot state**

```json
{
  "layout": {"generation": 14, "from_frame": 25845, "from_t": 861.5,
             "fcvm": {"x": 0, "y": 0, "w": 0.8928571428571429, "h": 1}, "ec2": {"x": 0.8928571428571429, "y": 0, "w": 0.10714285714285714, "h": 1}},
  "budget": 707107, "budget_from_t": 863.2,
  "tiles": [
    {
      "id": "fcvm:1", "half": "fcvm", "rect": {"x": 0, "y": 0, "w": 0.0893, "h": 0.1},
      "previous_rect": {"x": 0, "y": 0, "w": 0.0909, "h": 0.1},
      "phase": "running",
      "slot": "slot-1",
      "frame_url": "wss://slot-1-k3x7q2ab.<zone>/frames",
      "frame_url_v4": "wss://slot-1-k3x7q2ab-v4.<zone>/frames",
      "gpu": {"sbdf": "0000:01:00.0", "name": "Tesla T4"},
      "host": "<host name>",
      "place": "EC2 in us-east-1",
      "vm": "fleet-slot-1",
      "generation": 3,
      "fps": 30.0,
      "gpu_stats": { ... },   // the renderer's /health gpu object plus "at", the coordinator's receipt time (Unix ms)
      "vm_stats": {"cpu_pct": 12.5, "vcpus": 6, "at": 1761134401000},  // phones only; "at" is the coordinator's receipt time (its clock), vcpus the VMM's vCPU thread count; absent when the agent has no reading
      "error": null,
      "failure": null,
      "last_relaunch": {"clicked_at": 1761134400000, "by": "viewer:v-4", "first_frame_at": 1761134405200,
                        "phases": {"teardown_ms": 310, "restore_ms": 4300, "gpu_ms": 3100, "container_ms": 600, "first_frame_ms": 250, "total_ms": 5200}},
      "borrowed": null
    },
    {"id": "fcvm:2", "phase": "borrowed", "frame_url": null,
     "borrowed": {"session": "claim-3", "viewer": "v-9", "since": 1761134400000, "until": 1761134460000}, ...},
    {"id": "fcvm:3", "phase": "failed", "error": "...",
     "failure": {"kind": "relaunch_failed", "message": "fcvm exited ...", "retry_at": 1761134402000}, ...},
    {"id": "fcvm:8", "phase": "waiting_capacity", "slot": null, "frame_url": null, "host": null, ...},
    {"id": "ec2:1", "half": "ec2", "rect": {"x": 0.5, "y": 0, "w": 0.25, "h": 0.5}, "phase": "waiting_capacity", "slot": "ec2-1", "frame_url": null, ...}
  ],
  "aggregates": [
    {"id": "agg:<host>", "half": "fcvm", "host": "<host>", "rect": {"x": 0, "y": 0, "w": 0.5, "h": 1},
     "frame_url": "ws://<host>:<port>/frames", "tiles": ["fcvm:1", "fcvm:2", ...]},
    {"id": "agg:ec2", "half": "ec2", "host": null, "rect": {"x": 0.5, "y": 0, "w": 0.5, "h": 1},
     "frame_url": "wss://...", "tiles": ["ec2:1", ...]}
  ],
  "fleet": {"hosts": [{"name", "arch", "gpus": [{"sbdf", "name"}], "draining"}], "gpus": 8, "fcvm_gpus": 8,
            "ec2_instances": 0, "n": 8, "max_tiles": 100, "standby": ["slot-9"], "standby_ready": 1,
            "power": {"state": "waking", "idle_since": null, "asleep_since": null, "woke_at": 1761134400000,
                      "last_arrival_at": 1761134400000, "sleep_without_arrival_at": 1761138000000,
                      "hosts": [{"host": "i-0123456789abcdef0",
                                 "phases": [{"phase": "instance_pending", "at": 1761134401000},
                                            {"phase": "booted", "at": 1761134446000},
                                            {"phase": "store_ready", "at": 1761134470000},
                                            {"phase": "agent_connected", "at": 1761134492000}]}],
                      "last_wake": {"started_at": ..., "awake_at": ..., "gpus": 16, "ms": 98000},
                      "wakes": [...]}},
  "scene": {"epoch_unix_ms": ..., "camera": [...], "time_of_day": 0.3, "words": [{"text", "t", "text_style", "system"}], "lights": [{"pos", "color", "t"}]},
  "image_aspect": 1.7777777777777777,
  "next_race_at": 1761134700000,
  "cooldown_until": 1761134460000,
  "relaunch_all": {"race": 12, "started_at": 1761134400000, "by": "schedule",
                   "fcvm_done_at": 1761134407530, "ec2_done_at": null, "fcvm_pending": 0, "ec2_pending": 3,
                   "fcvm_gpus": 7, "ec2_gpus": 8, "fcvm_ms": 7530, "ec2_ms": null,
                   "ec2_capacity_wait_ms": 0, "ec2_waiting_since": 1761134402000},
  "scoreboard": {
    "fcvm": {"median_ms": 7410, "last_ms": 7530, "races": 11, "measured_on": 7, "last_capacity_wait_ms": 0, "last_race": 12},
    "ec2": null
  },
  "races": [{"id": 12, "started_at": 1761134400000, "by": "schedule",
             "fcvm": {"tiles": {"slot-1": {"tile": "fcvm:1", "generation": 4, "first_frame_at": 1761134407400,
                                            "phases": { ... }, "capacity_wait_ms": 0, "waiting_since": null}},
                      "dropped": 0, "done_at": 1761134407530, "time_ms": 7530, "last": "slot-6",
                      "capacity_wait_ms": 0, "sitting_out": ["fcvm:2"]},
             "ec2": { ... }}],
  "nudges": {"targets": [{"id": "coast", "label": "From the coast", "votes": 2, "arrive_at": 1761134422000},
                         {"id": "horizon", "label": "High above: the curve of the horizon", "votes": 0, "arrive_at": 1761134431000},
                         {"id": "dawn-valley", "label": "Dawn in the valley", "votes": 1, "arrive_at": 1761134420000}],
             "holding": "peak-seam", "holding_label": "The peak across the seam", "next_hold_at": 1761134407000, "next": null, "next_label": null,
             "arrive_next_at": null, "leading": "coast", "opened_at": 1761134383000,
             "closes_at": 1761134405000},
  "borrow": {"cap": 1, "lent": 1, "next_return_at": 1761134460000},
  "failures": [
    {"kind": "host_reclaimed", "host": "<host>", "since": 1761134400000, "retiling": true},
    {"kind": "coordinator_degraded", "component": "text_check", "reason": "...", "since": 1761134400000},
    {"kind": "gpu_quarantined", "host": "<host>", "sbdf": "0000:05:00.0", "error": "...", "since": 1761134400000},
    {"kind": "host_replacing", "host": "<host>", "sbdf": "0000:05:00.0", "since": 1761134400000, "step": "waiting"}
  ],
  "counters": {"restores": 1834, "restores_last_hour": 96, "scrubs": 212, "scrub_failures": 1},
  "claims": [{"session": "claim-3", "viewer": "v-9", "slot": "slot-2", "gpu": {...}, "host": "<host>",
              "claimed_at": 1761134400000, "expires_at": 1761134460000, "first_frame_at": 1761134405400,
              "click_to_first_frame_ms": 5400, "borrowed": "fcvm:2"}],
  "viewers": {"count": 3, "active": 2},
  "actions": [{"at", "viewer", "id", "name", "args", "summary", "outcome"}]
}
```

- `tiles` lists one tile per configured place, the fcvm side then the EC2 side: `fleet.n`
  fcvm tiles and `fleet.ec2_n` EC2 tiles. The fcvm side has `--fcvm-tiles` places less the
  GPUs connected hosts run phones on (`phones` in their hello) and less the wall GPUs of
  connected hosts that are quarantined (no GPU can fill either's place, so a place kept for
  one would stay dark for as long as its host runs), or one per live fcvm GPU (GPUs on hosts that are not draining, at most `max_tiles`) when there
  are more of those; the EC2 side has `--ec2-tiles` places (at most `max_tiles`), one per
  EC2 tile, with an instance or not. Asleep, both sides have none. Each side is as wide as
  its share of the places (`layout.fcvm`, `layout.ec2`: 8 and 8 give each side half the
  width, fcvm 100 and EC2 12 give the fcvm side 100/112), so the halves do not change when
  GPUs go dark: a race, an EC2 tile waiting for capacity, a host not yet connected or
  reclaimed. A side with no places has no rectangle (null) and the other takes the whole
  width; with none on either side there are no tiles. A place with no live renderer is a
  dark tile: an fcvm place with no GPU has `phase` `waiting_capacity` and a null `slot`,
  `host` and `frame_url`; an EC2 tile without an instance keeps its `slot` and reports its
  own phase (`fleet.ec2_waiting` counts those, and the race's `relaunch_all` shows a
  capacity wait), and so does a Lambda tile without an execution environment
  (`fleet.lambda_waiting`). With Lambda tiles (`fleet.lambda_n`, present only then) the EC2
  side is the AWS half: `fleet.ec2_n` EC2 tiles and then `fleet.lambda_n` Lambda tiles in
  its one grid, tiles `lambda:<k>` with `half` `lambda` and slots `lam-<n>`;
  `fleet.lambda_environments` counts the Lambda tiles holding an environment, and the
  half's aggregator (`agg:ec2`) lists both kinds. The fcvm side is cut into full-width bands, one per GPU host (hosts in
  the order of their lowest slot number) and, below them, one for the places with no GPU,
  each as tall as its share of the side's tiles and cut into its own grid, row-major, so a
  host's tiles cover one rectangle, which its aggregator encodes whole; the EC2 side is
  one grid.
  Tile ids `fcvm:<k>` and `ec2:<k>` (1-based) name places; `slot` names the GPU behind the
  place. A GPU keeps its slot (and its addresses) when the fleet re-tiles: only its
  rectangle changes. Slot ids are `slot-<n>` (fcvm, reused lowest first) and `ec2-<n>`. A
  borrowed GPU keeps its tile's place.
- `layout` is the current layout generation. Every change of the tiling (a GPU joining or
  leaving either side) makes a new `generation` that takes effect at frame `from_frame`
  (frames fall on scene time k/30; `from_t` is that time), 45 frames (1.5 s) after the
  change, so it reaches every renderer first. Each renderer draws its old rectangle up to
  that frame and its new one from it. A tile the change moved carries `previous_rect`
  (null for a tile that did not move; the whole image for a GPU that warmed before joining). The page reads `layout.generation`,
  `layout.from_t` (or `from_frame`), `layout.fcvm`, `layout.ec2`, and each tile's `rect`
  and `previous_rect`: it keeps the old tiles on screen until every tile of the new
  generation has delivered its first frame at or after `from_t`, then swaps them all at
  once.
- `budget` is the grid's render budget in pixel-samples per frame per tile and
  `budget_from_t` the scene time it took effect at (both null until every placed tile with a
  renderer has reported a fit; a dark place and an EC2 tile without an instance have none); see "Grid budget" below. The page may show it; it needs nothing from
  it.
- `phase`: `waiting_capacity` (dark: no fcvm GPU in the place, or EC2 refused capacity),
  `borrowed` (lent to a visitor, drawn black), `pending` (assigned, nothing reported yet),
  `relaunching` (a newer generation is wanted than the agent has reported), or what the
  agent reported: `stopping`, `restoring`, `starting`, `running`, `failed`.
- `frame_url` is the renderer's frame WebSocket as the browser should open it (append
  `?h=<height>`), over IPv6; `frame_url_v4` the same renderer over IPv4. Both are null while
  borrowed. With `--dns-subzone` both are the launch's own names (see "Running it"),
  published with the launch's address, and a relaunch gives new ones; without it
  `frame_url` is what the agent reported and `frame_url_v4` is null.
  A viewer uses one family for every tile of both halves. After a relaunch the tile
  reconnects when `phase` is `running` again and its URLs are set.
- `last_relaunch.first_frame_at - clicked_at` is the tile's relaunch time; `phases` are
  the agent's timings for that relaunch (see Agent).
- `next_race_at` is when the owner's cadence races next (null without one);
  `cooldown_until` is when `restart_now` is accepted again (null before any race).
- `relaunch_all` is the latest race (null before the first): who started it (`schedule`
  or `viewer:<id>`), each half's tiles timed (`*_gpus`), still to reach their first frame
  (`*_pending`), when the half finished and its time (`*_ms`, click to the last tile's
  first frame as the coordinator saw it, less EC2 capacity waits). A half with no GPUs
  (`*_gpus` 0) has nothing to restart: its `*_done_at` is `started_at` and its `*_ms` null,
  so the race is over once the other half is. `ec2_capacity_wait_ms`
  is the capacity waits finished so far; `ec2_waiting_since` is when the half's current
  wait began (null when none runs), so a page can draw the wait as it grows. A race with
  Lambda tiles also has the same fields for them, `lambda_done_at`, `lambda_pending`,
  `lambda_gpus`, `lambda_ms`, `lambda_capacity_wait_ms` (waits Lambda named as capacity) and
  `lambda_waiting_since`; a race without them has none of these fields.
- `scoreboard` holds only measured numbers; a half is null until one of its races has
  finished. `last_ms` is the latest finished race's time, `median_ms` the median of the
  last 20 finished, `races` how many that median is over, `measured_on` the tiles the last
  race timed, `last_capacity_wait_ms` its EC2 wait (left out of `last_ms`), `last_race`
  its id. A race with no tiles in a half does not count for it. With Lambda tiles the
  scoreboard has a third row, `lambda`, timed apart from `ec2` though both are on the AWS
  half; without them `lambda` is absent.
- `races` keeps the last 10 races with every tile's phases; tiles whose host was
  reclaimed mid-race are `dropped`, borrowed ones `sitting_out`.
- `nudges` is the directed camera: `targets` are the viewpoints the open vote is among,
  the ones `nudge` may name now (`id`), each with a label, its votes and `arrive_at`, when
  the camera gets there if it wins; `holding` (and `holding_label`) is the stop the camera
  is at now, moving slowly through it (null while flying), and `next_hold_at` when the
  camera leaves it; `next` (and `next_label`) is the next stop once decided,
  `arrive_next_at` when the camera gets there. While `next` is null the open vote decides
  it; otherwise it decides the stop after `next`. `leading` is the target that
  wins if the vote closed now (the default when nobody voted); `opened_at` and
  `closes_at` bound the open vote.
- `fleet.agents` is the coordinator's record of every host whose agent said hello since
  `since` (Unix ms): when this coordinator process started or resumed. Each entry is `name`
  (the agent's host name, the EC2 instance id on fleet hosts), `first_at` and `last_at` (its
  first and latest hello). A host whose agent has gone stays in it. The record keeps the 256
  most recently registered hosts, and dropping one moves `since` past its latest hello. A resume starts it again, because a restart may lose
  registrations it had not stored. The image release gate reads it (`fleet/ami/release_gate.py`,
  through `fleet/coord/stage-smoke.py --agents`): a release host absent from it never
  registered since `since`.
- `fleet.starts_class` is always present: `true` when this coordinator was started with a Starts host
  class (`--starts-template`), `false` when it was not and no Starts host can launch. It is the running
  flags' answer, never the stored state's: a restart with other flags reports the new ones. The Starts
  host smoke (`fleet/coord/stage-smoke.py --starts-host`) skips, saying so, only on `false`; a missing,
  null or other value, or an unreadable state, fails it.
- `fleet.starts_shortage` is there only while EC2 has no Starts host to give: `codes`, EC2's error codes
  from its last answer, and `since` (Unix ms), when the first such answer in a row was reported. Every
  code is one of `SHORTAGE_CODES` (`src/fleet/coord/hosts.rs`: no capacity, or a Spot price above the
  limit). A quota, a type the zones do not offer, a permission or a failed request is never a shortage,
  alone or beside one, and neither is a refusal after a host whose agent never said hello. It goes when a
  host is launched or none is wanted, and with a restart. The GPU hosts serve the mode meanwhile. The
  prod smoke then checks their board and says that the Starts host was not checked.
- `fleet.starts_boot` is there only while the Starts host is on its way or up: `since` (Unix ms) when
  the launcher or the agent first said so, and `step`, the furthest one reached: `instance_pending`
  (asked of EC2), `booted` (EC2 says it runs) or `agent_connected` (its agent said hello). It goes when
  the host reports its stream, when no host is wanted, when EC2 lists none pending or running, and
  when its agent is gone.
- `fleet.starts_machine_rate` is the starts a second the last Starts host said it is set to, kept after
  it goes. Absent until one has said.
- `fleet.power` is whether the GPU capacity is up, when the coordinator launches the GPU
  hosts (`--host-template`), pages mode's host (`--renders-template`) or the Starts host
  (`--starts-template`), or with
  `--sleep-when-idle` on hosts it does not launch (a
  fixed host, a test box); without either it stays `awake`. After
  `--idle-scale-down` seconds (default 600) with no active viewer (`viewers.active`), or
  after `--sleep-without-new-viewer` seconds (default 3600, 0 never; also
  `FLEET_SLEEP_WITHOUT_NEW_VIEWER`) with no arrival, even
  while viewers stay connected and visible, and never while a claim (a wall GPU or a phone)
  is active or a race is running, the fleet goes `asleep` (`asleep_since`). A claim or race
  that outlasts either limit holds the fleet awake until it ends, and it sleeps then. An
  arrival is a new viewer connection (one whose first message carries no seat ticket and
  not `returning`, see `admission`; with Turnstile on, at the moment it is verified) or a
  connected page's `wake` intent. A page that
  reconnects after a network blip or reloads in the same tab sends its ticket and is not an
  arrival; neither is a page turning visible again. A reconnect after the ticket's 60 s
  grace still carries the ticket, so it is not an arrival either. A tab whose storage is
  blocked or that was late (no ticket) reconnects as `returning`, but after a reload it
  cannot be told from a new viewer and counts as one. `last_arrival_at` is the last arrival
  and `sleep_without_arrival_at` when the limit runs out (null without power management or
  with the limit off). A coordinator that starts with no arrival on record counts from its
  start, and a restart keeps the stored one, since the pages that reconnect to it are not
  arrivals. Asleep: every GPU host is terminated, nothing is placed (every fcvm
  GPU still connected goes to standby, so its VM stops; the EC2 half's instances are
  terminated), no race is scheduled (`next_race_at` null) and
  `restart_now`, `claim_gpu` and `claim_phone` are refused. Hosts that leave then are not reclaimed. When an active viewer
  is there and at least `--min-wake-remaining` seconds (default 600; also
  `FLEET_MIN_WAKE_REMAINING`) of the limit remain
  (a new viewer arrived or a page sent `wake`, each of which has the whole limit ahead, or
  a hidden page turned visible again, or a page reconnected, that long before the limit
  runs out) it is `waking`
  from `woke_at`, the moment the wake began: the host regions together get `--awake-hosts`
  hosts again (default 1) and the EC2 half launches its `--ec2-tiles` tiles. A wake for a page
  shown again or reconnecting is not an arrival and moves no limit, so with less than the
  minimum left the fleet stays asleep: the wake would launch hosts that the limit
  terminates minutes later. Nor do connected pages wake a fleet whose limit has run out.
  In both cases the page shows the sleep card with a Wake
  button, which sends `wake`. A limit shorter than the minimum leaves only arrivals to wake
  the fleet. `hosts` lists each GPU host by EC2 instance id with the phases it has reached, in
  order: `instance_pending` and `booted` from EC2 (pending, then running),
  `store_ready` when the host marked its store mounted (the agent's hello reports it; the
  phase is absent when the host does not mark it), `agent_connected` when its agent says
  hello (the agent names itself by its instance id), `tiles_rendering` when all its placed
  slots run. Once every placed tile of both halves runs it is `awake`; `last_wake` gives
  the wake's start, when it was complete (`awake_at`), the tiles rendering then (`gpus`,
  both halves; an EC2 place without an instance is not one) and the time between (`ms`);
  `wakes` keeps the last 20. A coordinator that launches pages mode's or the Starts host
  and has nothing that renders the wall (no `--host-template`, EC2 or Lambda tile,
  `--agent-cmd` or `--fixed-host`) is `awake` at the event after `woke_at`, with no
  `last_wake` entry and no race scheduled. The EC2 half can make the image complete before a GPU host's agent has said hello (a host's slots are placed
  only then), so the hosts' phases keep being recorded after the fleet is `awake`, until
  every host of the wake has `tiles_rendering`. The coordinator logs each step at info
  (`wake: started`, `wake: host phase`, `wake: host boot` with the hello's boot times,
  `wake: tile running` with each tile's timings, `wake: fleet awake`), each with
  `since_wake_ms`, and each EC2 tile's readiness (`tile ready`: since its launch was
  accepted, when the instance was first seen running, when its renderer first answered
  `/health`, and when it was ready). A starting tile is described every 3 s and, once it
  runs with an address, its renderer's `/health` is asked every 250 ms in between.
  `reason` is absent, except `budget` while the daily spend ceiling holds the fleet asleep
  (`fleet.spend`), and `warm` while a `--warm-hours` window holds it awake with or without
  viewers: then it wakes at once, the two limits above do not sleep it, and
  `sleep_without_arrival_at` applies only after the window ends.
- `fleet.spend` is present with `--daily-spend-usd`: today's spend against the ceiling, per
  UTC day. The coordinator's meter prices every host (GPU, pages mode's and Starts) and EC2 tile the fleet runs
  every 30 s (spot at the current spot price of its type in its zone, on demand at its
  on-demand rate) and the state integrates that burn rate: `usd_today` is what the day
  cost through `at` (Unix ms of the last meter report, null before the first),
  `usd_per_hour` the current burn of `instances` instances, `ceiling_usd` the ceiling,
  `by_backing` (present when the meter splits its rate) each backing's part, `hosts` (the
  hosts of every class), `ec2` and `lambda`, with its own `usd_today` and `usd_per_hour` (the total alone trips the
  ceiling). The meter splits it with `--lambda aws`. The Lambda tiles' instances are not
  visible to the fleet's role, so each Lambda tile is charged two g4dn.xlarge instances at
  the on-demand rate plus the Managed Instances management fee ($0.051285 an hour for a
  g4dn.xlarge, the AWS Price List usage type
  `Lambda-Managed-Instances-g4dn.xlarge-Management-Hours`) while it is assigned and for
  120 s after (its function's delete took 37 to 66 s); Lambda keeps the instance the
  previous version ran on beside the current one. An inventory the meter cannot list
  charges the launch cap and reports no split,
  `day_start` and `resets_at` the day's 00:00 UTC and the next. The ledger is part of the
  stored state: a restart keeps the day's spend and charges the time it was down at the
  last burn it knew. When `usd_today` plus 15 minutes at the current burn reaches the
  ceiling, `reason` is `budget` (null before), and the fleet goes `asleep` at once, with
  `fleet.power.reason` `budget`: every claim (a wall GPU, a phone, a sandbox, a server) ends,
  a GPU claim a restart carried over and no page has taken back yet included,
  a running race ends with the tiles that had reached their first frame, and every host is
  terminated. Until 00:00 UTC `wake`, `restart_now`, every claim and `resume_claim` are refused with
  `today's GPU budget is spent; the fleet rests until 00:00 UTC`, and arrivals and active
  viewers do not wake it. The meter charges every instance whatever keeps it running, and
  the trip overrides every reason to be awake, a schedule that keeps hosts up included. At 00:00 UTC the next day starts from 0 and the fleet wakes by the
  rules above. The page shows "Resting until 00:00 UTC" and "Today's GPU budget is spent."
  with no Wake button.
- `counters` are totals since the fleet first started, kept in the state file across
  coordinator restarts: `restores` counts fcvm GPU VMs that reached their first frame
  (the wall's, races', claims' and returns'), `restores_last_hour` those in the current
  minute and the 59 before it, `scrubs` and `scrub_failures` the GPU scrubs agents
  reported.
- `fleet.standby` is the standby pool: GPUs beyond `max_tiles` (every other GPU draws the
  wall), on hosts that are not draining and not quarantined. They run no VM; their agent
  keeps them reset, scrubbed and bound, and `standby_ready` counts those that reported
  ready. A claim takes a standby GPU before it borrows a wall tile, and a standby GPU takes
  the place of a quarantined or reclaimed one when the fleet re-tiles.
- `fleet.warming` lists GPUs whose VM is starting before they join the wall. A GPU joins a
  wall that already has tiles only once its VM renders: a new host, a standby GPU taking a
  place, a GPU released from quarantine. Until then it warms off the wall (assignment
  `warm`), the wall keeps its tiling, and the tile a returning GPU will displace keeps its
  place; once it reports `running` at its generation the fleet re-tiles with it, so no
  re-tile waits on a VM that is still starting. With no tile on the wall (a cold start, a
  wake) every GPU joins at once.
- A GPU whose reset, scrub or attach fails is quarantined by its agent (Agent: `quarantine`):
  it leaves the tiling, the fcvm side's places (the side shrinks to the GPUs that serve) and
  the agent's assignment, `failures` lists it as `gpu_quarantined`
  while its host is connected,
  and it stays out (also when its agent reconnects or the coordinator restarts with its state
  file) until an operator releases it with `POST /quarantine/release`.
- A GPU that left the PCIe link (`gone` in the agent's `quarantine`) does not come back, so a
  coordinator that launches the GPU hosts replaces its host, when that is one its launcher keeps
  (not one started by hand, for example). `failures` lists the host as
  `host_replacing` while it is connected, with its `step`:
  - `waiting`: its other tiles stay on the wall until its replacement (the host kept that was
    not there when the replacing began; another host's faults do not count) serves what it
    still does. That is a running GPU for each of its tiles on the wall, a running phone,
    sandbox and Minecraft server for each it has that did not fail, and, when it is the potato
    host, another host whose players' snapshot is ready. With the wall full the replacement's
    GPUs warm off the wall (`fleet.warming`) rather than stand by.
  - `draining`: the replacement serves. The host drains as a reclaimed one does
    (`fleet.hosts[].draining`), without a `host_reclaimed`, and is terminated once nothing on
    it is lent.
  - `late`: the replacement did not serve all of it within 15 minutes of its hello
    (`REPLACEMENT_WAIT_MS`) but has more working GPUs, so the host drains. The wait does not run
    out in the first minute after the host's agent disconnects, since an agent that restarts
    reports its GPUs again within it.
  - `kept`: it did not, and has no more working GPUs. The host stays and is not replaced again
    in this wake; the replacement drains, listed as `host_replacing` too with `step`
    `surplus`.

  When the launcher had enough hosts without launching one, all the others together are the
  replacement, and none of them drains as the surplus. Hosts are replaced one at a time, the
  next once the one that drained has gone, and at most two per wake. A wake that begins before
  the last one's hosts have disconnected goes on with those still connected, and they count
  toward its two until a minute after they go. An operator's release of the GPU returns it
  to the tiling and does not withdraw the replacement.
- `borrow`: at most `cap` wall tiles are lent at once, `lent` are now, and the next comes
  back at `next_return_at`.
- A tile whose VM did not come back carries `failure` (`kind: "relaunch_failed"`, the
  agent's message, `retry_at` when the agent tries again). `failures` lists what is not
  one tile's, each with its own `kind`: `host_reclaimed` (a spot notice or the agent went
  away; kept for a minute after the host is gone) and `coordinator_degraded` (a component
  such as the text check is failing). A reclaimed host's tiles leave the tiling in the
  event that reports it (the side keeps its places: the other hosts' GPUs are re-tiled
  at once and the places left over are dark), so there is
  no `draining` tile phase and no tile-level `host_reclaimed`; `fleet.hosts[].draining`
  and `failures` carry it.
- `aggregates` lists the regions an aggregator serves (see Aggregator): one per GPU host
  that has placed tiles, with the tiles inside it, and the EC2 half when the coordinator
  runs its aggregator. `frame_url` is null until the host's aggregator is serving. With
  the coordinator's subzone (`--dns-subzone`) a host aggregator's `frame_url` and
  `frame_url_v4` are its published names (`wss://agg-<host>-<token>.<subzone>/frames`,
  `wss://agg-<host>-<token>-v4.<subzone>/frames`, port 443 through the host's IPv4 front;
  a URL names another port only for an agent that reports one, see "The IPv4 front"), and
  both stay null for an
  aggregator that serves no browser (no `--aggregate-tls-port`).
- `actions` holds the latest 50 intents, committed and refused, oldest first: the
  `viewer` that sent it, the intent `id`, its `args` (a refused word's are `{}`, so its
  text appears nowhere), and the outcome.

### Machine reports

The page names the hardware each mode runs on and shows how busy it is.

**From an agent.** Every 5 s an agent sends a `health` message with `"id": "machine"` and a
`machine` object. The other `health` fields are a renderer's and say nothing here. Every field of
`machine` is optional; one the agent could not read is left out.

```json
{"type": "health", "id": "machine", "ok": true, "fps": 0,
 "machine": {"instance_type": "c7g.metal", "cpu_model": "AWS Graviton3", "cpus": 64,
             "mem_total_mib": 130000, "arch": "aarch64", "kernel": "6.18.0",
             "cpu_pct": 41.2, "mem_used_mib": 20480, "load1": 12.4,
             "net_rx_bps": 310000, "net_tx_bps": 5200000}}
```

(`gpus` and `gpu_name` too, on a host with GPUs.) `instance_type` is from the instance's metadata
and absent off EC2. `cpu_model` is `/proc/cpuinfo`'s name, or on Arm the Graviton generation of
the instance type, and absent when neither says. `cpu_pct` is the whole host's CPUs busy over the
interval, `mem_used_mib` is `MemTotal` less `MemAvailable` and the free huge pages, and the network figures are bytes a
second on the default route's interface. A coordinator from before these reports ignores the field.

**To a page.** `/live` sends every visible page its own message: the latest set when a
connection opens (none before any host has reported) and when a hidden page is shown again, then
only when the set changes, at once when a host appears, goes or changes which modes it runs, and
otherwise at most every 5 s. It is no heartbeat: a page stops showing a reading 20 s after its
`at`, whether or not another message came.

```json
{"type": "machines", "at": 1761134400000,
 "hosts": [{"key": "3f9a0c2b7d1e", "modes": [{"mode": "starts"}, {"mode": "wall", "vms": 8}],
            "instance_type": "g4dn.metal", "cpus": 96, "mem_total_mib": 385024, "arch": "x86_64",
            "gpus": 8, "gpu_name": "Tesla T4", "kernel": "6.12.0",
            "reading": {"at": 1761134399000, "cpu_pct": 41.2, "mem_used_mib": 98304,
                        "load1": 31.0, "net_rx_bps": 2400000, "net_tx_bps": 48000000,
                        "gpu_pct": 62}}]}
```

It is no part of the state: it moves no version, nothing stores it, and it sends no snapshot. A
page from before it refuses a message type it does not know and only counts it, which nothing
shows, so either side may deploy first. A page that reads `machines` but not the `key` in
`starts.hosts` names every Starts machine listed, not only the one serving its board. `key` is the hash of the host's name that Minecraft's rows use, never the
name. `modes` is what the state says runs on the host, with `vms` where the state counts them. Every
host listed in `starts.hosts` has `starts`, and each entry there carries the host's `key`: the
page names the one that serves its board.
`reading` is absent once the host's last report is more than 20 s old; `gpu_pct` is the use of
the host's GPUs as its wall and phone renderers read it within 20 s, one value for each GPU,
summed and divided by `gpus`, the count in the same entry, because the host itself cannot read
a GPU its VMs hold. A host whose new connection replaces its old one stays listed; one whose
connection closed is listed again from its next hello, with its last report if that came within
20 s. The coordinator takes a report only from the host's current connection,
drops a number out of range, and drops a string that is long, has other than plain characters, or
names the host, an address or an instance. A host that has sent no report is not listed.

### `GET /poster.jpg`

The latest converged still of the whole image, for link previews and the page's first
paint. Once per camera stop, 5.5 s into it, the coordinator subscribes to every region's
aggregator (each host's band and the EC2 half), or, for a region with no aggregator (a fleet
that streams direct runs none), to each of its placed tiles' renderers at its height in a
1080-line image and the standard stream (`h=<lines>&q=std`, as the broadcast reads them). It
decodes the first frame at or after that scene time (every stream draws the same frame
times, so the parts are one frame), places each in the whole image and encodes one JPEG
(through the `ffmpeg` CLI). While the broadcast runs and draws a 1080-line image, the one source
is its aggregator's stream of the whole image instead: a decoder for every tile takes the CPUs
the broadcast's encoder needs. A stop after a capture that failed on it reads the regions and
tiles again. A source whose first read fails, or has no header within half the
time left to the capture time, is read once more; the second read has until the stop's capture
ends. A frame more than 5 frames past the capture time is refused. A capture that can start
only with less than 1 s left to that time, or after it (a place filled late), takes the frame
1 s after its start instead, if the hold lasts 5 frames longer than that.

The poster is the page's first paint, so only a whole one is published. A stop keeps the
previous poster when a place of the wall has no picture to give (its tile is lent to a
visitor or not running, or the place is dark; an aggregator draws these black inside its own
region), when a source fails twice, when an aggregator's frame has a tile drawn black (flags
bit 1), or when the parts leave part of the image uncovered (no uncovered square wider than 4
pixels: that is rounding). A capture is also thrown away when, by the time it is encoded, a
tile has been lent, a place has emptied, a race or a placed tile is starting, or the sources
or the layout generation have changed. Standby GPUs have no place on the wall and do not
count. A stop that gets no capture says why in the coordinator's log (`poster skipped` with
its `reason`), once each time the reason changes.
Served with `Cache-Control: public, max-age=10` and `Access-Control-Allow-Origin: *` (the
page reads it from its own origin); `404` with `no-store` until the first poster exists. A stop whose capture does not finish before the flight keeps the previous
poster, and so does a stop while a race runs or any placed tile is starting or
relaunching.

### Running it

```
fcvm fleet coord --listen <addr:port> [--agent-cmd '<command>']... [--state-file <path>]
                 [--text-check bedrock --text-check-model <id> --text-check-region <region> | --text-check none]
                 [--max-tiles 100] [--fcvm-tiles 8] [--ec2 none|fake] [--allowed-origin <scheme://host[:port]>]...
                 [--ec2-aggregate-listen <addr:port> (--ec2-aggregate-url <ws url> | --ec2-aggregate-tls
                  [--ec2-aggregate-tls-dir /run/fcvm-fleet/tls])] [--aggregate-arg <arg>]...
                 [--race-every <secs>] [--restart-cooldown 60] [--camera-seed 1] [--max-borrowed <n>]
                 [--trust-cf-connecting-ip] [--access-viewer-address]
                 [--turnstile-secret <secret> --turnstile-site-key <key> | --turnstile-secret-id <name or ARN>]
                 [--access-team-domain <team>.cloudflareaccess.com [--access-aud <aud>]... [--agent-access-aud <aud>]...]
                 [--admin-listen <addr:port>] [--ffmpeg ffmpeg]
                 [--host-template <region>:<template>... --host-subnet <region>:<subnet id>...]
                 [--awake-hosts 1] [--host-spread none|az] [--host-on-demand-max 8] [--idle-scale-down 600]
                 [--renders-template <region>:<template>... --renders-subnet <region>:<subnet id>...]
                 [--starts-template <region>:<template>... --starts-subnet <region>:<subnet id>...]
                 [--sleep-without-new-viewer 3600] [--min-wake-remaining 600]
                 [--history-idle 60]
                 [--daily-spend-usd <usd> [--spend-rates <instance type>=<usd per hour>,...]]
                 [--warm-hours <Mon..Sun> HH:MM-HH:MM,...]
                 [--state-bucket <bucket> [--state-key state.json] [--state-region <region>]]
                 [--ec2 aws --ec2-tiles 8 --ec2-regions <r1,r2,...> [--ec2-template fcvm-fleet-tile-x86_64]
                  [--ec2-on-demand-template <name>] [--fleet-name stage]
                  [--ec2-pool <n> --ec2-pool-template <name>]
                  [--ec2-subnets <region>:<subnet>,... --ec2-security-group <region>:<group>]...]
                 [--dns-zone fcvm.dev] [--dns-token-secret <secret> [--dns-zone-id <id>]]
                 [--dns-subzone <subzone> --dns-subzone-ns <ns>,... --dns-listen <addr:port> [--dns-rate-limit 200]]
                 [--tls-secret <secret> [--tls-scope zone|subzone]] [--secrets-region <region>]
                 [--broadcast-listen <addr:port> (--broadcast-secret <secret> | --broadcast-file <path>)
                  [--broadcast-arg <arg>]... [--direct-capacity 500]]
```

- `--broadcast-listen` runs the broadcast (docs/fleet/ARCHITECTURE.md, "Broadcast mode"): an
  aggregator child (this loopback address is its layout and stats listener) whose layout is the
  whole image, every placed tile read directly at its published IPv6 name. It runs while a
  tile is placed and is stopped while none is (asleep), and pushes to the ingest URL of
  `--broadcast-secret` (a Secrets Manager secret, read in `--secrets-region`) or
  `--broadcast-file`: JSON `{"ingest_url": "rtmps://<endpoint>:443/app/<stream key>",
  "playback_url": "https://<...>.m3u8", "channel_arn": "<arn>", "playback_key_pem": "<PKCS#8
  P-384 private key>"}` (`playback_url` optional; the last two together, for a private
  channel, or neither). The coordinator does not start when it cannot read it. With a
  broadcast, `--direct-capacity` (also `FLEET_DIRECT_CAPACITY`, default 500) seats that many
  viewers; the rest watch the broadcast (`admission` above). Its arguments are `--image-height 1080
  --tile-query q=std --maxrate-kbps 7500 --crf 18 --preset veryfast --late-ms 500` on a
  machine with 4 CPUs or more and `--image-height 720 --tile-query q=std --maxrate-kbps 4500
  --crf 21 --preset veryfast --late-ms 500` on a smaller one, then any `--broadcast-arg`.

- `--daily-spend-usd` (also `FLEET_DAILY_SPEND_USD`) is the most the fleet may spend in one
  UTC day, in USD (`fleet.spend` above); off without it. It needs a fleet that sleeps
  (`--host-template`, `--renders-template`, `--starts-template` or `--sleep-when-idle`) and
  instances to meter (`--host-template`, `--renders-template`, `--starts-template` or `--ec2
  aws`). Every 30 s the meter lists the instances tagged `Fleet=<--fleet-name>` and `Purpose`
  `fcvm-fleet-host`, `fcvm-fleet-tile`, `fcvm-fleet-renders` or `fcvm-fleet-starts` in every
  host, renders, Starts and tile region
  (`DescribeInstances`, pending to shutting-down) and prices each: spot at the current spot
  price of its type in its zone (`DescribeSpotPriceHistory`, `Linux/UNIX`, read again after
  30 minutes), on demand at the on-demand rate of its type. `--spend-rates` (also
  `FLEET_SPEND_RATES`) sets on-demand rates, `<instance type>=<USD per hour>` comma
  separated, over the built-in us-east-1 list prices of `g4dn.metal` (7.824), `g4dn.xlarge`
  (0.526), `g5g.metal` (2.744), `g5g.xlarge` (0.42), `m8gd.metal-24xl` (5.53536, pages mode's
  host) and `c8gd.metal-24xl` (4.70304), and with a `--starts-template` those of
  `c9gd.metal-48xl` (10.2528) and `c8gd.metal-48xl` (9.40608). The meter errs high where it cannot
  know: a spot instance without a spot price is charged its on-demand rate, an instance
  type without a rate the highest rate known, and a region it cannot list keeps its last
  listed instances; each marks the `spend` component degraded (`degraded`).
- A host group (`--host-template`, `--renders-template`, `--starts-template`) launches only instance types the
  table above prices (built in and `--spend-rates`, with or without `--daily-spend-usd`). When
  a template's validated default starts a type without a rate, the group sends no
  `CreateFleet` and marks its component (`scale`, `scale-renders`, `scale-starts`) degraded with the template,
  the type, and how to give it a rate. An instance of such a type that is already running is
  still metered, at the highest rate known. EC2 tiles (`--ec2 aws`) launch from their
  templates by `RunInstances` without reading the template's type, and are not checked.
- Every 30 s the coordinator writes one CloudWatch embedded metric format line to stdout,
  namespace `FCVM/Fleet`, dimension `Fleet` (`--fleet-name`), with or without a ceiling:
  `ActiveViewers` (joined viewers whose page is not hidden), `VerifiedViewers` (joined
  viewers; with Turnstile on, only verified connections join), `Power` (0 asleep, 1 waking,
  2 awake), `AwakeHosts` (hosts with a connected agent that reported a GPU, not draining), `SpendUsdToday`
  (with `--daily-spend-usd`), `BroadcastLive` (1 when IVS `GetStream` answers the
  broadcast channel is `LIVE`, else 0; with a broadcast secret that has `channel_arn`) and
  `CertDaysLeft` (days until the `not_after` of `--tls-secret`, read hourly; with
  `--tls-secret`, after its first read). `src/fleet/coord/metrics.rs`.
- `--warm-hours` (also `FLEET_WARM_HOURS`) lists weekly UTC windows in which the fleet
  stays awake with no viewers, comma separated, each `<day> HH:MM-HH:MM` with `<day>` one of
  `Mon` to `Sun` (any case): `Sat 17:00-23:00,Sun 17:00-21:00`. A window starts on its day at
  the first time, start included, and ends at the second, end excluded; an end at or before
  the start is on the next day (`Sat 22:00-02:00` ends Sunday 02:00), and `24:00` is an end.
  A window whose start equals its end is refused. It needs a fleet that sleeps
  (`--host-template` or `--sleep-when-idle`); off without it. Inside a window the fleet wakes
  at once with no viewer, with `--awake-hosts` hosts as any wake, and neither
  `--idle-scale-down` nor `--sleep-without-new-viewer` sleeps it; outside every window the
  viewer rules alone decide, so at a window's end a fleet with no viewer sleeps. While a
  window holds, `fleet.power.reason` is `warm`. Nothing about a window is stored: a restarted
  coordinator decides from the windows it starts with. The hosts a window keeps up are
  charged to `--daily-spend-usd` like any others, and a spent budget wins: the fleet sleeps
  with `reason` `budget`, and the window does not wake it before 00:00 UTC. The page shows a
  warm fleet as it shows any awake or waking one.
- `--state-bucket` (also `FLEET_STATE_BUCKET`, `FLEET_STATE_KEY`) keeps the state as one S3
  object instead of a file: read at start, rewritten whole (one PUT, atomic; the bucket
  keeps versions) at most once a second while it changes and at shutdown. A missing object
  is no state; a refused read (403, which S3 also answers for a missing object to a caller
  without `s3:ListBucket`) stops the coordinator rather than start it empty. Every PUT is
  conditional on the object this coordinator last read or wrote (`If-Match` on its ETag, or
  `If-None-Match: *` when there was none). A PUT answered 412 is first checked against the
  object: when it holds a body this coordinator sent since its last answered PUT (an earlier
  write that was stored and whose answer was lost), it takes that ETag and writes again.
  Otherwise another coordinator writes the object now: the coordinator logs
  `FLEET_STATE_WRITE_LOST` at error level and writes nothing more. When that happens while it
  runs, it exits without its shutdown write; when its shutdown write is the one refused, that
  write is attempted and refused. Either way it skips the EC2 sweep, which would terminate the
  other coordinator's tiles, and it also skips the sweep whenever its last write was not
  stored (a 412 whose check could not read the object leaves ownership unknown); the next
  coordinator sweeps at its start. An object that does not parse does not stop the coordinator:
  it logs `FLEET_STATE_UNREADABLE` at error level and resumes from the newest earlier
  version that parses (the changes stored after it are lost); with no such version among
  the 20 before it, it does not start. Its first write then replaces the unreadable object.
  The task's role needs `s3:ListBucketVersions` and `s3:GetObjectVersion` for this. Alarms
  match those two strings.
- `--lease hold|standby` (no environment variable) keeps a lease in that object, so that two
  coordinators can run at once and one acts. A coordinator that finds the object held answers
  `--dns-listen` from the stored state (a name it does not know is SERVFAIL), passes the
  connections of `--listen` on to the holder, and does nothing else. It takes the lease when the
  holder releases it, after a SIGTERM, or when the object has not changed for 45 s. The holder
  writes the object at least every 5 s, begins no AWS or Cloudflare request once its last stored
  write is 10 s old, and at 40 s logs `FLEET_LEASE_LAPSED` and ends. `standby` refuses an object
  with no lease, whose writer may still run; `hold` takes it, and is for the first start with a
  lease, with no other coordinator running. It needs `--trust-cf-connecting-ip`: a connection
  passed on comes from the standby's address, with its headers unchanged. Without `--lease` a coordinator writes no lease, and
  one that starts on a held object waits until it is released or 45 s old. `docs/fleet/ARCHITECTURE.md`,
  "Two coordinators and the lease", has the invariants, the sequence and the failure states.
- `--fcvm-tiles` (default 8, at most `--max-tiles`) is the fcvm side's places: with fewer
  live fcvm GPUs the rest are dark tiles, with more the side has one place per GPU. GPUs
  that connected hosts run phones on, and quarantined GPUs of connected hosts, come off it. It and
  the EC2 side's `--ec2-tiles` size the two sides (see `tiles` above).
- `--ec2 aws` runs `--ec2-tiles` EC2 tiles, whatever the fcvm side has. Each is one
  instance from the tile launch template (one-time spot), tagged `Purpose=fcvm-fleet-tile`,
  `FleetTile=<tile>` and `Fleet=<--fleet-name>` (`FLEET_NAME`, default `stage`) at launch,
  in the first of `--ec2-regions` (`FLEET_REGIONS`) with
  capacity. In a region given `--ec2-subnets` (`FLEET_EC2_SUBNETS`, entries separated by
  spaces; one subnet per AZ) a launch tries each subnet in order before the next region,
  naming the interface itself: that subnet, the region's `--ec2-security-group`
  (`FLEET_EC2_SECURITY_GROUPS`), a public IPv4 address and one IPv6 address. A refusal for
  capacity, or `Unsupported` (the AZ does not offer the type), moves to the next subnet. A
  region without subnets launches in the template's. When every region refuses for capacity
  it tries `--ec2-on-demand-template` the same way,
  and without one the tile waits for capacity (recorded on its own) and asks again every
  10 s. A tile is ready once its instance runs and its renderer answers
  `https://ec2-<n>.<zone>/health` (the name resolved to the instance; `<zone>` is the
  subzone with `--tls-scope subzone`, a name the certificate covers) with `ready` true; a
  reply carrying `error` fails the launch like no answer at all. It is terminated by
  id. A relaunch launches the replacement first and terminates the old instance once the
  new launch is accepted. A tile whose instance does not serve `/health` within 180 s of
  its accepted launch has that instance terminated and is launched again after a backoff (1 s
  doubling to 30 s); each instance in a row that did not serve in time doubles the tile's next
  wait, to 600 s at most, until one serves or the tile leaves the assignment. So does a
  running tile whose instance is found shutting down, stopped or terminated (a spot
  reclaim), whose renderer's `/health` carries an `error`, or whose renderer leaves
  `/health` unanswered three checks in a row (checked every 15 s). A running tile whose
  `/health` carries `"spot_interruption": true` (EC2's interruption notice, normally two minutes
  ahead, which `fcvm-fleet-spot-notice.service` reads on the instance) gets its replacement
  first: the tile stays `running` on its instance until the new one serves and has its scene,
  is then reported `running` on that one at the same generation, and the old instance is
  terminated 15 s later. While EC2 has no capacity the replacement is asked for again every
  10 s; an instance that stops first is reported failed, and a replacement already launched is
  the one waited for. A renderer that
  restarts on its instance (`fcvm-fleet-renderer.service` restarts it) answers with a new
  `boot_id`: the coordinator reads each tile's `/health` once a second (and once before the
  first scene post on an instance) and posts the scene and the budget again when the
  `boot_id` differs from the last one read. The coordinator
  keeps no instance ids across a restart, so before its first launch, and again when it
  stops, it terminates every instance tagged `Purpose=fcvm-fleet-tile` and
  `Fleet=<--fleet-name>` in `--ec2-regions`; another fleet's tiles in the same account (a
  different `--fleet-name`) are left alone.
- `--lambda aws` with `--lambda-tiles <n>` makes `n` of the AWS half's `--ec2-tiles` places
  Lambda tiles ("Lambda tile" below); it needs `--ec2`, `--ec2-aggregate-tls`
  (the task's addresses and the subzone certificate), `--dns-subzone`, `--tls-secret` (the
  scene token keys the tiles' tunnel credentials), `--lambda-image` (by digest, "Which lane
  image a stack runs" below), `--lambda-role` and
  `--lambda-capacity-provider`, and runs in `--lambda-region` (default us-east-1). Each tile
  is one function, `fcvm-lam-<--fleet-name>-<n>`, created at its first launch and deleted
  when it leaves the assignment (the fleet sleeps). A launch writes the tile's slot,
  generation, a tunnel credential for that generation and a value that differs on every
  launch (`FLEET_TILE_LAUNCH`) into the function's configuration and publishes it
  (`PublishTo: LATEST_PUBLISHED`), so every launch, a relaunch of the same generation
  included, starts a new environment; publishing the next version retires the previous
  one's. The tile is ready when its environment's tunnel for that generation is up and its
  renderer answers `/health` with `ready` true through it, within 300 s (else the launch
  fails and is retried after the usual backoff). Its timings carry `new_instance`: 1 when
  the environment runs on an instance the tile had not run on since the wake. On such an
  instance booted after the publish, the time from the publish to the boot is the tile's
  `capacity_wait_ms`, kept out of the race time as an EC2 tile's capacity wait is: bringing
  up a managed instance is not what the race measures, a restart on the instance the tile
  already had is (17.6 to 33.6 s to first frame, measured 2026-11-22). Lambda keeps the
  previous instance running, so a race's version lands there. Scene, budget and health go
  to the renderer over the tunnel; a tile whose tunnel for its generation is gone, or whose
  renderer does not answer, three checks in a row is launched again. A tile that leaves the
  assignment has its function deleted, also when its launch never served (it left while
  the launch started, or during the backoff after one failed). The function's name is the
  tile's for every wake, so a tile that leaves and comes back belongs to its newest launch
  task: an older task's launch is refused and its cleanup leaves the function alone. At
  start and stop the coordinator deletes the functions `fcvm-lam-<--fleet-name>-1` to
  `-40`, and at stop it waits for those deletes (up to 20 s) and launches nothing after
  them. Lambda tiles are part of the AWS half's aggregate and of the broadcast, read by
  their launch names through the front below. Port 443 of the
  task's addresses is then the coordinator's front, routed by TLS server name:
  `tunnel.<subzone>` (A and AAAA: the task's addresses) is the tunnel endpoint, TLS ending
  in the coordinator with the subzone certificate; a Lambda tile's launch name
  (`lam-<n>-<token>[-v4].<subzone>`) goes byte for byte over that tile's tunnel to the
  renderer's TLS listener; any other name to the EC2 aggregator, whose TLS listener moves to
  127.0.0.1:9443 behind the front.
- `--ec2-pool <n>` with `--ec2-pool-template <name>` keeps up to `n` tile instances stopped
  for the next wake. A tile that leaves the assignment (the fleet sleeps) has its instance
  tagged `FleetPool=<--fleet-name>` and stopped instead of terminated, while fewer than `n`
  are pooled and its image is the pool template's current one. A tile with no instance (a
  wake, or after its instance failed) first starts a pooled instance in the first region,
  retagged `FleetTile=<tile>`, and launches only when none starts; the tile's timings then
  carry `resumed: 1`. The relaunch of a running tile (a race) always launches. Cold
  launches use the pool template, which must give instances that can be stopped
  (persistent spot that stops on interruption, or on demand). Every terminate cancels the
  instance's spot request first when it is persistent, since a persistent request replaces
  a terminated instance, and leaves the instance running when the request cannot be read
  or cancelled. The start and stop sweeps keep up to `n` pooled instances that are stopped
  or stopping. A pooled instance of an older image, or launched more than 6 days ago (a
  persistent request without `ValidUntil` expires after 7), is terminated at the next wake
  instead of started. Measured on g4dn.xlarge (2026-10-25): a
  stopped tile started to its first frame in 15.5 s (persistent spot) and 17.2 to 17.5 s
  (on demand), against 81 to 84 s for a launch; a stopped persistent spot instance can be
  started again only once its request is `disabled`, 42 to 54 s after it stopped.
- `--dns-token-secret` is the zone's Cloudflare token, which the renewal of a zone
  certificate writes its DNS-01 records with (see "Certificate"). It is refused with
  `--tls-scope subzone`.
- `--dns-subzone` makes the coordinator the authoritative DNS server of a subzone of
  `--dns-zone` (the parent delegates it with NS records naming `--dns-subzone-ns`, and no DS
  record) and names launches there. Every launch of an fcvm slot or EC2 tile that reports
  an address gets a label never used before, `slot-<n>-<token>` / `ec2-<n>-<token>` (8
  random base32 characters), and under it `<label>.<subzone>` AAAA (the slot's own IPv6
  address) and `<label>-v4.<subzone>` A (the host's or the tile's public IPv4 address), TTL
  60. A launch's names answer until its slot has a newer launch or leaves the fleet. A
  host aggregator that reports public addresses is named the same way under
  `agg-<host>-<token>` (a host name of lowercase letters, digits and inner hyphens, at most
  40 characters): AAAA its own IPv6 address, A the host's IPv4 address, with the reported
  `v4_port` in `frame_url_v4` when it is not 443; the EC2 half's aggregator is `agg-ec2-<token>` (see
  `--ec2-aggregate-tls`). An aggregator's names answer while it reports the same
  addresses; new addresses get a new label. Minting a label and publishing its names are
  one step of the coordinator's state, and the server answers from that state, so a name
  answers from the moment a viewer can learn it, with no wait. It listens on
  `--dns-listen`, UDP and TCP (a high port; a load balancer maps 53), and answers only for
  the subzone: SOA (negative TTL 5 s), NS, the published names, and
  `_acme-challenge.<subzone>`: a CNAME to `_acme-challenge.<zone>` with `--tls-scope zone`,
  or, with `--tls-scope subzone`, the TXT records of the renewal in progress (TTL 5 s;
  NXDOMAIN while there is none); NXDOMAIN or NODATA
  with the SOA; REFUSED for any other name; AA set, no recursion, EDNS(0), TC over UDP when
  the client's buffer is too small. Over UDP, past `--dns-rate-limit` responses a second
  per source /24 or /56, every second response goes out truncated and the rest are
  dropped.
- `--tls-secret` keeps the wildcard certificate renewed, and `--tls-scope` (default `zone`)
  says what it covers (see "Certificate").
- `--ec2-aggregate-tls` (with `--ec2-aggregate-listen`, `--tls-secret` and
  `--dns-subzone`) serves the EC2 half's aggregator to browsers with TLS on port 443
  of the coordinator task's own addresses, read at start on ECS: the global IPv6 address
  from the task metadata (`ECS_CONTAINER_METADATA_URI_V4`) and the public IPv4 address of
  the task's network interface (EC2 `DescribeNetworkInterfaces` by its private address, in
  `AWS_REGION`, with the task role). It writes the certificate (from `--tls-secret`) as
  `tls.json` into `--ec2-aggregate-tls-dir` for the aggregator and reads the secret again
  hourly, and names the addresses `agg-ec2-<token>` in the subzone (AAAA and `-v4` A, both
  on 443) like a host aggregator. A non-root process binds 443 only where the task lowers
  `net.ipv4.ip_unprivileged_port_start` (it covers IPv6 too). With published names the
  EC2 aggregate's `frame_url`/`frame_url_v4` are those names, else null;
  `--ec2-aggregate-url` is used only without the subzone, for a browser on the same machine or
  a proxy in front of the aggregator: `--ec2-aggregate-listen`, like `--broadcast-listen`, must be
  a loopback address, and the coordinator refuses to start with another.

### Certificate

The wildcard certificate lives in one Secrets Manager secret,
a JSON object: `cert` (PEM full chain), `key` (PEM private key), `domains`, `not_after` and
`issued_at` (RFC 3339 UTC), `issuer` (fleet/tools/issue-cert.sh writes the first one) and
`scene_token`, the renderers' scene token (renderer, "Access"), which the coordinator adds at
startup when the secret has none and every renewal and issue-cert.sh keep.
What it covers is `--tls-scope`:

- `zone` (the default): `*.<zone>`, `<zone>` and, with `--dns-subzone`, `*.<subzone>`. Its
  DNS-01 TXT records are written at `_acme-challenge.<zone>` through the DNS token
  (`--dns-token-secret`, required); the subzone's challenge name is a CNAME to it.
- `subzone` (needs `--dns-subzone`): `*.<subzone>` and nothing else, so no key the fleet
  hands its hosts and tiles is valid for a name in front of Cloudflare (the apex or the
  coordinator's own names). Its one TXT record is answered at `_acme-challenge.<subzone>` by
  the coordinator's own DNS server for the subzone, so the coordinator holds no token that
  can write the parent zone: `--dns-token-secret` is refused. The EC2 tiles' health name is
  `ec2-<n>.<subzone>`. A stored certificate that names anything else (a zone certificate
  from before the switch) is renewed at once.

Twice a day the coordinator reads it; within 30 days of `not_after` (or when it is missing
or does not cover every one of those names) it orders a new certificate from Let's Encrypt
(`--acme-directory` for another CA), writes the DNS-01 TXT records, waits until public DNS
shows them, stores the new version and removes the records. A renewal that fails is tried
again 15 minutes later. Its key is PKCS#8 (`PRIVATE KEY`), where issue-cert.sh wrote SEC 1;
both are PEM that nginx and rustls read. Renderers get it from their agent
(`--tls-secret`), tiles from their own instance role.

- `--host-template` names a GPU host launch template (`<region>:<template>`, repeatable;
  the templates of a region are one request's pools, e.g. one per architecture), and
  `--host-subnet` the subnets hosts may launch in (`<region>:<subnet id>`, repeatable, at
  least one per region with a template). Both also come comma separated from
  `FLEET_HOST_TEMPLATES` and `FLEET_HOST_SUBNETS`, and `--host-on-demand-max` from
  `FLEET_HOST_ON_DEMAND_MAX`. The coordinator launches the hosts itself, with
  the credentials of its task or instance role: with fewer pending or running hosts in
  all regions together than `--awake-hosts` (also `FLEET_AWAKE_HOSTS`, default 1) it asks
  EC2 for the shortfall on spot in each region in turn, in the order the regions' first
  templates are given (`CreateFleet` of type `instant` over every template and subnet of
  the region, `price-capacity-optimized`), each region for what the earlier ones did not
  launch, and when spot was refused for capacity (`InsufficientInstanceCapacity`,
  `MaxSpotInstanceCountExceeded`, `UnfulfillableCapacity`, `VcpuLimitExceeded`, ...) asks
  for the rest on demand in each region in turn in the same pass (`spot launch refused;
  launching on demand now` with the refusal), while the fleet runs fewer than
  `--host-on-demand-max` on-demand hosts (default 8, at most 8) in all regions together. A
  region that refuses or cannot be listed is passed over for the next; a region that cannot
  be listed counts the hosts its last list named and those launched there since. A request
  that fails may have launched, so its count is asked of no other region until its token
  answers (below). The on-demand hosts
  are counted only when every region could be listed; otherwise no region falls back until
  it can. A fleet still short asks again 10 s later, spot in the first region first. Each host is tagged `Purpose=fcvm-fleet-host`,
  `Fleet=<--fleet-name>` and `Market=spot|on-demand`, and is found by those tags, so a
  restarted coordinator keeps the hosts it finds. Asleep, every host of the fleet is
  terminated; awake, a stopped host and a host over the awake capacity (on-demand first,
  then pending, then a later region's) are terminated, and a host that is reclaimed or terminated is replaced. With
  `--awake-hosts` above 1, a host whose agent reported a spot interruption notice
  (`draining`) is not counted: its replacement is launched at the notice, two minutes before
  EC2 takes the instance (the spot quota must hold the extra host, or the replacement falls
  back to on demand), and the draining host is terminated once the listed regions run
  `--awake-hosts` other hosts; with 1 the replacement is launched when EC2 takes the
  instance. A host with a dead GPU (`host_replacing`) is not counted either, whatever
  `--awake-hosts` is, and is terminated only once it drains. When it is kept after all
  (`step` `kept`), it counts again and the host launched beside it does not. Refused for capacity, quota or
  price, its replacement is asked for again as any shortfall is, and the host serves
  meanwhile. After `--awake-hosts` replacements terminated because their agents never said
  hello, the host counts again and no more are launched for it in that wake. With `--awake-hosts` above 1 the fcvm side also keeps no dark place for a host that drains, is gone or has not
  joined while any GPU renders: it re-tiles across the GPUs that render (coarser at the
  notice) and finer again as the replacement's GPUs render. `--host-spread az` (also
  `FLEET_HOST_SPREAD`; default `none`, one request for the whole shortfall) launches the
  hosts one request at a time, each into the subnets of zones no live host of the region is
  in (a draining host's zone included), then into zones no serving host is in, then into
  any zone, passing to the next set in the same pass when both markets refuse for capacity.
  Each set asks spot in every region before on demand in any; a region with no live host
  offers every zone in the first set.
  The subnets' zones are read once (`DescribeSubnets`); without them the launch is not
  spread. A launch logs its `zone`. The regions are
  listed (`DescribeInstances`) every 2 s while hosts come up or go away and every 15 s while
  they run; an instance a launch named counts as pending while lists leave it out (60 s at
  most), and a launch whose answer is lost is asked again with the same idempotency token and
  the same `CreateFleet` parameters, also after the fleet sleeps (an asleep pass terminates
  what it launched), for 2 minutes. The region then launches nothing new (its count is
  taken as launched, so no other region launches it again), and an on-demand
  launch keeps its place under the cap, until 2 minutes after the token's last ask, by when a
  list names whatever that ask launched. The
  coordinator logs `wake: host launch accepted` (`market`, `request_ms`, the
  `CreateFleet` round trip), `wake: host running` (`request_to_running_ms`) and, once the
  regions run the awake capacity, `wake: host capacity in service` with `path` (`spot`,
  `on-demand`, or `spot and on-demand`) and `since_wake_ms`; a fleet still short logs the
  last refusal of each region (`reason`). A call that fails marks the
  coordinator degraded (`scale`) and is retried at the next poll. A launch left short by
  the account's quota (the last market refused with `VcpuLimitExceeded` or
  `MaxSpotInstanceCountExceeded`) also marks `scale` degraded and logs `EC2 refused a GPU
  host launch`, the line the coordinator's degraded alarm matches; it still asks again
  10 s later, and stays degraded through the polls in between until an attempt is refused
  for something else or the regions hold the awake hosts.
- `--renders-template` and `--renders-subnet` (also `FLEET_RENDERS_TEMPLATES` and
  `FLEET_RENDERS_SUBNETS`, comma separated, the same `<region>:<name>` form) are pages mode's
  host's launch templates and subnets, in one region (templates in two regions stop the
  coordinator at start). Without them nothing of this paragraph applies. With them the
  coordinator runs a second host group as it runs the GPU hosts, over the same power state:
  one host while the fleet is awake, launched in the same wake as the GPU hosts, spot first
  and on demand in the same pass when spot is refused for capacity (at most one on-demand
  host of this group, counted apart from `--host-on-demand-max`), none while it sleeps. Its
  instances are tagged `Purpose=fcvm-fleet-renders`, `Fleet=<--fleet-name>` and
  `Market=spot|on-demand`, and found by those tags, so a restarted coordinator keeps the host
  it finds. With its one host, a spot interruption notice launches nothing: the replacement
  is launched when EC2 takes the instance. A failed call or a quota refusal marks the
  coordinator degraded as for the GPU hosts, under the component `scale-renders`, and logs
  `EC2 refused a renders host launch`. The host is no GPU host: it has no slot, takes no part
  in a wake's record (`fleet.power.hosts`) or the hosts the fcvm side waits for, and its agent
  passes the check below as an instance of this group, with a hello that fits it.
- `--starts-template` and `--starts-subnet` (also `FLEET_STARTS_TEMPLATES` and
  `FLEET_STARTS_SUBNETS`, the same form, one region) are the Starts host's. Without them
  nothing of this paragraph applies. With them the coordinator runs one more host group, over
  the demand for that host instead of the power state: one host from the first visible, joined
  viewer whose `visibility` says `starts` until 120 s after the last one, and none while the
  fleet sleeps, whoever watches. The demand is in the stored state, and a restarted
  coordinator starts the 120 s again, so a deploy keeps a host in use. It launches on spot
  only: a refusal is asked again after 60 s, and the GPU hosts serve the mode meanwhile. A
  host whose agent has not said hello 300 s after it runs is terminated, as a GPU host is. Its
  instances are tagged `Purpose=fcvm-fleet-starts`, a failed call or a quota refusal marks
  `scale-starts` degraded and logs `EC2 refused a Starts host launch`, and it takes no part in
  a wake's record or the hosts the fcvm side waits for ("Starts mode").
- Each host a group launches is recorded in the stored state for 60 s, with its class, region,
  market and zone. EC2's lists may not name a new instance for some seconds, and a coordinator
  that starts meanwhile counts the recorded host toward its group instead of launching another.
  The record is written after EC2 answers, at the next store write (within a second or so): a
  coordinator killed before that leaves the next one to launch a second host, and to terminate
  the excess once the lists name both.
- The regions each host group launches in are part of the stored state. A coordinator started
  without a group's templates, or without one region of them, lists that region for the
  class's instances every 15 s once it owns the state object, terminates every one it finds,
  and forgets the region when its lists have shown none for 190 s (a replaced coordinator may
  run, and launch, for up to 130 s of them). A list or terminate that
  fails marks `scale-retired-<region>` (`scale-renders-retired-<region>`,
  `scale-starts-retired-<region>`) degraded and is tried again, and until the region is
  forgotten every start resumes the work. A region whose lists always fail therefore stays
  degraded, since a host may still run there: a coordinator keeps its EC2 permissions in a
  region until it has logged `no host left in the region`. The spend meter prices those regions too; one it
  cannot list marks `spend` degraded and keeps its last charge, but does not charge the launch
  cap. A region is known only once a coordinator that stores regions has run with its
  templates.
- `--admin-listen` serves the operator's endpoint, `POST /quarantine/release` with
  `{"host": "<host>", "sbdf": "0000:05:00.0"}`, which returns a quarantined GPU to
  rotation. It has no authentication, so the coordinator refuses to start when the address
  (or any address a name resolves to) is not loopback (127.0.0.0/8 or `::1`); reach it from
  elsewhere through an SSH tunnel or `ecs execute-command`.

- `--agent-cmd` starts an agent as a child process and talks to it over its stdin and
  stdout: `fcvm fleet agent --stdio ...` locally, `ssh <host> fcvm fleet agent --stdio ...`
  for a remote host. Repeatable. An agent that exits is removed from the fleet (its
  slots leave the tiling in that event) and restarted after a backoff of 1 s doubling to
  30 s.
- `--state-file` keeps the state as JSON, rewritten atomically (temporary file, fsync,
  rename) at most once a second while it changes, and once more on shutdown; a restarted
  coordinator resumes from it (below). A file that does not parse stops the coordinator.

#### What a restart keeps

A coordinator that starts from a stored state (`State::resumed` in `fleet/core/src/state.rs`)
restores what it can and releases what was bound to the old process:

- Kept: the version, the scene (words, lights), the director, finished races, receipts, the
  action log, the per-address limits and cooldowns, quarantines and their reports, the hosts
  being replaced for a dead GPU, counters and potato mode's ladder and records.
- The open stop vote: kept with its votes when the stored offer is the open round's;
  otherwise the vote starts again. A stored vote may not have been answered (a coordinator
  that dies after the write and before the receipt goes); the page that resends the intent
  after reconnecting gets that vote's first receipt.
- A GPU claim: kept until it expires. A page proves it holds the claim with the claim's
  token. Its VM keeps running only on a host whose agent outlives the coordinator (an agent
  that dials in, or runs under its own service); an agent started with `--agent-cmd` is the
  coordinator's child and stops with it, taking its VMs, and the claim then comes back on its
  GPU's slot and is restored there anew. The claim waits for its host's agent to say
  hello (then it is back on that GPU's slot, under the slot id it had and at the generation
  the host runs, so nothing relaunches; hosts may come back in any order, and no other GPU
  takes that slot id while the claim waits, since agents key their VMs by slot id) and for its page to present the token with `resume_claim`, which it must do
  within 30 s of the restart or the claim ends and the GPU returns to the pool. A page that
  comes back late (past the direct seats) is refused the resume, since it holds no direct
  token to view the GPU with, and the claim ends at the deadline. A claim that
  borrowed a wall tile counts toward `--max-borrowed` while it waits. A claim whose
  time ran out while the coordinator was down ends then.
- Released: a borrowed phone, Windows sandbox or Minecraft server. These carry no token, so
  no page that reconnects can show it held one; each ends as it would when its viewer left
  (a sandbox or server is reset when its host is back, and the cooldown runs from the
  restart). The page sees the borrow gone from the snapshot.
- Released: a race the restart interrupted. Its times are the coordinator's sightings of each
  tile's first frame, and those during the restart were not seen, so it cannot finish with a
  true time. It leaves the race list; its tiles keep running.
- Rebuilt: hosts, slots, viewers and the layout, as agents say hello and pages reconnect.
- `--race-every` (also `FLEET_RACE_EVERY`) is the owner's race cadence; without it races
  run only on `restart_now`.
- `--turnstile-secret` and `--turnstile-site-key` (also `FLEET_TURNSTILE_SECRET`,
  `FLEET_TURNSTILE_SITE_KEY`) turn on Turnstile verification ("Turnstile" above): the site key
  goes out in each hello, and a `verify` token is checked with
  `POST https://challenges.cloudflare.com/turnstile/v0/siteverify` (the secret, the token
  and the client address). `--turnstile-secret-id` (also `FLEET_TURNSTILE_SECRET_ID`) reads
  both from a Secrets Manager secret instead (a name or ARN, read in `--secrets-region`), JSON
  with the keys `FLEET_TURNSTILE_SITE_KEY` and `FLEET_TURNSTILE_SECRET`; the coordinator does
  not start when it cannot read it. Production's is `fcvm-fleet/prod/turnstile`. With
  neither, verification is off. A siteverify call that fails (not a refusal) is logged at warn
  with `marker=turnstile-siteverify-error`.
- `--access-team-domain` (also `FLEET_ACCESS_TEAM_DOMAIN`) makes the coordinator verify
  Cloudflare Access tokens itself, with the keys the team publishes at
  `https://<team domain>/cdn-cgi/access/certs` (kept an hour, read again early for a key id
  it does not hold, at most every 10 s). `--access-aud` (also `FLEET_ACCESS_AUD`, comma
  separated) lists the Access applications a `/live` token may be for: such a request is
  verified for Turnstile, and with `--access-viewer-address` only a verified service token sets
  the viewer address. `--agent-access-aud` (also `FLEET_AGENT_ACCESS_AUD`) lists the
  applications an `/agent` token must be for (above). The team domain needs at least one of
  the two.
- `GET /healthz` answers `ok`.
- `GET /power` answers `{"power": "asleep"}`, `"waking"` or `"awake"` (`null` before the
  coordinator has a state), never cached. It is not a viewer: it wakes nothing and counts as no
  arrival. The release check reads it before each join, so that it does not wake a fleet that
  fell asleep (`stage-smoke.py --unless-asleep`).
- `/live?unless_asleep=1` does not wake the fleet: its join is refused while the fleet sleeps,
  and the socket is closed with code `4000` (reason `asleep`), after `hello` and with no
  `admission`; no seat is given or taken for it. A connection that joins later, through
  `verify`, is closed with the same code. The release check sends it on every connection, for
  a fleet that falls asleep after its `GET /power`.
- `/live` refuses a cross-origin browser with `403`: a request whose `Origin` is neither
  the coordinator's own (`Origin` naming the request's `Host`) nor one given with
  `--allowed-origin`. A request without `Origin` (not a browser) is served.
- `/live` refuses a socket with `503` (`Retry-After: 30`, body `too many connections from this
  network` or `the coordinator is full`) while its client holds 64 open sockets (an IPv4 address
  under carrier-grade NAT and an office's IPv6 /64 are both many people), or the coordinator holds 5,000 in all (about its memory's worth at
  about 160 KB a socket, docs/fleet/ARCHITECTURE.md), which is what bounds memory. A page
  holds one. The
  page does not read the status: a browser's WebSocket reports a refused handshake as a failed
  connection, so the page shows the connection as closed and tries again with its usual backoff.
- SIGTERM or SIGINT stops the coordinator after it has written the last state to
  `--state-file`; its agents' commands then end, and their VMs with them.

### Phones mode

`?mode=phones` on the page shows the phones instead of the wall (design:
`docs/fleet/ARCHITECTURE.md`, "Phones mode"). An agent started with `--phones N` runs phones
on the last N GPUs of its inventory and names them in its hello (`phones`, below); the
coordinator makes one phone per GPU, `phone-<n>`, apart from the wall's slots. A phone is
never a wall tile, never in a race, never given the wall's budget.

The snapshot's `state.phones` is absent with no phones, else:

```json
{"image_aspect": 1.125, "claim_secs": 120,
 "borrow": {"cap": 1, "lent": 1, "next_return_at": 1761134525000},
 "zoomed_out": false, "zoom_at": 1761134400000,
 "tiles": [{"id": "phone:1", "slot": "phone-1", "rect": {"x": 0, "y": 0, "w": 0.5, "h": 1}, "phase": "running",
            "actions": ["switch_screen", "rotate", "dark_mode", "dance", "wave", "gpu_benchmark", "restart_app", "open_browser", "open_app", "reboot_phone", "tap"],
            "front": "app",
            "frame_url": "wss://...", "borrowed": {"session": "phone-claim-3", "viewer": "v-12", "since": ..., "until": ...},
            "last_relaunch": {"clicked_at": ..., "by": "reboot:phone-claim-3", "first_frame_at": ..., "phases": {...}}, ...}]}
```

`tiles` are wall tiles' fields (`TileView`) laid out in the phones' own image: one row of up
to six, then rows of equal length, each phone `config.phone_aspect` wide for 1 high (Robot
Park's surface, 720 x 1280). `image_aspect` is that image's. A borrowed phone keeps its
place and its stream (`borrowed` names its viewer). `front` is the app in front, `app`
(Robot Park) or `browser`, as the actions the coordinator accepted for the phone's current
launch leave it (below). `last_relaunch` times the phone's last
restore from the click (or the wake) to the app's first stamped frame, as for a wall tile.

**Zooming out** (`phones_zoom`) is shared by every viewer, like the wall's scene. The
coordinator adds a key to every phone's scene (`chrome`: `{"t", "on"}`, a scene time 1 s
ahead, the newest 16), so every phone shows or hides its app's top and tab bars at the same
`t` (PROTOCOL "Phone app"); `zoomed_out` and `zoom_at` say which and since when, and the page
draws each phone in a phone body while zoomed out. A zoom already in effect commits and
changes nothing; a client changes it at most once every 2 s (`one zoom every 2 s; wait 1000
ms`); a fleet with no phones refuses it.

**Borrowing** (`claim_phone`): one phone per client address, at most `cap` lent at once
(`max_phones_lent`, default 2 or half the phones, the smaller), and after a phone comes back
its client waits `phone_claim_cooldown_secs` (60) to borrow again. A named phone must be
running its current launch and not lent; without a name the lowest-numbered such phone is
taken. Refusals name the rule: `one phone per client at a time`, `1 of 1 phones are already
lent; the next comes back in 28 s`, `your last phone was returned 1 s ago; borrow again in
59 s`, `phone-2 is lent to another viewer`, `phone-2 is not running`, `no phone can be lent
now: none is running and free`. The borrow ends after `phone_claim_secs`, on `release_phone`,
or when its viewer leaves; the phone is then restored from its snapshot
(`last_relaunch.by` `return:<session>`), so the next viewer finds it as every phone starts.

**Actions** (`phone_action`): only the viewer holding the phone, at most one a second (taps
have their own limit, below), and
only these names; anything else is refused (`args.action must be one of ...`) and nothing
reaches the phone. A phone also offers only what its host's agent lists in its hello (`phone_actions`), and
`reboot_phone`, which is the coordinator's own. Each phone tile lists its own (`actions`), and
an action its host does not list is refused (`phone-1's host does not support open_browser`)
before it reaches the assignment, which an agent without that name would skip whole:

| action | what the phone does | Robot Park's action (PROTOCOL "Phone app") |
|---|---|---|
| `switch_screen` | the app shows its other screen: the scene, or its info screen | `info`, then `scene` |
| `rotate` | portrait to landscape or back; a turned phone draws the whole image on its own | `scene`, then `rotate` |
| `dark_mode` | night or day on this phone | `scene`, then `dark` or `light` |
| `dance`, `wave` | the robots dance, or wave, on this phone | `scene`, then `dance` or `wave` |
| `gpu_benchmark` | the app's GPU benchmark; the result is on its info screen | `benchmark` |
| `restart_app` | the app in front exits and starts again (Robot Park, or the browser on www.nvidia.com) | `restart`, or none for the browser |
| `open_browser` | the phone's web browser comes to the front on https://www.nvidia.com/ and loads it again; while the holder's GPU mirror is open, the browser starts again instead (ARCHITECTURE.md, "The browser") | none |
| `open_app` | Robot Park comes to the front, on its scene tab; the page offers it only while the browser is in front (with Robot Park there it changes nothing) | `scene` |
| `reboot_phone` | the phone's VM is restored from its snapshot (`last_relaunch.by` `reboot:<session>`) | none |
| `tap` | a touch at `x`, `y` on the screen, while Robot Park is in front | none: adb's `input tap` |

**Taps** (`tap`) are the one action with arguments: `x` and `y`, fractions of the phone's
screen in its current orientation from its top left corner, each a finite number in [0, 1]
(`args.x must be between 0 and 1`, `args.y must be a number`); no other action takes them
(`args.x is only for tap`). A tap is refused unless the phone is running its current launch
(`phone-1 is not running`) with Robot Park in front (`taps reach the phone only in Robot Park;
phone-1 shows the browser`), and comes at most once every 200 ms from a holder (`one tap every
200 ms; wait 40 ms`), a limit of its own: taps and the other actions do not hold each other
back. `front` follows the accepted actions: `open_browser` puts the browser in front, every
action for Robot Park (`switch_screen` to `gpu_benchmark`, `open_app`) puts Robot Park there,
`restart_app` and `tap` change nothing, and every relaunch, a reboot or a return included,
starts the phone with Robot Park in front. A tap stays in the assignment for 3 s, not 30: one
that reaches the phone later would land on a screen the viewer no longer sees. The page sends
a tap for a click on the held phone's screen (its video or its GPU mirror), only on a phone
whose `actions` list `tap`.

The coordinator hands every action but `reboot_phone` to the phone's agent in the phone's
assignment (`phone.actions` below) for 30 s, numbered (`seq`) and tagged with the launch
they are for; the agent carries out each once with `phone.sh action <name>` in the phone's
container (`phone.sh action tap <x> <y>`, the point as two decimals with four places), which
sends the app the requests its name maps to (`switch_screen` asks the app which screen
it shows, since a tap on its tabs changes that too, and sends the other; `dark_mode`
remembers which it sent last; so each is a toggle). The agent drops a tap it reaches 3 s
into a batch of actions, behind a slow one. An action for Robot Park
brings it to the front first when the browser is there, and starts it again while the holder's
GPU mirror is open; after starting it again (this and `restart_app`), nothing more reaches the
app until its status shows a new process holding a scene (`scene_epoch_unix_ms`), 10 s at most. An action whose effect is drawn in the scene (`rotate`, `dark_mode`,
`dance`, `wave`) and `open_app` then show the scene tab, so the effect is not behind the info
screen. `open_browser` uses adb in the container and sends the app nothing; `open_app` uses
adb and sends the app `scene`. `tap` asks Robot Park its surface size
(`status`, which turns with the screen), maps the point to that pixel and runs `input tap`;
it fails, and nothing reaches the phone, when the container's own record says the browser is
in front.

### Potato mode

`?mode=potato` on the page shows the hot potato game (design: `docs/fleet/ARCHITECTURE.md`,
"Potato mode"). An agent started with `--potato-players N` runs up to N CPU-only player
VMs and says so in its hello (`potato_players`, below), with the ring's CPU allotment
(`potato_cpus`, from `--potato-cpus`, and `potato_confined`); the first such host to connect is
the potato host. When it goes, another connected host with players becomes the potato host, one
whose players' snapshot is ready first. The ball goes from player VM to player VM and never through the
coordinator; the coordinator reads what the agent reports, checks every player's proof,
and keeps the ladder.

Intents:

| name | args | effect |
|------|------|--------|
| `potato_faster` | `{}` | the hold the ball carries, less a fifth, from the players' next throws (`round.pace_ms`); one per client every 2 s; refused without a round or at the floor |
| `potato_restart` | `{}` | the current size starts again 1 s later, without a record; one per client every 10 s, and refused in a round's first 10 s |

The snapshot's `state.potato` is absent until a host has run players, else:

```json
{"size": 4, "colours": 12, "capacity": 96, "cpus": 8, "confined": true, "host": "<host name>",
 "next_round_at": null,
 "ladder": [{"size": 2, "record_pace": 0.84, "record_pace_at": 1762317000000, "record_prev_pace": null,
             "rounds": 3,
             "broke": {"reason": "not_listening", "player": 1, "thrower": 0, "seq": 11, "lap": 5,
                       "hold_ms": 1182, "stage": "waking", "stage_ms": 90.0, "listening_after_ms": 84.0,
                       "cause": "waking", "cause_ms": 84.0, "pace": 0.84,
                       "sleep_stages": {"prepare_ms": 17.6, "pause_ms": 0.5, "save_ms": 74.5, "disk_ms": 114.7, "stop_ms": 106.7},
                       "wake_stages": {"restore_ms": 352.0, "ack_ms": 201.0, "listen_ms": 355.3},
                       "at": 1762317000000, "round": 7, "size": 2, "detail": "player 1 was waking when player 0 threw (1 tries in 100 ms: connection timed out)"}},
            {"size": 4, "record_pace": null, "record_pace_at": null, "record_prev_pace": null,
             "broke": null, "rounds": 0}],
 "round": {"id": 8, "size": 4, "ring": [0, 1, 2, 3], "started_at": 1762317005000, "seq": 6, "lap": 1,
           "hold_ms": 599, "start_hold_ms": 666, "min_hold_ms": 2, "flight_ms": 100, "pace_ms": null,
           "turnaround_ms": 1797, "holder": 2, "last_catch_at": 1762317009100,
           "flight": {"from": 2, "to": 3, "at": 1762317009700}, "best_lap_hold_ms": 666,
           "pace": 1.5, "best_pace": 1.5,
           "laps": [{"lap": 0, "pace": 1.5, "hold_ms": 666, "cpus_peak": 3, "cpus_busy": 1.42}],
           "cpus_in_use": 3, "cpus_peak": 3, "cpus_busy": 1.42, "asleep": 1, "lead": 2,
           "slowest_wake_ms": 355.3,
           "cpu_slots": [{"player": 2, "phase": "ball"}, {"player": 3, "phase": "waking"},
                         {"player": 1, "phase": "saving"}]},
 "players": [{"player": 0, "colour": 5, "counter": 31, "phase": "asleep", "since": 1762317009400,
              "last_sleep_ms": 330.1, "last_wake_ms": 355.3, "cpu_wait_ms": null,
              "ready_margin_ms": 212.0}],
 "records": {"fastest_cycle_ms": {"value": 650.0, "size": 2, "player": 0, "at": 1762317000000},
             "longest_round": {"value": 151.0, "size": 64, "player": null, "at": 1762317000000}},
 "last_drop": {...}}
```

- `ladder`: the sizes being played, smallest first, each with its record and what ended its
  latest round (`broke`). The sizes come from the potato host's hello: 2 x `cpus`, doubling
  while below its players, then its players (8 CPUs and 96 players: 16, 32, 64, 96); from an
  agent that reports no allotment, the configured sizes it can run. `record_pace` is the
  fastest measured pace, in catches per second, a round of that size held for one full lap
  on `cpus` CPUs, `record_pace_at` when, and `record_prev_pace` the record that stood when
  the round that set it began (null until a record of that size has been beaten: a size's
  first record replaces nothing). Kept in the state file across a coordinator restart, with
  `records`, `last_drop` and the size being played (`size`). A ladder belongs to its
  allotment: a host that connects with another `cpus` gets its own, and the earlier one is
  kept for a host with that allotment. `record_hold_ms` and `record_at`, which older
  coordinators sent, are gone: a hold is not a pace, and none is shown as one.
- A round starts near where the pace last outran its size: `round.start_hold_ms` is 1.5
  times the median hold of the size's last five drops with a `cause` of `waking`, `cpu_wait`
  or `saving` for the size's first round since the host connected, 1.25 times for its later
  ones, and the configured start for a size with no such drop. It is at least what the
  latest such drop of any size asks for: 1.25 times the hold it happened at, or 1.5 times
  when it was in its round's first lap. It is never above the configured start.
- `round`: the round being played, or null between rounds (`next_round_at` says when the
  next starts). `hold_ms` is the hold the ball carries now; `turnaround_ms` is (size - 1)
  holds, the time a player has between its throw and its next catch to sleep and wake.
  `flight` is the ball in the air (thrown by `from` to `to` at `at`), null once caught.
  `flight_ms` is the most a thrower retries for; a thrower that reports its hold (`hold_us`,
  below) retries for that hold when it is shorter. `pace` is catches per second over the last
  completed lap, measured: the lap's catches divided by the time from the catch before its
  first to its last, by the host agent's stamps of the catch reports (lap 0: its last catch
  minus its first, over size - 1 catches); null before a lap completes, and never computed
  from the hold. The stamps are the agent's monotonic ones (`mono_us`, below) when every
  catch of the lap has one, and its wall clock (`at`) otherwise. A lap cannot have taken
  less than the holds its catchers kept: one whose monotonic stamps span less than all of
  them (less 1 ms), or whose wall stamps span less than nine tenths, was read late or in a
  burst and did not happen at that speed. Its `pace` is null, it sets no record and is not
  the round's best, and a page does not draw it. `best_pace` is the
  fastest of the round's laps, and `laps` the completed laps, oldest first, at most the last
  60, each with its pace (null as above) and the longest hold a catch of it carried.
  A page that does not know `pace`, `best_pace` or `laps` ignores them, and one that does
  shows nothing for a field that is null or absent (an older coordinator sends none).
- `cpus` is K, the CPU allotment of the host that played the ladder last: its agent never has
  more than K machines not asleep. `confined` says whether those machines, and the fcvm
  commands that save and restore them, run in a cpuset of exactly K host CPUs (true), or
  are only counted (false: a page says "CPU slots", not "CPUs"). Both are null from an agent
  that reports no allotment, and both stay after the host disconnects, as the ladder does.
- The round's CPU fields are the agent's own count, taken when it read the latest catch, so
  they move once per catch: `cpus_in_use` (machines not asleep: awake, waking, booting, or
  going to sleep until the save has finished and the process has exited), `asleep` (the
  ring's players asleep; one whose wake waits for a CPU is asleep), `lead` (how many catches
  ahead of the ball a wake is asked for), `slowest_wake_ms` (over the agent's 30 s window)
  and `cpu_slots`: one entry per machine not asleep, so as many as `cpus_in_use`, each with
  its `phase`, `ball` (caught and not yet thrown), `ready`, `waking`, `saving` or `booting`,
  in that order and in ring order within a phase. `cpus_peak` is the most in use at any
  instant of the last completed lap, and `cpus_busy` the host CPUs the ring's cpuset used on
  average over it (`cpu.stat`), null unless `confined`. Each of `laps` carries its own
  `cpus_peak` and `cpus_busy`. All are null before the first catch (the lap ones before the
  first lap) and from an agent without an allotment; a page shows nothing for a null or
  absent field, never zero.
- A player's `cpu_wait_ms` is how long its latest wake waited for a free CPU (null: it did
  not wait), and `ready_margin_ms` how long before the throw to it began it was ready at its
  latest catch (negative: the thrower waited; null for a round's first catch).
- `snapshot`: `{"step": "boot", "at": 1762317000000}` while the host makes the snapshot every
  player starts from (`step` as in `potato_snapshot`; `at` is when the step started), so no
  player can run yet; null after that.
- `host`: the potato host, by its agent's name (as a tile's `host`); null while none is
  connected. The viewer-path smoke attributes its potato probe to it for the image release
  gate.
- `players`: each player's colour (an index into `colours`), its catch count, and what the
  agent is doing with it: `awake`, `sleeping` (from its throw until its snapshot is written
  and its VM has exited), `asleep`, `waking` or `failed`.
- `records.fastest_cycle_ms.value` is ms; `records.longest_round.value` is a count of
  verified catches. Every time in `state.potato` (`at`, `since`, `started_at`,
  `last_catch_at`, `flight.at`) is the coordinator's clock: it stamps an agent's report
  when it reads it, and keeps the host's own stamp only for durations.
- A drop's `reason` is `not_listening` (the catcher did not accept within the flight
  window; `stage` is what it was doing: `asleep`, `sleeping` or `waking`, for `stage_ms`),
  `proof` (a catch or a wake whose colour, counter or chain is not the step of the last
  verified ones), `<stage>_failed` for an agent's `failed` report (`boot_failed`,
  `sleep_failed`, `wake_failed`, `kickoff_failed` today; a page shows any such value),
  `deadline` (no catch reported by the hold plus the flight plus 3 s) or `host_gone`.
- A drop's `cause` is what was measured, or null: `waking` (the catcher's wake was not
  finished in time; `cause_ms` is how late it was, null until the agent reports it a moment
  later), `cpu_wait` (its wake waited for a free CPU; `cause_ms` is how long), `saving` (it
  was still going to sleep from its last throw; `cause_ms` is how long that had run) or
  `proof` (no `cause_ms`). `cpu_wait_ms` is how long the catcher's wake waited for a free
  CPU, whatever the cause, null when it did not wait. Between `waking` and `cpu_wait` the
  wait decides when it is more than half of the lateness; a wake that had not started is
  `cpu_wait`; and until the lateness is known, a wake that waited longer than it has run
  is `cpu_wait`. So a `cause` can change once, from `waking` to `cpu_wait` or back, when
  the lateness arrives. A catcher whose wake was reported less than a flight window before
  the drop was read (`stage` is then `awake`) is `waking` or `cpu_wait` by the same rule.
  Every other drop has a null `cause`, and a page shows its `reason`. `pace` is the pace of
  the last completed lap when the ball dropped, null if none had completed.

### Windows mode

`?mode=windows` on the page shows disposable Windows sandboxes (design:
`docs/fleet/windows-sandboxes.md`). An agent started with `--windows N` on an x86_64 host runs
N CPU-only Windows VMs and says so in its hello (`windows`, below); the coordinator makes one
sandbox per VM, `win-<n>` (numbered fleet-wide, lowest free first), apart from the wall's
slots and the phones. A sandbox is never a wall tile, never in a race, never given the
budget. Every sandbox is a Cloud Hypervisor clone of its host's gold snapshot: one idle,
logged-on desktop of the host's Windows image.

The snapshot's `state.windows` is absent with no sandboxes, else:

```json
{"label": "Windows Server 2025 evaluation, for demonstration only",
 "image_aspect": 7.111111111111111, "claim_secs": 120,
 "borrow": {"cap": 2, "lent": 1, "next_return_at": 1761134525000},
 "image": {"id": "3f9c0a1b2c4d", "edition": "Windows Server 2025 Datacenter Evaluation (Desktop Experience)",
           "build": "26100.1742", "installed_at": "2026-11-07T10:00:00Z", "eval_expires": "2027-05-06T10:00:00+00:00",
           "age_days": 12, "warning": null, "refused": null, "gold": "ready", "gold_error": null},
 "last_reset_all": {"clicked_at": 1761134400000, "by": "viewer:v-3", "sandboxes": 4},
 "tiles": [{"id": "win:1", "slot": "win-1", "rect": {"x": 0, "y": 0, "w": 0.25, "h": 1}, "phase": "running",
            "actions": ["start_menu", "notepad", "explorer", "task_manager", "about", "terminal", "close_all", "reset"],
            "frame_url": "wss://...", "borrowed": {"session": "windows-claim-3", "viewer": "v-12", "since": ..., "until": ...},
            "last_relaunch": {"clicked_at": ..., "by": "reset_all", "first_frame_at": ...,
                              "phases": {"restore_ms": 2100, "connect_ms": 900, "first_frame_ms": 300, "desktop_ms": 120, "total_ms": 3500}}, ...}]}
```

`tiles` are wall tiles' fields (`TileView`) laid out in the sandboxes' own image: one row of
up to four, then rows of equal length, each sandbox 16:9 (its desktop, 1280 x 720).
`image_aspect` is that image's. A tile's `phase` is the agent's (`restoring`, `connecting`,
`running`, `failed`; `relaunching` until the agent reports the new launch, `pending` before
its first report). `last_relaunch` times the sandbox's last restore from the click to the
first frame of its desktop: `first_frame_at` is the bridge's desktop time
(`desktop_at`, below), kept between the click and the coordinator's read of the report, so a
host clock ahead of the coordinator's cannot put it after the report or before the click.
`label` is the evaluation notice the page shows once, in its header. `image` is the Windows image of
the first host (by name) that reported one (`windows_image`, below): its manifest, its age in
whole days, `warning` from 150 days after its installation, `refused` once the agent refuses
to start sandboxes from it (170 days old, or within 7 days of its evaluation's expiry), and the
gold snapshot's state, `building`, `ready` or `failed` (`gold_error` says why).
`last_reset_all` is the last committed `windows_reset` of every sandbox, with how many it
reset.

Intents:

| name | args | effect |
|------|------|--------|
| `windows_reset` | `{"slot": "win-2"}` or `{"all": true}` | the sandbox (or every sandbox) is restored from the gold snapshot: its generation moves, timed from the click (`last_relaunch.by` `viewer:<id>`, or `reset_all` for all) |
| `claim_windows` | `{"slot": "win-2"}` or `{}` | borrow a sandbox (below) |
| `release_windows` | `{"claim": "windows-claim-3"}` or `{}` | give it back |
| `windows_action` | `{"action": "notepad", "claim": ...}` | one fixed action on the borrowed sandbox (below) |

**Resets.** `windows_reset` of one sandbox is limited per client as the wall's `relaunch`
is (`one reset per 2 s per client`, `relaunch_interval_ms`); reset all, at most once every 10 s
per client (`one reset all per 10 s per client`), resets every sandbox that is not lent and
not on a draining host. A lent sandbox is refused (`win-2 is lent to a viewer`), and so is a
sandbox on a draining host (`win-2 is on a draining host`), a name that is no sandbox (`no
sandbox "win-9"`), args with both or neither of `slot` and `all` (`args must name a slot or
say all`), a reset all with nothing to reset (`no sandbox can be reset now`), and every reset
while the fleet sleeps (`the hosts are asleep`).

**Borrowing** (`claim_windows`) follows `claim_phone`'s rules: one sandbox per client
address, at most `cap` lent at once (`max_windows_lent`, default 2 or half the sandboxes,
the smaller), and after a sandbox comes back its client waits
`windows_claim_cooldown_secs` (60) to borrow again. A named sandbox must be running its
current launch and not lent; without a name the lowest-numbered such sandbox is taken.
Refusals name the rule: `one sandbox per client at a time`, `1 of 1 sandboxes are already
lent; the next comes back in 28 s`, `your last sandbox was returned 1 s ago; borrow again in
59 s`, `win-2 is lent to another viewer`, `win-2 is not running`, `no sandbox can be lent now:
none is running and free`. A broadcast-only viewer is refused before the state sees the
intent, as for `claim_phone`. The borrow ends after `windows_claim_secs` (120), on
`release_windows`, or when its viewer leaves; the sandbox is then reset
(`last_relaunch.by` `return:<session>`), so the next viewer finds the snapshot's idle desktop.

**Actions** (`windows_action`): only the viewer holding the sandbox, at most one a second
(`one action a second; wait 500 ms`), and only these names; anything else is refused
(`args.action must be one of start_menu, notepad, explorer, task_manager, about, terminal,
close_all, reset`) and nothing reaches Windows. No intent carries a point, a key or text:
there is no free input of any kind, and any argument but `action` and `claim` is refused
(`args.text is not accepted`). A sandbox offers only what its host's agent lists in its
hello (`windows_actions`), and `reset`, which is the coordinator's own; an action the host does
not list is refused (`win-1's host does not support terminal`).

| action | what the sandbox does |
|---|---|
| `start_menu` | opens the Start menu |
| `notepad` | opens Notepad with a fixed line naming the sandbox and its restore time |
| `explorer` | opens File Explorer on This PC |
| `task_manager` | opens Task Manager on its Performance tab |
| `about` | opens `winver` (edition, build, evaluation expiry) |
| `terminal` | opens PowerShell running `Get-ComputerInfo` for the OS fields |
| `close_all` | closes every window the actions opened |
| `reset` | the sandbox is restored from the gold snapshot (`last_relaunch.by` `reset:<session>`) |

The coordinator hands every action but `reset` to the sandbox's agent in its assignment
(`windows.actions` below) for 30 s, numbered (`seq`) and tagged with the launch they are for;
the agent posts each once to the sandbox's bridge (`POST /action {"name": "<action>"}`, with
the scene token as the bearer token), which sends its fixed input sequence over Remote
Desktop.

### Minecraft mode

`?mode=minecraft` on the page shows Minecraft servers (design: `docs/fleet/minecraft.md`). An
agent started with `--minecraft N` runs N Pumpkin VMs and says so in its hello (`minecraft`,
below); the coordinator makes one server per VM, `mc-<n>` (numbered fleet-wide, lowest free
first), apart from the wall's slots, the phones and the Windows sandboxes, and keeps a
server's name across a hello that keeps its index. A server is never a wall tile, never in a
race, never given the budget. Every server is an fcvm clone of its host's gold snapshot: one
Pumpkin server with its world loaded and its bots joined.

The snapshot's `state.minecraft` is absent with no servers, else:

```json
{"server": "Pumpkin 3ea7d281 (Java Edition 26.3)",
 "image_aspect": 2.0, "claim_secs": 120,
 "borrow": {"cap": 2, "lent": 1, "next_return_at": 1761134525000},
 "last_reset_all": {"clicked_at": 1761134400000, "by": "viewer:v-3", "servers": 4, "back": 4, "took_ms": 6120},
 "last_fork": {"from": "mc-1", "to": "mc-2", "clicked_at": 1761134410000, "by": "viewer:v-5",
               "first_chunk_at": 1761134412300, "snapshot_ms": 640, "restore_ms": 1100, "total_ms": 2300},
 "tiles": [{"id": "mc:1", "slot": "mc-1", "rect": {"x": 0, "y": 0, "w": 0.25, "h": 0.5}, "phase": "running",
            "frame_url": "wss://mc-1-<token>.<subzone>/view", "join": "mc-1-<token>.<subzone>",
            "forked_from": null,
            "borrowed": {"session": "minecraft-claim-3", "viewer": "v-12", "since": 1761134400000, "until": 1761134520000},
            "last_relaunch": {"clicked_at": 1761134400000, "by": "reset_all", "first_frame_at": 1761134401900,
                              "phases": {"restore_ms": 410, "first_chunk_ms": 1900, "total_ms": 1900}}, "...": "TileView's other fields"}]}
```

`tiles` are wall tiles' fields (`TileView`) laid out in the servers' own image: one row of up
to four, then rows of equal length, each tile square (the map is 128 x 128 columns);
`image_aspect` is that image's. `frame_url` is the tile's view socket ("Minecraft tile",
below): the agent's URL, or with published names the launch's name under the subzone with the
path `/view` (`mc-<n>-<token>`, as `slot-<n>-<token>` names a slot's frames). `frame_url_v4` is
the same view socket over the host's IPv4 address on 443, through the host's IPv4 front
(`mc-<n>-<token>-v4`, "The IPv4 front"), null when the agent reports no IPv4 path. The Java
Edition game port (25565, IPv6 only) is not part of the front; the page picks the family as it
does for every stream (IPv6 first, IPv4 when IPv6 does not connect). A lent server
keeps its `frame_url`: everyone watches it, and only its driver drives it. `join` is the host
name Java Edition players connect to (port 25565): the frame URL's host when the URL is
`wss://` on a DNS name, else null (an IP literal, or a plain `ws://` URL). A tile's `phase` is
the agent's (`restoring`, `forking`, `running`, `failed`; `relaunching` until the agent reports
the new launch, `pending` before its first report). `last_relaunch` times the server's last
restore from the click to its first chunk (the restored tile answering with its map, a chunk and
every bot connected; a restore keeps the bots' connections): `first_frame_at` is the
report's `first_chunk_at` (below), kept between the click and the coordinator's read of the
report, as a sandbox's desktop time is; a launch nobody clicked starts `total_ms` before it.
`phases` are the report's `timings`. `server` is the first host's (by name) `minecraft_server`
from its hello. `forked_from` names the server whose running world the current launch is a copy
of, null for a launch from the gold snapshot; it is cleared by the server's next launch.
`last_fork` is the last fork whose copy reached `running`, with the agent's times:
`first_chunk_at` the copy's first chunk (kept as `first_frame_at` is), `snapshot_ms` the
source's `fcvm snapshot create`, `restore_ms` the copy's `fcvm snapshot run` until its view
answered, `total_ms` the click to the copy's first chunk. `last_reset_all` is the last committed
`minecraft_reset` of every server, with how many it reset, and the coordinator's count of it:
`back`, how many of those servers are back on the launch the reset began (a server reset again
before that is never counted, nor one the reset did not touch), and once one is, `took_ms`, the
click to the first chunk of the last of them. Both are absent from a record written before the
coordinator counted.

Intents:

| name | args | effect |
|------|------|--------|
| `minecraft_reset` | `{"slot": "mc-2"}` or `{"all": true}` | the server (or every server) is restored from the gold snapshot: its generation moves, timed from the click (`last_relaunch.by` `viewer:<id>`, or `reset_all` for all) |
| `minecraft_fork` | `{"slot": "mc-2"}` | the server's running world is copied into the next server on its host (below) |
| `claim_minecraft` | `{"slot": "mc-2"}` or `{}` | borrow a server to drive its first bot (below) |
| `release_minecraft` | `{"claim": "minecraft-claim-3"}` or `{}` | give it back |

Each intent takes only the arguments in its row; any other is refused (`args.keys is not
accepted`), as are a `slot` that is not a string (`args.slot must be a server id`) and an `all`
that is not a boolean (`args.all must be true or false`).

**Resets** follow `windows_reset`'s rules and wording, with `server` for `sandbox`: one per 2 s
per client (`one reset per 2 s per client`, `relaunch_interval_ms`), reset all at most once
every 10 s per client (`one reset all per 10 s per client`) and of every server that is not lent
and not on a draining host. Refused: a lent server (`mc-2 is lent to a viewer`), one on a
draining host (`mc-2 is on a draining host`), a name that is no server (`no server "mc-9"`),
args with both or neither of `slot` and `all` (`args must name a slot or say all`), a reset all
with nothing to reset (`no server can be reset now`), and every reset while the fleet sleeps
(`the hosts are asleep`). A reset of a fork's target before its copy runs drops the fork: the
server restores from the gold snapshot.

**Forks** (`minecraft_fork`): the source must be running its current launch (`mc-2 is not
running`); a lent source is allowed and is not touched. The target is the next server after it
on the same host, in index order and wrapping, that is running its current launch, not lent and
not on a draining host (`no server on mc-2's host can take a copy`). The target's generation
moves with `fork` set to the source in its assignment, `last_relaunch.by` is `fork:<source
slot>`, and `forked_from` is the source until the target's next launch. The assignment carries
`fork` for that generation only, and no longer once the agent reports it running: a copy that
later fails is relaunched from the gold snapshot. One fork per 10 s per client (`one fork per 10
s per client`), a name that is no server is refused (`no server "mc-9"`), and nothing forks
while the fleet sleeps (`the hosts are asleep`). The coordinator logs each fork at target
`fcvm::fleet::minecraft`: when it is asked for, and when its copy runs (with the times above)
or the fork ends before that (the target's generation moved on, or its host left).

**Borrowing** (`claim_minecraft`) follows `claim_windows`'s rules and wording with `server` for
`sandbox`: one server per client address (`one server per client at a time`), at most `cap`
lent at once (`max_minecraft_lent`, default 2 or half the servers, the smaller: `2 of 2 servers
are already lent; the next comes back in 26 s`), and after a server comes back its client waits
`minecraft_claim_cooldown_secs` (60) to borrow again (`your last server was returned 1 s ago;
borrow again in 59 s`). A named server must be running its current launch, not lent and not on
a draining host (`mc-2 is not running`, `mc-2 is lent to another viewer`, `mc-2 is leaving the
fleet`); without a name the lowest-numbered such server is taken (`no server can be lent now:
none is running and free`). A claim while the fleet sleeps is refused (`the GPUs are asleep`),
and a broadcast-only viewer is refused before the state sees the intent, as for
`claim_windows`. The borrow puts its viewer in the server's assignment (`driver`, with
`driver_until`, the borrow's end), which the agent gives the tile, and the tile accepts drive
messages on the view socket only from a socket whose direct token names that viewer. The
borrow ends after `minecraft_claim_secs` (120), on `release_minecraft` (`this viewer holds no
server`, `"minecraft-claim-1" is not this viewer's server`), or when its viewer leaves; the
server is then reset (`last_relaunch.by` `return:<session>`). A server lent when its host
leaves or the coordinator restarts is reset when its host reports it again, and stays owed
that reset until its fresh launch reports running, as a sandbox does. There is no drive intent:
keys go from the page to the tile.

#### Many servers: the field and the status rows

A snapshot that listed every server of a large fleet as a tile would be large and would be sent
again at every restore: measured with `make fleet-snapshot-size`, 512 servers on one host made
a snapshot of 271,732 bytes (525 a server). So:

- **`tiles` lists at most 16 servers** (`fleet_core::minecraft::TILES_LISTED`) once the fleet
  runs more: the first 16 by number and every lent one (its holder's page needs its borrow), laid
  out in an image of their own (`rect`, `image_aspect`), with their ids unchanged (`mc:<k>`, k
  the server's place among all of them). A fleet of 16 or fewer is listed whole, as before.
- **`field`** (absent with 16 servers or fewer) names every server:

  ```json
  "field": {"servers": 512,
            "hosts": [{"key": "3f9a0c2b7d1e", "servers": [1, 2, 3, "..."],
                       "frames": {"prefix": "wss://mc-", "suffix": ".mc.example.test/view",
                                  "names": ["1-abcdefgh", null, "3-zyxwvuts", "..."]},
                       "frames_v4": {"prefix": "...", "suffix": "...", "names": ["..."]}}]}
  ```

  A host's `servers` are its servers' numbers (`mc-<n>`) in the order of its status rows.
  `frames` is each one's view URL (`frame_url`): `prefix + name + suffix`, null for a server with
  none now; `frames_v4` the same for `frame_url_v4`, absent when no server has one. `key` is a
  hash of the host's name, never the name. The field holds no state of any server, so a restore
  changes it only when the server's URL changes. With it, the 512-server snapshot is 15,810
  bytes.
- **Status rows** carry the servers' state, outside the snapshot. A page that shows Minecraft
  mode says so in its `visibility` message (`"minecraft": true`; absent or false for every other
  page), and is then sent, for each host, about once a second:

  ```json
  {"type": "minecraft_status", "host": "3f9a0c2b7d1e", "received_at": 1761134400310,
   "t": 1761134400000, "rows": "<base64>", "cpus": 192, "busy": 98.7,
   "mem_total_mib": 385024, "mem_used_mib": 20480}
  ```

  `rows` is 8 bytes for each of the host's servers, in the order of `field.hosts[].servers`:
  the phase (0 nothing yet, 1 restoring, 2 forking, 3 running, 4 failed), ticks per second
  times ten (255: none), players (255: none), a zero, then two little-endian 16-bit numbers:
  seconds since this launch's first chunk, and the launch's milliseconds to that chunk (65535:
  none; a larger value is 65534). "None" is what the host did not read, and a page draws
  nothing for it, never a zero. A server with phase 0 beside others with a phase waits for its
  turn: a host restores a few at a time. `t` is the host's clock. `cpus`, `busy` (CPUs busy over
  the last second) and the memory figures (`MemTotal`, and `MemTotal` less `MemAvailable`) are the
  whole host's, whatever else it runs. For an agent in a container they are the container's own
  (its cgroup's CPU time, its limit, and its memory without the page cache), because the rest of
  that machine is somebody else's. Each is absent when the agent could not read it. A page whose
  rows are not 8 bytes for each server of the host in its snapshot ignores them. The messages
  are no part of the state: they move no version, nothing stores them, and a page that asks
  later gets each host's latest at its next report. A page from before them sends no
  `minecraft` and is sent none (it would refuse a message type it does not know).

  Rows are a reading, and an old reading is none. `received_at` is the coordinator's clock when
  the report reached it; rows older than 5 s (`STATUS_EXPIRE_MS`, five missed reports) are
  sent to no page, and a page that holds them shows their servers as not reported, never as
  they last were. A host whose last server is unassigned sends one report with every row's phase
  0 and then none. The coordinator takes a report only from the host's current
  connection and only when `rows` is base64 of whole rows for no more servers than the host's
  hello said it runs; anything else is dropped. It takes them no closer together than 500 ms
  (an agent sends one a second): of those that come sooner it keeps the latest and takes it
  when the 500 ms end, so a host's last report is not lost.

#### Agent messages (Minecraft mode)

- Hello: `minecraft` (the servers the host runs, 0 or absent for none) and `minecraft_server`
  (a name and version for the header, e.g. `Pumpkin 3ea7d281 (Java Edition 26.3)`).
- Assignment: a server's `AssignSlot` has `minecraft` set and `sbdf` empty, `rect` null:
  `{"index": 0, "clicked_at": 1761134400000, "fork": {"slot": "mc-1", "index": 1} | null,
  "driver": "v-12" | null, "driver_until": 1761134520000 | null}` (absent fields are null).
  `index` is the server's place among the host's; `clicked_at` the click that asked for this
  generation, when one did; `fork` the server (and its index on the same host) whose running
  world this generation copies.
- Slot report: as a sandbox's, with the `mc-<n>` id, `phase` one of the above, `frame_url` the
  view socket, `timings` with `restore_ms`, `first_chunk_ms`, `total_ms` and for a fork
  `snapshot_ms`, and `first_chunk_at` (Unix ms, host clock) with `running`.
- Status rows: about once a second, a health report whose `id` is `minecraft` and whose
  `minecraft` field is the status message above without its `type` and `host`
  (`{"type": "health", "id": "minecraft", "fps": 0, "minecraft": {"t", "rows", "cpus", "busy",
  "mem_total_mib", "mem_used_mib"}}`). The agent asks each running server's `/health` (64 at a
  time, 400 ms each; one that does not answer has no tick rate in that row) and reads
  `/proc/stat` and `/proc/meminfo`. It rides in a health report because the coordinator closes
  an agent's connection on a message it cannot parse: a coordinator from before the field reads
  it as a health report for a slot it does not have, and drops it.

### Pages mode

`?mode=pages` ("One VM per page"). A renders host renders a fixed set of web pages from a local
replay on two sides at once, each on its own equal set of pinned CPUs: `fcvm` (every render
restores a new microVM running Chromium and discards it) and `kitesurf` (Kitesurf engines on
workerd). Each side searches for the number of renders in flight its CPUs carry. Every figure
is measured on the host from completed renders. Screenshots and per-render events go from the
host to the page on the host's frame socket ("The frame socket", below); the coordinator carries
the summary below.

**The search.** A side takes each page's render time at one render in flight as its baseline.
Then the renders in flight double (1, 2, 4, up to the side's most) until a level spikes: render
time over 1.25 times the baseline, more than 0.15 of the time with a task waiting for a CPU, or
a failed render. The first spike on a doubled step goes back to the last level that held and
climbs from there by one; after going back, the dwell is measured once a render has ended at
the new level, so the renders still over it do not count against it. A level that spikes on a
step of one sends the side back to the level below, its limit (half the level on a failure),
which it holds for five minutes before trying one more. A stop and a start, or a host started
on another snapshot or engine build, searches from nothing.

**After an overlay change** (set, transform, clear, expiry) each side renders every page it
renders once, all at once up to its most in flight, so the tiles show the change soon. Those
renders count toward nothing in the search. The side then goes on at its level, phase, limit,
curve and hold. A page whose refresh render fails is
left to the rotation. Another change starts another pass.

A dwell is a sum over the time a side renders the pages as captured: its render times, its
time, its CPU pressure and its completed renders add up over those stretches, and it ends and
is judged as a dwell in one piece would be (every page has its renders, or 90 s). While a side's
pages carry other content, a refresh pass runs, or the renders over a level drain, nothing is
added and nothing is decided but a failed render, which still backs off. So a side raises no
level and gets no curve point under an overlay, a set and a clear in turn only slow it down,
and visitors who keep other content up without a break hold it where it is: a side that has no
baseline yet stays at one in flight until they stop (an overlay goes two minutes after its last
change). A side takes its baseline again, after the other side found its limit, once the pages
have been plain for 90 s; an overlay that lands in that baseline sends the side straight back
to its level, to hold, and the baseline is taken later.

`state.renders` is absent while no host runs the mode. With one:

| field | what |
|-------|------|
| `host` | the host's name |
| `pages` | `[{"id", "url"}]`, the wall's tiles in order; `url` is the live site the tile's name links to |
| `cpus`, `confined` | the pinned CPUs of each side, and whether each side runs in a cpuset of exactly that many |
| `build` | what runs, by name, for the `Setup` lists (absent when empty) |
| `report`, `report_at` | the host's last report as it sent it (below), and when the coordinator received it; absent before the first |
| `draining` | true once the host reported a spot interruption notice; absent otherwise |
| `frame_url`, `frame_url_v4` | the host's frame socket and its IPv4-only name: with the coordinator's subzone, the names it published for the addresses the hello gave (`renders-<host>-<token>`, below; absent until published), otherwise the report's; absent while the last report says `serving: false` |
| `overlay` | `{"text"?, "transform"?, "chromium_only", "until", "seq"}`: what viewers put on every page; absent with none |
| `transforms` | `{"both": [...], "chromium_only": [...]}`: the names a viewer may pick from |
| `max_overlay_chars`, `change_interval_s` | the text's limit, and the least seconds between two texts or transforms from one viewer |

The host is no host of the wall's: it is not in `fleet.hosts` (the hosts the phones, Windows
and Minecraft pages count), it has no slot and no entry in `fleet.power.hosts`, and its spot
interruption notice and its loss change only this section (`draining`, then no `renders`),
never `failures` (no `host_reclaimed`) or the wall's tiling. A host that said hello as a wall
host and then with `renders` on the same name leaves the wall.

While `overlay.chromium_only` is true the transform is in the `fcvm` side's pages only, the two
sides render different work, and a page compares nothing across them.

| intent | args | effect |
|--------|------|--------|
| `renders_overlay` | `{"text": "hello"}` | the text on every page: 1 to 40 characters once its ends are trimmed and each run of whitespace is one space, plain text (the host escapes it into the page). Refused with a control character (a tab or a newline is one), with a character that changes the direction of the text around it (the embeddings, overrides and isolates, U+202A to U+202E and U+2066 to U+2069), when it shows nothing (only whitespace, `Default_Ignorable_Code_Point` characters and the blank fillers), with a private-use or unassigned code point, and with a character that draws nothing where no script or emoji uses it (`fleet/core/src/text.rs` lists where each may stand: a joiner between emoji or after a virama, a zero-width space in Thai or Japanese, a direction mark in a text with a right-to-left letter, one variation selector after a character, the tags of a subdivision flag). Checked alone by the text check as a `word` is, and its receipt carries the `check` |
| `renders_transform` | `{"name": "mirror"}` | one of `transforms`; any other name is refused |
| `renders_clear` | `{}` | the text and the transform go; refused with nothing set |

A text or a transform is refused with no host of the mode, within 30 s of the same client's last
one, and within 10 s of anyone's (every change renders every page again on both sides). A clear
is refused only with no host of the mode or nothing set: it waits out neither interval, and it
does not count toward them, so it neither holds up the next change nor lets it in sooner. A
change keeps the
other part of the overlay and sets `until` to two minutes on, so an overlay goes two minutes
after its last change, whoever made it. A change that arrives at `until` or after it starts
from nothing. The overlay leaves `/live` and the hosts' order at the coordinator's next tick, up to
a second after `until`, so a page treats an overlay whose `until` has passed as gone. Each
change, an expiry included, takes the next `seq`. The overlay is in the stored state before its receipt is sent,
and a restarted coordinator keeps it, its `until` and its `seq`.

The order a change gives the host is sent when the change is applied, which can be before the
state holding it is stored, as with every other order. A coordinator that dies in between comes
back without the change and can give its `seq` to another one. A host's connection ends with
the coordinator, and the order at the start of the next one replaces whatever the host served,
so a host or a page compares an overlay by its content and its `seq` within one connection,
never by a `seq` kept across connections.

In the recent-actions list a pages intent shows what was parsed and committed and nothing else:
a committed `renders_overlay` its text as kept, a committed `renders_transform` its `name`, and
`{}` for a `renders_clear` and for any of the three that was refused. Its args as sent can hold
text nobody checked.

#### The frame socket

A renders host serves one endpoint for viewers (version 1), over TLS with the fleet's wildcard
certificate, from `fcvm fleet renders-frames`, a process of its own that the host module starts
in `renders-harness/frames` and feeds on its standard input (`src/fleet/renders/frames.rs`):

- `state.renders.frame_url`: the WebSocket `wss://renders-<host>-<token>.<subzone>/frames`, on
  port 443 of the host's address `<prefix>::1` (the address a GPU host's aggregator takes; on a
  renders host a unit run as root puts it there, see below).
- `state.renders.frame_url_v4`: the same socket by its IPv4-only name, through the host's IPv4
  front ("The IPv4 front"), which routes `renders-<host>-<token>-v4` to the socket's port in the
  `renders` range of `fleet/published-ports.json`.
- Images are fetched over HTTPS from the same host name and port as the socket the page is
  connected to: `wss:` becomes `https:`, and the path is the hello's `shot`.

A viewer is admitted as at the fleet's other host sockets. Its first message is the coordinator's
admission, within 5 s:

```json
{"admit":"v1.1795624130.v-17.<mac>"}
```

Anything else, a token that has expired and one made with a key the coordinator no longer sends
among them, closes the socket with 1008 before anything is sent. The token is checked when the
socket opens, not while it runs: new keys leave the sockets that are open. One socket a viewer: a
newer one of the same name under the same key closes the older with 1008. The keys come with the coordinator's scene; the agent gives
them to the module, and the module to the frame process on its standard input, at its start and at
every change, never in an argument, the environment or a log. Without a key the socket answers
`503` (`{"error":"no admission keys yet"}`), no image is given, and the process does not say it
serves. A later list with no usable key changes nothing. Every listener asks for the admission, the plain one of the host
checks too. A module run without an agent reads its keys from `--frames-admit-file`, a JSON list.

The coordinator carries no frames. Everything a viewer needs when it cannot reach the host (the
roster, the URLs, the last report and its age) is in `/live` `state.renders`. The socket runs
while the host's module runs (an order to run, up to the order to stop).

Messages are JSON text frames, each an object with a `type`. Either end ignores a `type` it does
not know and fields it does not know. Host to viewer:

- `hello`, once, first. `pages` is the roster in the wall's order, the same as
  `state.renders.pages`; `shot` is the path every image is fetched from; `at` is when it was sent
  (Unix ms, the host's clock). The host sends a new connection the latest report and renders it
  has kept, whatever their age, so a viewer that has kept none reads one made well before `at`
  as kept, not news (`KEPT_BEFORE_HELLO_MS` in `fleet/web/core/pages-frames.ts`).

  ```json
  {"type":"hello","v":1,"at":1795623530000,"pages":[{"id":"example.com","url":"https://example.com/"}],"sides":["fcvm","kitesurf"],"shot":"/shot"}
  ```

- `render`, one per completed render this connection is sent. `seq` counts the side's renders;
  `at` is when the answer arrived (Unix ms, the host's clock); `ms` is the render's time; `level`
  is the side's renders in flight then; `restore_ms`, on an fcvm render, is the part of `ms` until
  the clone's browser first answered (absent from a host that does not say, and then the page's
  strip marks the restore with a fixed width); `sha256` and `bytes` are the screenshot's (absent when
  `ok` is false, which carries `error`, a short text, instead), and `grant` is what the image is
  fetched with; `skipped` is how many renders of
  this tile completed since the last one this connection was sent. Right after the hello, each
  tile that has rendered is sent its latest render, with `skipped` 0.

  ```json
  {"type":"render","side":"fcvm","page":"example.com","seq":123,"at":1795623530696,"ms":288.8,"restore_ms":96.4,"ok":true,"sha256":"75d7c3b8a4f0e1d2c3b4a5968778695a4b3c2d1e0f1a2b3c4d5e6f708192a3b4","grant":"v1.1795623590.image.4.812.<mac>","bytes":17377,"level":15,"skipped":0}
  ```

- `rendering`, when a tile's oldest render still out has been out for 2 s: `since` is when that
  render started (Unix ms, the host's clock). It is sent again when `since` changes, and with
  `since` null once no render of the tile has been out that long, each within a second. A render
  that answers sooner is never named. A new connection is told those under way; until then a viewer
  holds none.

  ```json
  {"type":"rendering","side":"fcvm","page":"example.com","since":1795623530407}
  ```

- `stats`, about once a second (and once right after the hello): `report` has the shape of
  `state.renders.report` (sides, tiles, search state, `overlay_seq`).

  ```json
  {"type":"stats","at":1795623531000,"report":{"at":1795623531000,"sides":{"fcvm":{"search":{"in_flight":15,"phase":"adding"},"renders_per_s":41.5,"cpus_busy":38.2,"done":1200,"failed":0,"since":1795623400000}},"tiles":[{"page":"example.com","side":"fcvm","state":"rendering","renders_per_s":3.1,"last_ms":288.8,"last_at":1795623530696,"done":90,"failed":0}]}}
  ```

Viewer to host:

- `want`: the least time between two `render` messages of one tile on this connection. Default
  500; a smaller value is raised to 100 (and a larger one lowered to an hour). A viewer that
  shows fewer or smaller tiles asks for a larger value. Any other message is ignored; one over
  4 KiB closes the connection.

  ```json
  {"type":"want","per_tile_ms":500}
  ```

`GET /shot` with a render's `grant` (`Authorization: Bearer <grant>`; "Content of an admitted
socket" under "Starts mode") answers `200`, `Content-Type: image/jpeg`, `Cache-Control: no-store`:
the screenshot as the renderer returned it (1280x720, JPEG quality 80; 17 to 160 KB a page in the
recorded campaign). The grant opens that image once, within 60 s, while the socket it came over is
open; a socket keeps its newest unused ones, 16 times the number of tiles. A `GET` without such a
grant is `401` with no body, `OPTIONS` is the browser's preflight, and another method is `405`. Each
tile keeps its four most recent distinct images: an image the tile no longer shows is there until
the tile has moved on four images further (four other images have been its latest since), and
answers `404` after that. The same image again is not a further one. Any other path answers `404`.
There is no thumbnail in version 1: the page fetches an image only when a tile's `sha256` changes,
and no more often than its own cap for the tile.

The host never waits on a viewer. The module publishes each completed render into a latest-value
cell (per tile, the latest render and the count of the tile's renders) and a task of its own
writes the changes to the frame process, which keeps the latest render of each tile and the
latest stats, and since when each tile has had a render out. A connection holds, per tile, the
count of the last render it was sent and when, and what it was last told of a render under way: a
newer render of the tile replaces the pending one and adds to `skipped`, so memory per connection
is bounded by the roster's size, never by the renders. A message not sent within 20 s ends the
connection.

Limits. A viewer holds one WebSocket and at most six image connections (a browser's parallel
HTTP/1.1 connections to one host): 7 connections. A source is an IPv4 address or an IPv6 /64.

| limit | number | why | over it |
|---|---|---|---|
| WebSockets in all | 256 | the viewers the socket serves | `503`, `Cache-Control: no-store`, `{"error":"the frame socket is full"}`, before the upgrade |
| WebSockets from one source | 8 | | `503`, `{"error":"too many connections from this address"}` |
| connections of any kind in all | 2048 | 256 x 7 = 1792, with a margin for handshakes in progress and a reloading page's old connections | closed at accept, before any TLS: no response |
| connections of any kind from one source | 64 | 8 x 7 = 56, with the same margin | closed at accept |
| new connections from one source | a burst of 64, then 16 a second | eight viewers reconnecting their seven connections at once; the page reconnects after 0.5 s, doubling to 10 s, under 6 a second for eight at the cap | closed at accept |
| new connections from all sources together | a burst of 2048, then 256 a second | 256 viewers reconnecting their seven connections at once after the frame process restarts (1792); 256 viewers at the 10 s cap open 179 a second; without it each source, and each IPv6 /64 is one, has a burst of its own | closed at accept |

The same limits apply on both paths, to the viewer's own address. Over IPv6 a viewer connects
straight to the socket. Over IPv4 it connects through the host's IPv4 front, which connects from
the host's own address and begins each connection with a PROXY protocol v2 header naming the
viewer and carrying the front's token (a TLV of type 0xE0, 32 random bytes the agent makes at its
start and gives the frame process in its environment). The socket serves the front on a listener
of its own (the agent's `--publish-ip` and the `renders` port, `--frames-proxied-listen`): there it
closes a connection from any other address, one without a header, one whose header does not carry
the token (any process on the host can connect from its address) and one whose header names no
viewer, counts each connection against the
total at accept, and applies the per-source limits and the rate to the address the header names
once it is read. Its other listeners close a connection that begins with a header. The header and
the TLS handshake share the handshake's 10 s. The front also relays at most 64 connections from
one IPv4 address to the socket, as a coarse guard, and 2048 in all ("The IPv4 front"). Private and link-local sources
(10/8, 172.16/12, 192.168/16, 100.64/10, fc00::/7, fe80::/10, 0/8) are not counted per source;
loopback is (nothing relays viewers to the socket over it). Image requests count as connections,
not as WebSockets.
A page turns a refusal of any kind, a `503`, a `1008` or a closed connection, into the tile text `Cannot
reach this tile. Trying again.` and retries, as it does a failed connect or fetch.

Every phase of a connection has a deadline (`src/fleet/renders/wire.rs`):

| phase | deadline | then |
|---|---|---|
| the PROXY header (behind the front) and the TLS handshake | 10 s from accept, for both together | closed |
| a request's head, and a kept-alive connection's wait for its next request | 10 s (hyper's header timer; a head is at most 16 KiB) | closed |
| a write that makes no progress (a response, an image, a WebSocket message) | 20 s | the connection closes |
| a viewer's message, from its first byte (at most 4 KiB, a frame declaring more is refused at its header) | 10 s | closed |
| a message to a viewer | 20 s | closed |

An image is read and written in 16 KiB pieces, so a response nobody reads holds one piece. Each
accepted socket's buffers are fixed (SO_SNDBUF 128 KiB, SO_RCVBUF 16 KiB, which the kernel
doubles), so a viewer that reads fast and then stops cannot grow its send buffer, and requests it
pipelines wait in hyper's 16 KiB buffer and the receive buffer (hyper reads no further while it
answers one). The frame process's cgroup (`renders-harness/frames`) has `memory.max` 1280 MiB and
no swap, which counts the kernel's socket buffers: a connection holds at most about 130 KiB in the
process (hyper's read buffer, rustls's buffers, a piece of an image) and 288 KiB of socket
buffers, and a WebSocket up to 260 KiB more, so 2048 connections of which 256 are WebSockets hold
about 901 MiB. At the limit the kernel kills the process and the module starts it again (below).
The process needs a descriptor a connection and 256 more; it raises its soft open-file limit to
its hard one and does not start when that is less. It runs under `SCHED_IDLE`: it shares the
harness's CPUs with the replays and the drivers, which serve every measured render, and runs only
when none of them wants a CPU. On the renders image the NIC's interrupts and its receive and
transmit steering are on the harness's CPUs too (`fcvm-fleet-renders-nic.service`, checked queue
by queue by `host-check.py host`; the image runs no irqbalance), so the softirq work viewers cause
never runs on a side's CPUs.

Over IPv4 the front's two sockets of each connection are the agent's memory, so the front treats a
relay to the frame socket apart from every other place's (`src/fleet/agent/sni.rs`): both sockets'
buffers are fixed, the viewer's as the frame socket's own (SO_SNDBUF 128 KiB, SO_RCVBUF 16 KiB) and
the socket's side the mirror, a write that makes no progress for 20 s either way ends the relay,
and so does a viewer that has not taken all the relay sent it 20 s after the frame socket closed,
however steadily it reads; such a relay is reset at both ends, so nothing stays queued in the kernel. It relays at
most 2048 such connections at once. On a renders host that serves viewers the agent's own cgroup
(the unit's `agent` subgroup, which holds the agent and the module's reaper and none of the
module's cgroups) has `memory.max` 3072 MiB and no swap. It counts 2048 relays, each with
2 x (128 + 16 + 16 + 128) KiB of socket buffers, 32 KiB of relay buffers, 32 KiB of ClientHello and
up to 128 KiB the viewer sent past its hello before the buffers were fixed (the kernel's default
receive buffer, `net.ipv4.tcp_rmem`'s middle value; the place is known only once the hello is
read): 1536 MiB. It counts the front's other 6144 connections in their ClientHello, each with
that default receive buffer and 32 KiB of hello: 960 MiB. With 256 MiB assumed for the agent
itself, not yet measured (`renders_agent_check.py` records the cgroup's `memory.peak`), that is
2752 MiB, 320 MiB under the limit. Such an agent refuses to start with anything else for its front
to relay (GPU slots, phones, Windows sandboxes, Minecraft servers, an aggregator). GPU hosts set no
limit on the agent, and their places' relays keep the kernel's sockets.

No `Origin` is refused, as at the fleet's other host sockets (the renderers and the aggregator),
since it is the admission that opens them:
every response the socket's router makes carries `Access-Control-Allow-Origin: *`, the `101` and
the router's own rejections included. A connection closed at accept, at a deadline, or by hyper
for a head it cannot parse gets no such response.

A frame process that exits (a certificate it cannot load, its port taken, its memory limit) is
started again after 1 s, doubling to 30 s; the module renders on meanwhile, counts the starts in
its samples and `report.json` (`frames_restarts`), and logs the process's last line of standard
error with each. The module's reports carry the plain listener's `frame_url` only while the process
says it serves (its `renders frames serving on` line, until it exits). The names the coordinator
mints from the hello's addresses stay published meanwhile. The agent binds every address and port
the socket will listen on once at its start, and does not start, naming the address and the OS's
reason, when one cannot be bound. A certificate the module's user cannot read
stops the module at its start with the file and the user named (`withheld` in the agent's reports).
The images are under the module's run directory and the process is in the module's harness cgroup,
so the module's reaper removes both however the module ends.

Pages mode runs as an unprivileged user (a renders host's agent runs as `ubuntu`), and the agent
with `--renders`, `renders-bench` and `renders-frames` each refuse to start as root. The agent writes the
certificate it fetches (`--tls-secret`) to `--tls-dir`, a directory of its own (the unit's
`RuntimeDirectory=`), mode 0600 as its user, which the frame process (the same user) reads. The
IPv6 address is put on the host by a unit run as root before the agent (`<prefix>::1` of the
prefix IMDS gives the primary interface), and the agent is given it with `--frames-ipv6
<address>` or `--frames-ipv6-from-imds`, binds it, and adds nothing; it refuses to start, naming
the address and the command that adds it, when the address is not on the host. The options are
refused without a certificate (`--tls-secret` or `--tls-file`). Port 443 needs no
capability on the renders image: its `net.ipv4.ip_unprivileged_port_start=0` (for the replays'
ports 80, 443 and 53) covers both families. On the image the root unit is
`fcvm-fleet-renders-address.service` (`fleet/ami/renders/renders-address.sh`), which the agent's
unit requires: it adds the address and writes the agent's `--publish-ip <private IPv4 address>
--public-ipv4-from-imds --frames-ipv6 <address>`, checking each value the metadata service gives (a
MAC address, a global unicast IPv6 /80, a private IPv4 address, an interface name the kernel
allows) and writing nothing on any other. The agent's unit checks the user data's options before
the agent starts (`host-check.py user-data`): the user data gives only `--dial`, `--access-secret`,
`--tls-secret`, `--secret-region`, `--spot-notice-url` and `--store-ready-file`, and any other is
refused with a message that says the image gives it. The IPv4 front and the frame socket's IPv4 port
bind the host's private address, not `0.0.0.0`: a wildcard listener on 443 would take the port
from the module's replays on 127.0.0.1 and 127.0.0.3.

What the page does with it:

- A tile shows the image of its last `render` with `ok`, the render's `ms`, and one mark per
  `render` in its strip. `skipped` renders are drawn as skipped marks, never as fewer renders.
- Every figure (renders a second, CPU per render, in flight, the search's state, failed counts)
  comes from `stats.report` or, without the socket, from `state.renders.report` with its age. The
  page never counts messages to make a figure.
- Without the socket: each tile says `Cannot reach this tile. Trying again.` and shows the last
  report's numbers with their age. Nothing is blank.
- A tile's image, state by state:
  - no `render` with `ok` for the tile yet: `Waiting for the first render` with the clock;
  - a `render` arrived and its image is being fetched for the first time: the tile keeps
    `Waiting for the first render` with the clock until the image has loaded, then shows it. The
    render's time and its mark on the strip show at once (they need no image);
  - a later image is being fetched: the tile keeps showing the image it has until the new one has
    loaded, then swaps. It never shows an empty frame between two images;
  - a fetch fails (a network error, or `404` because the tile has moved four images on): the tile
    keeps the image it has, if any, and fetches the image of the tile's next `render`, which brings a
    grant, at its next turn under the cap. With no image yet, or after three fetches in a row have failed, the
    tile says `Cannot reach this tile. Trying again.` over what it has, and goes on trying at the
    cap; the text goes when a fetch succeeds.

### Starts mode

`?mode=starts`. The board's stream goes from the page straight to a host, on `/starts/v1`; the
snapshot only names the hosts that serve it. `starts` is absent while none does.

```json
"starts": {"host": "<name>", "url": "wss://starts-<host>-<token>.<zone>/starts/v1",
           "v4_url": "wss://starts-<host>-<token>-v4.<zone>/starts/v1",
           "hosts": [{"host": "<name>", "kind": "starts", "url": "wss://...", "v4_url": "wss://..."},
                     {"host": "<name>", "kind": "gpu", "url": "wss://...", "v4_url": "wss://..."}]}
```

`hosts` is in the order a page tries them, and `host`, `url` and `v4_url` name the first. `kind`
is `starts` for a host that runs only this demo and `gpu` for one of the wall's. `url` is the
IPv6 name and `v4_url` the IPv4 one; an entry has at least one of them. A host that drains or
whose demo stopped is not listed. An entry's `rate`, the verified starts a second its demo is set to
(`--starts-rate`), comes from the agent's `starts` message (`"rate": 1050`) and is absent from an
agent that does not send it. While the host a page streams from is `gpu` and `fleet.starts_class` is
true, the page says so, with that host's rate, what `fleet.starts_boot` or `fleet.starts_shortage`
say, and `fleet.starts_machine_rate`. The `starts` hosts with both names come first, then the `gpu`
hosts, then a `starts` host with one name, so a fault in one family leaves every viewer on a GPU
host.

A host runs only this demo when its agent has `--starts-only`, and its hello then says
`"starts_only": true`. It is no host of the wall: it is not in `fleet.hosts`, a wake's record,
`fleet.reclaimed` or any other mode's part of the snapshot. The agent refuses to start with
`--starts-only` and a GPU, a phone, a sandbox, a server, a potato player or `--renders`.
`--starts-rate`, the verified starts a second the demo aims at, has no default and goes with
`--starts-image`: each host image writes its own (150 on the GPU host, `fleet/ami/host/build.sh`).
The viewer smokes probe the first `gpu` entry, whose host is part of the image release they
decide.

`/starts/v1` takes `{"admit": "<direct token>"}` (the coordinator's `admission` message) as its
first message within 5 s and closes with 1008 without a valid one. It answers `503` while the
host has no admission key.

The board is one for everyone watching. A host starts it in Show on the New Year scene (`mode`
2, scene 6), and a viewer who joins while no other socket is open finds that again, with `ram_disk`
on, `audio_sync` off and no Remember card holding a viewer's color, whatever the last viewer left.
Its pixels are not cleared: what was there
stays until the scene's VMs flip it. A page shows the same before its first keyframe.

The host says when it did that: bit 4 (`0x10`) of the flags (byte 7) is set in the keyframe it
sends a socket that found no other socket open, and in no other frame. A page that reconnects and
reads the bit sends the choices it held before (`mode`, `scene`, `ram_disk`) again.
Without the bit it takes the board as it finds it, the default board included, because others are
watching it. A host from before the bit never sets it, and a page from before it ignores it.

The rate is Ping's, so a probe of the rate selects Ping itself. When it is done, whether or not
the rate passed, it puts back the `mode` and `scene` it found if the board is still in that Ping.

A later list with no usable key (`POST /admit-keys`: `422`) changes
nothing: the demo keeps the keys it has and the host goes on reporting it. The agent gives a demo
the last list that had a usable key, and posts one the demo refuses again after waits that double
from 250 ms to 30 s. The demo's plain listener, on
loopback, asks for no admission.

#### Modes and scenes

The board is one for every viewer of a host. A page sends `{"type": "mode", "mode": "ping" |
"remember" | "show"}` and `{"type": "scene", "scene_id": <id>}`, and the stream's keyframes
carry both. In Show a microVM starts for each flap a scene changes.

| id | scene | its flaps |
|----|-------|-----------|
| 0 | Departures | those that differ between two frames, which follow each other at most every 200 ms |
| 1 | Christmas | the same |
| 2 | Firecracker | the same |
| 3 | Fireworks | the same |
| 4 | Paint | those a viewer paints |
| 5 | Full board | all 1,000 at every frame, in the order the wave crosses the board, with no pause between frames, so Show runs at the host's full start rate. A flap is not started again while its last start is in flight |
| 6 | New Year | as 0 to 3 |

In Remember each of the 36 cards is a lineage that runs one step at a time (restore, check the
state, change it, snapshot and stop). A host starts the lineage that has waited longest as soon as
a step slot is free, within `--rate`: it has one slot for each 12.5 starts a second of `--rate`
(12 at 150, all 36 from 450), and no more than the stores' admission slots together. A lineage whose step
failed waits a second.

A viewer gives a card a colour with `{"type":"inject_color","tile":t,"r":..,"g":..,"b":..}`, `t`
being the card's flap. In Remember a host ignores one without a tile or whose tile is no card's.
The lineage sets that colour at every step for 60 s, or until the card is given another, and its
summary then has flags bit 2 (4). A page that names no tile changes nothing.

A viewer's color on a Full board takes at most every other start, so dabs cannot stop the wave.
At most 1,000 wait; a host drops the rest.

A host says how many scenes it draws, `"scenes": 7`, in every `sync_reply`; it draws the ids
below that and ignores a `scene` message with any other. A `sync_reply` without `scenes` is from
a host that draws 0 to 4, and a page offers a later scene only to a host that says it has it. A
page labels a board on a scene it does not know as Departures and draws it as it is.

`audio_sync` is each socket's own wish (`{"type": "audio_sync", "enabled": true}`). The board's
beat, flag bit 1, is on while any open socket wants it; a socket's wish ends with the socket. A
page sends `false` when its viewer turns the music off or mutes it, and sends `true` again on a
new socket while its viewer still wants the music.

While the beat is on, a host holds each VM of the scenes with a song until the next beat (every
500 ms) before it sends the VM its ping. Every `sync_reply` names those scenes, `"beat_scenes":
[1, 2, 3, 6]`. A page takes a host that does not say to hold `[1, 3]`, and claims the beat for no other.

#### Content of an admitted socket

What a page fetches over HTTP from a host it streams from belongs to its socket
(`src/fleet/socket_content.rs`). The host gives a grant over the socket; the page presents it as
`Authorization: Bearer <grant>`, never in the URL, which logs and caches keep. A grant opens one
thing, once, within 60 s, while the socket it was given over is open. It is made and checked as a
direct token, with a key the process makes for that path alone, so it opens nothing on another path,
host or socket, and an admission is no grant. A `GET` without such a grant is answered `401` with no
body, whatever is wrong with it, and another method `405`. The path is constant and the grant names
the thing, so a browser asks its CORS preflight once (`OPTIONS`: `204`,
`Access-Control-Allow-Headers: authorization`, `Access-Control-Max-Age: 86400`). Every answer is
`Cache-Control: no-store`.

`GET /starts/audit` gives one second's receipts, a `VmRecord` a line as NDJSON (empty for a
second the host no longer has; it keeps 15):

- the page sends `{"type": "audit", "sec": <unix s>}` on its `/starts/v1` socket;
- the host answers `{"type": "audit", "sec": <unix s>, "grant": "<grant>"}`, with `grant` null
  past the socket's allowance (3 at once, then one a second);
- a host that answers `audit` says `"audit": true` in every `sync_reply`, and the page offers the
  receipts only of such a host.

For a receipt of a listed host that is not the one serving the board, the page opens a second
socket there, asks, fetches and closes it. The receipts are saved as a file.

## Agent

`fcvm fleet agent` runs on a GPU host, one per host. It speaks newline-delimited JSON:
one message per line, UTF-8, on stdin (coordinator to agent) and stdout (agent to
coordinator); its logs go to stderr. The same lines run over a local pipe, over
`ssh <host> fcvm fleet agent --stdio`, and over the WebSocket the agent dials (`--dial`).

With `--dial wss://<api host>/agent` the agent dials the coordinator instead and sends the
same messages, one per WebSocket text frame, with the Cloudflare Access service token's
`CF-Access-Client-Id` and `CF-Access-Client-Secret` headers (from `--access-secret`, read
with the instance role). The VMs keep running while the connection is down; the agent
reconnects (1 s doubling to 30 s) and starts each new connection with its hello and the
latest of every state message (each slot's report, the aggregator, a draining notice,
quarantines), so a coordinator that lost the host learns where each slot is without a
restart. A slot's report is replayed while the slot is assigned; a quarantine until the
coordinator answers it with `quarantine_stored` (below). A reported generation above the
coordinator's is adopted, so the next relaunch goes past it. The coordinator serves `/agent` on its `/live` listener; Cloudflare Access
admits only the agents' service token there. With `--agent-access-aud`, the coordinator also
verifies that token itself (`Cf-Access-Jwt-Assertion`: the team's RS256 signature, issuer,
one of those audiences, expiry, and a service token rather than a person) and answers `403`
without it. With host templates (`--host-template`, `--renders-template` or `--starts-template`), the host a dialed
agent's hello names must be one of this fleet's hosts: an EC2 instance, pending or running,
tagged `Fleet=<--fleet-name>` and `Purpose=fcvm-fleet-host` in a host region or
`Purpose=fcvm-fleet-renders` in the renders region or `Purpose=fcvm-fleet-starts` in the
Starts region, and the connection
must come from that instance: its public IPv4 address, one of its IPv6 addresses, or an
address in one of its delegated IPv6 prefixes (the source is `CF-Connecting-IP` with
`--trust-cf-connecting-ip`, which a coordinator behind Cloudflare needs for this, else the
peer address). Instance ids appear in snapshots, so the name alone proves nothing. A host
the coordinator does not launch is admitted by its name, given as `--fixed-host` (also
`FLEET_FIXED_HOSTS`, comma separated; not an instance id): nothing else about it is checked,
and its hello must fit a GPU host's. Any other
name (another fleet's instance, a terminated one, no instance), a connection from elsewhere,
or a listing that fails, closes the connection before the hello is applied, and the agent
dials again. So does a hello that does not fit the class of the instance: an agent on a
`fcvm-fleet-renders` instance must carry `renders` and no GPU, phone, Windows sandbox,
Minecraft server or potato player, and an agent on a `fcvm-fleet-host` instance must not carry
`renders`. An agent on a `fcvm-fleet-starts` instance must say `starts_only` and offer none of
those, and no other instance's agent may say it. The refusal names the instance's class and what the hello said. Without host
templates nothing is checked and the hello alone says what a host runs. Both refusals are
logged at warn with `marker=fleet-agent-refused`. Agents started with `--agent-cmd` are not
checked.

When its input closes (`--stdio`), the agent tears down every VM it started and exits. If the agent
is killed outright, each VM's fcvm gets SIGTERM from the kernel (the agent arms
`PR_SET_PDEATHSIG` on every fcvm it starts, and fcvm arms it on every process below).

### Agent to coordinator

```json
{"type": "hello", "host": "<name>", "arch": "x86_64", "gpus": [{"sbdf": "0000:01:00.0", "name": "Tesla T4"}], "capacity": 8,
 "store_ready_at": 1761134470000,
 "boot": {"kernel_started_at": 1761134405000, "store_started_at": 1761134417000, "store_mounted_at": 1761134418000, "agent_started_at": 1761134471000}}
```

First line, once. `store_ready_at` (optional) is when the host's store was ready: the
modification time of `--store-ready-file`, which the host's store unit
(`fleet/ami/host/store.sh`) writes once the store is restored. `boot` (optional) is when the
host's boot reached each step, Unix milliseconds on the host's clock: `kernel_started_at`
(now less `/proc/uptime`), `agent_started_at`, and every `*_at` number in the store-ready
file, which the store unit writes as a JSON object (`store_started_at`, `store_mounted_at`).
The coordinator keeps the times that fall inside the current wake in the wake's host record
(`power.hosts` in the state object) and logs them. `phones` (optional, phones mode) are the
GPUs the host runs phones on (`--phones N`: the last N of its inventory), apart from
`gpus`; the coordinator makes one phone per address not among `gpus`. `phone_actions`
(optional, phones mode) names the take-over actions the host's phones carry out (an agent
whose phones have no browser leaves out `open_browser` and `open_app`; an agent that knows `tap`
lists it, and an older one does not). `windows` (optional, Windows mode) is how many Windows
sandboxes the host runs (`--windows N`); the coordinator makes one sandbox per index below it
and keeps a sandbox's name across a hello that keeps its index. `windows_actions` (optional,
Windows mode) names the take-over actions the host's sandboxes carry out (every action of
"Windows mode" but `reset`, the coordinator's own). `gpus` are the NVIDIA display functions bound to `vfio-pci`, in address
order; `capacity` is how many VMs the host runs at once (default: one per GPU). The
coordinator makes one slot per GPU and ignores a repeated address. `starts_only` (optional) is
true on a host that runs only the Starts demo ("Starts mode"). The first hello binds the
connection to `host`, and a later hello on the same connection must name the same host. A
hello naming a host another connection holds replaces that connection: a dialing agent that
lost its network reconnects while the coordinator may still hold the old, half-open one. The
host's slots stay, and the old connection's later messages are ignored.

```json
{"type": "slot", "id": "slot-3", "phase": "running", "generation": 4, "vm": "fleet-slot-3",
 "frame_url": "ws://<host>:<port>/frames", "ipv6": "2001:db8::3", "ipv4": "192.0.2.10", "v4_port": 443,
 "place": "EC2 in us-east-1",
 "timings": {"teardown_ms": 310, "restore_ms": 4300, "ack_ms": 4300, "gpu_ms": 3100, "container_ms": 600, "first_frame_ms": 250, "total_ms": 5200},
 "error": null, "retry_in_ms": null}
```

On every phase change. `place` is where the host runs, `EC2 in <region>` (`protocol::place_label`;
absent off EC2): the browser view shows it as the tile's `place` instead of the host name. A slot
that first reports `running` with no `last_relaunch` gets one (`by` is `wake`) timed from
`timings.total_ms`, so a tile that came up at a wake has a last launch. `generation` is the generation the agent is working toward or
running. Phases, in order: `stopping` (tearing the old VM down), `restoring` (fcvm started;
the snapshot restore and GPU attach run inside it), `starting` (fcvm acknowledged the
restore; the container and renderer are coming up), `running` (the renderer reported its
first frame), and `failed` (`error` says why; `retry_in_ms` is when the agent tries again,
its backoff; absent when the failure quarantined the GPU). A slot assigned `standby`
reports `standby` once its GPU is free (and scrubbed, with `--scrub`) and no VM runs.

`timings`, all milliseconds, present once known:

| key | from | to |
|-----|------|----|
| `teardown_ms` | the agent starts stopping the old VM | its fcvm process has exited and the GPU is free |
| `restore_ms` | the agent starts fcvm | fcvm prints its `restored` record |
| `ack_ms` | fcvm's restore call (fcvm's own clock, the record's `ack_ms`) | the guest's ACK |
| `gpu_ms` | the guest starts its GPU attach (the record's `guest_phases.gpu_ms`) | the attach is done |
| `container_ms` | the `restored` record | the renderer's `GET /health` first answers |
| `first_frame_ms` | `/health` first answers (the scene is posted then) | `/health` reports a frame drawn after the scene was posted: `ready` is not false and `frame` is above its value in the reply read just before the post (for a renderer without `frame`, a numeric `t`) |
| `renderer_gpu_ready_ms` | the renderer process starts | CUDA is ready (`/health` `startup_ms.gpu_ready`) |
| `renderer_first_frame_ms` | the renderer process starts | its first frame is drawn (`startup_ms.first_frame_drawn`) |
| `total_ms` | the agent starts the relaunch | the first frame |

A `/health` reply carrying `error` (the renderer failed) fails the relaunch at once.

```json
{"type": "renders", "at": 1795560000000, "frame_url": "wss://renders-h1-4f2a.tiles.example/frames",
 "frame_url_v4": "wss://renders-h1-4f2a-v4.tiles.example/frames", "serving": true,
 "sides": {"fcvm": {"search": {"in_flight": 16, "phase": "holding", "limit": 16,
     "backed_off": {"from": 18, "cause": "render_time", "ratio": 1.3, "at": 1795559990000},
     "hold_until": 1795560290000,
     "curve": [{"in_flight": 1, "renders_per_s": 1.9, "render_ms": 300.0}]},
   "renders_per_s": 23.0, "render_ms": 360.0, "cpus_busy": 32.5, "cpu_ms_per_render": 1400.0,
   "done": 500, "failed": 0, "since": 1795559000000, "setup": {"vcpus": "4"}}},
 "tiles": [{"page": "example", "side": "fcvm", "state": "rendering", "renders_per_s": 1.7,
   "last_ms": 180.0, "last_at": 1795559999000, "done": 40, "failed": 0}],
 "overlay_seq": 3, "harness": {"cpu_pressure": 0.0, "replay_ms": {"fcvm": 0.4, "kitesurf": 0.5}}}
```

Pages mode: the host's summary, about every 5 s. At the top level only `at` is required. A
side that is present carries `search` (with `in_flight` and `phase`),
`renders_per_s`, `cpus_busy`, `done`, `failed` and `since`; a tile carries `page`, `side`,
`state`, `renders_per_s`, `done` and `failed`. A host says it runs
the mode with `renders` in its hello (`{"pages": [{"id", "url"}], "cpus", "confined"?,
"build"?, "ipv6"?, "ipv4"?, "v4_port"?}`), and sends this message on a connection only after it
has received a `renders` order on that connection: a coordinator built before the mode sends
none, and would close the connection on this message. The agent (`fcvm fleet agent --renders`)
sends the module's summary while the module's loop runs (every fifth tick of its one-second
loop, so 5 s or a little more apart), and otherwise its own every 5 s, with nothing in flight
and every tile `waiting`: while the order is `run: false`, while the module starts, while it
sweeps after its loop has ended, and, with `withheld` set to the error, after a module failed.
A failed module is started again after 60 s while the order is `run: true`, and at once on any
new order that says `run: true`. An agent started again right after it was killed reports
`withheld` (the run directory's lock is held) until the killed module's reaper has finished
its sweep, and starts the module at the next retry.

`build` names, when the host knows them: `instance_type` (on EC2), `kernel`, `fcvm_commit`
and `kitesurf_commit` (the agent's `--setup fcvm.commit=` and `--setup kitesurf.commit=`
module options), `bundle_sha256` (the engine bundle's `index.js`), `viewport`, `vcpus` and
`page_size` (the snapshot's once it is made), and `recycle_mib`.

`ipv6` and `ipv4` are the public addresses of the host's frame socket (port 443 on IPv6,
`v4_port` on IPv4, 443 when absent); the agent sends none until it serves frames. With its
subzone the coordinator names them as it names a host's aggregator: `renders-<host>-<token>`
AAAA the IPv6 address and `renders-<host>-<token>-v4` A the IPv4 address, a label minted once
for those addresses and never answered before it is minted; `state.renders.frame_url` and
`frame_url_v4` are then those names.

`serving` says whether the host's frame socket is serving. The agent sets it once it runs a
frame server: the module's reports say whether its frame process serves (it says so on its
standard output once bound, and is false from its exit until it serves again), and the
agent's own reports while no module runs (stopped, starting, failed) say `false`. An agent
without one sends none, and sends no `ipv6` or `ipv4` in its hello
either, so nothing is named for it. While a report says `false` (the frame process exited, or
cannot bind) the coordinator publishes none of the host's frame
names: they leave `state.renders.frame_url`, `frame_url_v4` and the subzone, as a host's that
leaves do, and the coordinator mints none. The first report after that without `false` names
the socket again under a new label. A new hello does not: it says nothing of the socket and
can come from the same agent dialing again, so a `false` stands until a report says
otherwise. A report without the field (an agent built before it)
counts as serving, so a rolling deploy in either order keeps a serving host's names; a
coordinator built before the field ignores it.

- `sides`, by `fcvm` and `kitesurf`. `search` is the side's search for its limit: `in_flight`
  now; `phase` `starting` (no baseline at one in flight yet, or the pass after an overlay change,
  when `in_flight` is the renders of the pass not yet ended, up to the side's most), `adding` or
  `holding`;
  `backed_off`, the last step back (`from`, `cause` one of `render_time`, `cpu_pressure`,
  `failed`, with the `ratio` or `pressure` measured there); `hold_until`, while `holding` on the
  captured pages below the most the side may run, when the hold ends and the side probes the level above (Unix
  ms; a hold starts at a back-off and again after a probe that held); `limit`, the highest level that
  held, absent before a side has found one; `curve`, what each level last measured. The rest
  is over the host's window: `renders_per_s`, `render_ms` (the mean over the pages of each
  page's median render time, as in a `curve` point), `cpus_busy` of the side's set, the mean `cpu_ms_per_render`, `done` and `failed` since `since`, and for
  `kitesurf` the `engines` running and `recycles`. `setup` holds the live values of the
  side's `Setup` list.
- `tiles`, one per page and side: `state` is `waiting` (no render yet), `rendering`, `stopped`
  (repeated failures) or `unsupported`, with the host's `reason` for the last two.
- `overlay_seq`: the `seq` of the overlay order the replays serve now; absent while they serve
  the pages as captured.
- `harness`: the replays', drivers' and frame server's own CPU pressure and each replay's
  response time to a probe. The page shows none of it; the smoke fails on it.
- `withheld`: why the host renders nothing, when it does not.


A Windows sandbox (Windows mode) reports as a slot with its `win-<n>` id, its phases
`stopping`, `restoring` (fcvm started the clone), `connecting` (fcvm reports it healthy; the
bridge is starting), `running` (the bridge reports the desktop) and `failed` (`error`,
`retry_in_ms` as for a slot; the image's refusal, or a failed gold snapshot, is a `failed`
with no retry). `vm` is the sandbox's id, and `running` carries `desktop_at`, the bridge's
`times_unix_ms.desktop` (Unix ms, the host's clock). Its `timings`, all milliseconds, on the
host's clock, present once known:

| key | from | to |
|-----|------|----|
| `teardown_ms` | the agent starts stopping the old VM and its bridge | both have exited |
| `restore_ms` | the agent starts `fcvm snapshot run` | `fcvm ls --json` shows the VM `healthy` with its `rdp_socket` |
| `connect_ms` | healthy | the bridge's Remote Desktop connection is up (`times_unix_ms.rdp`) |
| `first_frame_ms` | `rdp` | the bridge's first frame of the session (`first_frame`) |
| `desktop_ms` | `first_frame` | the first frame that is the desktop (`desktop`) |
| `total_ms` | the agent starts the relaunch | `desktop` |
| `click_to_desktop_ms` | the assignment's `clicked_at` (the coordinator's clock) | `desktop`; absent when the host's clock puts the click after it |

```json
{"type": "windows_image", "id": "3f9c0a1b2c4d", "edition": "Windows Server 2025 Datacenter Evaluation (Desktop Experience)",
 "build": "26100.1742", "installed_at": "2026-11-07T10:00:00Z", "eval_expires": "2027-05-06T10:00:00+00:00",
 "age_days": 150, "warning": "the Windows image installed 2026-11-07 is 150 days old; sandboxes stop starting from it on 2027-04-26: rebuild it from fresh evaluation media",
 "refused": null, "gold": "ready", "gold_error": null}
```

Windows mode: the host's image (`--windows-image`, its `manifest.json`), its age in whole days
on the host's clock, the evaluation rules' verdict and the gold snapshot's state (`building`,
`ready`, `failed` with `gold_error`). Sent after the hello, whenever any of it changes (the age
is read every minute), and again at the start of every connection. `warning` is set from 150
days after `installed_at`; `refused` from 170 days, or from 7 days before `eval_expires`,
whichever is first, and then every sandbox reports `failed` with it and none starts; a running
sandbox is stopped within a minute of it (the agent checks the image every minute). The
coordinator logs a new warning, refusal or gold failure.

```json
{"type": "health", "id": "slot-3", "fps": 29.8, "gpu": { ... }, "budget_fit": 1210000, "t": 861.9, "render_ms_max": 14.2, "vm_stats": {"cpu_pct": 12.5, "vcpus": 6}}
```

Once a second per running slot: the renderer's `/health` `fps`, its GPU readings,
`budget_fit` (absent while the renderer is not `ready`), `t` (the scene time of its newest
frame) and `render_ms_max` (its `frames_2s.render_ms_max`), passed through. The coordinator
reads the same fields from each EC2 tile's renderer (`GET https://ec2-<n>.<zone>/health`)
once a second.

```json
{"type": "draining", "reason": "spot interruption notice: terminate at 2026-10-22T10:00:00Z"}
```

The host is going away (EC2 `spot/instance-action` appeared). The coordinator takes the
host's slots out of the tiling at once and stops relaunching them; the agent keeps its VMs
until the host stops.

```json
{"type": "scrub", "slot": "slot-9", "sbdf": "0000:09:00.0", "ok": true}
{"type": "scrub", "slot": "slot-9", "sbdf": "0000:09:00.0", "ok": false, "error": "..."}
```

A GPU scrub finished (with `--scrub`: `<fcvm> gpu scrub <sbdf>`, exit status 0 is ok).

```json
{"type": "quarantine", "slot": "slot-5", "sbdf": "0000:05:00.0", "error": "...", "report": "<32 hex>", "gone": true}
```

The agent took a GPU out of rotation and runs nothing on it again: its scrub failed, a
relaunch failed with an error naming the GPU's address, or three relaunches in a row
failed before fcvm's `restored` record (the GPU reset and attach) or while the GPU was
still held. Failures after the restore (the container or the renderer) do not count.
`gone` (left out when false) says the GPU left the PCIe link: the vendor and device ids in its
config space read all ones in every read for 5 s, longer than a reset takes. A config space
that cannot be read is not `gone`. An agent built before the field never says it, and a
coordinator built before it ignores it.
`report` names this report (random per quarantine). The agent sends it again at the start
of every connection until the coordinator answers with `quarantine_stored` for that report.
A replay of a report whose quarantine an operator released (the coordinator keeps the last
released report per GPU in its state) is acknowledged and changes nothing; a new report for
the same GPU quarantines it again.

```json
{"type": "potato", "at": 1762317009100, "player": 2, "kind": "caught", "round": 8, "seq": 6, "colour": 5, "counter": 31, "chain": "<64 hex>"}
```

Potato mode (`--potato-players N`, which the hello reports as `potato_players`): one thing
that happened to player `player`, at `at` on the host's clock. The hello also carries
`potato_cpus` (`--potato-cpus`, the ring's CPU allotment; absent or 0 from an agent built
before it, which caps nothing) and `potato_confined` (true when the ring's processes run in a
cpuset of that many host CPUs; absent means false). `kind` is one of:

| kind | fields | when |
|------|--------|------|
| `hello` | `colour`, `counter`, `chain`, `colours`, `connections`, `last_round`, `last_seq` | the player opened a report connection: once when new (`connections` 1, `counter` 0), and once after each wake. `last_round`/`last_seq` name its last catch |
| `caught` | `round`, `seq`, `colour`, `counter`, `chain`, `hold_us`, `ring`, `ready_margin_ms`, `mono_us` | it caught the ball. `ring` is the agent's count when it read the catch, `{"cpus_in_use", "cpus_peak" (the most since the catch before), "asleep", "lead", "slowest_wake_ms", "slots": [{"player", "phase"}], "cpu_usec" (the cpuset's `usage_usec`, absent when not confined)}`; `ready_margin_ms` is how long before the throw to it began the catcher was ready, absent for a round's first catch and when the catch was read before the end of the catcher's wake. Both are absent from an agent without an allotment. `mono_us` is when the agent read the report on its monotonic clock, in microseconds since the agent started (`at` is its wall clock, which can step); laps are timed by it, and an agent built before it sends none. `hold_us` is the hold it will keep, in microseconds, after any pace cap; absent from a player built before it, and the coordinator then computes the hold as those players do (a tenth off per lap in whole milliseconds) |
| `threw` | `round`, `seq` (the ball's new seq), `to`, `attempts`, `wait_ms`, `send_ms` | the next player accepted the ball |
| `dropped` | `round`, `seq`, `to`, `attempts`, `reason`, `catcher_phase`, `catcher_phase_ms`, `catcher_cpu_wait_ms`, `catcher_late_ms` | nothing accepted the ball within its flight window; `catcher_phase` is what the agent was doing with `to`. `catcher_cpu_wait_ms`, when present, is how long `to`'s wake has waited for a free CPU (it is still `asleep`) or waited before it started (`waking`, `awake`). `catcher_late_ms`, present when `to` is `awake` by the time the drop is read, is how long after the end of the thrower's flight window it was ready (0: between the thrower's last try and that end) |
| `slept` | `sleep_ms`, `stages`, `written_mib` | its snapshot is written and its fcvm has exited. `stages` splits `sleep_ms` into the agent's steps, `ask_ms` (telling the player its round is over), `create_ms` (`fcvm snapshot create --stop`) and `reap_ms` (waiting for the player's fcvm to exit), and splits `create_ms` with fcvm's own: `stage_ms` (the new generation's directory and memory file), `prepare_ms`, `pause_ms`, `save_ms`, `disk_ms`, `memory_ms` (the VM's own pages, written over the last memory file; 0 when `save_ms` wrote a whole one), `publish_ms` (installing it and removing the old one) and `stop_ms` |
| `waking` | `cpu_wait_ms` | its restore started; `cpu_wait_ms`, when present, is how long it waited for a free CPU first |
| `woke` | `wake_ms`, `stages` (`restore_ms`, `ack_ms`, `listen_ms`), `ready_margin_ms` | its ball port accepts again; `ready_margin_ms` as a catch's, when the player's catch was read before this |
| `listening` | `round`, `seq`, `after_ms` | the catcher of a dropped ball accepted, `after_ms` after the drop |
| `failed` | `stage` (`boot`, `sleep`, `wake`, `kickoff`), `error` | a step failed |

The ball itself is never reported: the players throw it to each other.

```json
{"type": "potato_snapshot", "step": "save", "for_ms": 0}
```

Potato mode: the step the host is at with the snapshot every player starts from, and for how
long it has been. `step` is `boot` (one player's machine is starting), `save` (it is being
saved), `retry` (that failed, and the next try starts within 10 s) or `ready`. The agent sends
it with a `potato` message that has `snapshot_steps`, beside the round or in it, and then when a
step starts, while the latest one has it. It sends none otherwise, because a coordinator built before the message closes the
connection on it.

Every addition to these messages is an optional field. The coordinator closes an agent's
connection on a message it cannot parse, so a new `kind` or a new message type from an agent
would disconnect it from a coordinator built before it; an unknown field is ignored.

A machine report (`health` with `"id": "machine"`) is described under "Machine reports".

### Coordinator to agent

```json
{"type": "assign", "slots": [{"id": "slot-3", "sbdf": "0000:01:00.0", "generation": 4, "rect": {"x": 0, "y": 0, "w": 0.25, "h": 0.5}},
                             {"id": "slot-9", "sbdf": "0000:09:00.0", "generation": 1, "rect": null, "standby": true,
                              "layout_generation": 14, "rect_from_frame": 25845},
                             {"id": "slot-4", "sbdf": "0000:02:00.0", "generation": 7, "rect": null,
                              "private_camera": [{"t": 812.0, "pos": [-100, 0.35, -90], "look": [-63.5, 2.2, -87], "fov_deg": 60, "intent": "<claim id>"}]}],
 "region": {"x": 0, "y": 0, "w": 0.5, "h": 0.5}}
```

The complete set of slots the host runs, sent after the hello and whenever any of them
changes, and `region`, the rectangle the host's placed slots cover together (null when
none is placed). For each slot the agent reconciles:

- no VM, or a VM below `generation`: tear the old one down, wait until its fcvm process
  has exited and no process holds the GPU's VFIO group, start a new one, wait for the
  renderer's `/health`, post the scene, report `running` with the timings. All slots of a
  host do this at once.
- a newer `generation` arriving mid-relaunch waits for the current relaunch and then runs
  once.
- `rect` changed, generation not: post the new scene to the running renderer, no
  relaunch. `rect: null` (the host drains): keep the VM, post nothing.
- the renderer's `/health` names a different `boot_id` than the last read (the renderer
  restarted inside its VM and lost its scene): post the scene and the budget again, no
  relaunch.
- `standby: true` (the standby pool): stop any VM, wait until the GPU is free, scrub it
  with `--scrub`, report `standby`, and run nothing until the slot is placed again.
- `warm: true` (with `rect: null`): the GPU is joining. Run its VM as for a placed slot and
  post the whole image (`rect` `{"x": 0, "y": 0, "w": 1, "h": 1}`) with the shared camera,
  outside the host's aggregator layout. When it is placed (same generation, `warm` gone,
  `rect` set, `previous_rect` the whole image) post its rectangle; the renderer keeps drawing
  the whole image until `rect_from_frame`, so it opens the new encoders ahead of the switch.
  No relaunch.
- `phone: {"image_aspect": 1.125, "actions": [{"seq": 7, "action": "rotate", "at": ..., "generation": 2}, {"seq": 8, "action": "tap", "at": ..., "generation": 2, "point": {"x": 0.25, "y": 0.9}}], "chrome": [{"t": 812.0, "on": true}], "mirror_viewer": "v-12"}`
  (phones mode): the slot is a phone. With `--phone-snapshot` its VM is a clone of that warm
  snapshot of a running phone (flow B: `fcvm snapshot run --snapshot <tag> --gpu <sbdf>` with
  the slot's ports, routed address and the host's certificate map; the phone's GPU hook
  retakes the clone's GPU). Without it the phone boots cold: `fcvm podman run
  --kernel-profile phone --gpu <sbdf> --privileged --cpu 6 --mem 6144 --portable-volumes`,
  `--phone-aosp` mapped at `/android`, `--phone-emulator` at `/emu`, the app's directory at
  `/work`, the phone image running `phone.sh serve`; that names neither the slot nor the
  GPU, so every phone restores from one pre-start snapshot, and the AMI's warm snapshot is
  taken of a phone launched this way. Its scene is the shared scene with `rect`, its
  rectangle of the phones' image, `image_aspect`, `mirror_viewer` when a viewer holds the
  phone (the only viewer the streamer's GPU mirror opens for), and the scene's `mirror_keys`
  (the coordinator's key for the mirror's tokens, sent with or without a broadcast; no other
  slot gets them); it gets no budget; its first frame is
  the streamer's first frame of the app, a stamped scene frame or, zoomed out, a frame of its
  screen (`phone.scene_frames` plus `phone.screen_frames`; the streamer sends nothing before
  the app renders on the GPU). Each action of the
  running launch with a `seq` above the last carried out is carried out once, in order
  (`fcvm exec --pid <vm> -- /usr/local/bin/phone.sh action <name>`); `reboot_phone` never
  appears (the coordinator relaunches the phone). The aggregator's layout leaves phones out.
- `windows: {"index": 0, "clicked_at": 1761134400000, "actions": [{"seq": 4, "action": "notepad", "at": ..., "generation": 3}]}`
  (Windows mode): the slot is a Windows sandbox, the `index`-th of the host's (its ports and
  address follow every GPU's: inventory index GPUs plus `index`); `sbdf` is empty and `rect`
  null. `clicked_at` is the click that asked for this generation, when one did. The agent
  restores it from the gold snapshot (`fcvm snapshot run --snapshot win-gold-<image id>
  --name <slot id>`), waits until `fcvm ls --json` shows it healthy, starts its bridge (below),
  and reports `running` once the bridge's `/health` says `windows.state` is `desktop`. Each
  action of the running launch with a `seq` above the last carried out is posted once, in
  order, to the bridge (`POST /action {"name": "<action>"}`, the scene token as the bearer
  token); `reset` never appears (the coordinator relaunches the sandbox). An action is one of the
  sandbox's events: a new generation, the sandbox leaving the assignment or its image's refusal
  ends the batch at once, the request in flight included, so a slow action never holds back a
  reset, a borrow's end, a teardown or the cutoff. A sandbox whose VM or
  bridge exits, or whose bridge reports `failed`, is relaunched with the slots' backoff.
- a slot no longer listed: tear its VM down.
- a VM that exits on its own: report `failed`, relaunch after 1 s, doubling to 30 s; the
  backoff resets once a VM has run for 60 s.
- `private_camera` present: the GPU is claimed by a visitor. The claim and its end each
  come with a new `generation`, so a fresh VM restores; the renderer is posted the whole
  image (`rect` `{"x": 0, "y": 0, "w": 1, "h": 1}`) with this camera instead of the
  shared one, and `rect` is null so the slot is not in the host's aggregator layout.

```json
{"type": "scene", "epoch_unix_ms": 1761134400000, "image_aspect": 3.5555555555555554,
 "camera": [{"t": 0, "pos": [-32, 1.9, -55], "look": [-60, 1.9, -100], "fov_deg": 62}], "time_of_day": 0.3,
 "words": [{"text": "hello", "t": 12.5, "text_style": "lockup"}], "lights": [{"pos": [1, 2, 3], "color": [1, 0.5, 0], "t": 14.0}]}
```

The scene shared by every renderer, sent after the hello and whenever it changes. The
agent posts `scene` plus the slot's `rect` to each running renderer as
`POST http://<publish ip>:<port>/scene`, with the scene token as the bearer token
(renderer, "Access"), and the body
`{"epoch_unix_ms", "rect", "layout_generation", "rect_from_frame", "previous_rect",
"image_aspect", "camera", "time_of_day", "time_of_day_keys", "words", "lights", "weather"}`
(`weather` and `time_of_day_keys` only when the scene has such keys: renderer `POST /scene`,
"Weather" and "Time of day keys"). The
coordinator posts the same body to each EC2 tile's renderer
(`POST https://ec2-<n>.<zone>/scene`). A tile is reported `running` only after its
renderer has taken the scene: a viewer streams a running tile at once, and a renderer
with no scene draws against epoch 0.

The layout fields of that body, for the renderer (#1174 implements them):

| field | meaning |
|---|---|
| `layout_generation` | the layout generation `rect` belongs to; it only grows (0 before the first) |
| `rect_from_frame` | the frame index `k` (scene time `t = k / 30`, the same slots the renderer draws on) from which the renderer draws `rect` |
| `previous_rect` | the rectangle the tile drew before this generation, or absent when the tile is new or did not move |
| `rect` | the tile's rectangle from `rect_from_frame` on |

For a frame `k < rect_from_frame` the renderer draws `previous_rect` when present (its
streams keep the old tile size and crop until then); from `k >= rect_from_frame` it draws
`rect`. With no `previous_rect`, it draws `rect` at once. A body that arrives after
`rect_from_frame` (a late post, a relaunch) draws `rect` at once. Every renderer of the wall
gets the same `rect_from_frame` for one generation, so every tile switches at one slot; the
page and the aggregators swap their composites at that frame (see "Aggregator"). A new
scene body with the same `layout_generation` and `rect_from_frame` does not restart the
switch.

A renderer needs `rect_from_frame` at least 0.5 s after the post that brings it arrives, to
open the new rectangle's encoders off its render thread (renderer round 10). The coordinator
sets it, for a layout made at scene time `t`, to `ceil(30 t) + 30 + 15`
(`fleet_core::state::layout_from_frame`): 30 frames (1 s) for the post to reach every
renderer (coordinator to agent to renderer, or coordinator to an EC2 tile) and 15 frames
(0.5 s) for the encoders. A post that takes longer than the allowance leaves the renderer
less than 0.5 s. A stream's height can change at
`rect_from_frame` (the whole image keeps its height): the renderer sends a new stream header
there, which a subscriber must take, as the aggregator does.

```json
{"type": "budget", "budget": 707107, "t": 863.2}
```

The grid budget, sent after the hello and whenever it changes. The agent posts
`{"budget", "t"}` to every running renderer that draws a wall tile
(`POST http://<publish ip>:<port>/budget`): when it arrives, and again after every scene
post. Since renderer round 10 a scene with the same `epoch_unix_ms` keeps the budget
schedule, a new epoch keeps the budget in force, and only a scene carrying its own `budget`
clears it (the coordinator's scene never carries one), so the re-post is no longer needed to
avoid the renderer's default; it is kept because it costs one small request per scene
change and keeps a renderer that missed the original post on the grid's budget. A renderer
drawing the whole image for a claim gets no budget (it chooses its own). The coordinator posts the same
body to each EC2 tile's renderer.

```json
{"type": "quarantine_stored", "sbdf": "0000:05:00.0", "report": "<32 hex>"}
```

A stored state holds the agent's `quarantine` report `report` for this GPU: the coordinator's
state write (`--state-file` or `--state-bucket`) that came after the report succeeded.
Without it a coordinator that stopped before its next write would come back with no record
of the quarantine and assign the GPU again, so the agent keeps the report in its replay
until this arrives for that report (a newer report for the same GPU stays). The
coordinator sends it on the store tick (1 s) after the write, to the
host's connection at the time; a host that reconnected first replays the report and is
answered on the new connection. With no store configured it is sent on the next tick. A
release by the operator before the write still gets it: the stored state then holds the
release, and the report must no longer be replayed.

```json
{"type": "potato", "round": {"round": 8, "ring": [0, 1, 2, 3], "hold_ms": 666, "shrink_permille": 100,
 "min_hold_ms": 2, "flight_ms": 100, "colours": 12, "pace_ms": null, "snapshot_steps": true}, "snapshot_steps": true}
```

Potato mode, to every host with players: the round its players play, or `"round": null`, which
is all a host that is not the potato host gets. The
agent reconciles to it as to an assignment. A round it has not played starts: it boots any
player it does not have from its player snapshot, wakes the players within reach of the ball,
and throws the first ball to `ring[0]` once that player accepts; a round it no longer gets
ends, and every awake player sleeps, so a ball still in the air drops. A new `pace_ms` in the
same round goes to the awake players, whose next throws hold no longer than it. `flight_ms`
is the most a thrower retries for: a player retries for its hold when that is shorter.
`snapshot_steps` asks for `potato_snapshot` messages; absent means false. Beside the round it
asks for them with no round too, and an agent built before that reports them during a round only.

```json
{"type": "renders", "order": {"run": true, "overlay": {"text": "hello", "transform": "tilt", "chromium_only": true, "seq": 3}}}
```

Pages mode, only to a host whose hello carried `renders` (an agent built before the mode ends
its connection on a message it cannot parse), at the start of its connection and whenever the
order changes. `run` is false while the fleet is asleep: the host stops every clone and engine.
`overlay` is what the replays put into every page's main document before it is rendered, absent
for none: `text` (plain text; the host escapes it), `transform` (a name; the style behind it is
the host's), `chromium_only` (the transform goes into the `fcvm` side's pages only), and `seq`,
which the host's reports repeat as `overlay_seq` once its replays serve it. A render sees the
old overlay or the new one whole. An overlay whose content or `seq` differs from the one the
replays serve is written again; one with another `seq` (a clear included) also has every page
rendered again ("Pages mode", above). The same order sent again changes nothing.

### Grid budget

One budget for every tile of the wall, so tiles draw the same samples per pixel, and take
the same path (fast, or high quality from `HQ_SPP` = 8 samples per drawn pixel), at the same
frame, and moving frames match across tile edges. The one difference between tiles is the
checkerboard: a tile whose own fit draws every pixel does (below), where the grid's budget
would give it a checkerboard. Tiles never adapt on their own. The
coordinator runs the rule of the renderer's reference controller
(`fleet/renderer/tools/budgetctl.py` at 55e81ad5 on `fleet-renderer-adapt`) in the pure core
(`fleet_core::budget`), on its 1 s tick:

- Every 2 s, a round over every placed tile of both sides that is not lent to a claim (an
  EC2 tile without an instance has no renderer and is left out). No decision until every
  one of them has reported a `budget_fit` (a tile that just joined holds the round until
  its first report; a held round changes nothing, so the count of rounds below carries
  over it). A renderer that is not `ready` reports no fit.
- The smallest fit governs, smoothed half the way each round.
- The first budget is the ladder rung under smoothed fit / 1.15 (the ladder is
  250,000 x 2^(n/4), n from -8 to 40).
- Down, to the rung under the lower of the smoothed fit and this round's, when the budget
  exceeds the smoothed fit by more than 5%. When any tile's `render_ms_max` (its slowest
  render over the last 2 s) is over 90% of a slot (30 ms), at least one rung down at once.
- Up, to the rung under smoothed fit / 1.15, after three rounds in a row allow it.
- A change takes effect at one scene time for every tile: `t` = the newest frame any tile
  has drawn plus 1 s, rounded up to a frame (k/30). The agents and the EC2 poster post the
  same `{budget, t}` everywhere.
- **Every pixel where the tile's own fit allows it.** Each renderer reports
  `budget_every_pixel`, the budget at which it draws every pixel of its drawn size at one
  sample (stride 1). A tile whose `budget_fit` reaches it while the grid's budget is under
  it (the grid's budget would give it a checkerboard) is granted `every_pixel` after three
  rounds in a row allow it, for the renderer process its `/health` names (`boot_id`); the
  grant ends at once when its fit falls under that budget, it reports no fit, its
  `boot_id` changes, or its `render_ms_max` passes 90% of a slot (which also steps the grid
  down, as any tile's overrun does). A grant and its end each take effect at their own `t`,
  chosen as the grid's is. The coordinator sends the agents the grid's `{budget, t}` with
  every tile's grant (`every_pixel: {"<tile>": {"on": true, "t": T, "boot": "<boot_id>"}}`),
  and each tile is posted `{budget, t, every_pixel}` with the later of the two times;
  `every_pixel` is true only when the grant names the boot id its poster last read from that
  renderer's `/health`, so a replacement renderer never draws under another's grant. So every
  tile that can draw every pixel does, and the slowest tiles keep the grid's checkerboard and
  its samples per pixel. A tile's pixels are the whole image's at its own stride (the seam
  test holds per stride, and with neighbours at different strides), so its edge with a
  neighbour at another stride joins two correct images at one `t`; the neighbours differ
  only in the grain the extra samples remove.

The renderer's fit is a cost model of its frames: a fixed part per frame and a cost per
sample on each path. The fast path's and the high-quality path's fits differ, and each
renderer reports the larger budget that fits 70% of a slot on either. The path a frame takes
follows from the budget and the tile's drawn size, and every tile of the wall has the same
size, so the high-quality choice is grid-wide with the budget: the slowest tile decides it
for all.

The budget does not ride on layout generations. Every tile covers the same share of the
image (each side is as wide as its share of the tiles), so one budget gives every tile the
same samples per pixel, and the same path, in any layout, and a re-tile, which every
renderer applies at the layout's frame, changes them for all tiles together. A tile's size
moves its fit little; when it does, the next rounds answer it. A tile that joins draws the
budget in force (its `t` is in the past, so it applies from its first frame) until the
round that counts it.

### Running it

```
fcvm fleet agent (--stdio | --dial <wss url> [--access-secret <secret>]) --image <renderer image> --base-port <port>
                 [--host <name>] [--publish-ip <ip>] [--frame-host <name or ip>]
                 [--gpus <sbdf>=<name>,...] [--fcvm <path>] [--fcvm-arg <arg>]...
                 [--spot-notice-url <url>] [--aggregate-port <port> [--aggregate-arg <arg>]...
                  [--aggregate-tls-port <port>]]
                 [--scrub] [--store-ready-file <path>] [--host-from-imds] [--secret-region <region>]
                 [--tls-secret <secret> [--tls-dir /run/fcvm-fleet/tls]]
                 [--ipv6-prefix <prefix/len> | --ipv6-prefix-from-imds] [--frame-zone <zone>]
                 [--tls-publish-base <port> [--public-ipv4-from-imds]]
                 [--windows <n> --windows-image <dir> [--windows-bridge-image <image>]
                  [--windows-state-dir <dir>] [--windows-snapshot-dir <dir>] [--windows-idle-cpu <share>]]
                 [--minecraft <n> [--minecraft-image <image> | --minecraft-snapshot <tag>]
                  [--minecraft-snapshot-dir <dir>]]
```

`--host-from-imds` names the host by its EC2 instance id. `--tls-secret` hands the fleet's
wildcard certificate to every renderer in the renderer's TLS interface (its PROTOCOL.md,
"TLS", round 6): the agent reads the secret (the format below, "Certificate") with the
instance role, writes its `cert` and `key` as `tls.json` (a JSON object with those two
fields, mode 0600, replaced by rename) into `--tls-dir`, maps that directory read-only into
each VM at `/run/fleet-tls` with `TLS_CERT_FILE=/run/fleet-tls/tls.json` and
`TLS_PORT=443`, and reads the secret again every hour. The file also carries the secret's
`scene_token` (renderer, "Access"), which the agent sends with its own scene and budget
posts. A renewal is a new file renamed into
place; the renderer checks its file every 2 s and loads a new version for the connections
that follow (the mapped directory's attribute cache is 1 s), so a renewal needs no
restart.

`--ipv6-prefix` (or `--ipv6-prefix-from-imds`: the prefix AWS delegates to the instance's
primary interface, `Ipv6PrefixCount = 1`) runs each slot's VM in fcvm's routed mode at
`<prefix>::<GPU index + 2>` (`--network routed --ipv6-prefix <prefix> --ipv6-address
<addr>`; fcvm refuses the prefix's addresses 0 and 1). The slot keeps the address across
relaunches and reports it as `ipv6` in every slot message; the coordinator names it in DNS
(see the coordinator's `--dns-subzone`). The renderer's container shares the VM's
network, so a browser reaches its TLS port at that address. `--frame-zone` reports the frame
URL as `wss://<slot id>.<zone>/frames`.

The IPv4 path: a GPU host has one public IPv4 address, shared by its slots.
`--tls-publish-base <port>` forwards each slot's TLS port on the host (`--publish-ip`, port
`<port> + GPU index`, fcvm's `--publish`, which relays into a routed VM and goes away with its
fcvm, with `--publish-limit-per-source 32`, "Connection limits"), and
`--public-ipv4-from-imds` reports the host's address (IMDS `public-ipv4`, assigned by EC2 at
launch) as `ipv4`, with `v4_port` 443, the IPv4 front's port (below). Every place's
TLS port is in its mode's range of `fleet/published-ports.json`: `<port>` plus the range's
offset plus the place's index in its mode (GPU slots by GPU index, then Windows sandboxes,
the aggregator and Minecraft servers in ranges of their own). The agent refuses to start with
more places of a mode than its range holds, and an `--aggregate-tls-port` other than the
declared one. A range is `published` when the security group also admits its ports from
viewers; Minecraft's is not (1024 ports at offset 1000, after every published range), so a
Minecraft server's IPv4 listener is reached only through the front. A host runs as many
servers as its IPv6 neighbour table, store, memory and CPUs hold, and at most the range's 1024
(docs/fleet/minecraft.md, "What bounds N"); the agent refuses a count the neighbour tables
have no room for (about 39 servers at the kernel's default of 1024 IPv6 entries). Over IPv6
each server has its own address in the host's prefix, on 443.

Without a prefix the servers run in rootless mode, each published at a host port of its own
(docs/fleet/minecraft.md, "Without an IPv6 prefix").

#### The IPv4 front

With both `--tls-publish-base` and `--public-ipv4-from-imds`, the agent listens on port
`gpu_host_ipv4.sni_port` of `fleet/published-ports.json` (443) of `--publish-ip`, which must
then be an IPv4 address (`0.0.0.0` on the fleet's hosts), and refuses to start when it cannot.
It reads each connection's TLS ClientHello, takes the server name, and relays the connection,
the ClientHello included and every byte unchanged, to the TLS port of the place the name is
for, on the address the connection arrived at (the host's private address behind its public
one). TLS still ends in the place, with the certificate it already holds; the agent holds no
key for it. A name routes when it is a `-v4` launch name, `<id>-<token>-v4.<zone>` (the token
is 8 base32 characters), and a place of this host reports `<id>`: a GPU slot or phone
(`slot-<n>`, `phone-<n>`), a Windows sandbox (`win-<n>`), a Minecraft server's view socket
(`mc-<n>`) or the host's aggregator (`agg-<host>`). Every other connection is closed without a
byte sent: bytes that are not a ClientHello, a hello with no server name, any other name, a
hello not complete within 10 s or over 16 KiB, and connections past 8192 at once (past 2048 to a
renders host's frame socket, whose relays alone have fixed buffers and a 20 s deadline on write
progress: "The frame socket"). Every place
sees the front's connections come from the host's own address, so the front also counts them
by source (an IPv4 address; `src/fleet/agent/sni.rs`) and closes, without a byte and before
it dials the place, a connection whose source already has 32 connections in their
ClientHello (`MAX_HELLO_PER_SOURCE`: a wall page opens one to each place of a host it shows,
up to 8 GPU slots and the aggregator, plus the address-family probe's), 32 relayed to the
place its name routes to (`MAX_RELAYED_PER_SOURCE_PLACE`, as the EC2 tile's nginx allows one
source on its renderer) or 256 relayed in all (`MAX_RELAYED_PER_SOURCE`, 8192 / 32: one
client needs 32 sources to fill the front). A connection gives its places back however it
ends.

The front learns where each place listens from the place's own reports. Every slot and
aggregate message passes it on its way to the coordinator: a report whose IPv4 path names the
place's own port records that port under the report's id (or the aggregator's), and goes on
with `v4_port` 443, so the coordinator names every IPv4 path `wss://<label>-v4.<subzone>/...`
with no port. A port belongs to the id that reported it last. Every mode's IPv4 path takes
this one route (`src/fleet/agent/sni.rs`). Minecraft's Java Edition game port (25565, over
IPv6) is not TLS and not part of it.

Rollout: the places' own ports still listen, as the front's backends, and the security group
admits the published ranges' ports as before (with the per-source cap of "Connection limits"
on each), so a page that holds a URL an agent without the front published
(`...-v4.<subzone>:<port>/...`) keeps working until that launch ends. The front takes effect
on a host started from a host image built with it (the agent binary is in the image). The
security group's rule for 443 from any IPv4 address already covers the hosts (it is the
fleet's one group, shared with the EC2 tiles). A published range can leave the security
group once no host runs an older image: then no published name carries a port other than 443
(check the coordinator's state for a `frame_url_v4` with a port), and the places' ports are
only the front's backends. The viewer-path smoke accepts both 443 and a place's own port in a
published range or a retired one of its mode until then, and only 443 otherwise. Minecraft's
range left the published ones first (#2119). An agent built before that listens for
Minecraft's view sockets at offsets 12 to 15 and runs at most 4 servers; those offsets are
`gpu_host_ipv4.retired`, which the security group keeps admitting while a host can boot such
an image and no agent allocates. One built after it runs up to 1024, whose listeners only the
front reaches, and its image says so (`MINECRAFT_SERVERS_MAX` in
`/etc/fcvm-fleet/minecraft.env`, `fleet/ami/host/build.sh`). The host bootstrap is to give
`--minecraft` past 4 only to such an image; that check is in the host's Terraform
(ejc3/aws#1163), not in this repository, and until it lands every host gets at most 4. The host
AMI's unit (`fcvm-fleet-agent.service`, `ExecStart=/usr/local/bin/fcvm fleet agent
$FLEET_AGENT_ARGS`) takes, in `/etc/fcvm-fleet/agent.env`:

```
FLEET_AGENT_ARGS=--dial wss://fleet-api-stage.fcvm.dev/agent --access-secret fcvm-fleet/agent-access-token --host-from-imds --image localhost/fcvm-renderer:fleet --base-port 20100 --publish-ip 0.0.0.0 --tls-secret fcvm-fleet/tls-wildcard --ipv6-prefix-from-imds --frame-zone fcvm.dev --tls-publish-base 20200 --public-ipv4-from-imds --store-ready-file /var/lib/fcvm-fleet/store-ready
```

Each slot's VM is `fcvm podman run --name fleet-<slot> --kernel-profile gpu --gpu <sbdf>
--publish <publish ip>:<base port + gpu index>:8080 [--fcvm-arg ...] <image>`, run
rootless; the pre-start snapshot cache makes every launch after the first a restore. The
frame URL is `ws://<frame host>:<port>/frames`, or the slot's name with `--frame-zone`. `--gpus` replaces
the sysfs inventory (tests and hosts without vfio-pci). `--spot-notice-url` polls an EC2
metadata URL (IMDSv2) for `spot/instance-action` every 5 s.

With `--windows N --windows-image <dir>` (Windows mode, an x86_64 host) the agent runs N
Windows sandboxes from the image directory `fleet/windows/build-image.sh` made (`disk.raw`,
`CLOUDHV.fd`, `sandbox-password`, `manifest.json`). At start it makes the gold snapshot,
`win-gold-<key>`, where the key is the image id and the first 12 hex digits of a SHA-256 of
`manifest.json` and `sandbox-password` (the id hashes the build's recipe only, so a rebuild of
the same recipe is a new installation, with a new password and new dates, under the same id).
It is reused when the snapshot's `config.json` in `--windows-snapshot-dir` and the desktop
reference in `--windows-state-dir/<key>/desktop-ref.ppm` are both there. Otherwise:

1. `fcvm vm run --name win-gold --firmware <dir>/CLOUDHV.fd --disk <dir>/disk.raw --cpu 2
   --mem 4096 --guest windows --health-port 3389`, until `fcvm ls --json` shows it `healthy`
   (600 s at most);
2. the bridge in logon mode (`logon`, below, with `DESKTOP_REF_OUT`), which logs
   on, saves the desktop it reached as the reference, disconnects and exits 0 (300 s);
3. until the gold VM's processes (its fcvm and every process below it, from `/proc`) use
   under `--windows-idle-cpu` of one core (0.25) on average over 20 s (300 s; the settled gold
   desktop measured 0.14 to 0.17 of a core);
4. the logon again, which reconnects to the session and saves the reference clones are checked
   against: the first logon creates the profile, and its shell can draw the wallpaper seconds
   before the taskbar, so its reference can match no restored desktop;
5. step 3 again;
6. `fcvm snapshot create --pid <pid> --tag win-gold-<key> --stop`.

A step that fails reports the gold snapshot `failed` (`windows_image`) and every sandbox
`failed` with it. Every way out of the flow (success, a failure, the agent stopping) stops the
gold VM and the logon container and waits for both before the outcome is reported. Each
sandbox's bridge runs in a container on the host, one per sandbox, named afresh for every
launch (`fleet-<slot>-bridge-g<generation>-<8 hex>`):

```
podman run --rm --replace --pull=never --label fcvm.fleet.windows-bridge=1
  --name fleet-<slot>-bridge-g<generation>-<8 hex>
  --volume <rdp_socket>:/run/windows/rdp.sock --volume <dir>/sandbox-password:/run/windows/sandbox-password:ro
  --env RDP_SOCKET=/run/windows/rdp.sock --env RDP_USER=sandbox --env RDP_PASSWORD_FILE=/run/windows/sandbox-password
  --volume <state dir>/<image id>/desktop-ref.ppm:/run/windows/desktop-ref.ppm:ro --env DESKTOP_REF=/run/windows/desktop-ref.ppm
  [--network fcvm-windows-bridge]
  --env PORT=8080 --publish <publish ip>:<port>:8080
  [--volume <tls dir>:/run/fleet-tls:ro --env TLS_CERT_FILE=/run/fleet-tls/tls.json --env TLS_PORT=443
   [--publish <publish ip>:<tls port>:443] [--publish [<ipv6>]:443:443]]
  <--windows-bridge-image> serve
```

with the HTTP port a slot at its index would have (`--base-port`), the TLS port of the sandbox's
index in the Windows range (`--tls-publish-base`, above), and with an IPv6 prefix the address a
slot at its index would have, which the agent puts on the host's default IPv6 interface as for
the aggregator); the scene token is in `tls.json`, as for a renderer. A bridge that publishes on
its IPv6 address runs on `fcvm-windows-bridge`, a podman network with IPv6, which the agent
makes before the gold flow (`podman network create --ipv6 --ignore`, then checks
`IPv6Enabled`, and makes it again if a network of that name has none; the gold flow fails if
podman cannot). podman's default network has no IPv6, and there netavark forwards no IPv6 port:
conmon holds `[<ipv6>]:443` with nothing behind it, so an IPv6 viewer's socket opens and is
never answered. The logon is the same
container without ports or certificate, with `--volume <state dir>/<image id>:/run/windows/state
--env DESKTOP_REF_OUT=/run/windows/state/desktop-ref.ppm` and `logon`; the image's entrypoint
is the bridge, so the mode is its only argument. A bridge is stopped through podman, since the
container outlives a killed `podman run` client: `podman stop -t 10 <name>`, `podman rm -f
<name>`, then the client is awaited (killed after 5 s more). An agent killed with SIGKILL
stops nothing, and podman does not pass SIGKILL on to the container, so before its gold flow an
agent removes every container labelled `fcvm.fleet.windows-bridge=1` (`podman ps -a -q --filter
label=...`, then `podman rm -f`). The agent gives each bridge the shared scene's clock and
admission keys (`POST /scene` with `epoch_unix_ms` and `admit_keys`, the scene token) and each
new one as it comes; a bridge with a certificate serves no frames without a key. A sandbox
reports `running` only once its bridge holds the current scene, or, without `--tls-dir`, when
the agent has no scene yet; a bridge that reached the desktop but never took the scene fails
its launch saying so. The removal of labelled containers assumes one agent per host, which
systemd's unit gives (an agent restarts only after the old one stopped). Every failure of a launch stops both its
VM and its bridge this way. A sandbox that replaces another on the same index starts only once
the old one's VM and bridge have exited, waiting as long as the steps of a teardown may take
together (both podman commands, the client, the VM's grace and the SIGKILLs). Every fcvm and
podman child is armed with `PR_SET_PDEATHSIG`.

With `--aggregate-port` the agent runs `fcvm fleet aggregate --listen 127.0.0.1:<port>`
(the publish address instead when that is a loopback one, a local run) as a child (it dies
with the agent, and is restarted with backoff if it exits), posts it the layout (`region`,
every placed slot's rect and renderer URL, the scene's epoch) after every assignment or scene
change, and reports it once it answers. The `frame_url` is for readers on the host:

```json
{"type": "aggregate", "frame_url": "ws://127.0.0.1:<port>/frames"}
```

`--aggregate-tls-port <port>` (with `--tls-secret`) also serves the stream to browsers with
TLS (the aggregator's `--tls-listen`, the renderers' certificate file): on `<publish ip>:<port>`,
and with an IPv6 prefix on port 443 of `<prefix>::1`, the host's side of the prefix (fcvm
never gives it to a VM), which the agent puts on the host's default IPv6 interface
(`ip -6 addr replace <addr>/128 dev <iface> nodad`) before it starts. The message then
carries what the coordinator names (`agg-<host>-<token>`, see `--dns-subzone`):
`ipv6` (port 443), and with `--public-ipv4-from-imds` the host's `ipv4` and `v4_port` 443, the
IPv4 front's, which routes `agg-<host>-<token>-v4` to the aggregator's TLS port.

## Lambda tile

A Lambda tile is the renderer in a Lambda Managed Instances execution environment. An
environment takes no inbound connection, so the tile dials out to the coordinator, and every
stream the tile serves (viewers, the coordinator's scene and budget posts and health reads,
the aggregators) runs over that tunnel to the renderer, which is the same image an EC2 tile
runs. TLS for a viewer still ends in the renderer.

### The lane image

`fleet/lambda/Containerfile` is the renderer image with the fcvm binary, whose
`fcvm fleet lambda-tile` is the image's entrypoint and the function's Lambda custom runtime
(`make -C fleet/lambda image RENDERER=<renderer image>` after `make build`, on x86_64: the
lane runs on g4dn). Lambda injects the NVIDIA devices and driver libraries. The coordinator
sets everything in the function's configuration:

| variable | |
|---|---|
| `FLEET_TILE_SLOT` | the slot, `lam-<n>` |
| `FLEET_TILE_GENERATION` | the generation this version runs. A race changes it, so publishing creates a new version and a new environment (publishing an unchanged function returns the old version and starts nothing) |
| `FLEET_TILE_CREDENTIAL` | the tunnel credential for this slot and generation (below) |
| `FLEET_TILE_TUNNEL` | the endpoint, `host[:port]`, 443 by default |
| `FLEET_TLS_SECRET`, `FLEET_SECRET_REGION` | the certificate secret an EC2 tile reads (`cert`, `key`, `scene_token`), default `fcvm-fleet/tls-wildcard` in us-east-2 |

In the environment's init the runtime writes the secret's certificate as the renderer's
`TLS_CERT_FILE` and its scene token as `SCENE_TOKEN_FILE` under `/tmp/fleet-tile` (mode
0600), starts the renderer with HTTP on 127.0.0.1:8080 and TLS on 8443 (the environment's
user binds no port below 1024), starts it again 2 s after it exits, and dials the tunnel.
An init that cannot read the secret reports an init error to Lambda. An invocation
(`{"action": "health"}`, the default, two served at once) answers the renderer's
`GET /health` as `health`, with the tile's slot, generation, environment, instance and
whether its tunnel is up. Nothing restarts the renderer inside a running environment: a
restart of a Lambda tile is a new published version, which is what a race times.

When the endpoint ends the environment's tunnel for good (a newer generation is wanted, an
environment that started later holds the tile, or the credential is refused), the runtime
stops the renderer, so the GPU is idle until Lambda retires the environment.

### Which lane image a stack runs

Each stack has its own lane repository in us-east-1 (ejc3/aws `fcvm-fleet-lambda.tf`):
staging's `fcvm-fleet/lambda-tile` and prod's `fcvm-fleet/lambda-tile-prod`. Each stack's
GitHub environment sets `LAMBDA_TILE_REPO` to its own repository, and `release.py` and
`publish.py` refuse a stack's tags, or a stack's release, in any other repository. Nothing in
staging reads or writes prod's repository. `.github/workflows/fleet-lambda-image.yml` builds
the image on an x86_64 runner when any of its inputs changes (the workflow's `paths`, which
`fleet/lambda/test_release.py` checks against the inputs it derives from the sources) and, on
main, pushes it to staging's repository as `rev-<commit>` and records its digest as
`keep-built` (`release.py publish`). `keep-built` moves only forward in commit order: a build
of an older commit that finishes later, or a rerun, leaves it on the newer one. A tag outside
`keep-` is immutable. Each repository's lifecycle policy expires every image outside the newest
five unless it carries one of its stack's protected tags: `keep-stage-current`,
`keep-stage-previous`, `keep-stage-next` and `keep-built` in staging's, `keep-prod-current`,
`keep-prod-previous` and `keep-prod-next` in prod's. Those are the only mutable tags, and
`fleet/lambda/release.py` is what moves them. An image reaches prod's repository only as a
copy: a promotion copies the digest staging tested from staging's repository into prod's by
digest, on prod CI's credentials (`release.py copy`, `skopeo copy --preserve-digests`), tags it
`from-stage-<hex>`, and refuses unless prod's repository then holds that same digest. Prod CI
may only read staging's repository. The lane image build is not reproducible (no fixed
timestamps, an unpinned base, a cargo-built binary), so prod cannot rebuild it and prove the
digest instead.

- A stack's coordinator takes `--lambda-image <repository>@sha256:<digest>` and refuses a tag, so
  every function it creates runs that one digest, and it deletes its functions at start and at
  shutdown.
- With the repository variable `FLEET_LAMBDA_LANE` set to `on` (one switch, on the repository;
  not also on the `fleet-stage-deploy` environment, whose variable of the same name would
  override it for the step), the staging coordinator release (`fleet/coord/publish.py`) asks the release function which
  lane digest the coordinator runs (R), selects the lane build that pairs with the commit it
  deploys (below), keeping R as previous, and releases with that digest. The release function
  (ejc3/aws `fcvm-coordinator-release`) refuses a lane digest that `keep-stage-current` does not
  hold, and sets the coordinator's `FLEET_LAMBDA_IMAGE`. If the release fails, publish.py asks
  again what runs and, unless the new lane image does, puts the stage's tags back as they were
  before the selection. Unset or `off`, the release is the one without a lane.
- **Prod.** With the repository variable `FLEET_LAMBDA_LANE_PROD` on, the set prod takes
  (`prod_release.py decide`) carries the lane image staging runs as `lambda_digest`. What a stack
  runs comes from its release function: the prod function's `candidate` action names the lane
  image each running coordinator task names (`FLEET_LAMBDA_IMAGE`). The lane repositories' tags only
  protect images: decide reads staging's running lane image after its other checks and refuses
  unless `keep-stage-current` in staging's repository holds it (read on prod CI's credentials). A new lane image alone is a promotion. The release record
  is passed back to the record's compare-and-swap byte for byte, and decide refuses when the record
  names another lane image than prod runs. The promotion copies the set's lane image into prod's
  repository (`release.py copy`, above) in its own step, before the host and tile images move, so a
  failed copy changes nothing prod runs; a copy no release selects carries no `keep-` tag and expires.
  The Coordinator step then passes it to `publish.py --stack prod --lambda-digest`, which selects it for prod in prod's repository (keeping the lane image prod
  runs as previous), releases it with the coordinator, and puts prod's tags back if the release
  fails or is held. A prod release with `--lambda-digest` is refused before any call when
  `LAMBDA_TILE_REPO` is unset or names staging's repository. Neither rollback copies: each returns
  to an image prod's repository already holds, or the selection is refused. Leaving a set that carries a lane image, a failed promotion's rollback returns
  to the lane image prod ran before it, or, when it ran none, passes `--lambda-digest none`, and
  the function removes `FLEET_LAMBDA_IMAGE`. A record entry without `lambda_digest` names no lane
  image. Off, prod's sets carry no lane image and its releases are the ones without a lane.
- **Manual rollback.** `fleet-prod-rollback.yml` takes its lane flag from both recorded entries:
  the previous set's lane image when it names one, else `none` when the current set names one,
  else no flag, which is today's release. When either entry names a lane image, its first step
  (`prod_release.py current`) refuses, before any release, when the function could not read the
  lane image prod runs (`lane_error`), or when prod runs another lane image than the current entry
  names and is not already on the previous entry's coordinator and lane image (a rollback whose
  Coordinator step applied and whose later step failed: a rerun finishes it). With neither entry
  naming one it reads no lane image, as before, and the flagless release leaves
  `FLEET_LAMBDA_IMAGE` alone: a lane image prod runs that neither entry names (the unsupported
  switch-off below) stays on the task beside the previous coordinator, and stays unrecorded. The record job writes the restored set with the
  rolled-back one as its previous, so a second rollback returns to the set the first one left.
  When the previous entry's lane image is no longer in the lane repository, the Coordinator step
  fails before any tag moves or any release, but the Worker step has already run and the host and
  tile image step still runs: the fleet ends on the previous Worker and images with the current
  coordinator and lane image, the record unchanged, and every rerun fails at the same point.
  Recover by hand: `publish.py --stack prod --force --commit C --digest D --lambda-digest none`
  (or a lane image the repository holds) with the previous entry's coordinator, then
  `prod_release.py record` with that entry, its `lambda_digest` set to what was passed (removed
  for `none`).
- **Not supported:** turning `FLEET_LAMBDA_LANE_PROD` off while prod runs a lane image. A lane-off
  promotion writes an entry without `lambda_digest` while the running task keeps its lane image.
  Return prod to `none` first.
- **A stack's first selection is not put back.** `release.py reset` restores the tags a
  selection moved, but a stack's first selection moved tags that did not exist, and nothing here
  deletes a tag: after a failed or held first release, `keep-<stack>-current` stays on the image
  it selected. It only protects that image; what the stack runs comes from its release function,
  and the next selection moves the tag again.
- **Pairing.** With the lane on, a coordinator deploy carries the lane build paired with its
  commit: the `keep-built` image's `rev-<commit>` is the deployed commit, or a commit on its line
  (an ancestor or a descendant) with no path of the lane workflow changed in between
  (`release.py paired_build`). When `keep-built` holds an earlier build, or none, the release
  waits up to 25 minutes for this commit's lane build; when it holds a later build with other lane
  inputs, or an image with no `rev-<commit>` tag, it refuses at once. Either refusal changes
  nothing.
- **Ordering.** With the lane on, a lane build main publishes starts a staging release at main's
  head (`workflow_run` in `fleet-coordinator-deploy.yml`), so a push that changes only lane inputs
  reaches staging. Four rules hold:
  1. No release of an ancestor over a descendant: under the deploy job's `fleet-viewer-smoke`
     group, before any release call, the order step (`publish.py --order`) asks the release
     function which commits the running coordinator image carries, and skips the release step when
     the run's commit is a strict ancestor of one (`staging-runs-a-descendant`). The skipped release
     step concludes `skipped`, so prod's release discovery does not take that run for what staging
     runs. A running commit main does not contain, after a fetch of main (a commit of another branch
     can be in the full-history checkout), stops the release; an answer with no commit does too.
  2. A no-op run cannot cancel or displace a real one: a lane-started run has a concurrency group of
     its own, one per lane run, and a push's deploys keep `fleet-coordinator-stage`.
  3. At most one release at a time: every release runs in the deploy job, which holds
     `fleet-viewer-smoke` with `queue: max`.
  4. A smoke says which commit it tested: the coordinator reports its image's commit at
     `GET /version` (baked in at build, `FLEET_COMMIT`), and the smoke prints it beside its run's
     commit (`tested_commit`, `run_commit`, `same`).

  A deploy refused because `keep-built` holds a newer lane build is recovered by that build's own
  lane-started release; the refusal also names a `workflow_dispatch` at main's head.
- `release.py select --stack S --built --running R` (or `--digest D`; R is the digest S's
  coordinator runs now, or `none`) takes D from `keep-built`, moves `keep-S-next` to D,
  `keep-S-previous` to R, then `keep-S-current` to D, and reads them back. Both digests carry a protected tag after every write, a rollback (a swap of
  current and previous) included, and a selection that stopped part way completes when run again.
  Selecting the digest S already runs leaves `keep-S-previous` where it is. Configure the
  coordinator with D after the selection; R stays as the rollback target.
- `release.py copy --digest D` (prod CI, `LAMBDA_TILE_REPO` set to prod's repository) copies D from
  staging's repository into prod's as `from-stage-<hex>` and refuses unless prod's repository then
  holds D under that tag; it moves no `keep-` tag. A digest prod's repository already holds under that
  tag is not copied again; one it holds without the tag is copied again, so a rerun converges.
- `release.py rollback --stack S --running R` needs R to be `keep-S-current`, selects
  `keep-S-previous`, and keeps R as previous, all in S's own repository.
- Selections of one stack run one at a time: the script fails when another holds that stack's
  lock on the host.

An image its stack does not run and cannot roll back to keeps no protected tag and expires once five
newer images exist in its repository. `fleet/lambda/test_release.py` checks both repositories
against a model of each policy.

### The tunnel

Every connection is TLS to the endpoint's name, verified against the public roots, and starts
with one JSON line from the tile, its hello, answered by one line from the endpoint:

```
{"v":1,"kind":"control","slot":"lam-1","generation":7,"env":"9f3c2a71b0de","started_ms":1795300000000,
 "credential":"<expires_ms>.<hex>","instance":"5d8e1b4c7a20","instance_boot_ms":1795299940000}
{"ok":true}
```

- `env` is a random id the environment draws at start and `started_ms` when it started.
- `instance` names the managed instance by a hash of its DMI board asset tag (never the
  value), and `instance_boot_ms` is its kernel's boot time (`btime` in `/proc/stat`).
  Environments on one instance share both, so the coordinator can tell an environment that
  landed on an instance it already had from one that waited for Lambda to launch an instance.
- `credential` is `<expires_ms>.<hex HMAC-SHA256>` over `v1`, the slot, the generation and
  the expiry, one per line, keyed with a key derived from the fleet's scene token, so every
  coordinator of the fleet accepts it across a restart.

A refusal is `{"ok":false,"error":"<reason>"}`: `bad_hello`, `unauthorized` (not minted for
this slot and generation, or expired), `stale_generation` (the endpoint wants a newer
generation), `superseded` (an environment of the same generation that started later holds the
tile), `unknown_stream`. `unauthorized`, `stale_generation` and `superseded` end the
environment's tunnel for good; the tile dials again after any other end (`bad_hello`,
`unknown_stream`, a lost connection), 1 s doubling to 30 s, from 1 s again after a session that came up.

The endpoint keeps one session per slot. Of two environments of one generation, the one that
started later holds the tile, whatever order they dial in (Lambda replaces an environment on
its own, and the old one keeps answering for a while). After the hello of a control
connection, the endpoint sends one JSON line per message and the tile answers pings:

| endpoint to tile | |
|---|---|
| `{"open":{"stream":3,"port":"tls"}}` | dial a data connection for stream 3 and join it to the renderer's `tls` (8443) or `http` (8080) listener |
| `{"ping":{"n":1}}` | every 10 s; the tile answers `{"pong":{"n":1}}` |
| `{"close":{"reason":"superseded"}}` | the session ends for good |

Either side drops a control connection that delivers nothing for 30 s. A data connection is
a hello with `"kind":"data"` and the `stream` id, then the stream's bytes unchanged in both
directions; the endpoint takes it only from the environment holding the tile, for a stream it
is waiting for, within 10 s of asking, and at most 256 streams per tile wait at once.

## Aggregator

`fcvm fleet aggregate` joins one region's tiles into one stream: the agent runs one per
GPU host for its band, the coordinator one for the EC2 half. It subscribes to every tile
(`<renderer url>?h=<tile height>&q=hi`, near-lossless; the renderer's highest bitrate
until `q=hi` exists), decodes each frame, and for each slot `k` (t = k/30) waits until
every streaming tile has its frame for `k` or `--late-ms` past the slot's time (default 150;
the broadcast's is 500). It then draws each tile's inner rectangle (crop margins dropped) at
its place in the region: a tile without its frame for `k` at its newest older one, and one
with no frame within the last 3 slots black (relaunching, dark, down). A tile whose frames keep
coming, but all after their slots are drawn (a machine that has just started, its clock still
slow), is drawn at its newest one, behind the others, until 100 ms pass without a frame. When the newest tile
frame is more than the wait's slots and two more ahead of the next slot, it skips to 3 slots
behind that frame. It encodes the region once (libx264, zero-latency tuning, no B-frames, a
keyframe every 2 s, High profile 4:2:0, BT.709 limited range). Decoding and encoding run in
`ffmpeg` child processes; the host needs the `ffmpeg` CLI with libx264.

- `GET /frames` (WebSocket): the renderer's frame protocol. The header is
  `{"codec","width","height","full_width","full_height","x0","y0","fps":30,
  "crop":{"left":0,"top":0,"right":0,"bottom":0},"aggregate":true,"tiles":[...]}`,
  `x0, y0` the region's top-left pixel in the whole image; then FCVF frames, each at the
  slot's `t`, with flags bit 1 set when any of its tiles is drawn black. A viewer that
  joins gets the header and every frame since the last keyframe, then live frames; one that
  falls behind resumes at the next keyframe. A
  layout change sends a new header and a keyframe. A tile stream's own header can change
  mid-stream (a re-tile changes its height at `rect_from_frame`); the aggregator takes the
  new header and decodes the frames that follow at its size. Each generation subscribes
  with `?h=` of its own tile height. A renderer reads that height under the rectangle it
  draws at that moment, which for a new generation's streams is still the old one, and
  keeps `full_height` when it moves ("Layout generations"). So when a stream's header has a
  `full_height` other than the region's image (by more than rounding), the aggregator sends
  `{"h": <height>}` with the height that makes them equal.
- A tile whose `full_width x full_height` is the region's grid is copied pixel for pixel.
  Any other is resampled (bilinear) onto the region's grid, so a tile covers its whole
  place at whatever size it streams.
- A layout of a newer `generation` (a re-tile) swaps the way the page does: the aggregator
  keeps composing the old layout up to the frame before `from_frame` and subscribes to the
  new layout's tiles, dropping their frames before `from_frame`. The new layout is ready
  once every tile of it has delivered a frame at or after `from_frame` (or 2 s have passed
  since `from_frame`'s time, or since the layout arrived if that is later; a tile that has
  delivered nothing is then drawn black); one in which nothing streams is ready at
  `from_frame`'s time. It is composed and encoded from then on, from the first frame every
  tile still holds, and takes over with a new header and a keyframe once the old composite
  has sent its slots before `from_frame`, without waiting for late tiles, and ended. The
  old composite has 1 s for that, then 250 ms once cancelled; nothing it encodes later is
  sent. The new composite's output is held meanwhile, for as many slots as that takes (60
  at a 500 ms wait, 58 at 150). Past that, which takes an aggregator that has stalled, it
  is dropped up to its next keyframe: viewers hold the old composite's last frame until
  that keyframe has been encoded, then the picture jumps ahead, by 2 s if the first
  keyframe alone was dropped. Across a new header `t` may repeat once or jump. Until the
  new layout takes over viewers hold the old composite's last frame. No frame mixes the two
  generations. A layout of the same generation in which only tiles' URLs changed (a tile
  restarted, or lent to a visitor) moves those tiles' subscriptions and nothing else: the
  composite sends every slot under the header it has, and a moved tile is black until its
  new stream's first frame. Any other layout of the same generation replaces the old one at
  once. If the new layout's pipeline stops before it takes over (its encoder failed),
  the old layout keeps composing past `from_frame`. If it stops while the old composite is
  sending its last slots, the new layout is tried again after 1 s (doubling, as below, also
  when a retry does not start), to take effect a second after that; a publishing pipeline that stops is
  started again after 1 s, doubling to 30 s. A viewer that falls behind the stream starts
  again from the newest keyframe.
- In an aggregator that pushes (the broadcast) the old composite does not stop at
  `from_frame`: it sends every slot until the new layout is ready, and the new one starts at
  the slot after its last. The stream therefore goes on when a new tile's first frame is late.
  At `from_frame` the old composite gives the new one 3 slots' time to be ready, so a re-tile
  whose tiles are all on time still switches at that frame. From `from_frame` on it draws the
  frames its tiles deliver where their headers put them, the newest on top, and leaves the last
  picture where no tile draws any more. A layout with another `epoch_unix_ms` switches at
  `from_frame`, as in a region's stream. The page takes a region's frames from `from_t` on for
  the new generation's, so the aggregators it reads keep the rule above.
- The region's size is its share of a whole image `--image-height` tall (default 1080):
  the fcvm half of a 1920 x 1080 image is 960 x 1080. `?h=` is accepted and ignored. A
  fleet renderer streams a tile at most 1080 tall ("Stream limits"): a tile taller than
  that at `--image-height` is refused.
- `admit_keys` in a layout (the coordinator's admission keys, hex): the public
  listener's `/frames` needs a first message `{"admit": "<direct token>"}` made with
  one of them within 5 s (the socket is closed with 1008 otherwise; before a layout with a
  key it answers `503`; it takes no message over 4 KiB), and the aggregator's own tile
  subscriptions send a token it makes with the first. The coordinator's poster sends one
  the same way. The agent passes its scene's keys; the coordinator its own. Each tile
  reader names a viewer of its own, `aggregator-<id>`, in every token it makes (a renderer
  serves one stream per viewer, and `q=hi` only to an aggregator: "Stream limits").
- The public listener serves one stream per viewer and at most 512 at once, as a renderer
  does ("Stream limits"): a stream whose token names a viewer that already streams closes
  the older one with 1008 and takes its place once it has ended, so the count never passes
  the cap. The close waits at most 0.5 s (`REPLACED_CLOSE_WAIT`) to be sent; an older stream
  whose client stopped reading is dropped without it. A new viewer past 512 is closed with
  1013.
- `POST /layout`: `{"epoch_unix_ms","image_aspect","region":{x,y,w,h},
  "tiles":[{"id","rect","url"}],"generation","from_frame"}` (`generation` and `from_frame`
  default to 0: the layout generation of the tiles' rects and its frame; the agent sends
  its placed slots' newest, the coordinator the EC2 side's). Nothing returns the layout. A
  `POST /layout` needs `Authorization: Bearer <token>` when the aggregator was started with
  `FCVM_FLEET_AGGREGATE_TOKEN` in its environment (the agent and the coordinator make one
  for the aggregator they run), and otherwise comes only from this host (a loopback
  address); anything else is refused with 403.
- `GET /stats`: frames out, the output bitrate over the last 10 s, and percentiles of
  `after_last_tile_ms` (last tile frame used to the region frame out of the encoder),
  `after_first_tile_ms`, `encode_ms`, `tile_lateness_ms` and `out_lateness_ms` (wall
  clock minus the slot's scene time), and per tile whether it is streaming.
- `--tls-listen <addr:port>` (repeatable, with `--tls-file <path>`) also serves `GET
  /frames` and `GET /healthz` with TLS on that address, for browsers on an https page.
  `/layout` and `/stats` are served on `--listen` only, which must be a loopback address (any
  other is refused at start). `--tls-file` is the file the agent writes
  for its renderers (`tls.json`, `{"cert", "key"}`, PEM; see the agent's `--tls-secret`):
  it is read again every 2 s and a new version is used for the connections that follow;
  a version that does not load is logged and the previous one kept.

### Pushing to a live ingest (the broadcast)

`--push-url-env <VAR>` also pushes the stream to the URL in that environment variable
(`rtmps://<endpoint>:443/app/<stream key>`; the variable keeps the key off the aggregator's
command line, and the child's stderr reaches the log with the URL and the stream key taken
out). The aggregator writes FLV to an `ffmpeg` child that copies it there: an
`onMetaData` tag naming the size first (so the copy probes nothing), the video, and a silent
AAC-LC track (48 kHz mono, a frame every 1024 samples up to each video frame's time; IVS
serves a stream without audio about 3.4 s later). A child that exits is started again after
1 s, doubling to 30 s. The push starts at a keyframe, and after frames are lost (the pusher fell
behind) waits for the next one. Each frame's FLV timestamp is its scene time in milliseconds
after the first pushed frame, so a skipped slot is a gap. Each frame's access unit carries,
before its first slice, an SEI message of type 5 (user data unregistered) with UUID
`6a0e3c5d-9b41-4f2e-8d77-1c52f30ab619` and the JSON payload

```json
{"t": 1234.533333, "e": 1761134400000}
```

`t` the frame's scene time (seconds) and `e` the scene epoch (unix milliseconds), so the
frame's wall time is `e + 1000 t`. A player reads it as the frame is shown (the IVS web
player's `MetadataEventType.SEI`).

A pushing aggregator logs one info line a minute, `broadcast tiles, last 10 s`: frames
composed, the shares of tile places drawn at an older frame (`held_pct`) and black
(`black_pct`), and the percentiles of `tile_lateness_ms` (of the frames drawn at their own
slot), `decode_ms` and `encode_ms`. The coordinator's log is where the broadcast's late tiles
show, since its `/stats` answers on loopback only.

## Renderer

The renderer is the program in the container of every GPU VM (fcvm and EC2
alike). It draws one rectangle of one shared image and streams it as H.264.
The agent (or, locally, any client) sets the scene with `POST /scene`;
browsers read frames from `GET /frames`, a poster frame from `GET /still`
and stats from `GET /health`.

The renderer listens on `0.0.0.0:8080` (IPv4 and IPv6, plain HTTP and
WebSocket) for host-local clients, and, given a certificate, on `:443` with
TLS for browsers (HTTPS and WSS, the same routes; see "TLS"). Source:
`fleet/renderer/`.

### Access

Its addresses are public (a slot's IPv6, a tile's DNS name), so a renderer that runs for
the fleet checks who sets its scene and who streams it. It runs for the fleet when
`SCENE_TOKEN_FILE` (a file holding the token: a tile instance) or `TLS_CERT_FILE` (the
certificate JSON, whose `scene_token` field is the token: a VM on a host agent) is set.

- `POST /scene` and `POST /budget` need `Authorization: Bearer <scene token>`: `401`
  without it, `503` while no token can be read. The file is read again whenever it changes
  (a new inode, size or modification time), and a removed file authorizes nothing.
- `GET /frames` needs a direct token, and is `503` while no scene has brought a key to check
  one with (`admit_keys`).
  What a stream may ask for, and how many streams run at once, is under "Stream limits".
- `GET /still` and `GET /raw` need the scene token as `POST /scene` does (`401` without it,
  `503` while none can be read): no viewer uses them, and each makes the renderer draw or
  encode a frame for the caller.
- The scene token is the `scene_token` field of the certificate secret ("Certificate"
  under the coordinator), so it reaches each renderer the way its certificate does. The
  coordinator adds one when the secret has none (32 random bytes, hex; two coordinators
  adding one at once agree, since both write with a request token derived from the version
  they read and the service stores only the first), keeps it through every renewal, and
  every hour puts its own back into a version that lost it; the host agents and tile
  instances read it with the certificate. To rotate it, store a new one, then restart the
  coordinator and relaunch the tiles and hosts: a tile reads its token once, at boot.

A renderer with neither variable set (a local run) takes any scene and streams at once.

### Stream limits

A fleet renderer serves a stream no more than the page asks for, and a bounded number of
them (`fleet/renderer/src/access.h`):

- `h` is at most 1080 (`FLEET_MAX_STREAM_H`), the largest height the page asks for
  (`STREAM_HEIGHTS` in `fleet/web/core/layout.ts`, already scaled by the device pixel ratio);
  `400` above it, before the upgrade. A height message above it is ignored.
- `q=hi` is for an aggregator: a stream asking for it
  must be admitted with a token naming a viewer `aggregator-<id>` (the aggregator's own
  tokens, `subscriber_name` in `src/fleet/aggregate/mod.rs`), and is closed with 1008 ("q=hi
  is for aggregators") otherwise; a `{"q": "hi"}` message from such a stream is ignored. The
  page asks for `std`, `mid` and `lo` only.
- One stream per viewer: a stream admitted with a token naming a viewer that already
  streams from this renderer ends the older stream (its connection is shut down), so a
  reloaded page streams at once and one token, or the page's refreshed token for the same
  viewer, never holds two. Each of an aggregator's tile readers names a viewer of its own.
- At most 512 streams at once (`MAX_FLEET_STREAMS`): a stream past it is closed with 1013
  (try again later), except one that replaces its viewer's own. 512 is the coordinator's
  most seats (`MAX_SEATS`, 500, the default `--direct-capacity`) and 12 for the aggregators
  that read a tile (`STREAM_RESERVE`, `src/fleet/coord/admission.rs`); a coordinator with a
  broadcast does not start with `--direct-capacity` above 500.

A renderer outside the fleet keeps the earlier limits: `h` up to 2160, any `q`, any number
of streams, and no token while no scene has brought `admit_keys`. The phone streamer and the Windows bridge serve frames with the renderer's code,
under the same limits.

### Connection limits

Every server built on the renderer's code (the renderer, the phone streamer, the Windows
bridge; fleet or not) bounds the connections that have not reached a stream
(`fleet/renderer/src/access.h`; measurements in `fleet/renderer/README.md`, "Connections
that reach no stream"). A connection is pending from accept until it is admitted to a stream
or a mirror, its request is answered, or it ends.

- At most 512 are pending at once (`MAX_PENDING_CONNECTIONS`, the stream cap). One more is
  closed at accept: no TLS handshake, no response.
- At most 16 from one source (`MAX_PENDING_PER_SOURCE`): an IPv4 address (an IPv4-mapped
  address counts as its IPv4 address), or an IPv6 /64. Loopback, private (10/8, 172.16/12,
  192.168/16, 100.64/10, fc00::/7) and link-local sources count only against the 512: they
  are the host's relays (a tile instance's nginx, a GPU host's published-port proxy and IPv4
  front), each carrying many viewers.
- The TLS handshake and the request header share one 10 s deadline from accept. The
  admission message on `/frames` and `/mirror` then has its 5 s ("Access").

A server behind a relay sees the relay's address for every viewer, so each relay in front of
a fleet server counts its clients by the same source rule (an IPv4 address, or an IPv6 /64)
and closes one past its cap without a response:

- An EC2 tile's nginx (`fleet/ami/tile/nginx-renderer.conf`): at most 32 requests in
  progress from one source, on every route; a frame socket counts for as long as it streams.
  A page holds at most 3 sockets to one tile (its stream, the address-family probe's, and
  across a reload the old page's stream until it closes), so 32 is about ten viewers behind
  one address, and one client needs 16 sources to hold all 512 of the renderer's pending
  places. The TLS handshake and the request header each have 10 s, and nginx gives the
  renderer 5 s to accept.
- A GPU host's IPv4 front ("The IPv4 front"): at most 32 connections from one source still
  in their ClientHello, 32 relayed to one place and 256 relayed in all.
- A GPU host's published ports (the places' own IPv4 ports, which fcvm's routed networking
  relays into each VM): at most 32 connections from one source on one VM's published ports
  (`fcvm podman run`/`snapshot run --publish-limit-per-source`, which the agent passes with
  every TLS port). The host's own addresses are not counted there: the IPv4 front connects
  from them, and has counted each viewer already.

### Coordinates and time

- **World units are kilometres.** A position is `[x, altitude, z]`: `x` and
  `z` are horizontal, the second number is the altitude above sea level. The
  renderer bends the world into a planet (radius 6360 km) itself, so altitudes
  stay altitudes anywhere on the map. The default flight works around
  `x, z in [-60, 0]`; land, sea and mountains continue in every direction, at
  the same cost per frame.
- The eye is kept at least 120 m above the sea, the lakes and the broad shape
  of the ground, and about 80 m above any spur that stands higher than that; a
  keyframe below is lifted. One above 1,000 km is lowered to it, and a scene
  with a camera more than 10,000 km from `x, z = 0, 0` is refused. Above about
  10 km the terrain march reaches the horizon, and above 60 km the camera is
  outside the atmosphere, which is then drawn as a limb around the curved
  planet (`tools/scene-high.json` holds at 80 km).
- The world has one fixed landmark: an orbital ring, a band 120 km wide at
  420 km above the surface on an axis through the planet's centre, seen as an
  arc over the southern sky: lanes of plating and solar panels, lattice edges
  and two open gaps crossed by trusses. It shades the ground where it crosses
  the sun and is dark where the planet's shadow falls on it. It is part of the
  world, like the terrain, and needs nothing in the scene.
- Round 6: mountain basins hold lakes (water at a level of their own, a few
  metres below the basin floor); the sea is at altitude 0. The eye is kept 120 m
  above either.
- **`t`** is seconds since `epoch_unix_ms` on the VM's clock (chrony keeps the
  VMs in step): `t = (now_unix_ms - epoch_unix_ms) / 1000`.
- **Frames are drawn on a fixed grid of times:** `t = k / 30` for integer `k`
  (`FPS`, default 30). Every renderer draws the same `t` values, so frames of
  different tiles with equal `t` are the same instant; a renderer that cannot
  keep up skips slots rather than drawing between them. The `t` in a frame
  header is that exact double.

### `POST /scene`

`Content-Type: application/json` is required (anything else is `415`), so a
web page cannot send a scene without a CORS preflight, which the renderer never
grants. The body is at most 1 MiB.

```json
{"epoch_unix_ms": 1761100000000,
 "rect": {"x": 0.5, "y": 0.0, "w": 0.0625, "h": 0.111},
 "image_aspect": 1.7778,
 "camera": [{"t": 0.0, "pos": [-16, 0.3, -19], "look": [-42, 1.3, -72], "fov_deg": 60.0}, ...],
 "time_of_day": 0.30,
 "words": [{"text": "HELLO", "t": 12.0}],
 "lights": [{"pos": [-36, 1.75, -61], "color": [1.0, 0.45, 0.15], "t": 30.0}]}
```

`Authorization: Bearer <scene token>` is required on a fleet renderer ("Access").
`admit_keys` (optional): the coordinator's admission keys, hex, newest first, at
most 4 (see `GET /frames`). The coordinator always sends them, with or without a
broadcast; they never appear in a browser's snapshot.

| field | meaning | accepted |
|-------|---------|----------|
| `epoch_unix_ms` | the scene clock's zero | integer |
| `rect` | this renderer's part of the whole image, normalized, origin top-left | inside the unit square, `w` and `h` at least 1/256 |
| `image_aspect` | whole image width / height | 0.1 to 10 |
| `camera` | keyframes; sorted by `t` on arrival | 1 to 4096 entries; `fov_deg` (vertical) 1 to 170 |
| `time_of_day` | sun position: 0.25 sunrise, 0.5 noon, 0.75 sunset (the built-in scene uses 0.245, golden hour) | 0 to 1 |
| `time_of_day_keys` | the same by scene time: `{"t", "time_of_day"}` (see "Time of day keys") | optional; at most 64; absent, null or empty means `time_of_day` in every frame |
| `words` | viewer text: `{"text", "t", "text_style"}` (see "Words, the clock and lights") | optional; may be empty |
| `lights` | viewer lights | optional; may be empty; `color` components 0 to 64 |
| `weather` | weather keys: `{"t", "cover", "towers", "rays", "snow_line_km"}` (see "Weather") | optional; at most 64; absent, null or empty means the defaults throughout |
| `budget` | pixel-samples per frame for every tile (see "Budget") | optional; 10,000 to 50,000,000; absent means the renderer's `BUDGET` |
| `layout_generation` | the coordinator's layout this rect belongs to (see "Layout generations") | optional; a non-negative integer or null |
| `rect_from_frame` | the first frame (scene time x 30) drawn with `rect` | optional; a non-negative integer or null |
| `previous_rect` | the rect drawn for frames before `rect_from_frame` | optional; null, or a rect as above; needs `rect_from_frame` |

Answers `200 {"ok":true}`, or `400 {"error":"<what is wrong>"}` naming the
field. A scene replaces the previous one whole.

#### Layout generations (addition, round 10)

The coordinator re-tiles a running wall by posting every renderer a scene with
a new `layout_generation`, its new `rect`, its old one as `previous_rect` and
one `rect_from_frame` K shared by all of them, far enough ahead that every post
arrives first. Each renderer then:

- draws frames before K with `previous_rect` and frames from K with `rect`, so
  the frames before K stitch under the old layout and the frames from K under
  the new one;
- starts its history again at K (every renderer, whether its rect moved or not:
  a moving frame reads the 8 frames before it, and those were drawn under
  another layout on some neighbours), so frame K and the 7 after it draw like
  the first frames of a stream;
- sends every subscriber a new text header at frame K, with the new tile's
  size and position and `layout_generation`, followed by a keyframe. A
  subscriber keeps the whole image's height: its height is converted so that
  `full_height` stays what it was under `previous_rect` (asked at `h=270` for a
  1/2-high cell of a 540-high image, it gets `height` 540 after a move to a
  full-height column).

A scene whose `layout_generation` is the one in force, or already pending,
changes nothing about the switch (the coordinator re-posts the same body).
Without `layout_generation` a scene takes effect at once, as before: it
cancels a pending switch, and headers sent after it carry `layout_generation`
null. If a generation was in force, every open stream gets a new header (and a
keyframe) with `layout_generation` null at the next frame, even when the geometry
is unchanged. With it
and no `previous_rect`, the new rect applies from K and frames before K use it
too. A re-tile keeps the clock, so it keeps the budget schedule (see "Budget"),
and the budget the coordinator re-posts after the scene, with a `t` at or
before the current frame, changes nothing: every frame drawn between the two
posts already has the grid's budget.

A switch must skip no slot: a tile that skips one lacks that frame in its
history, and its moving frames stop matching its neighbours' for 8 frames. So
the renderer opens the new layout's encoders ahead of K, on a separate thread,
as soon as the scene arrives, and tears the old ones down on that thread after
K (opening took 10 to 25 ms per encoder and tearing down 29 to 245 ms on a T4;
done on the render thread they skipped 1 to 8 slots at K). K must leave time
for that: at least 0.5 s after the last post arrives.

#### Camera interpolation and holds

- Between two keyframes that differ, `pos` and `look` follow a Catmull-Rom
  spline (tangents scaled to each segment's duration) and `fov_deg` is linear.
- **A hold** is a run of consecutive keyframes with identical `pos`, `look`
  and `fov_deg`. Inside it the camera is exactly still. Before the first
  keyframe and after the last, the nearest keyframe holds (and joins any hold
  it starts or ends).
- Next to a hold the tangent is zero, so motion eases out of and into holds.
- To let the image converge, include holds: two equal keyframes a few seconds
  apart. The coordinator's directed camera includes none: its path never stands still,
  and its moving frames rely on the reprojected history (below).

#### Words, the clock and lights

A word (an entry of `words`):

| field | meaning | accepted |
|-------|---------|----------|
| `text` | the message | a string; printable ASCII is kept (other bytes below 0x80 become `?`, bytes from 0x80 are dropped), at most 28 characters, case kept |
| `t` | scene time at which it appears | a number |
| `text_style` | how it is drawn (round 12) | optional; `lockup` (the default), `skywriting` or `landmark`; absent or null means `lockup`; any other value is refused with `400` naming `words[].text_style` |
| `system` | the coordinator wrote it, not a viewer (see "System words") | optional boolean the renderer ignores; absent means false |

- Each word is drawn in the `text_style` it was sent with. Only the newest
  word that has appeared and not yet expired is drawn: a newer one replaces
  it whatever either's style. There is no scene-wide style.
- All text is set in Inter (SIL Open Font License 1.1,
  `fleet/renderer/fonts/OFL.txt`), weight 600, from a signed distance atlas
  built into the binary (`src/font_sdf.h`, generated by
  `tools/make_font_sdf.py`), with the font's kerning. It is drawn every frame
  at that frame's `t`, exactly (no sampling), as rays against geometry in the
  world, on top of the accumulated image (below), so every tile draws the
  same pixels.
- **The clock** is always drawn, the same in every style: the time of the
  frame (`epoch_unix_ms / 1000 + t`, to the second) in America/Los_Angeles,
  labelled `PDT` or `PST`. Daylight time runs from 2:00 local on the second
  Sunday in March (10:00 UTC) to 2:00 local on the first Sunday in November
  (9:00 UTC); the renderer applies that rule in code. Warm white type, 2.9%
  of the image height to the cap, its left end at 5% of the width from the
  left edge and its cap top at 17% of the image height from the top, whatever
  the word's style. Its digits sit on one fixed advance so it does not shift
  as it counts. It stands 1.2 km in front of the camera, along the camera's
  right and up axes (so it keeps its place in the frame), and it is drawn
  over whatever the pixel shows: no cloud or terrain hides it. Its light is
  set against the frame's exposure, so it is near white at any time of day,
  and a soft shade around its letters (fading out over 0.14 em) holds what
  lies behind them below 0.22 of the exposed range: bright cloud is darkened,
  dark sky and ground are left as they are.
- A word appears at its `t`, fading in over 1.5 s, and fades out at 90 s
  (skywriting sooner, below). By style:

| style | the word |
|---|---|
| `lockup` | the clock's type at 4.9% of the image height to the cap, 6 km out (the haze dims it and scatters its light around the letters), with the same shade at 80%, left-aligned with the clock above it, its cap top at 8% of the image height from the top; a line wider than 57% of the image breaks at its middle space onto two lines (the last line keeps the one-line baseline, the first sits above it). Laid out on the screen like the clock; nearer terrain hides it: where the first hits of a pixel and its 8 neighbours lie on both sides of the word, the ground is marched up to the word at four fixed points of the pixel and the word shows through the share that meet none (round 17). Its glow is drawn toward the letters' own color over about 0.12 em, never brighter than them. |
| `skywriting` | smoke written across the sky 9 km out, in the plane facing the camera where it was when the word arrived (upper middle of that view), 8.5% of that view's height to the em. Puffs lie along each glyph's centreline (from the glyph's skeleton, 0.055 em apart) and appear left to right at 2.2 em/s. At the head a puff is the stroke's own width and dense; behind it each grows 0.003 em a second (thinning, keeping its smoke), drifts with the wind (0.008 em/s right, 0.003 em/s up) and wanders on its own. Lit by the sun with the clouds' own scattering (several orders, through the puff's depth toward the sun) and by the sky. It holds until 25 s after the last letter, then fades out over 8 s. |
| `landmark` | big solid letters standing on a ridge in the view the camera had when the word arrived, facing where the camera was, cap height 6.5% of that view's height. The ridge: of the ground a fan of rays just below the horizon meets first (2.5 to 14 km out, above the sea), among the points at least 60% as high as the highest, where the whole row is in that view, no ground hides it (checked 0.15, 0.4 and 0.7 em above the ground along it) and the ground under it is flattest; 6 km ahead when there is none. Each letter stands on the ground under its middle. The glyphs extruded 0.22 em, painted white, lit by the sun (shadowed by terrain and clouds) and the sky; they cast shadows on the terrain in the path-traced samples, nearer terrain hides them, and at dusk a soft warm light runs along the edges of their faces. A new landmark word starts a new hold. |

Skywriting and the landmark stay where the camera was looking when the word
arrived, so a moving camera can leave them behind; the clock stays on the
screen.

- A **light** appears at its `t` as a glowing sphere (35 m) of its `color`, and
  lights the terrain within 3 km. At most 32.

#### Weather (addition, round 14)

`weather` is a list of keys. A frame draws the weather at its layer's time:
the frame's `t`, or the hold's start while the camera holds (so a hold keeps
one weather and converges). Between two keys each field eases from one to the
next (smoothstep of the fraction of the span); before the first key and after
the last the nearest key holds. With no keys every field has its default,
which is the sky through round 13.

| field | meaning | accepted |
|-------|---------|----------|
| `t` | scene time of the key | a finite number; keys are sorted by `t` on arrival |
| `cover` | cloud cover: 0 a clear sky, 0.5 the default, 1 nearly overcast (it moves the coverage threshold of the cloud field) | optional; 0 to 1; default 0.5 |
| `towers` | 0 fair-weather cumulus with tops at 5.6 km (the default), 1 towering cumulus whose densest cores reach 9.6 km | optional; 0 to 1; default 0 |
| `rays` | crepuscular rays: haze below the cloud base, densest near the ground, lit by the sun only where the clouds let it through, so the gaps throw beams and the clouds' shadows lie across the air; strongest looking toward a low sun. 0 draws no haze and costs nothing | optional; 0 to 1; default 0 |
| `snow_line_km` | altitude where snow starts on flatter ground (steeper slopes need more height); 1.6 is the default, 0.5 a winter landscape, 2.6 only the peaks | optional; 0 to 4; default 1.6 |

A field outside its range, or a key without `t`, is refused with `400` naming
the field. A change of the weather a hold draws starts a new hold.

#### Time of day keys

`time_of_day` takes effect in the frame after its scene arrives, so while the day moves two
tiles whose posts arrive apart draw different light in the same frame (#3154).
`time_of_day_keys` is a list of `{"t", "time_of_day"}`, and with it a frame's light depends
only on its scene time: between two keys the time of day moves evenly and always forward
through the day (0.815 to 0.185 passes midnight); before the first key and after the last the
nearest key holds. `time_of_day` is then not drawn, and stays required. `t` is a finite
number, `time_of_day` is 0 to 1, both are required in a key, and keys are sorted by `t` on
arrival.

- **A late or lost post.** The coordinator publishes a flight's keys when it decides the next
  stop, 2 s before the flight starts, the last one at the arrival. A tile that gets no scene
  after that draws the whole flight's light and then holds the arrival's, which is the light
  of the whole stay. A tile whose post of the flight itself is more than 2 s late holds the
  light of the stop before until the post arrives, and then has the light of the others.
- **A held camera** (a borrowed tile) draws each frame's own light, not its hold's start's as
  the weather does. While the light moves its frames accumulate nothing, as with a moving
  camera; its clouds and water stay the hold's.
- **Mixed versions.** The coordinator goes on posting `time_of_day` once a second during a
  flight. A renderer from before the keys ignores them and draws that; a renderer given no
  keys draws `time_of_day`.

### `GET /frames?h=<height>&q=<quality>` (WebSocket)

`h` is 16 to 2160 (16 to 1080 on a fleet renderer). `q` is optional: `hi`, `std` (the
default), `mid` or `lo`; see "Stream quality" and, on a fleet renderer, "Stream limits". A fleet
renderer answers `503` while no scene has brought `admit_keys` ("Access"). With them the client's first message must be
`{"admit": "<direct token>"}` (the coordinator's `admission` message), made with one of
them and not expired, within 5 s; anything else closes the socket with 1008 before a
frame is sent. The URL never carries the token, so no proxy or access log holds one. The
renderer keeps the newest keys and the ones before them (at most 4), so a token made just
before a new key still opens a stream; a scene without `admit_keys` takes them all away.
The token is checked when the stream opens, not while it runs. The tile's size follows from `h` and the rect; see
"Tile geometry". The first message is text:

```json
{"codec":"avc1.64001f","width":512,"height":556,
 "full_width":1920,"full_height":1080,"x0":480,"y0":0,"fps":30,
 "crop":{"left":16,"top":0,"right":16,"bottom":16},"q":"std","bitrate":6830899,
 "layout_generation":2}
```

`codec`, `width`, `height` are the contract: the size of the delivered
(decoded) pictures. The renderer adds `full_width`, `full_height` (the whole
image's pixel grid at this height), `x0`, `y0` (the tile's top-left pixel in
that grid), `fps` and `layout_generation` (the layout the tile belongs to,
null without one; a new header arrives at the frame a new layout takes
effect).

**`crop` (addition, round 3).** Each picture is the tile plus an overlap of up
to 16 pixels (`MARGIN`) on every side that lies inside the image (none past the image's
own edges; one side is one pixel short where that keeps the size even). The
client draws only the inner rectangle:

```
source x = crop.left,  y = crop.top,
       w = width - crop.left - crop.right,  h = height - crop.top - crop.bottom
destination (in the whole image grid) = (x0, y0), same w x h
```

The overlap pixels are the neighbours' pixels, drawn under the same rules, so
the encoder codes each tile edge from both sides of it like any other pixels
inside its picture; a tile edge is never an edge of an encoded picture, where
H.264 neither deblocks nor predicts across. A client that ignores `crop` sees
each tile 16 pixels too large on its inner sides.

Then binary messages, each one access unit:

| bytes | content |
|-------|---------|
| 0-3 | ASCII `FCVF` |
| 4 | version, 1 |
| 5 | flags: bit 0 keyframe; bit 1, set only by an aggregator: a tile of the region is black ("Aggregator") |
| 6-7 | width, u16 LE (the delivered picture, overlap included) |
| 8-9 | height, u16 LE |
| 10-17 | `t`, f64 LE |
| 18-21 | frame number, u32 LE (the renderer's own count; it skips numbers for frames a subscriber did not get) |
| 22- | one H.264 Annex-B access unit; SPS and PPS precede every keyframe |

- H.264 High profile, no B-frames, NVENC with ultra-low-latency tuning,
  BT.709 limited range (signalled in the VUI), CBR at the quality's rate (the
  header's `bitrate`, bits per second).
- The SPS's VUI carries a `bitstream_restriction` with
  `max_num_reorder_frames` 0 and `max_dec_frame_buffering` equal to
  `max_num_ref_frames`. Without it a decoder must assume the level's
  MaxDpbFrames of reordering and holds that many frames before outputting
  one (Chrome on macOS: 7 or 8 frames, 234 to 268 ms). The page adds the
  restriction itself to an SPS without one (`fleet/web/core/sps.ts`), for
  renderers built before it.
- The first binary message is a keyframe. Keyframes follow at least every 2 s.
- **A stream's first frames (round 10).** A moving frame averages the 7
  frames before it, so a tile whose stream starts must have those 7 or its
  first frames differ from a neighbour whose stream started at another slot.
  When a tile starts drawing at a new size (a stream starts or changes
  height; not at a layout switch, where every tile starts its history at the
  same frame, and not for a whole-image renderer), it draws the current slot
  and the following ones back to back, unsent, until it has drawn 7 and is at least a
  slot ahead of the clock (at most 90 slots), then continues on the
  clock. A tile that took more than 90% of a slot for its last frame stops
  after 7 unless its frames are still getting faster (a GPU leaving its idle
  clocks: 585 MHz on a T4 against 1590, about 1.5 s to full speed): it cannot
  get ahead, and skips slots on the clock as before. Its first frame sent has
  all 7 behind it.
- **Warming (round 10).** A posted scene keeps the renderer drawing every
  slot for 10 s at the height it last streamed (540 before any stream), as
  it would for a subscriber. A tile that joins or rejoins the wall gets its
  scene before its stream, so its GPU has left the idle clocks and, when the
  stream asks for the height being drawn, the 7 slots before its first frame
  are already drawn and it starts at once. A stream at another height primes
  as above. The encoder opens on a
  second thread meanwhile, and NVENC's minimum frame size is asked once at
  start on that thread (opening a session to ask took about 250 ms on the
  render thread). Measured on a 2 x 2 grid at 270 px: priming took 111 to
  392 ms (7 to 13 slots; a GPU clocking up from idle draws its first frames
  slower than later ones) at 353,553 pixel-samples, so a stream's first frame
  arrived 0.1 to 0.4 s after it subscribed. At 500,000, where one cell drew a
  frame in about a slot, priming took up to 1.9 s (57 slots) and that cell
  still skipped a slot right after it, as any tile that slow does at any
  time; the controller's 70% target keeps tiles clear of that.
- The client may send text `{"h": <height>}`. The renderer then sends a new
  text header and continues from a keyframe at the new size.
- A subscriber whose oldest queued frame waited more than 200 ms, or that falls
  more than 90 messages or 16 MiB behind, has its queued frames dropped and
  resumes at the next keyframe (which the renderer then forces): a stalled link
  costs a keyframe, not seconds of old frames replayed afterwards. The socket
  holds at most 64 KiB not yet sent (`TCP_NOTSENT_LOWAT`), so what a stall backs
  up waits in that queue. 200 ms is 6 frames at 30 fps; a frame of 80 KB takes
  about 30 ms to send at 20 Mbit/s, so a reader that keeps up holds one or two.
- **Minimum size:** NVENC's H.264 encoder on a T4 takes nothing narrower than
  145 px or shorter than 49 px. When the requested height gives a smaller
  tile, the tile is drawn at the smallest larger even height that fits (a
  1/16 x 1/9 rect of a 16:9 image asked at `h=136` has a 146 x 146 inner
  rectangle). The header says the actual sizes; the client scales.
- The renderer draws once per frame at the largest height any subscriber
  wants, scales it down (area filter) for the smaller ones, and encodes each
  (height, quality) pair that has subscribers, once. A stream taller than the
  drawn frame (below) is scaled up bilinearly between pixel centres (round
  16; the area filter's box, narrower than a drawn pixel, picked one drawn
  pixel per stream pixel and magnified the frame into squares).

#### Stream quality (addition, round 4)

| `q` | bits per pixel of the delivered picture, at 30 fps | floor | cap | preset | for |
|---|---|---|---|---|---|
| `hi` | 4 | 2 Mbit/s | 160 Mbit/s | P4 | an aggregator on the same host that decodes and re-encodes once: near-lossless, so its own encode sees no tile edges |
| `std` | 0.8 (`ENC_BPP`) | 0.6 Mbit/s | 20 Mbit/s | P6 | the default; tile edges decode within the seam ratio of the unencoded image |
| `mid` | 0.45 | 0.3 Mbit/s | 20 Mbit/s | P6 | between `std` and `lo`: a wall whose `std` streams do not fit the viewer's link |
| `lo` | 0.25 | 0.15 Mbit/s | 20 Mbit/s | P6 | direct mode at high tile counts, where a browser receives many small tiles |

All four are CBR with no B-frames and the same keyframe rules. Measured
seam ratios and rates for `hi`, `std` and `lo` are in the PR and
`fleet/renderer/README.md`; `mid` has not been measured.

#### Tile geometry

For a requested height, `H` is `h` clamped to 16..2160 and rounded down to
even. Then

```
full_h = round(H / rect.h)          full_w = round(full_h * image_aspect)
y0     = round(rect.y * full_h)     x0     = round(rect.x * full_w)
W      = round(rect.w * full_w), rounded up to even
```

and the tile is whole-image pixels `[x0, x0+W) x [y0, y0+H)`. W is at most
4096 (NVENC H.264): when it would be wider, `H` is lowered to
`floor(H * 4096 / W)` rounded down to even and the geometry worked out again, so
the tile still covers the whole rect at a lower height. Tiles of a grid
asked at one height share `full_w x full_h`; neighbours meet with no gap and at
most one pixel of overlap, and an overlapping pixel is the same whole-image
pixel in both, drawn identically.

### `GET /health`

```json
{"fps":30.0,"heights":[240],"streams":[{"h":240,"q":"std"}],
 "gpu":{"name":"Tesla T4","temp_c":38,"power_w":64.2,"util_pct":70,"mem_used_mb":648.3,"mem_total_mb":15360.0,
        "clock_mhz":1590,"app_clock_mhz":1590,"max_clock_mhz":1590},
 "t":1234.5,"frame":5678,"boot_id":"9f0c2a6e41d84b7c8e2f5a1b3c4d6e7f",
 "ready":true,"render_ms":13.0,"encode_ms":0.5,"spp":3,"checkerboard":1,"hold":false,"hold_samples":0,"slots_missed":0,
 "startup_ms":{"gpu_ready":1515,"first_frame_drawn":1845,"first_frame_sent":1899}}
```

The first six keys are the contract. GPU numbers come from NVML, sampled once
a second; a value NVML does not give is `null`. `clock_mhz` is the graphics clock
when sampled, `app_clock_mhz` the application clock (the clock a busy GPU runs its
kernels at) and `max_clock_mhz` the board's maximum. The VM's agent and the EC2
tile set the application clock to the maximum at start: a T4's default is 585 MHz,
and the renderer, idle between frames, ran at it (renderer README, "GPU clocks").
The rest: `ready` (the GPU is initialized), `error` (only when the renderer has failed), `render_ms` and
`encode_ms` of the last frame, `streams` (each height and quality being
encoded), `spp` (samples per pixel drawn in it), `checkerboard` (see below),
`hold`/`hold_samples` (see below), `slots_missed` (frame slots skipped while a
subscriber was connected, since start), `viewers` (one per frame stream: its
height `h`, messages `queued`, the age `oldest_ms` of its oldest queued frame,
and `drops`, the times its queue was dropped to the next keyframe), and
`startup_ms`, milliseconds from the
process start (read from `/proc/self/stat`) to CUDA being ready, the first
frame drawn and the first frame sent to a subscriber (`-1` until it happens).
`boot_id` is 32 hex digits drawn at random when the process starts: a client
that reads a different one than before is talking to a restarted renderer,
which has no scene and no budget until they are posted again.
`drawn_h` is the stream height the last frame was drawn at (0 while nothing
streams). A renderer draws at the tallest height its streams ask whose frame
fits a frame slot, judged from its last 2 s of frames (render and encode), and
scales that frame to the taller streams: an opened 16:9 tile asks 720 against
the wall's 432, and on terrain a 720 frame overran its slot at the lowest
budget, which held the whole wall to that tile's rate. A height whose frames'
90th percentile passes 85% of a slot is left for the tallest height predicted
within 70%, and not drawn again for 60 s; a taller height is taken after 10 s at
one height when predicted within 65%. A height is predicted from the frames drawn
now: the trace in proportion to the samples the budget draws at that height, the
rest of the render in proportion to the drawn pixels, and the encodes as they are.
`layout_generation` is the layout in force (null without one), and
`layout_pending` (`{"generation", "from_frame"}`, present only while one is
waiting) the next.
`Access-Control-Allow-Origin: *` is set on this route only.

### Sampling, accumulation and determinism

Every pixel is a path-traced estimate. Its random numbers are seeded by
(whole-image pixel, seed, sample index), never by the tile or the GPU, and no
value is reduced across pixels, so a pixel's samples are the same wherever it
is drawn.

**Budget.** Each frame spends a fixed number of pixel-samples (its budget)
over the pixels it draws: its rect plus the stream overlap plus a guard band
(below), counted before clipping to the image. The samples per pixel are
`round(budget / drawn pixels)`, clamped to 1..64, so every tile of a grid
given the same budget draws the same number. Moving frames match across tile
edges only if every tile uses the same budget at the same slot and draws
every slot.

The budget for a slot is, in this order (round 8):

1. **A posted schedule.** `POST /budget` with `{"budget": B, "t": T}`
   (`Content-Type: application/json`; B in 10,000..500,000,000) sets budget B
   from the first slot at or after scene time T, until a later entry takes
   effect. With `"every_pixel": true` the entry draws at least one sample on
   every pixel of the drawn size (the larger of B and `budget_every_pixel` at
   that size), so it stays one sample a pixel when the drawn height changes. A later entry for the same slot replaces it. A T at or before the
   current frame applies from the next frame drawn. A new scene with the same
   `epoch_unix_ms` (a re-tile) keeps the schedule; one with a new
   `epoch_unix_ms` keeps only the budget in force at the last frame drawn, from
   slot 0, since the old entries' times are on the old clock; one with its own
   `budget` clears it (round 10; until then every scene cleared it, so a frame
   drawn between a scene post and the controller's next budget post fell back
   to `BUDGET` on some tiles and not others). `200 {"ok":true}` or `400`
   naming the field.
2. The scene's `budget`.
3. For a renderer drawing the whole image (`rect` is the unit square, so it
   has no edges to match) with `ADAPT=1` (the default): its own fit, rounded
   down to the ladder below.
4. `BUDGET` (250,000).

A hold keeps the budget it started with (its samples per frame and its
quality stay fixed while it accumulates); a new budget reaches a hold at the
next hold.

**Adapting a grid.** Each renderer reports in `/health`: `budget` (the last
frame's), `budget_source` (`schedule`, `scene`, `local` or `default`),
`budget_fit`, `every_pixel` (the last frame's schedule entry had it),
`budget_every_pixel` (half the drawn pixels: the budget at which a frame of the
last drawn size draws every pixel at one sample), `hq` (below), `trace_ms` (the part of `render_ms` spent drawing
samples) and `frames_2s` (over the last 2 s: `n`, `frame_ms_p50`,
`frame_ms_p99`, `frame_ms_max` for a whole frame including encoding and
sending, `render_ms_max`, `encode_ms_max`). `budget_fit` comes from a cost
model of the frames the renderer drew: the fixed part of a frame
(`render_ms - trace_ms`) and the cost per sample of each path (`trace_ms` /
samples drawn), each the 95th percentile over the frames of the last 180 s,
so the fit holds over what the camera has shown in that time instead of
following the latest frames (round 10: on the coordinator's directed camera
the latest frames' fit swung 2x and the grid budget changed 9 times in 2
minutes). It is 0 until the window spans 60 s (a controller leaves it out);
when the drawn size changes the model is kept and its fixed part scaled by the
pixels (a model started again left a tile whose height guard moved it between
two heights with no fit for 60 s at a time). `budget_fit_now` is the
same fit from the latest frames (smoothed over about five), for diagnosis. The model gives the most samples a
frame can draw in 70% of a slot, on the fast path below `HQ_SPP` samples per drawn pixel or on the
high-quality path from it; until a renderer has drawn a high-quality frame it
assumes that path costs `HQ_COST_PRIOR` (1.0) times the fast one per sample.
So a tile that cannot afford the high-quality path fits just under
`HQ_SPP` samples per pixel. Samples here are those of a frame that draws every pixel:
one on a checkerboard costs more, and counts as 1.5 at half the pixels and 2 at a
quarter. The fit is reported as the largest budget whose frame costs no more than that
(`budget_for_work`): a frame's samples step with its budget (a quarter of the pixels
under 0.3 per drawn pixel, half under 0.5, then every pixel at round(budget / pixels)
samples), so a budget just over half a sample a pixel draws twice the samples of one
just under it.

One controller sets one budget for all tiles of a grid. Every 2 s it reads
every tile's `budget_fit`, takes the smallest (the slowest tile governs) and
smooths it over rounds (half the way each round), and posts the budget in
force to every tile with one `t`, at least a second past the newest frame any
tile has drawn, so every tile switches at the same slot. The budget moves on
the ladder `250,000 x 2^(n/4)` (n from -8 to 40) with hysteresis: down, to the
rung under the fit, when the budget exceeds the smoothed fit by more than 5%,
and by at least a rung at once when any tile's `render_ms_max` is over 90% of
a slot; up, to the rung under fit / 1.15, after three rounds in a row that
allow it. It posts a first budget, and raises one, only when every tile has
reported a fit; while a tile has none (a model starting again at a new drawn
size), an overloaded frame and the fits that are known still step it down. Tiles never adapt on
their own. `tools/budgetctl.py` is the reference controller; the fleet
coordinator is to run the same rule.

**The high-quality path.** From `HQ_SPP` (8) samples per drawn pixel, with
every pixel drawing, a frame takes the high-quality path: the full cloud march
(fine steps of 1.5% of the distance, the light march every second step with
four samples, until transmittance falls under 0.01), a second diffuse bounce
with the first bounce's sunlight shadowed, a sun shadow march of up to 56
steps over 60 km, and 12 aerial-perspective steps. Below it a frame takes the
fast path of round 7. The choice follows from the budget and the tile size, so
every tile of a grid makes the same one at the same slot. `/health` and the
`/raw` tile header report `hq`.

**Checkerboard (round 4).** Where the budget gives under 0.5 samples per
drawn pixel, a frame draws one sample on half its pixels (stride 2: those
whose whole-image `X + Y + k` is even, `k` the frame slot), and under 0.3 on
a quarter (stride 4: one pixel of each 2 x 2 block, top-left, bottom-right,
top-right, bottom-left over four slots). At the default budget that is a 720p
or 1080p view; wall tiles keep a sample on every pixel. Every pixel that drew
nothing is filled from its 8 neighbours that did, at half their weight, and the
history below does the rest. Round 6: where one or more pairs of opposite
neighbours (left-right, up-down, the two diagonals) both drew and share a hit
kind, the fill averages the pair whose brightness (and, on land and water,
distance) differs least, so an edge is continued along its own direction;
otherwise it averages the neighbours of the first one's hit kind (left, right,
up, down, then the diagonals). In a hold, a pixel's next sample index is its own sample count, so a
hold's sum is still independent of how frames split it. The pattern, the fill
and the rule for when to use it name only whole-image pixels, slots and the
budget, so the matching rules below hold unchanged. `/health` reports the
stride as `checkerboard` (1 when every pixel draws).

**While the camera holds** (see "Camera interpolation and holds"):

- The hold has a seed computed from the hold's start `t`, its pose, the time of
  day, the whole-image size and the lit lights (a light appearing, or any
  change to those, starts a new hold). The rect is not part of it.
- Sample `k` of a pixel in a hold is a pure function of (pixel, hold seed, `k`),
  drawn at the hold's start time (clouds and water stand still during a hold).
  Each frame adds the next samples to a per-pixel sum in order, so the sum
  after `n` samples does not depend on how they were split across frames.
- Accumulation stops at 1024 samples per pixel.
- While fewer than 256 samples are in, the last moving frame's output (below)
  is blended in, weighing up to 16 samples and falling linearly to zero at 256
  samples, so the switch from motion to hold does not flash noisy. From 256
  samples on, a held pixel is the hold's own path-traced average and nothing
  else.
- **Result:** once a renderer has at least 256 samples of a hold, its pixels
  depend only on (scene, hold, sample count, whole-image pixel) and, for the
  overlays, on `t`. Two renderers with the same sample count give identical
  pixels; at 1024 every renderer gives the same image. A relaunched renderer
  starts at 0 and catches up, showing as a noisier patch that heals.

**While the camera moves:** frame `k` (at `t = k/30`) draws its samples at
its own `t`, seeded by (pixel, `t`, sample index), over its rect **plus a guard
band** of `g + 18` pixels past the stream overlap on each side, where `g = ceil(0.015 * full_h)`
(clipped to the image). It keeps the last 8 frames it drew. Each pixel of the
rect is then the sample-weighted average of

- this frame's samples, and
- for each of the frames `k-1 .. k-7` this renderer drew: that frame's color
  at the point where this pixel's first hit was in that frame's camera
  (bilinear over four pixels), counted only where the four pixels' hit kind
  (sky, land, water) matches, their hit distance agrees within 4% (land and
  water only), and the point moved at most `g` pixels in x and in y. A frame
  weighs its sample count, at most 64.
- Round 6: a pixel's "first hit" is the cloud in front of what it shows when
  that cloud lets through under half the light (over the sky) or under a fifth
  (over land and water), at the cloud's transmittance-weighted distance, taken
  from the pixel's first sample. Its hit kind stays that of what lies behind.
  Before, a near cloud was reprojected through the terrain behind it, or
  through the sky at infinity, and smeared while the camera moved fast.
- Round 13: over the sky (hit kind sky, with or without a cloud in front), each
  earlier frame's color is first clamped, per channel, to the range of this
  frame's own colors over the 3 x 3 pixels around it that are sky. A cloud near
  the eye crosses the sky faster than reprojection through the sky's distance
  follows, and before this it left a trail of itself up to 7 frames long
  behind the camera.
- Round 16: a pixel whose first hit is a cloud (over land or water too), and
  an earlier frame's texel whose first hit was one, are not held to the 4%
  distance rule; that frame's color is clamped like the sky's, to this frame's
  colors over the 3 x 3 pixels around it of the same hit kind. One sample's
  cloud distance varies by more than 4% between frames, and at a cloud's edge
  the first hit flips between the cloud and the ground behind it, so the rule
  dropped the history of the noisiest pixels: on golden-hour clouds seen from
  7 km over terrain, 74% of the single-pixel speckle was in the 7.5% of pixels
  left with fewer than 8 frames.

This is computed for the rect plus the stream overlap (16 pixels) plus 16
pixels on each side (the denoiser's reach), together with an albedo guide (the
mean, over a pixel's samples, of its first hit's surface albedo, weighted
toward 1 by the haze and cloud in front of it, reprojected and weighted like
the color) and the first sample's normal. Where a pixel's total weight is
under 48 samples (fast motion, a fresh renderer, a 1080p view) it is then
denoised, blended in fully below 16 samples and not at all from 48 (converged
holds are not filtered): the color divided by the albedo guide is filtered by
an edge-aware a-trous wavelet (Dammertz et al. 2010) of four 3 x 3 passes at
steps 1, 2, 4 and 8 pixels, and multiplied back. A neighbour's weight falls
with its distance off this pixel's tangent plane (against the pixel's
footprint at its hit distance), with the angle between the normals (cosine to
the 8th; the 64th until round 16, which stopped the filter at every turn of
the terrain's detail normals and left a speckle along shading edges on rock
and snow) and with the luminance difference over 4 standard deviations of the
local noise (the variance of the luminance over the 3 x 3 pixels on the same
surface, carried through the passes as in SVGF, Schied et al. 2017); it is
zero across hit kinds, and the sky and every pixel whose first hit is a cloud
(over the sky, land or water; round 16) are one surface that only the
luminance stops.

A pixel whose samples hit different kinds (land, water, sky; two clouds count as
one kind) is not filtered, and its neighbours do not read it. The kinds have no
albedo in common (forest 0.05, water and sky 1), so the light of the land beside
it, multiplied by the pixel's mean albedo, is up to ten times too bright: every
shore was a dotted line of bright pixels in a hold's first frames (#3000). The
mark follows the samples through a checkerboard's fill, the reprojected frames
and the motion a hold starts from. Moving frames at one sample a pixel match
their history by kind and mix none, except the first 7 after a hold: they read
the hold's entries, marks included.

Every input of that rule is a whole-image pixel, a frame time or the scene, and
every pixel it can read lies inside the drawing renderer's guard band (the
denoiser reads 16 pixels past the overlap, whose reprojection reads `g + 1`
past those), so:
**two renderers that drew the same frames `k-7 .. k` give identical pixels for
frame `k`**, whatever their rects, if they are the same build: two builds side by
side in a rollout may differ (at shore pixels, across #3000). A renderer that started (or missed a slot)
less than 8 frames ago differs only until 8 frames have passed. History older
than 8 frames contributes nothing. Motion faster than `g` pixels over the
window simply uses fewer frames, the same way on every renderer.

During a hold, each frame's entry in those 8 is the hold's current average, so
the first moving frames after a hold reproject the converged image instead of
starting from noise.

**Accumulation off** (`ACCUMULATE=0`, and the seam test): each frame is the
filtered average of its own samples, a pure function of (scene, `t`, samples
per pixel, whole-image pixel).

**The seam test** (`fleet-renderer test`, run inside the container on a GPU)
draws a 960 x 540 image whole and as a 2 x 2 grid of tiles and compares them
pixel for pixel, 8-bit and float: with accumulation off on a moving frame; in a
hold with 16 samples split 4 x 4 for the whole image and 2 x 8 for the tiles;
on the 12th of 12 consecutive moving frames with history; and the same two with
checkerboard frames of stride 2 and 4. Two controls (a tile drawn one pixel off, another `t`)
must differ.

### `GET /still?h=<height>&quality=<1-100>` (addition, round 5)

A fleet renderer serves it only to a holder of the scene token ("Access"). A poster frame: the next frame of this renderer's rectangle, as a baseline
JPEG (`image/jpeg`, 4:2:0, default `quality` 90), with the same
`X-Fleet-Tile` header as `GET /raw` (it says `hold` and `hold_samples`, so a
page can tell how far the image has converged). `Access-Control-Allow-Origin:
*` and `Access-Control-Expose-Headers: X-Fleet-Tile` are set, so a page can
read it with `fetch`.

- `h` is the tile height, as in `GET /frames` (16 to 2160, default 540;
  anything else is `400`).
- While a stream runs, the frame is the stream's, at the stream's height.
- With no stream, the request makes the renderer draw every slot for tile
  height `h` for the next 30 s, and the frame returned is drawn that way. In a
  hold, each frame adds samples (the same accumulation as a stream), so a
  second request a few seconds later returns a more converged image.
- `503` if no frame was drawn within 15 s (the GPU is not ready yet).

### TLS (addition, round 6)

Browsers reach renderers directly over IPv6, so the renderer terminates TLS
itself.

- With `TLS_CERT_FILE` set, every route is also served over TLS on `TLS_PORT`
  (443): `https://` for `/health`, `/scene`, `/still`, `/raw`, and `wss://`
  for `/frames`, with the same requests and responses as plain. Plain HTTP
  stays on `PORT` (8080) for host-local clients (an aggregator, the agent).
- **The file** is a JSON object in the format of the fleet's wildcard secret
  (`fleet/tools/issue-cert.sh` on `fleet-deploy` documents it): `cert`, the
  leaf certificate followed by its intermediates, PEM; `key`, the leaf's
  private key, PEM; `scene_token`, the scene token ("Access"). Other fields
  are ignored. The host hands it to the VM
  (for fcvm: `--map <dir>:/run/fleet-tls:ro --env TLS_CERT_FILE=/run/fleet-tls/tls.json`).
- **Reload:** the file is checked every 2 s. A new version of it (renamed into
  place, or rewritten: a new inode, size or modification time) is loaded and
  used for every connection accepted after that; connections already open,
  streams included, keep the pair they started with and are not dropped. A
  version that does not load (unparsable, no certificate, a key that does not
  match) is logged and the pair in use stays. Until a pair has loaded, TLS
  handshakes fail and plain HTTP works as before.
- TLS 1.2 and 1.3 only. TLS 1.2 uses ECDHE with AES-GCM or ChaCha20-Poly1305;
  no renegotiation, no compression. ALPN selects `http/1.1` when offered.
- `/health` adds `"tls": {"loaded": bool, "loads": n, "not_after": "<RFC 3339>"}`
  (`loads` counts pairs loaded since start) and, for every listener,
  `"cpu_s"`, the process's CPU seconds (user + system).

### `GET /raw?t=<t>` (debug)

Waits for the frame at `t` (a future slot, at most 15 s ahead) and returns this
renderer's tile of it unencoded, as a binary PPM at the height being drawn,
with a header `X-Fleet-Tile: {"t":..,"x0":..,"y0":..,"width":..,"height":..,
"full_width":..,"full_height":..,"spp":..,"layout_generation":..}` (and
`hq`, `budget`, `budget_source`); the tile is the one drawn for that frame,
under `previous_rect` before `rect_from_frame`; `404` if the renderer skipped that
slot. `tools/rawmosaic.py` uses it to stitch an unencoded mosaic that can be
compared pixel for pixel with the same frame drawn whole
(`fleet-renderer still --seq 12`). Not for browsers; a fleet renderer serves it only to a
holder of the scene token ("Access").

### Process

- `fleet-renderer` (or `serve`) listens at once and initializes the GPU in
  the background; `/health` answers with `"ready": false` until it is ready.
- With no subscriber it draws twice a second at a small size, so `/health`
  stays current; a new subscriber wakes it at once.
- Kernels are SASS for `sm_75` only (no PTX), so CUDA compiles nothing at
  start. Other GPU generations need a build with their `GENCODE`.
- Environment: `PORT` (8080), `FPS` (30), `BUDGET` (250000), `ADAPT` (1), `MARGIN` (16), `ENC_BPP` (0.8),
  `ACCUMULATE` (1), `TLS_CERT_FILE` (unset: no TLS listener), `TLS_PORT` (443),
  `SCENE_TOKEN_FILE` (unset: the token, if any, is `TLS_CERT_FILE`'s; see "Access"). `FIT_SCALE`
  (1) scales the reported `budget_fit`, to test a grid of unequal GPUs; never set it in production.

## Phone app

Robot Park (`fleet/phone-app`) is the app every phone of phones mode runs
(docs/fleet/ARCHITECTURE.md, "Phones mode"). It draws its rectangle of one
Android-themed scene, the same way a renderer draws its tile of the wall, and takes
its scene, its place and a fixed set of actions from the phone container over a
local socket. Source of truth for the messages: `fleet/phone-app/scene/src/main/kotlin/dev/fcvm/robotpark/scene/Protocol.kt`.

### Transport

The app listens on an abstract-namespace Unix socket, `dev.fcvm.robotpark`, inside
Android. It needs no network permission, and nothing outside the emulator can reach it.
The phone container forwards a TCP port on its own loopback to it:

```
adb forward tcp:7070 localabstract:dev.fcvm.robotpark
```

`fleet/phone/phone.sh app <apk>` installs the app, starts it and sets up that forward;
`phone.sh ctl '<json>'` sends one request and prints the reply. Only processes in the
phone container (the agent's controller) reach port 7070; a viewer never does.

Each request is one JSON object on one line (UTF-8, at most 1 MiB), with a `type`.
Each gets exactly one reply line, in order: `{"ok": true, ...}` or
`{"error": "<what is wrong>"}` naming the field, as the renderer's `POST /scene` does.
A connection may carry any number of requests; several connections may be open.

### Scene time

`t` is the renderer's: seconds since `epoch_unix_ms` on the phone's clock. A phone
draws on the grid `t = k / 60` (`k = floor((now_unix_ms - epoch_unix_ms) * 60 / 1000)`),
so phones that agree on the clock draw the same `t` at the same moment. The Android
emulator takes its clock from the VM's at boot; `clock` (below) corrects it.

Every pixel is a function of `t`, the scene and the rect: every robot's position, pose
and colour, every particle and sign are computed from `t` and its index, with no frame
counter and no state carried from frame to frame. A phone restored from a snapshot,
restarted, or given its scene late draws the right frame at once.

### `scene`

The renderer's `POST /scene` body with `"type": "scene"`, plus the phone's fields.

```json
{"type": "scene", "epoch_unix_ms": 1761100000000,
 "rect": {"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0}, "image_aspect": 1.125,
 "camera": [{"t": 0.0, "pos": [0, 8, 30], "look": [0, 1.6, -4], "fov_deg": 40}],
 "words": [{"text": "HELLO PHONES", "t": 20.0}],
 "lights": [{"pos": [-2, 1.6, 6], "color": [1.0, 0.45, 0.15], "t": 0.0}],
 "moves": [{"t": 60.0, "move": "dance"}],
 "night": false, "chrome": [{"t": 90.0, "on": true}], "stamp": false}
```

| field | meaning | accepted |
|---|---|---|
| `epoch_unix_ms`, `rect`, `image_aspect` | as the renderer's | as the renderer's: `rect` inside the unit square, `w`, `h` at least 1/256; `image_aspect` 0.1 to 10 |
| `camera` | keyframes, with the renderer's interpolation and holds; **units are metres of the park** (x across, y up, z toward the camera; robots walk along x between z = -46 and 16, about 1 m tall) | optional, at most 4096; empty means the park's own slow sway from (0, 8, 30) toward (0, 1.6, -4), fov 40. A fleet agent sends none: the shared scene's keyframes are the wall's, in kilometres of its terrain, and frame no part of the park |
| `words` | a word appears on a sign a robot carries across the whole image, left to right, over 45 s | optional, at most 256; the renderer's text rule (printable ASCII, 28 characters); the 3 newest show |
| `lights` | a glowing orb at `pos` (metres) that lights what is near it, fading in over 1.5 s | optional, at most 32; the 16 newest show; `color` 0 to 64 |
| `moves` | `dance`: the crowd stops, faces the camera and dances on one 120 bpm beat under confetti; `wave`: the crowd stops and waves. Each lasts 8 s with 0.6 s ramps | optional, at most 256 |
| `night` | night palette: dark sky, stars, the moon, glowing eyes, fireflies | optional boolean; absent follows the phone's own dark mode |
| `chrome` | keys: from `t`, show (`on: true`) or hide the app's top and tab bars over the scene. Zooming out is a key at a `t` every phone reaches together | optional, at most 64; absent means hidden (seamless) |
| `stamp` | write the frame number `k` (the `t = k / 60` grid) into the bottom 8 rows: 32 cells across the surface, most significant bit first, white for 1 and black for 0, for the phone streamer to read and crop. With `held`, the top bit is set and the app lifts its bars and info screen 8 rows above the screen's bottom, so the band shows below them (the bit stays set for 10 frames after `held` ends, while they come down) | optional boolean, default false |
| `held` | a viewer holds this phone (the phone streamer sets it while the scene names a holder): the phone draws the whole image on its own, at its own aspect, with the held camera instead of `camera`, 5.5 m in front of the phone's own robot and following it along the lawn, until a scene without it arrives. The robot is a grown walker near the front of the lawn, the k-th of them for the phone in column k of `rect` | optional boolean, default false |
| `layout_generation`, `rect_from_frame`, `previous_rect` | as the renderer's: frames before `rect_from_frame` (on the renderer's 1/30 s grid) use `previous_rect` | optional |
| `time_of_day`, `time_of_day_keys`, `weather`, `budget` | the renderer's; accepted and ignored | |

A scene replaces the previous one whole. Unknown fields are ignored.

**The phone's part of the image.** A phone's surface is `w x h` pixels (720 x 1280
portrait). It shows whole-image pixels `[x0, x0 + w) x [y0, y0 + h)` where
`full_h = round(h / rect.h)`, `full_w = round(full_h * image_aspect)`,
`x0 = round(rect.x * full_w)`, `y0 = round(rect.y * full_h)` (the renderer's tile
geometry at the surface's height). For N phones side by side, `image_aspect` is
`N * 720 / 1280` and phone k's rect is `{x: k/N, y: 0, w: 1/N, h: 1}`. Pixels beyond the
image are black. The whole image must fit the GPU's framebuffers (32768 pixels a side on
a T4, 45 phones wide).

**Seams.** Every phone draws the whole image into a framebuffer of the whole image's
size, scissored to its own part, so the GPU rasterizes the same window coordinates on
every phone. `scripts/phone/scene-test.sh` measures it on the T4 (see "The seam test").

### `action`

```json
{"type": "action", "name": "dance", "t": 64.0}
```

`name` is one of a fixed set, and nothing else is taken:

| name | effect |
|---|---|
| `scene`, `info` | the scene tab, or the info tab: device model, Android version, the GLES renderer, vendor and version of the app's context, frames per second, uptime, the place (below), the benchmark result, and the attribution lines. Sent before the app's screen is up (a process just started), the tab is kept and shown when it is |
| `rotate` | portrait to landscape or back (the surface becomes 1280 x 720). A phone turned the other way from its rect has left the wall: it draws the whole image on its own, at its own aspect, until it turns back |
| `dark`, `light` | night or day on this phone, over the scene's `night` |
| `dance`, `wave` | a move on this phone from `t` (default: the current frame's): the crowd dances or waves as it walks. Only the scene's `moves` stop the crowd, and those every phone shows together. The phone keeps its last 64; once older ones are dropped, `capture`, `freeze` and `dance` or `wave` refuse a `t` before the end of the last dropped one (its confetti included) |
| `benchmark` | draws the scene offscreen at 2,400, 9,600 and 38,400 robots, 30 frames each, and reports milliseconds per frame (in `status` and on the info tab) |
| `restart` | the app exits and starts again in a new process |

The same actions arrive by intent, for adb:
`am start -a dev.fcvm.robotpark.ACTION --es name dance [--ef t 64.0]`.

### `place`

```json
{"type": "place", "vm": "phone-3", "slot": "3", "host": "example-host", "gpu": "Tesla T4",
 "region": "us-east-1", "restored_in_ms": 5400}
```

Where the phone runs, for the info tab. Each field optional, a string or number,
printable ASCII, at most 64 characters. A fleet agent sends it once each launch of a phone
slot runs, with `phone.sh place`, which keeps it and sends it again whenever `phone.sh`
restarts the app (the app keeps it in memory only): `vm`, `slot`, `region` (the slot's
`place`, `EC2 in <region>`) and `restored_in_ms` (the launch to the app's first frame), and
never `host`, since every viewer of the phone reads the info tab.

### `clock`

`{"type": "clock", "unix_ms": 1761100012345}`: the sender's time now. The app keeps
the difference to its own clock and adds it from then on. The reply carries
`offset_ms`.

### `status`

`{"type": "status"}` answers with the app's state:

```json
{"ok": true, "t": 41.5, "fps": 60.0, "frames": 2490, "frame_ms": 16.6,
 "renderer": "Android Emulator OpenGL ES Translator (Tesla T4/PCIe/SSE2)",
 "vendor": "Google (NVIDIA Corporation)", "gl_version": "OpenGL ES 3.1 (OpenGL ES 3.2 NVIDIA 580.196.07)",
 "surface": [720, 1280], "samples": 4, "context_generation": 1, "screen": "scene", "held": false,
 "scene_epoch_unix_ms": 1761100000000,
 "night": false, "robots": 2400, "benchmark": null, "uptime_ms": 41000,
 "device": "Google sdk_gphone64_x86_64", "android": "15 (API 35)", "place": {}}
```

`scene_epoch_unix_ms` is the `epoch_unix_ms` of the scene the app holds, 0 until a scene
arrives: a process just started draws the default scene until the phone streamer sends it the
posted one, and a dance or wave taken before then is filed under the default scene's clock
and cleared when the scene comes. `phone.sh` waits for it after a restart (below).
`context_generation` counts EGL contexts the app has created: it goes up when the app
rebuilds after `EGL_CONTEXT_LOST`. `last_error` is present when something failed
(the control socket could not bind, EGL could not start).

### `capture`

```json
{"type": "capture", "name": "left-12", "t": 12.0, "rect": {"x": 0, "y": 0, "w": 0.5, "h": 1},
 "image_aspect": 1.125, "w": 720, "h": 1280}
```

Draws one frame offscreen, with the current scene's inputs but this `t`, `rect`,
`image_aspect` and size, through the same path as the screen, and writes it as raw RGBA,
top row first, to the app's external files directory. The reply names the file (`path`,
for `adb pull`), the geometry (`x0`, `y0`, `full_w`, `full_h`) and an FNV-1a 64 hash of
the bytes (`fnv64`). `name` is 1 to 40 of `a-z`, `0-9` and `-`. This is the seam test's
instrument; the agent does not need it.

### `freeze` and `drop_context` (tests)

`{"type": "freeze", "t": 12.0}` draws that `t` on screen until `{"type": "freeze", "t": null}`.
`{"type": "drop_context"}` tears down the app's EGL display and context and builds them
again, the path an `EGL_CONTEXT_LOST` takes; the reply carries the new `context_generation`.

### Surface loss and the GPU

The app renders on its own thread with its own EGL context, which lives on a 1 x 1
pbuffer, so the context survives losing the window: `surfaceDestroyed` only drops the
window surface, and a new surface is drawn on at once. `EGL_CONTEXT_LOST` from any EGL
call tears down the display, the context and every GL object, and builds them again;
the scene has no state to lose. Before a restart the app releases EGL first.

### The seam test

`make phone-test` (scripts/phone/run.sh, then `scripts/phone/scene-test.sh`) installs the
app on the phone, sets a two-phone scene, and for three times (robots walking; a sign
crossing the middle under two lights; the crowd dancing under confetti) captures the whole
image (1440 x 1280) and its two halves (720 x 1280 each). `scripts/phone/seam.py` compares
every pixel of each half with the whole image at the same whole-image position, and a
redraw of one half with the first. Any pixel apart fails; the result names the exact count.

## Phone streamer

The program in the phone container (`fleet/phone/streamer/`) that serves a phone's screen
with the renderer's routes and frame format, so the page draws a phone like a renderer's
tile. It reads the screen from the emulator's gRPC controller (`emulator -grpc 8554`, on the
container's loopback): one `streamScreenshot` call with format RGBA8888 returns every new
frame the emulator composes, top row first. It converts each to NV12 on the CPU and encodes
it with NVENC on the VM's GPU with the renderer's encoder: the same H.264, quality table,
keyframe rules and `bitstream_restriction`.

`phone.sh serve` starts the streamer before the phone, so `/health` answers while Android
boots, and lets it stream (the file `PHONE_GO_FILE`) only once SurfaceFlinger and Robot Park
both render on the VM's GPU. A phone that does not is never streamed: the streamer is
replaced by one that reports the failure (`ready` false, `error`) and streams nothing. The
GPU hook (`fleet/phone/gpu-hook`) stops the streamer before it releases the phone's GPU for a
warm snapshot and lets `serve` start it again after the retake, so a clone's streamer runs on
the clone's GPU.

### Routes

- `GET /frames?h=&q=` (WebSocket): the renderer's protocol. `h` is accepted and changes
  nothing: a phone sends its screen at the screen's size, and the header says it. `admit`
  is checked as the renderer checks it.
- `POST /scene`: the renderer's checks for `epoch_unix_ms` (required), `rect`,
  `image_aspect`, `layout_generation`, `rect_from_frame`, `previous_rect`, `admit_keys` and
  `mirror_viewer` (at most 128 characters) and `mirror_keys` (as `admit_keys`, but for the
  mirror alone); `400` names a refused field. The streamer passes the body without
  `admit_keys`, `mirror_keys` and `mirror_viewer` to Robot
  Park as its `scene` request with `"stamp": true` (PROTOCOL "Phone app"), and `"held": true`
  while `mirror_viewer` names a holder (a `held` in the posted body is dropped), again whenever a new one is posted, and sends it
  the host's `clock` every 2 s, over the app's control socket (127.0.0.1:7070 in the
  container, `PHONE_APP_PORT`), reconnecting when it closes.
- `GET /mirror` (WebSocket): the GPU mirror (docs/fleet/ARCHITECTURE.md, "The GPU mirror"),
  for the viewer holding the phone only. The first message is `{"admit": "<direct token>"}` as
  for `/frames`; the stream opens when one of the scene's `mirror_keys` or `admit_keys` made
  the token and the token names the scene's `mirror_viewer`, and is closed with 1008 otherwise
  (no keys, nobody holds the phone, another viewer's token, an expired one). It relays the
  emulator's command-stream tap (gfxstream `host/mirror_tap.h`, on the container's Unix
  socket `MIRROR_SOCKET`, `/tmp/gfxstream-mirror.sock`), started with a join (`J`): the
  phone's state at the start as `JOIN` records (every color buffer's pixels, the GL state, then
  the color buffer posted last), then every render channel's guest-to-host bytes and the first
  4096 bytes of every reply, as the tap's records, in binary messages of one zstd stream (level
  3, a window of at most 1 MiB; each message ends at a `ZSTD_e_flush`, so a streaming decoder
  gives back every byte so far). The `JOIN` records travel in messages of their own. The page
  decodes it with zstd's own decoder built for WebAssembly and refuses a larger window. The
  page never answers; the phone's GPU answers every call.
  It closes with 1000 when the scene names another holder or none, 1011 when the tap cannot
  be reached or ends or the join's messages pass 256 MiB queued, and 1013 when the viewer
  falls 8 MiB behind on the live records ("join again") or a mirror is already open (the tap
  has one consumer).
- `POST /budget`: accepted when well formed and ignored (the wall's budget controller posts
  every tile; a phone draws at its display's rate).
- `GET /still`: the screen as last copied, JPEG. A fleet streamer serves it only to a holder
  of the scene token, as the renderer does ("Access").
- `GET /health`: the renderer's first six keys (`fps`, `heights`, `streams`, `gpu`, `t`,
  `frame`), `boot_id`, `ready`, `error` when failed, `startup_ms` (`first_capture`,
  `first_frame_sent`, from the process start), and `phone`:

```json
{"picture":"scene","screen":[720,1280],"copies":890,"scene_frames":294,"screen_frames":171,
 "held_frames":0,"implausible":0,"odd":290,"repeats":135,"verified":true,"screen_error":null,"screen_connects":1,
 "app_connects":1,"app_error":null,
 "draw_to_capture_ms":{"p50":36.3,"p90":36.6,"n":300},
 "capture_to_sent_ms":{"p50":14.0,"p90":15.0,"n":300},"encode_ms":{"p50":4.6,"p90":4.7,"n":300}}
```

and `mirror`: `{"open": false, "opened": 3, "behind": 0, "tap_bytes": 51234567, "wire_bytes": 9876543,
"error": null}`, the streams opened, the ones closed for falling behind, the tap's bytes and the
compressed bytes sent, and the tap's last failure.

A screen image whose stamp has the held bit (Robot Park's held layout) is sent as the whole
screen (`picture` `screen`) with the band cropped (`crop.bottom` 8) and the scene time of its
stamp, never placed in the shared image as a scene frame, and is counted in `held_frames`; the
GPU mirror reads the same band, so the page can say how far the mirror runs ahead of the video.

`draw_to_capture_ms` is the time a screen image reached the streamer minus the scene time of
the frame number the stamp names; `capture_to_sent_ms` is from then to the frame queued on
every stream. `screen_error` is the last failure of the emulator's screen stream and
`screen_connects` how many times it was opened.
Each is over the last 300 frames.

### Which copies become frames

Robot Park stamps each frame with its number `k` (`t = k / 60`) in the bottom 8 rows
(PROTOCOL "Phone app", `stamp`). The streamer reads the band's middle row at the middle
pixel of each of the 32 cells: a cell is 1 when red, green and blue are all at least 160, 0
when all are at most 96, and anything else is no stamp. The stamp has no checksum, so a
number counts only when its `t` lies within 5 s of the copy's time on the scene clock; a
screen whose bottom happens to show 32 black or white cells is not a frame of the scene.

| one screen image (the gRPC stream delivers whole images) | what the streamer does |
|---|---|
| a stamp read and plausible, `k` even | a scene frame, sent once per `k`, stamped `t = k / 60` (the wall's 1/30 s grid) |
| a stamp read and plausible, `k` odd | dropped: the app draws at 60 Hz, the wall at 30 |
| no stamp (the app's bars over the band, another screen) | the screen: sent at most once per 1/30 s, stamped with the slot of its copy time |

A frame always carries the whole screen. A scene frame's header places it the way the app
places its part of the image (the renderer's tile geometry at the surface's height:
`full_height = round(H / rect.h)`, `full_width = round(full_height * image_aspect)`,
`x0 = round(rect.x * full_width)`, `y0 = round(rect.y * full_height)`), with the rect the app
drew that frame with: `previous_rect` for a frame before `rect_from_frame` (`floor(k / 2)` on
the 1/30 s grid), `rect` from it. `crop.bottom` 8 cuts the stamp off. A screen frame has no
crop and is an image of its own (`x0`, `y0` 0, the full size the screen's). The header adds
`"phone": {"picture": "scene" | "screen"}`, and a new header (and a keyframe) starts each
change between them. With no new copy the last picture is sent again once a second, and at
once to a new stream.

Measured numbers are in `docs/fleet/ARCHITECTURE.md`, "Getting the screen to the page".

## Windows bridge

The program that serves a Windows sandbox's desktop (docs/fleet/windows-sandboxes.md) with the
renderer's routes and frame format, so the page draws a sandbox like a renderer's tile
(`fleet/windows/bridge/`, built by `fleet/windows/Containerfile`). One runs per sandbox on the
host. It connects to the sandbox's Remote Desktop with FreeRDP 3, built from source with FFmpeg
so the graphics pipeline offers AVC444 and AVC420 (Ubuntu's FreeRDP packages have no H.264),
through the sandbox's `rdp.sock`: FreeRDP takes a server name that starts with `/` as a Unix
socket path and connects to it directly (`freerdp_tcp_default_connect` in
`libfreerdp/core/tcp.c`).

FreeRDP's GDI decodes every graphics command into one 32-bit BGRX surface of the desktop
(1280 x 720 by default). After each frame Windows ends (an rdpgfx EndFrame, or a GDI EndPaint
outside the graphics pipeline) the bridge keeps the surface, and while at least one stream is
open it converts the surface to I420 (BT.709 limited range, the renderer's coefficients) and
encodes it with x264 on the host's CPU. Windows' own H.264 is not passed through: it covers
only the regions that changed, it is mixed with other codecs, and AVC444 splits a picture in
two streams, while a frame here is a whole picture. With no stream open nothing is encoded.

The connection: TLS security only (NLA, the RDP security layer, RDSTLS and AAD off; the image
has NLA off), the user `RDP_USER` (`sandbox`) with the password in the file `RDP_PASSWORD_FILE`
(read at every attempt; never logged and never on a command line), the certificate accepted for
the connection and never stored, no proxy (FreeRDP's `ProxyType` is ignore, so `https_proxy`
in the environment does not apply) and no gateway. The image's FreeRDP is built without the
client side of the clipboard, device redirection (drives, printers, smart cards, serial and
parallel ports), USB, audio playback and capture, cameras, RemoteApp, remote assistance,
multimedia redirection, TCP tunnels and the SSH agent. The bridge loads its channels itself
(`rdpgfx` and `ainput` over `drdynvc`) instead of with FreeRDP's client loader, which turns
settings into channels and adds device redirection and a fake audio channel whenever network
autodetect or the heartbeat is on. Before connecting, and again with the channels in place
before the channel transport loads, it checks its settings (`settings_violation`,
`fleet/windows/bridge/logic.cpp`): every setting that redirects or shares something is off,
UDP, a gateway and FreeRDP's own reconnect are off, TLS and the graphics pipeline with H.264
are on, no device is redirected, and the channels are only `rdpgfx`, `drdynvc` and `ainput`. A
connection that fails the check is never made, and the bridge reports `failed` and stops
connecting. It ends the connection and stops the same way when the server negotiates or resizes
to a desktop outside 200..4096 x 200..2160 (checked before FreeRDP's GDI allocates the surface)
and when the server redirects the connection; the socket connect goes to `RDP_SOCKET` whatever
host FreeRDP's settings name.

It connects at once and, when the connection cannot be made or drops, again after 100 ms,
doubling to 2 s, for ever: it starts before the sandbox restores.

### Routes

- `GET /frames?h=&q=` (WebSocket): the renderer's protocol. `h` is accepted and changes
  nothing: a sandbox sends its whole desktop, and the header says its size (`width` and
  `height`, `full_width` and `full_height` the same, `x0` and `y0` 0, no crop). `q` picks the
  quality as for the renderer. `admit` is checked as the renderer checks it.
- `POST /scene`: needs the scene token when one is configured ("Access" under "Renderer").
  The bridge reads `epoch_unix_ms` (required, an integer of at most 9e15 in magnitude, as the
  renderer requires) and `admit_keys` (at most 4) as the phone streamer does, and ignores the
  rest. `400` names a refused field.
- `POST /budget`: accepted when well formed and ignored.
- `POST /action` with `{"name": "<action>"}`: needs the scene token when one is configured,
  as `POST /scene` does. Runs one of the fixed input sequences below through FreeRDP's
  keyboard input and answers `200 {"ok":true,"action":..,"ms":..}` once the sequence has been
  sent. `400` for a name not in the table (the message lists the allowed names, and
  `actions` lists them as an array), `409` while another action runs, `503` with no
  connection or when a step's keys were not sent (a send failed, after which every key the step
  pressed is released, and the link reconnects when a release fails; the connection ended; or they
  were not sent within 5 s; keys not yet sent are then dropped, never sent later, and a new
  step is refused while an earlier one is still being sent), `504` when a step that waits for
  the Run dialog or for the screen to change did not see it, or when Windows is signing out at the
  end of `close_all`. Nothing a
  caller sends reaches Windows: the name selects a sequence written in the source
  (`kActions`, `fleet/windows/bridge/logic.cpp`), other fields are ignored, and no free keys,
  text or clicks exist. An action never holds up frames.
- `GET /still`: the surface as last composed, JPEG, for local development only. A fleet bridge
  returns 404 for GET and HEAD; its desktop is available through the admitted `/frames` stream.
- `GET /health`: the renderer's first six keys (`fps`, `heights`, `streams`, `gpu` null, `t`,
  `frame`), `boot_id`, `ready` (connected), `error` when failed, `startup_ms`
  (`first_frame_sent`, from the process start), `viewers`, and `windows`:

```json
{"state":"desktop","connects":2,"attempts":8,
 "times_unix_ms":{"start":1794079324214,"connect_started":1794079324222,"tcp":1794079324231,
                  "rdp":1794079324380,"first_frame":1794079324532,"desktop":1794079324544},
 "desktop_by":"settled","surface":[1280,720],"fps":30.3,"encode_ms_p50":2.83,"encode_ms_p90":2.99,
 "frame_age_ms":33,"last_error":null,"h264":true,"gfx_frames":189,"paint_frames":0,
 "gfx_codecs":{"avc444v2":189}}
```

(FreeRDP's shadow server on an Xvfb desktop through a socat Unix-socket relay, on an arm64
host; not a Windows measurement.)

`state` is `connecting` (no connection), `connected` (connected, no desktop yet), `desktop` (the
desktop has been seen) or `failed` (the settings check, the desktop size or a redirection
refused the connection; `error` says why). `connects` counts connections made and `attempts` attempts started. The times are on the
host's clock, each the first since the process started: `start` the process, `connect_started`
the start of the attempt that first reached the socket (the latest attempt before one did),
`tcp` the socket connected (`rdp.sock` answers), `rdp` FreeRDP's post-connect (TLS, the
capability exchange and the logon or reconnect done), `first_frame` the first frame composed,
and `desktop` the first desktop frame. `last_error` is the last attempt's failure while it
retries, `fps` the frames sent per second, `encode_ms_p50` and `_p90` the conversion and
encode time per frame over the last 300, `frame_age_ms` now minus the newest sent frame's
stamp, and `h264` whether FreeRDP has H.264 for the graphics pipeline. `gfx_frames` counts
frames ended by an rdpgfx EndFrame and `paint_frames` frames composed outside the pipeline, and
`gfx_codecs` the pipeline's surface commands by codec (`avc420`, `avc444`, `avc444v2`,
`clearcodec`, `planar`, `progressive`, `remotefx`, `uncompressed`, `alpha`, or the id in hex),
so a run shows whether Windows sent H.264.

### The desktop

A frame is the desktop when its 160 x 90 downscale (each cell the mean of its area) is within
an RMSE of 0.05 (channels on 0..1) of the reference picture `DESKTOP_REF` (binary PPM or PNG,
any size, downscaled the same way). Without a reference (unset, missing or unreadable), the
desktop is the first frame the surface then stays at for 2 s on one connection (a disconnect
or a reconnect starts the wait again), where a change of at most 0.01
RMSE (the taskbar clock turning a minute) does not count and a picture of one flat colour
(below 0.02 of luma spread) never counts; `desktop_by` is `settled`, and the bridge writes that
frame's 160 x 90 thumbnail to `DESKTOP_REF_OUT` (binary PPM) when it is set. The gold flow makes
the reference that way, with `windows-bridge logon`.

### Frames

Each frame is one access unit of H.264 from x264: preset ultrafast with zero-latency tuning,
the main profile or lower (ultrafast's tools fit the constrained baseline), one slice, no
B-frames, Annex B, SPS and PPS before every keyframe, BT.709 limited range in the VUI, and a
VUI `bitstream_restriction` with `max_num_reorder_frames` 0 (the bridge refuses an encoder
that does not write one). The rate control is constant quality (CRF 28 for `lo`, 24 for `mid`,
21 for `std`, 16 for `hi`) under a VBV cap of the renderer's rate for that quality at the desktop's size,
holding half a second; the header's `bitrate` is that cap. A stream starts with a keyframe, a
reader dropped behind restarts at one, and keyframes follow at least every 2 s.

A new surface is sent at most once per 1/`FPS` s slot. Its `t` is the slot of the frame's
EndFrame on the scene's clock (`floor((unix_ms - epoch_unix_ms) * FPS / 1000) / FPS`, the
phone streamer's screen frames' rule, with the epoch 0 before any scene), so the page's frame
age works as for a phone. Frames that end within one slot go out as one, in the slot after the
last one sent. A desktop that stands still is sent again once a second, stamped with the slot
it is sent in, and at once to a new stream.

### Actions

| name | keys sent |
|---|---|
| `start_menu` | Win |
| `notepad` | Win+R, waits up to 5 s for the Run dialog, `notepad`, Enter, then waits up to 5 s for the screen to change, 500 ms, then types `fcvm Windows sandbox` |
| `explorer` | Win+E |
| `task_manager` | Ctrl+Shift+Esc |
| `about` | Win+R, the same wait, `winver`, Enter |
| `terminal` | Win+R, the same wait, `powershell -noe gin osname,osv*,cspro*,csto*\|fl`, Enter (`Get-ComputerInfo` for OsName, OsVersion, CsProcessors and CsTotalPhysicalMemory, as a list; `*` is the number pad's, which needs no Shift) |
| `close_all` | rounds of Esc, Alt+Space, C, N and Alt+Tab (40, 150, 300, 250 and 200 ms apart), looking for the desktop reference (or the settled desktop) before every key and stopping there, at most 12 rounds; on Windows' sign-out screen a round is Esc alone, which cancels it; never Alt+F4, which signs the user out when the focus is on the desktop; the reply carries `presses` |

Text is typed as US-layout scancodes. Every key pressed is released within its step. An action
sends at most 100 key events between two waits for the screen: Windows keeps the last 100 unread
events of a session and drops the older ones without telling the sender.

### Process

- `windows-bridge serve` (the default) listens at once and connects in the background;
  `/health` answers while it connects.
- `windows-bridge logon [--settle-secs N]` connects, waits until the desktop has stood still
  for N s, 5 by default (the settle rule above, whatever `DESKTOP_REF` says), writes its thumbnail to
  `DESKTOP_REF_OUT`, prints one JSON line with `desktop_by`, `connects`, `attempts` and
  `times_unix_ms`, disconnects (Windows keeps the session logged on, Disconnected) and exits
  0; at `LOGON_DEADLINE_SECS` (300) it prints the same line and exits 1. It serves no routes.
- `windows-bridge check-build` exits 0 when FreeRDP has H.264 for the graphics pipeline (the
  image build runs it).
- Environment: `PORT` (8080), `TLS_CERT_FILE`, `TLS_PORT` (443) and `SCENE_TOKEN_FILE` as for
  the renderer, `RDP_SOCKET` (required, the absolute path of the sandbox's `rdp.sock`),
  `RDP_USER` (`sandbox`), `RDP_PASSWORD_FILE` (required), `RDP_WIDTH` (1280), `RDP_HEIGHT`
  (720), `FPS` (30, the cap), `DESKTOP_REF`, `DESKTOP_REF_OUT`, `LOGON_DEADLINE_SECS` (300),
  `ENC_BPP` as for the renderer, and `WLOG_LEVEL` (FreeRDP's log level; errors only when
  unset).

## Minecraft tile

`mctile` (`fleet/minecraft`), beside Pumpkin in each Minecraft tile VM: the renderer's access
rules (`SCENE_TOKEN_FILE` is not used; `TLS_CERT_FILE` and its `scene_token`, reloaded every
2 s) and its TLS contract, on `PORT` (8080, plain, for the host) and `TLS_PORT` (443).

- `GET /view` (WebSocket): `503` before the first scene in a fleet run. The first message is
  `{"admit": "<direct token>"}`, checked against the scene's `admit_keys` as a renderer checks
  `/frames` (expired, unknown key or anything else: close 1008); with no `admit_keys` (a local
  run) it may be `{"viewer": "<id>"}`. The socket acts as the viewer the token names. Beside
  either, `"blocks": true` asks for each column's blocks (below); the page's 3D view asks, a map
  read for its top blocks does not. A tile from before blocks reads past it and sends what it
  always sent, and a socket that does not ask gets the messages of a tile from before them. Then
  the tile sends text messages:
  - `{"type": "hello", "tile": "mc-2", "generation": 7, "viewer": "v-12", "materials": [...48
    names], "bots": 3, "bot_names": ["fcvm_bot1", ...], "driver": "v-12" | null, "actions": true}`.
    `actions`: this tile sends an `action` message for each place and dig. Without it the page
    takes the first change near the driven bot for the action's. To a socket that asked for
    blocks: `"blocks": [...63 names]`, what the codes 1 to 63 in the runs below stand for: the 48
    materials, then 15 more (`birch_log` to `torch`; `fleet/minecraft/src/blocks.rs`). 0 is air.
    The page draws a name it does not know as unknown.
  - `{"type": "map", "seq": 41, "region": {"x0", "z0", "w", "h"}, "cells": "<base64>"}`: every
    column, row by row (z then x), two bytes each: its top block's material (an index into
    `materials`) and its height (`y + 64`, held to 0..255). Sent on connect, when the region
    changes, and to a socket that fell behind. Optional `"ground": "<base64>"`, in the same
    layout and of the same length (the page refuses another length): for each column the highest
    block that is not leaves, a plant or water. The page reads it only under those three; without
    it the page guesses the forest floor and the lake's bed from the columns beside them.
    To a socket that asked for blocks, `"blocks": "<base64>"` in place of `ground`. Decoded, it is
    a table and an index into it. The table: a varint count of the different columns, then each
    column as its number of runs (one byte) and, for each run, the block's code and how many of
    it (one byte each). The index: one varint for each column of the region, row by row, its
    place in the table. (A varint is 7 bits a byte, lowest first, the high bit set on all but the
    last.) A column's runs start at its top block and go down to where nothing more of it can be
    seen: its first three full blocks in a row, or further, to where the lowest of the eight
    columns round it stops. What is under the last run is not said; the page draws soil and stone.
    At most 24 runs over 96 blocks a column, and at most 8 bytes a column over the map: a map over
    that goes out without `blocks`. The page refuses blocks past 24 runs or 256 levels a column or
    16 bytes a column over the map, an index outside the table or bytes left over, says so in its
    console, and draws the top blocks.
  - `{"type": "delta", "seq": 42, "cells": [[index, material, height], ...]}`: the columns that
    changed, at most every 200 ms, or every 100 ms within 6 blocks of a driven bot. Optional
    `"ground": [[index, material, height], ...]`, the ground that changed, read only by a page
    that holds a `map.ground`. A socket whose last `map` had `blocks` is sent, in place of
    `ground`, `"blocks": [[index, code, count, code, count, ...], ...]`: the whole runs of each
    column whose runs changed, whether or not its top block did. One that asked for blocks and
    whose last `map` came without them is sent `ground` as if it had not asked.
  - `{"type": "status", "t": <unix ms>, "tps": 19.98 | null, "players": [{"name", "x", "y",
    "z", "yaw", "bot", "driven"}], "drive": {"seq": 12, "moved_at": <unix ms>} | null}`, ten a
    second. `drive` is the last drive message whose effect the tile saw (the driven bot moved
    or turned), on the tile's clock. Optional `"day_time": 0..23999`, the game's tick of the day
    (0 sunrise, 6000 noon, 12000 sunset, 18000 midnight), for the world's sky; without it the
    page lights every world at mid-morning.

  `ground` and `day_time` are optional: without them the page guesses the forest floor and the
  lake's bed and lights every world at mid-morning. The tile sends `ground` in every `map` that
  has no `blocks`, and to a socket with such a map in a `delta` when the ground changed. No tile sends `day_time`: Pumpkin 3ea7d281's time
  packets carried no day clock that moved (none in 150 s on five servers, 2026-11-24), so every
  world keeps the one sky. The page's mock sends both from every other server.
  - `{"type": "drive_ack", "seq": 12, "ok": true, "at": <unix ms>}` or `{"ok": false,
    "reason": "..."}`, for each drive message.
  - `{"type": "action", "seq": 12, "action": "place" | "dig", "result": "changed" | "hidden" |
    "unchanged" | "out_of_reach"}`: what the action of drive message `seq` did, once it is known
    and after the delta that shows it. It goes by the state the server gives for the action's
    block (a block update), not by the client's own world, where a dug block is gone before the
    server answers and comes back when it refuses: a `delta` can show that for a moment.
    `changed`: the server gave the block a new state and the map's entry for its column changed;
    `hidden`: a new state, and the entry did not change (a block under the top one, outside the
    region, or above y 191); `unchanged`: the server refused a dig, or
    gave no new state within 1 s, or 8 actions were already waiting (the tile carries out one
    each 100 ms, aimed by the `yaw` and `pitch` of its own message); `out_of_reach`: the bot
    looked at no block in reach. Every action accepted by a `drive_ack` is answered while the
    borrow lasts. One change answers one action. The server does not say who made a
    change, so another bot's on that very block in that second counts as the action's. The page
    ends the key's time on `changed` and says the others in its panel until the next key.

  The page sends drive messages: `{"type": "drive", "seq": 12, "keys": ["forward", "left",
  "jump", "sprint", "back", "right"], "yaw": 90.0, "pitch": 45.0, "action": "place" | "dig" |
  null}`. `seq` increases; `yaw` is degrees in the game's convention (0 faces +z, 90 faces -x),
  within 3600 of 0; `pitch` within 90; at most 6 keys from that set; any other field is refused.
  Only the scene's `driver` may drive (`another viewer holds this tile`, `nobody holds this
  tile; take it over first`), and only until its `driver_until` (`the borrow has ended`), even
  when no new scene comes; the held keys end 1 s after the last message and at `driver_until`;
  at most 30 messages a second per socket.
- `POST /scene` (the agent; the scene token when one is configured): `{"tile": "mc-2",
  "generation": 7, "admit_keys": ["<hex>", ...], "driver": "v-12" | null, "driver_until":
  <unix ms> | null}`. `driver` and `driver_until` are the assignment's (Minecraft mode, above).
  `400` names a refused field; any other field is refused.
- `POST /restored` (plain `PORT` only, never TLS; the scene token in a fleet run, read again
  from the TLS file when it is not the one the tile holds): the restore hook, `mctile restored`, which
  the agent's `fcvm snapshot run --on-restore` runs in the container before the clone takes
  connections. The tile drops the scene it was copied with: no driver, and in a fleet run no
  view opens (`503`) until the agent posts the tile's own scene. It only takes access away.
- `GET /health`: `ready` (the server listens, every bot spawned, every column known), `tile`,
  `generation`, `scene`, `tps`, `bots` (`wanted`, `online`), `players`, `sessions` (how many
  times the first bot joined; a restore keeps the bots connected, so it does not change), `chunks` (in the current session),
  `map` (`known`, `cells`), `viewers`, `times_unix_ms` (`start`,
  `server_listening`, `first_chunk` of the current session, `bots_spawned`, `map_ready`),
  `top_blocks` (the commonest top blocks of the map), `tls` (`loaded`, `loads`), `tps_age_ms`
  (how long ago the last game time behind `tps` arrived; a rate that old says nothing about
  the server now) and `error`.
