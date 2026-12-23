# Pages mode: the host's frame socket (contract, version 1)

Written 2026-11-25 for the frame server PR and the page PR, which are built in parallel against it.
The frame server PR puts this into `fleet/PROTOCOL.md` ("Pages mode", a subsection "The frame
socket"); from then on PROTOCOL.md is the source and this file is history.

## Where

A renders host serves one endpoint for viewers, over TLS with the fleet's wildcard certificate:

- `state.renders.frame_url`: the WebSocket, on the host's IPv6 address, port 443.
- `state.renders.frame_url_v4`: the same socket by the host's IPv4-only name, through the host's
  SNI front.
- Images are fetched over HTTPS from the same host name and port as the socket the page is
  connected to (replace `wss:` with `https:` and the path with the image's path).

The coordinator carries no frames. Everything a viewer needs when it cannot reach the host (the
roster, the URLs, the last report and its age) is already in `/live` `state.renders`.

## Messages

JSON text frames, each an object with a `type`. Either end ignores a `type` it does not know and
fields it does not know.

Host to viewer:

- `hello`, once, first: `{"type":"hello","v":1,"at":1795623530000,"pages":[{"id","url"}],"sides":["fcvm","kitesurf"],
  "shot":"/shot"}`. `pages` is the roster in the wall's order, the same
  as `state.renders.pages`. `shot` is the path every image is fetched from. `at` (added for #2160) is
  when the hello was sent (Unix ms, the host's clock).
- `render`, one per completed render that this connection is sent:
  `{"type":"render","side":"fcvm","page":"example.com","seq":123,"at":1795623530696,"ms":288.8,
  "ok":true,"sha256":"75d7…","grant":"v1.…","bytes":17377,"level":15,"skipped":0}`.
  `"restore_ms":96.4` (added for #2160) is the part of an fcvm render's `ms` until the clone's
  browser first answered. `seq` counts the side's renders; `at` is when the answer arrived (Unix ms, the host's clock); `ms`
  is the render's time; `level` is the side's renders in flight then; `sha256` and `bytes` are the
  screenshot's, and `grant` what it is fetched with (all absent when `ok` is false, which carries `"error"`, a short text, instead);
  `skipped` is how many renders of this tile completed since the last one this connection was sent.
- `rendering` (added for #2160): `{"type":"rendering","side":"fcvm","page":"example.com","since":1795623530407}`,
  once a tile's oldest render still out has been out for 2 s: when that render started. Sent again
  with another `since`, or null once it is over.
- `stats`, about once a second: `{"type":"stats","at":…,"report":{…}}` where `report` has the shape
  of `state.renders.report` (sides, tiles, search state, `overlay_seq`).

Viewer to host:

- `want`: `{"type":"want","per_tile_ms":500}`: the least time between two `render` messages of one
  tile on this connection. Default 500; the host raises a smaller value to 100. A viewer that shows
  fewer or smaller tiles asks for a larger value.

## Images

`GET /shot` with `Authorization: Bearer <grant>` answers `200`, `Content-Type: image/jpeg`,
`Cache-Control: no-store`, once, while the socket the grant came over is open: the screenshot as the
renderer returned it (1280x720, JPEG quality 80; 17 to 160 KB a page in the recorded campaign, about
1 MB for one of each page of a side). Any other request for it answers `401`. An image a tile no
longer shows is kept until the tile has moved on four images further; after that its grant answers
`404`. Any other path answers `404`.

There is no thumbnail in version 1. Of the 14 pages, 9 (fcvm) and 10 (Kitesurf) returned one image
for a whole five-minute run, and the busiest changed on nearly every render. The page fetches an
image only when a tile's `sha256` changes, and no more often than its own cap for the tile.

## A slow or absent viewer

The host never waits on a viewer. Each connection holds one pending `render` per tile, not a
queue: a newer render of the tile replaces the pending one and adds to `skipped`. The render loops
publish into a latest-value cell. Memory per connection is bounded by the roster's size.

At most 256 connections in total and 8 from one source address. A connection over either limit is
refused before the upgrade with `503` and a JSON body `{"error":"…"}` that says which. The `Origin`
rule is the one the fleet's other host sockets apply.

## What the page does with it

- A tile shows the image of its last `render` with `ok`, the render's `ms`, and one mark per
  `render` in its strip. `skipped` renders are drawn as skipped marks, never as fewer renders.
- Every figure (renders a second, CPU per render, in flight, the search's state, failed counts)
  comes from `stats.report` or, without the socket, from `state.renders.report` with its age. The
  page never counts messages to make a figure.
- Without the socket: each tile says `Cannot reach this tile. Trying again.` (TEXT.md, tile states)
  and shows the last report's numbers with their age. Nothing is blank.
- A tile's image, state by state (coordinating session, 2026-11-25; the owner's rule is that
  nothing is blank):
  - no `render` with `ok` for the tile yet: `Waiting for the first render` with the clock;
  - a `render` arrived and its image is being fetched for the first time: the tile keeps
    `Waiting for the first render` with the clock until the image has loaded, then shows it. The
    render's time and its mark on the strip show at once (they need no image);
  - a later image is being fetched: the tile keeps showing the image it has until the new one has
    loaded, then swaps. It never shows an empty frame between two images;
  - a fetch fails (a network error, or `404` because the tile has moved four images on): the tile
    keeps the image it has, if any, and fetches the image of the tile's newest `render` at its
    next turn under the cap. With no image yet, or after three fetches in a row have failed, the
    tile says `Cannot reach this tile. Trying again.` over what it has, and goes on trying at the
    cap; the text goes when a fetch succeeds.
