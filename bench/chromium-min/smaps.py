"""Memory of every process in a cgroup, by process and by kind of mapping. Needs root: a sandboxed renderer's files are not its user's.

    smaps.py CGROUP [--detail]

Prints one JSON object, all sizes in KiB."""
import collections, json, os, re, sys

FIELDS = ("Rss", "Pss", "Pss_Dirty", "Shared_Clean", "Shared_Dirty", "Private_Clean", "Private_Dirty", "AnonHugePages", "Swap")


def kind(path, perm, binary):
    if not path:
        return "anonymous"
    if path.startswith("[anon:"):
        return path[6:-1]
    if path.startswith("[anon_shmem:"):
        return "shared: " + path[12:-1]
    if path.startswith("["):
        return path
    base = os.path.basename(path.split(" (deleted)")[0])
    seg = "text" if "x" in perm else "data" if "w" in perm else "read-only"
    if path == binary:  # before the rule for /tmp: a build may sit there
        return "browser " + seg
    if path.startswith(("/memfd:", "/dev/shm/", "/tmp/")) or "org.chromium" in path:
        return "shared memory"
    if re.search(r"\.(ttf|otf|ttc|pfb)$", base):
        return "fonts"
    return ("libraries " + seg) if ".so" in base else "other files"


def one(pid):
    cmd = open(f"/proc/{pid}/cmdline", "rb").read().split(b"\0")
    exe = os.readlink(f"/proc/{pid}/exe")
    words = [c.decode(errors="replace") for c in cmd]
    # Chromium writes its title over argv, so the switches can sit in one string.
    text = " ".join(words)
    m = re.search(r"--type=([\w-]+)", text)
    s = re.search(r"--utility-sub-type=(\S+)", text)
    name = (m.group(1) if m else "browser") + (":" + s.group(1).split(".")[0] if s else "")
    rows, total, vmas = collections.defaultdict(collections.Counter), collections.Counter(), []
    here = None
    for line in open(f"/proc/{pid}/smaps"):
        f = line.split(None, 5)
        if "-" in f[0] and not f[0].endswith(":"):
            a, b = (int(x, 16) for x in f[0].split("-"))
            here = kind(f[5].strip() if len(f) > 5 else "", f[1], exe)
            vmas.append({"at": a, "size": (b - a) // 1024, "perm": f[1], "kind": here})
            rows[here]["maps"] += 1
        elif f[0][:-1] in FIELDS:
            k, v = f[0][:-1], int(f[1])
            rows[here][k] += v
            total[k] += v
            if k in ("Rss", "Private_Dirty", "Pss"):
                vmas[-1][k] = v
    threads = len(os.listdir(f"/proc/{pid}/task"))
    out = {"pid": int(pid), "name": name, "exe": os.path.basename(exe), "threads": threads, **{k: total[k] for k in FIELDS}, "kinds": {k: dict(v) for k, v in rows.items() if v["Rss"]}}
    if "--detail" in sys.argv:
        out["vmas"] = [v for v in vmas if v.get("Rss")]
        out["reserved"] = [v for v in vmas if not v.get("Rss") and v["size"] >= 1024]
    return out


procs = []
for d, _, _ in os.walk(sys.argv[1]):
    for pid in open(d + "/cgroup.procs").read().split():
        try:
            procs.append(one(pid))
        except (FileNotFoundError, ProcessLookupError):
            pass
stat = {k: int(v) // 1024 for k, v in (l.split() for l in open(sys.argv[1] + "/memory.stat")) if k in ("anon", "file", "shmem", "kernel", "kernel_stack", "pagetables", "slab", "sock")}
print(json.dumps({"procs": procs, "cgroup": stat, "current": int(open(sys.argv[1] + "/memory.current").read()) // 1024, "peak": int(open(sys.argv[1] + "/memory.peak").read()) // 1024,
                  **{k: sum(p[k] for p in procs) for k in FIELDS}}))
