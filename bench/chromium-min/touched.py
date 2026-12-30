"""Which pages of its files the browser below PID has mapped, for chromium.sh to read in before a snapshot. Needs root.

    touched.py scan PID...     path, first page and count of every mapped run, as the container names the path
    touched.py join FILE...    the union of such lists, on standard output, and its size by file on standard error

The kernel maps the 16 pages around a file fault: record with /sys/kernel/debug/fault_around_bytes at 4096."""
import collections, os, struct, sys

got = collections.defaultdict(set)


def out():
    for path in sorted(got):
        run = None
        for p in sorted(got[path]) + [None]:
            if run and p == run[1]:
                run[1] += 1
                continue
            if run:
                print(path, run[0], run[1] - run[0], sep="\t")
            run = [p, p + 1] if p is not None else None


def scan(root):
    kids, todo = collections.defaultdict(list), [root]
    for d in filter(str.isdigit, os.listdir("/proc")):
        try:
            kids[int(open(f"/proc/{d}/stat").read().rsplit(")", 1)[1].split()[1])].append(int(d))
        except (FileNotFoundError, ProcessLookupError):
            pass
    seen = 0
    while todo:
        pid = todo.pop(); todo += kids[pid]
        try:
            if not os.readlink(f"/proc/{pid}/exe").startswith("/opt/shell/"):
                continue
            seen += 1
            fd = os.open(f"/proc/{pid}/pagemap", os.O_RDONLY)
            for line in open(f"/proc/{pid}/maps"):
                f = line.split(None, 5)
                path = f[5].strip() if len(f) > 5 else ""
                if f[4] == "0" or not path.startswith(("/opt/shell/", "/usr/")):
                    continue
                a, z = (int(x, 16) for x in f[0].split("-")); first = int(f[2], 16) >> 12
                raw = os.pread(fd, (z - a) >> 9, a >> 9)
                got[path].update(first + i for i, (v,) in enumerate(struct.iter_unpack("Q", raw)) if v >> 62)
            os.close(fd)
        except (FileNotFoundError, ProcessLookupError):
            pass
    if seen < 3:
        sys.exit(f"BLOCKED: {seen} browser processes below {root}")


if sys.argv[1] == "scan":
    for pid in sys.argv[2:]:
        scan(int(pid))
else:
    for name in sys.argv[2:]:
        for line in open(name):
            path, a, n = line.rstrip("\n").split("\t")
            got[path].update(range(int(a), int(a) + int(n)))
    for path, v in sorted(got.items(), key=lambda x: -len(x[1])):
        print(f"{len(v) / 256:8.2f} MiB  {path}", file=sys.stderr)
    print(f"{sum(map(len, got.values())) / 256:8.2f} MiB in all", file=sys.stderr)
if not got:
    sys.exit("BLOCKED: no mapped file pages found")
out()
