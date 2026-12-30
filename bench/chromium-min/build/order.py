"""An ordering file for lld: the functions a render runs and the constants it reads, side by side in the next link.

    order.py --table STRIPPED UNSTRIPPED > TABLE                         every function's address, for functions.sh
    order.py --hits DIR --touched LIST STRIPPED UNSTRIPPED > NEW.order

DIR is functions.sh's record of STRIPPED: functions come first by how many of the sites run them, then in the order they already had.
LIST is touched.py's: constants on the pages it names follow. A page holds some fifteen functions, so pages cannot say which ran."""
import argparse, collections, glob, os, struct, subprocess, sys

ap = argparse.ArgumentParser()
for x in ("stripped", "unstripped"):
    ap.add_argument(x)
ap.add_argument("--table", action="store_true"); ap.add_argument("--hits"); ap.add_argument("--touched"); ap.add_argument("--readelf", default="llvm-readelf")
a = ap.parse_args()


def loads(path):
    with open(path, "rb") as f:
        h = f.read(64); off, = struct.unpack_from("<Q", h, 32); size, n = struct.unpack_from("<HH", h, 54); f.seek(off); t = f.read(size * n)
    return [(o, v, fs, fl) for i in range(n) for ty, fl, o, v, _, fs, _, _ in [struct.unpack_from("<IIQQQQQQ", t, i * size)] if ty == 1]


seg = loads(a.stripped)
if seg != loads(a.unstripped):
    sys.exit("BLOCKED: the two files are not laid out alike")
code = next((v, v + fs) for o, v, fs, fl in seg if fl & 1)
functions, constants = collections.defaultdict(list), collections.defaultdict(list); size = {}
for line in subprocess.run([a.readelf, "-sW", a.unstripped], stdout=subprocess.PIPE, text=True, check=True).stdout.splitlines():
    f = line.split()
    if len(f) != 8 or f[3] not in ("FUNC", "OBJECT") or f[6] == "UND": continue
    at, n = int(f[1], 16), int(f[2], 0)
    if not n: continue
    inside = code[0] <= at < code[1]
    if f[7].startswith("Builtins_"): continue # V8's own code: one section the linker cannot reorder, and V8 may run a copy of it
    if inside and f[3] == "FUNC" and at % 4 == 0: functions[at].append(f[7])
    elif not inside and f[3] == "OBJECT": constants[at].append(f[7])
    else: continue
    size[at] = max(n, size.get(at, 0))
order = sorted(functions)
if a.table:
    sys.stdout.buffer.write(struct.pack(f"<{len(order)}Q", *order)); print(f"{len(order)} functions, {sum(size[x] for x in order) / 1048576:.1f} MiB", file=sys.stderr); sys.exit()
sites = collections.Counter()
files = glob.glob(a.hits + "/*.hits")
for name in files:
    b = open(name, "rb").read()
    if len(b) != len(order): sys.exit(f"BLOCKED: {name} is of another build")
    sites.update(order[i] for i, v in enumerate(b) if v)
if not sites:
    sys.exit("BLOCKED: no function was recorded")
touched = set()
for line in open(a.touched):
    path, first, n = line.rstrip("\n").split("\t")
    if os.path.basename(path) in ("chrome-headless-shell", "headless_shell"):
        for p in range(int(first), int(first) + int(n)):
            touched.update((p * 4096 - o + v) >> 12 for o, v, fs, fl in seg if o - 4095 <= p * 4096 < o + fs)
read = [x for x in sorted(constants) if any(p in touched for p in range(x >> 12, ((x + size[x] - 1) >> 12) + 1))]
seen = set()
for names in [functions[x] for x in sorted(sites, key=lambda x: (-sites[x], x))] + [constants[x] for x in read]:
    for name in names:
        if name not in seen: seen.add(name); print(name)
run = sum(size[x] for x in sites); every = sum(size[x] for x in sites if sites[x] == len(files))
print(f"{len(sites)} functions run, {run / 1048576:.1f} of {sum(size[x] for x in order) / 1048576:.1f} MiB, {every / 1048576:.1f} MiB of it on every site; {sum(size[x] for x in read) / 1048576:.1f} MiB of constants", file=sys.stderr)
