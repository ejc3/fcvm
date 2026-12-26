#!/usr/bin/env python3
"""What the broadcast's aggregator does with late tiles, on one machine, with no GPU and no fleet.

Cuts a recording of the wall into a grid of tiles with margins, encodes each as a renderer does
(H.264, no B-frames, about 3 Mbit/s), serves them on loopback in the renderer's frame protocol,
each frame at its slot's wall time plus a delay, and runs `fcvm fleet aggregate` over them with
the broadcast's own arguments, pinned to a set of CPUs. Prints, per run, the share of tile
places drawn exact, held and black, the output's frame rate and lateness, and the CPU the
aggregator and its ffmpeg children took. A run that decides something needs a quiet machine.

    broadcast-late.py --fcvm target/release/fcvm --cpus 0-3 --case all=70 --case 'all=70,3=300'

A case is `<tile>=<ms>[~<ms>]` joined by commas: a delay, and with `~` a random extra of up to
that much per frame (frames stay in order). `all` is every tile; a later entry replaces an
earlier one for its tile. `<tile>=stop@<s>` stops a tile <s> seconds into the measurement,
connected and silent. `retile=<s>` posts the layout again every <s> seconds as a new generation
that takes effect 45 slots later, as the coordinator does; `retiles` counts the posts and those
that failed. A viewer reads the output: `skipped`
and `repeated` count its slots left out and sent again (or out of order), `longest_ms` is the
longest it waited for a frame (all three null when it got fewer than two frames). The percentiles
are under `worst_10s_window`: the highest of each over the measured windows. A re-tile replaces the ffmpeg children, so `cores` is null then.
Arguments this script does not know go to the aggregator, after the broadcast's
(src/fleet/coord/broadcast.rs, DEFAULT_ARGS_FULL_HD), and override them: `--late-ms 150` in place
of the broadcast's 500.
"""
import argparse
import asyncio
import base64
import hashlib
import json
import os
import random
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "renderer/tools"))
import aggstream  # noqa: E402
import fleetclient  # noqa: E402

FPS = 30
MARGIN = 16
FULL = (1920, 1080)
# The broadcast's arguments, DEFAULT_ARGS_FULL_HD in src/fleet/coord/broadcast.rs (test_tools.py
# compares them).
BROADCAST_ARGS = ["--image-height", "1080", "--tile-query", "q=std", "--maxrate-kbps", "7500", "--crf", "18",
                  "--preset", "veryfast", "--late-ms", "500"]


def access_units(b):
    """An Annex-B stream cut at its access unit delimiters, which a renderer does not send."""
    cuts, i = [], b.find(b"\0\0\0\1\x09")
    while i >= 0:
        cuts.append(i)
        i = b.find(b"\0\0\0\1\x09", i + 5)
    return [b[a + 6:z] for a, z in zip(cuts, cuts[1:] + [len(b)])]


def cut_tiles(a, out):
    """One H.264 file per tile, and each tile's header."""
    w, h = FULL[0] // a.cols, FULL[1] // a.rows
    tiles = []
    for i in range(a.cols * a.rows):
        cx, cy = i % a.cols, i // a.cols
        crop = {"left": MARGIN * (cx > 0), "right": MARGIN * (cx < a.cols - 1),
                "top": MARGIN * (cy > 0), "bottom": MARGIN * (cy < a.rows - 1)}
        dw, dh = w + crop["left"] + crop["right"], h + crop["top"] + crop["bottom"]
        x, y = cx * w - crop["left"], cy * h - crop["top"]
        cut = ["ffmpeg", "-v", "error", "-y", "-i", a.reel, "-t", "20", "-vf",
               f"fps={FPS},scale={FULL[0]}:{FULL[1]},crop={dw}:{dh}:{x}:{y}", "-c:v", "libx264", "-preset", "medium",
               "-tune", "zerolatency", "-bf", "0", "-g", "60", "-sc_threshold", "0", "-b:v", f"{a.tile_kbps}k",
               "-maxrate", f"{a.tile_kbps}k", "-bufsize", f"{a.tile_kbps // 4}k",
               "-x264-params", "aud=1:repeat-headers=1", "-pix_fmt", "yuv420p", "-f", "h264"]
        # A --work directory keeps a tile under what made it: the command and the recording.
        reel = os.stat(a.reel)
        made = json.dumps([cut, reel.st_size, reel.st_mtime_ns])
        path = out / f"tile-{hashlib.sha1(made.encode()).hexdigest()[:12]}.h264"
        if not path.exists():
            subprocess.run([*cut, str(path)], check=True)
        header = {"codec": "avc1.640028", "width": dw, "height": dh, "full_width": FULL[0], "full_height": FULL[1],
                  "x0": cx * w, "y0": cy * h, "fps": FPS, "crop": crop}
        rect = {"x": cx / a.cols, "y": cy / a.rows, "w": 1 / a.cols, "h": 1 / a.rows}
        tiles.append({"header": header, "rect": rect, "aus": access_units(path.read_bytes())})
    return tiles


def parse_case(text, n):
    delays, retile = [(0.0, 0.0, None)] * n, None
    for part in text.split(","):
        who, what = part.split("=")
        if who == "retile":
            retile = float(what)
            continue
        which = range(n) if who == "all" else [int(who)]
        if what.startswith("stop@"):
            for i in which:
                delays[i] = (delays[i][0], delays[i][1], float(what[5:]))
            continue
        ms, _, extra = what.partition("~")
        for i in which:
            delays[i] = (float(ms), float(extra or 0), None)
    return delays, retile


def ws_frame(op, b):
    n = len(b)
    head = bytes([0x80 | op])
    if n < 126:
        return head + bytes([n]) + b
    if n < 1 << 16:
        return head + b"\x7e" + struct.pack(">H", n) + b
    return head + b"\x7f" + struct.pack(">Q", n) + b


async def serve_tile(tile, delay, clock, reader, writer):
    head = await reader.readuntil(b"\r\n\r\n")
    key = next(h.split(b":", 1)[1].strip() for h in head.split(b"\r\n") if h.lower().startswith(b"sec-websocket-key"))
    accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
    writer.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                 b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n" + ws_frame(1, json.dumps(tile["header"]).encode()))
    ms, extra, stop = delay
    aus = tile["aus"]
    rng = random.Random(ms)
    k = int((time.time() - clock["epoch"]) * FPS) + 1
    n, sent = 0, 0.0
    try:
        while True:
            # The clip starts again at its first frame, a keyframe.
            due = max(clock["epoch"] + k / FPS + (ms + rng.random() * extra) / 1000, sent)
            await asyncio.sleep(max(0, due - time.time()))
            if stop is not None and clock["start"] and time.time() > clock["start"] + stop:
                await reader.read()  # connected and silent until the aggregator leaves
                return
            sent, au, h = due, aus[n % len(aus)], tile["header"]
            writer.write(ws_frame(2, b"FCVF" + bytes([1, n % len(aus) % 60 == 0]) + struct.pack(
                "<HHdI", h["width"], h["height"], k / FPS, n) + au))
            await writer.drain()
            k, n = k + 1, n + 1
    except (ConnectionError, asyncio.CancelledError):
        pass
    finally:
        writer.close()


async def drain(reader, writer):
    while await reader.read(1 << 16):
        pass
    writer.close()


def get_stats(port):
    return json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/stats", timeout=10))


class Viewer:
    """The output's slots and when each arrived."""

    def __init__(self, port):
        self.got = []
        self.stream = fleetclient.Stream("127.0.0.1", port, FULL[1])
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        try:
            while True:
                op, payload = self.stream.recv()
                if op == 2:
                    self.got.append((round(fleetclient.parse_fcvf(payload)[0]["t"] * FPS), time.time()))
        except (OSError, ConnectionError):
            pass

    def summary(self, since):
        got = [g for g in self.got if g[1] >= since]
        if len(got) < 2:
            return {"frames": len(got), "skipped": None, "repeated": None, "longest_ms": None}
        steps = [b[0] - a[0] for a, b in zip(got, got[1:])]
        return {"frames": len(got), "skipped": sum(s - 1 for s in steps if s > 1), "repeated": sum(s < 1 for s in steps),
                "longest_ms": round(1000 * max(b[1] - a[1] for a, b in zip(got, got[1:])))}


def post_layout(port, layout):
    req = urllib.request.Request(f"http://127.0.0.1:{port}/layout", json.dumps(layout).encode(),
                                 {"content-type": "application/json"})
    urllib.request.urlopen(req, timeout=10).read()


def worst_window(rows):
    """The highest of each percentile over the 10 s windows; null when no window had a frame."""
    def worst(name, q):
        got = [r[name][q] for r in rows if r[name][q] is not None]
        return round(max(got)) if got else None
    names = ("tile_lateness_ms", "decode_ms", "wait_ms", "encode_ms", "out_lateness_ms")
    return {name: {q: worst(name, q) for q in ("p50", "p95", "max")} for name in names}


async def post_retile(port, layout, tally):
    """Post a re-tile and count it. A post that fails is reported, and the next still sent."""
    tally["posted"] += 1
    try:
        await asyncio.to_thread(post_layout, port, layout)
    except OSError as e:
        tally["failed"] += 1
        print(f"re-tile {layout['generation']}: posting the layout failed: {e}", file=sys.stderr, flush=True)


async def run_case(a, text, tiles, extra_args, tmp):
    delays, retile = parse_case(text, len(tiles))
    clock = {"epoch": int(time.time()) - 5, "start": None}
    servers, specs = [], []
    for i, (t, d) in enumerate(zip(tiles, delays)):
        s = await asyncio.start_server(lambda r, w, t=t, d=d: serve_tile(t, d, clock, r, w), "127.0.0.1", 0)
        servers.append(s)
        port = s.sockets[0].getsockname()[1]
        specs.append({"id": f"t{i}", "rect": t["rect"], "url": f"ws://127.0.0.1:{port}/frames"})
    sink = await asyncio.start_server(drain, "127.0.0.1", 0)
    servers.append(sink)
    layout = tmp / "layout.json"
    spec = {"epoch_unix_ms": clock["epoch"] * 1000, "image_aspect": 16 / 9,
            "region": {"x": 0, "y": 0, "w": 1, "h": 1}, "tiles": specs}
    layout.write_text(json.dumps(spec))
    argv = ["taskset", "-c", a.cpus, a.fcvm, "fleet", "aggregate", "--listen", "127.0.0.1:0", "--layout", str(layout),
            *BROADCAST_ARGS, "--push-url-env", "BROADCAST_LATE_SINK", *extra_args]
    env = {**os.environ, "BROADCAST_LATE_SINK": f"tcp://127.0.0.1:{sink.sockets[0].getsockname()[1]}"}
    p = await asyncio.create_subprocess_exec(*argv, env=env, stderr=asyncio.subprocess.PIPE,
                                             stdout=asyncio.subprocess.DEVNULL, preexec_fn=os.setsid)
    try:
        while True:
            line = (await asyncio.wait_for(p.stderr.readline(), 30)).decode()
            if "aggregator listening on" in line:
                port = int(line.rsplit(":", 1)[1])
                break
            if not line:
                sys.exit("the aggregator did not start")

        async def log():
            while line := await p.stderr.readline():
                sys.stderr.write(line.decode())
        logging = asyncio.create_task(log())

        retiles = {"posted": 0, "failed": 0}

        async def re_tile():
            for generation in range(1, 1 << 30):
                await asyncio.sleep(retile / 2 if generation == 1 else retile)
                k = int((time.time() - clock["epoch"]) * FPS) + 45
                await post_retile(port, {**spec, "generation": generation, "from_frame": k}, retiles)
        await asyncio.sleep(a.settle)
        viewer = Viewer(port)
        await asyncio.sleep(1)
        f0 = (await asyncio.to_thread(get_stats, port))["frames"]
        cpu0, _ = aggstream.proc_cpu(p.pid)
        clock["start"] = t0 = time.time()
        re_tiling = asyncio.create_task(re_tile()) if retile else None
        exact = held = black = 0
        rows = []
        # /stats covers its last 10 s.
        for _ in range(a.windows):
            await asyncio.sleep(10)
            rows.append(await asyncio.to_thread(get_stats, port))
            exact, held, black = (n + rows[-1][k] for n, k in
                                  ((exact, "tiles_exact"), (held, "tiles_held"), (black, "tiles_black")))
        took = time.time() - t0
        cpu1, _ = aggstream.proc_cpu(p.pid)
        total = max(1, exact + held + black)
        rss = 0
        for line in open(f"/proc/{p.pid}/status"):
            if line.startswith("VmHWM"):
                rss = int(line.split()[1]) // 1024

        print(json.dumps({
            "case": text, "args": extra_args, "cpus": a.cpus, "fps": round((rows[-1]["frames"] - f0) / took, 1),
            "exact_pct": round(100 * exact / total, 2), "held_pct": round(100 * held / total, 2),
            "black_pct": round(100 * black / total, 2), "cores": None if retile else round((cpu1 - cpu0) / took, 2), "peak_rss_mib": rss,
            "retiles": retiles if retile else None, **viewer.summary(t0),
            "worst_10s_window": worst_window(rows),
        }), flush=True)
        logging.cancel()
        if re_tiling:
            re_tiling.cancel()
    finally:
        os.killpg(p.pid, signal.SIGKILL)
        await p.wait()
        for s in servers:
            s.close()


async def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--fcvm", required=True)
    p.add_argument("--case", action="append", required=True)
    p.add_argument("--cpus", default="0-3", help="the aggregator's CPUs, as taskset -c takes them")
    p.add_argument("--reel", default=str(HERE.parent / "web/public/media/wall-reel-1080.h264.mp4"))
    p.add_argument("--rows", type=int, default=4)
    p.add_argument("--cols", type=int, default=5)
    p.add_argument("--tile-kbps", type=int, default=3000)
    p.add_argument("--windows", type=int, default=3, help="10 s windows measured per case")
    p.add_argument("--settle", type=float, default=8)
    p.add_argument("--work", help="keep the cut tiles here for the next run")
    a, extra = p.parse_known_args()
    with tempfile.TemporaryDirectory() as d:
        tmp = Path(d)
        work = Path(a.work) if a.work else tmp
        work.mkdir(parents=True, exist_ok=True)
        tiles = cut_tiles(a, work)
        for case in a.case:
            await run_case(a, case, tiles, extra, tmp)


if __name__ == "__main__":
    asyncio.run(main())
