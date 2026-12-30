"""Who has each page of this guest's memory: /proc/kpageflags, and every process's mappings by name.

Runs as root in the VM (not in the container) and prints one line of base64: zlib over a JSON header line and
the raw kpageflags words of the guest's memory."""
import array, base64, json, mmap, os, re, sys, zlib

PAGE = os.sysconf("SC_PAGESIZE")
ram = [tuple(int(x, 16) for x in m.groups()) for m in
       (re.match(r"([0-9a-f]+)-([0-9a-f]+) : System RAM", l) for l in open("/proc/iomem")) if m]
flags = b""
with open("/proc/kpageflags", "rb", 0) as f:
    for a, b in ram:
        f.seek(a // PAGE * 8)
        n = (b + 1 - a) // PAGE * 8
        part = b""
        while len(part) < n:
            got = f.read(n - len(part))
            if not got:
                sys.exit("kpageflags ended early")
            part += got
        flags += part
# A page the host must find at the address named here, which shows that both sides mean the same page.
mark = os.urandom(PAGE)
with open("/dev/shm/browser-memory-mark", "w+b") as f:
    f.write(mark); f.flush()
    m = mmap.mmap(f.fileno(), PAGE, mmap.MAP_SHARED, mmap.PROT_READ); m[0]
    at = next(int(l.split("-")[0], 16) for l in open("/proc/self/maps") if "browser-memory-mark" in l)
    with open("/proc/self/pagemap", "rb", 0) as pm:
        mark_pfn = int.from_bytes(os.pread(pm.fileno(), 8, at // PAGE * 8), "little") & ((1 << 55) - 1)
procs = []
for pid in filter(str.isdigit, os.listdir("/proc")):
    try:
        cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace")
        if not cmd or int(pid) == os.getpid():
            continue
        comm = open(f"/proc/{pid}/comm").read().strip()
        smaps, pm = open(f"/proc/{pid}/smaps").read().splitlines(), open(f"/proc/{pid}/pagemap", "rb", 0)
    except OSError:
        continue
    kind = re.search(r"--type=(\S+)", cmd)
    out, maps = [], []  # each mapping's fields and its resident KiB
    for l in smaps:
        p = l.split(None, 5)
        if not p[0].endswith(":"):
            maps.append([p, 0])
        elif p[0] == "Rss:":
            maps[-1][1] = int(p[1])
    for p, rss in maps:
        a, b = (int(x, 16) for x in p[0].split("-"))
        # A browser reserves address space by the gigabyte. Most of it holds nothing and is not walked.
        if p[1].startswith("---") and not rss:
            continue
        runs, at, end = [], a // PAGE, b // PAGE
        while at < end:
            k = min(end - at, 65536)
            part = os.pread(pm.fileno(), k * 8, at * 8)
            at += k
            if part.count(0) == len(part):
                continue
            for w in array.array("Q", part):
                pfn = w & ((1 << 55) - 1) if w >> 63 else 0
                if not pfn:
                    continue
                if runs and pfn == runs[-1][0] + runs[-1][1]:
                    runs[-1][1] += 1
                else:
                    runs.append([pfn, 1])
        if runs:
            out.append([p[1], p[5] if len(p) > 5 else "", b - a, runs])
    procs.append({"pid": int(pid), "comm": comm, "type": kind.group(1) if kind else "", "maps": out})
head = json.dumps({"page": PAGE, "ram": ram, "mark": [mark_pfn, mark.hex()], "procs": procs, "meminfo": open("/proc/meminfo").read()})
print(base64.b64encode(zlib.compress(head.encode() + b"\n" + flags, 3)).decode())
