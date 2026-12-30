#!/usr/bin/env python3
"""Which guest pages one clone wrote, how much of each changed, and what in the guest has them.

    probe.py --fcvm BIN --tag SNAPSHOT --out DIR [--render COMMAND] [--hold SECONDS]

The clone is restored on Firecracker's File backend, which maps the snapshot's memory.bin privately: a page the
clone wrote is one that /proc/PID/pagemap no longer calls a file page. Memory the guest gave back (free page
reporting) is anonymous in the VMM from then on; what the guest writes there again is the clone's own too. The host's
list is taken first, so what the collection in the guest writes is not in it."""
import argparse, array, base64, bisect, collections, json, os, re, subprocess, sys, time, zlib

HERE = os.path.dirname(os.path.abspath(__file__))
PAGE, LINE = 4096, 64
TASK = (504, -281477124194304, 1784)
RAM = {"aarch64": 0x80000000}[os.uname().machine]  # guest physical address of the first byte of memory.bin
KPF = {n: 1 << b for n, b in dict(SLAB=7, BUDDY=10, MMAP=11, ANON=12, SWAPBACKED=14, HUGE=17, THP=22, OFFLINE=23,
                                  ZERO=24, PGTABLE=26, LRU=5, RESERVED=32).items()}


def firecracker_of(pid):
    """The VMM under the fcvm process `pid`."""
    parent, comm = {}, {}
    for p in filter(str.isdigit, os.listdir("/proc")):
        try:
            name, rest = open(f"/proc/{p}/stat").read().rsplit(")", 1)
        except OSError:
            continue
        parent[int(p)], comm[int(p)] = int(rest.split()[1]), name.split("(", 1)[1]
    for p, c in comm.items():
        q = p
        while c.startswith("firecracker") and q > 1:
            q = parent.get(q, 0)
            if q == pid:
                return p
    sys.exit(f"BLOCKED: no firecracker under {pid}")


def regions_of(fc, image):
    """The guest's memory in the VMM, as [(start, end, offset in memory.bin)].

    Free page reporting puts anonymous memory over parts of the one mapping, so the pieces that still name the file
    only say where it starts; its length is the file's."""
    want = os.stat(image)
    starts = set()
    for l in open(f"/proc/{fc}/maps"):
        p = l.split(None, 5)
        if len(p) > 5 and int(p[4]) == want.st_ino:
            starts.add(int(p[0].split("-")[0], 16) - int(p[2], 16))
    if not starts:
        sys.exit(f"BLOCKED: {image} is not mapped by the VMM: not a File-backend restore")
    if len(starts) > 1:
        sys.exit(f"BLOCKED: the VMM maps {image} at {len(starts)} places")
    a = starts.pop()
    return [(a, a + want.st_size, 0)]


def page_at(fc, image, off):
    with open(f"/proc/{fc}/mem", "rb", 0) as mem:
        return next((os.pread(mem.fileno(), PAGE, a + off - o) for a, b, o in regions_of(fc, image) if o <= off < o + b - a), None)


def own_pages(fc, image):
    """{offset in memory.bin: changed 64-byte lines} for every page of the mapping that is the clone's own (in memory or in
    swap), and how many of the mapping's pages are present and how many swapped."""
    regions = regions_of(fc, image)
    own, present, swapped = {}, 0, 0
    with open(f"/proc/{fc}/pagemap", "rb", 0) as pm, open(f"/proc/{fc}/mem", "rb", 0) as mem, open(image, "rb", 0) as img:
        lists = []
        for a, b, off in regions:
            pm.seek(a // PAGE * 8)
            words = array.array("Q", pm.read((b - a) // PAGE * 8))
            if len(words) != (b - a) // PAGE:
                sys.exit("BLOCKED: short read of pagemap")
            for i, w in enumerate(words):
                if w >> 62:
                    present += w >> 63
                    swapped += w >> 62 & 1
                    if not w >> 61 & 1:
                        lists.append((a + i * PAGE, off + i * PAGE))
        for at, off in lists:
            now, was = os.pread(mem.fileno(), PAGE, at), os.pread(img.fileno(), PAGE, off)
            changed = 0 if now == was else sum(now[i:i + LINE] != was[i:i + LINE] for i in range(0, PAGE, LINE))
            own[off] = [changed, not now.strip(b"\0"), not was.strip(b"\0")]
    return own, present, swapped


def name_of(proc, perm, path):
    who = (proc["comm"] + (":" + proc["type"] if proc["type"] else "")).strip()
    if path.startswith("[anon"):
        what = path
    elif path in ("[heap]", "[stack]"):
        what = path
    elif not path:
        what = "unnamed anonymous"
    elif "memfd" in path or "/dev/shm" in path or "SYSV" in path or path.startswith("/tmp"):
        what = "shared memory"
    else:
        what = "file " + os.path.basename(path.split(" (deleted)")[0]) + (" (private)" if "w" in perm and "p" in perm else "")
    return who, what


def owners(guest):
    head, flags = guest.split(b"\n", 1)
    head = json.loads(head)
    flags = array.array("Q", flags)
    base, table = {}, collections.defaultdict(set)
    n = 0
    for a, b in head["ram"]:
        for pfn in range(a // PAGE, (b + 1) // PAGE):
            base[pfn] = flags[n]
            n += 1
    for p in head["procs"]:
        for perm, path, _, runs in p["maps"]:
            for pfn, k in runs:
                for q in range(pfn, pfn + k):
                    table[q].add(name_of(p, perm, path))
    return head, base, table


NO_FLAGS = "no flags: free, or kernel memory"


def kernel_name(f):
    for bit, name in (("BUDDY", "free again"), ("SLAB", "kernel: slab"), ("PGTABLE", "kernel: page tables")):
        if f & KPF[bit]:
            return name
    if not f:
        return NO_FLAGS  # a free page on a CPU's own list has none, and so do many of the kernel's own allocations
    if f & KPF["LRU"] or f & KPF["MMAP"]:
        return "kernel: file cache" if not f & KPF["SWAPBACKED"] else "kernel: tmpfs or shared memory, mapped by nobody"
    if f & KPF["RESERVED"]:
        return "kernel: reserved (image, memmap)"
    return "kernel: other (stacks, per-CPU, network buffers, vmalloc)"


class Writers:
    """The guest's code that first wrote each page: the PC of the host's stage-2 write faults, by address."""

    def __init__(self, out):
        self.path = f"{out}/faults.txt"
        # The name of the guest's current process, for these two kernels: where the host keeps the guest's SP_EL0 in
        # struct kvm_vcpu, the guest's linear map minus its physical address, and task_struct's comm.
        sp, linear, comm = TASK
        program = """BEGIN { printf("ready\\n"); }
kprobe:kvm_handle_guest_abort { @v[tid] = arg0; }
tracepoint:kvm:kvm_guest_fault /@v[tid]/ { @pc[tid] = args->vcpu_pc; @esr[tid] = args->hsr; }
kprobe:user_mem_abort /@v[tid]/ {
  $ipa = *kptr(arg0 + 8); $base = *kptr(arg0 + 32) - $ipa; $t = *kptr(@v[tid] + %d);
  if (($t >> 47) == 0x1fffe) { printf("%%d %%llx %%llx %%llx %%lld %%s\\n", pid, @pc[tid], @esr[tid], $ipa, nsecs, str(uptr($t - (uint64)(%d) + $base + %d), 16)); }
  else { printf("%%d %%llx %%llx %%llx %%lld -\\n", pid, @pc[tid], @esr[tid], $ipa, nsecs); } }
END { clear(@v); clear(@pc); clear(@esr); }""" % (sp, linear, comm)
        self.tracer = subprocess.Popen(["sudo", "env", "BPFTRACE_PERF_RB_PAGES=4096", "bpftrace", "-B", "line", "-e", program],
                                       stdout=open(self.path, "w"), stderr=open(f"{out}/bpftrace.err", "w"))
        while "ready" not in (open(self.path).read() if os.path.exists(self.path) else ""):
            if self.tracer.poll() is not None:
                sys.exit(f"BLOCKED: bpftrace ended: {open(f'{out}/bpftrace.err').read()[-300:]}")
            time.sleep(.05)

    def stop(self):
        subprocess.run(["sudo", "pkill", "-INT", "-P", str(self.tracer.pid)])
        self.tracer.wait()

    def first(self, fc, symbols):
        table = sorted((int(a, 16), n) for a, k, n, *_ in (l.split() for l in symbols.splitlines() if l.count(" ") >= 2) if k in "tTwW")
        if not table or not table[-1][0]:
            sys.exit("BLOCKED: the guest's kallsyms has no addresses")
        starts, first = [a for a, _ in table], {}
        for l in open(self.path):
            f = l.split(None, 5)
            if len(f) < 5 or f[0] != str(fc):
                continue
            pc, esr, ipa = (int(x, 16) for x in f[1:4])
            # Data aborts only (EC 0x24): WnR is bit 6. A stage-1 walk that faults (bit 7) writes the access flag.
            if esr >> 26 != 0x24 or not (esr >> 6 & 1 or esr >> 7 & 1) or ipa < RAM:
                continue
            i = bisect.bisect_right(starts, pc) - 1
            name = "user code" if pc < 1 << 63 else table[i][1] if i >= 0 else "?"
            first.setdefault((ipa - RAM) // PAGE * PAGE, ("page-table walk" if esr >> 7 & 1 else name, re.sub(r"[/:0-9].*", "", f[5].strip()) if len(f) > 5 else "?"))
        return first


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fcvm", required=True); ap.add_argument("--tag", required=True); ap.add_argument("--out", required=True)
    ap.add_argument("--hold", type=float, default=2); ap.add_argument("--render", help="command to run with the clone's address in $CDP")
    ap.add_argument("--port", default="9222"); ap.add_argument("--snapshots", default="/mnt/fcvm-btrfs/snapshots")
    ap.add_argument("--writers", action="store_true", help="name the code that first wrote each page (needs sudo and bpftrace)")
    ap.add_argument("--clone-args", default="", help="more arguments for `fcvm snapshot run`")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    image, name = f"{a.snapshots}/{a.tag}/memory.bin", f"bm-{os.getpid()}"
    log = open(f"{a.out}/clone.log", "w")
    writers = Writers(a.out) if a.writers else None
    clone = None
    try:
        clone = subprocess.Popen([a.fcvm, "snapshot", "run", "--snapshot", a.tag, "--name", name, "--rootless-stack", "tun", *a.clone_args.split()], stdout=log, stderr=log)
        for _ in range(300):
            ls = json.loads(subprocess.run([a.fcvm, "ls", "--json"], capture_output=True, text=True).stdout or "[]")
            state = next((s for s in ls if s["name"] == name and s.get("health_status") == "healthy"), None)
            if state or clone.poll() is not None:
                break
            time.sleep(.1)
        if not state:
            sys.exit(f"BLOCKED: the clone did not become healthy; see {a.out}/clone.log")
        if a.render:
            ip = state["config"]["network"]["loopback_ip"]
            subprocess.run(a.render, shell=True, check=True, env={**os.environ, "CDP": f"{ip}:{a.port}", "PID": str(state["pid"])}, stdout=open(f"{a.out}/render.log", "w"))
        time.sleep(a.hold)
        fc = firecracker_of(state["pid"])
        own, present, swapped = own_pages(fc, image)
        if writers:
            writers.stop()
        r = subprocess.run([a.fcvm, "exec", "--pid", str(state["pid"]), "--vm", "--", "/usr/bin/python3", "-c", open(f"{HERE}/guest.py").read()],
                           capture_output=True, text=True)
        lines = [l for l in r.stdout.splitlines() if len(l) > 1000]
        if r.returncode or len(lines) != 1:
            sys.exit(f"BLOCKED: the guest's collection failed ({r.returncode}): {r.stderr[-400:]}")
        guest = zlib.decompress(base64.b64decode(lines[0]))
        pfn, mark = json.loads(guest.split(b"\n", 1)[0])["mark"]
        if page_at(fc, image, pfn * PAGE - RAM) != bytes.fromhex(mark):
            sys.exit("BLOCKED: the guest's marked page is not where the host looks for it")
        if writers:
            symbols = subprocess.run([a.fcvm, "exec", "--pid", str(state["pid"]), "--vm", "--", "/bin/cat", "/proc/kallsyms"], capture_output=True, text=True, check=True).stdout
    finally:
        if clone:
            clone.terminate(); clone.wait()
        if writers and writers.tracer.poll() is None:
            writers.stop()
    head, flags, table = owners(guest)
    first = writers.first(fc, symbols) if writers else {}
    by_writer = collections.Counter()
    rows, lost = collections.defaultdict(lambda: [0, 0, 0, 0, 0, 0]), 0
    for off, (changed, zero_now, zero_was) in own.items():
        pfn = (RAM + off) // PAGE
        f = flags.get(pfn)
        if f is None:
            lost += 1; continue
        t = table.get(pfn)
        if t:
            who = {w for w, _ in t}
            key = (next(iter(who)) if len(who) == 1 else "several processes", sorted(t)[0][1])
        else:
            key = ("", kernel_name(f))
        if writers:
            by_writer[(" / ".join(key), first.get(off, ("not traced", "?")))] += 1
        r = rows[key]
        r[0] += 1
        r[1 if changed == 0 else 2 if changed <= 4 else 3 if changed <= 32 else 4] += 1
        r[5] += zero_was
    out = {"tag": a.tag, "present_pages": present, "swapped_pages": swapped, "own_pages": len(own), "outside_ram": lost,
           "rows": [{"who": k[0], "what": k[1], "pages": v[0], "unchanged": v[1], "lines_1_4": v[2], "lines_5_32": v[3], "lines_33_64": v[4],
                     "zero_in_snapshot": v[5]} for k, v in sorted(rows.items(), key=lambda x: -x[1][0])]}
    json.dump(out, open(f"{a.out}/pages.json", "w"), indent=1)
    mib = lambda n: n * PAGE / 2**20
    print(f"own {mib(len(own)):.1f} MiB ; mapping: {mib(present):.1f} present, {mib(swapped):.1f} swapped; outside the guest's RAM list {lost} pages")
    print(f"{'MiB':>7} {'same':>6} {'1-4':>6} {'5-32':>6} {'33-64':>6} {'was 0':>6}  who / what   (64-byte lines changed per page)")
    for r in out["rows"][:40]:
        print(f"{mib(r['pages']):7.1f} {mib(r['unchanged']):6.1f} {mib(r['lines_1_4']):6.1f} {mib(r['lines_5_32']):6.1f} {mib(r['lines_33_64']):6.1f} {mib(r['zero_in_snapshot']):6.1f}  {r['who']} / {r['what']}")
    if writers:
        def show(title, key, most):
            total = collections.Counter()
            for (page, (code, who)), n in by_writer.items():
                total[key(page, code, who)] += n
            print(f"\n{title}")
            for k, n in total.most_common(most):
                print(f"{mib(n):7.1f}  {k}")
        show("by the process that first wrote the page ('-' is user code)", lambda page, code, who: who, 30)
        show("by the kernel's function", lambda page, code, who: code, 20)
        show("pages that are free again, by process", lambda page, code, who: who if "free again" in page else f"({NO_FLAGS})" if NO_FLAGS in page else "(still in use)", 20)


if __name__ == "__main__":
    main()
