"""An ordering file for lld: the functions and constants on the pages a render touched, so that the next link puts them side by side.

    order.py TOUCHED.list STRIPPED UNSTRIPPED [--keep OLD.order] [--nm llvm-nm] > NEW.order

TOUCHED.list is touched.py's, recorded with STRIPPED. A 4 KiB page holds dozens of functions, most of them untouched: with --keep,
only symbols that are also in the ordering file STRIPPED was linked with are kept, so each round of link and record narrows the set."""
import argparse, bisect, os, struct, subprocess, sys

ap = argparse.ArgumentParser()
for x in ("list", "stripped", "unstripped"):
    ap.add_argument(x)
ap.add_argument("--keep"); ap.add_argument("--nm", default="llvm-nm")
a = ap.parse_args()


def loads(path):
    with open(path, "rb") as f:
        h = f.read(64); off, = struct.unpack_from("<Q", h, 32); size, n = struct.unpack_from("<HH", h, 54); f.seek(off); t = f.read(size * n)
    return [(o, v, fs) for i in range(n) for ty, fl, o, v, _, fs, _, _ in [struct.unpack_from("<IIQQQQQQ", t, i * size)] if ty == 1]


seg = loads(a.stripped)
if seg != loads(a.unstripped):
    sys.exit("BLOCKED: the two files are not laid out alike")
touched = set()
for line in open(a.list):
    path, first, n = line.rstrip("\n").split("\t")
    if os.path.basename(path) in ("chrome-headless-shell", "headless_shell"):
        for p in range(int(first), int(first) + int(n)):
            touched.update((p * 4096 - o + v) >> 12 for o, v, fs in seg if o - 4095 <= p * 4096 < o + fs)
if not touched:
    sys.exit("BLOCKED: no page of the browser in the list")
keep = set(open(a.keep).read().split("\n")) if a.keep else None
syms, total, taken, nt = [], 0, 0, set()
for line in subprocess.run([a.nm, "--print-size", "--defined-only", a.unstripped], stdout=subprocess.PIPE, text=True, check=True).stdout.splitlines():
    f = line.split(" ", 3)
    if len(f) == 4 and f[2] in "tTwWrRvV":
        syms.append((int(f[0], 16), int(f[1], 16), f[3]))
out, seen = [], set()
for at, size, name in sorted(syms):
    if not size: continue
    first = (at, size) not in nt; nt.add((at, size)); total += size * first
    if any(p in touched for p in range(at >> 12, ((at + size - 1) >> 12) + 1)) and (keep is None or name in keep):
        taken += size * first
        if name not in seen: seen.add(name); out.append(name)
print("\n".join(out))
print(f"{len(touched) / 256:.1f} MiB of pages touched; {len(out)} symbols, {taken / 1048576:.1f} of {total / 1048576:.1f} MiB", file=sys.stderr)
