"""How a browser's processes are confined, as the kernel sees it. Runs on the host or, through fcvm exec, in a guest. Needs root.

    isolation.py [CGROUP]     one JSON object: every browser process, in that cgroup or on the machine"""
import json, os, re, sys

NS = ("user", "pid", "net", "mnt", "ipc")
if len(sys.argv) > 1:
    pids = [int(p) for d, _, _ in os.walk(sys.argv[1]) for p in open(d + "/cgroup.procs").read().split()]
else:
    pids = [int(p) for p in os.listdir("/proc") if p.isdigit()]
out, first = [], None
for pid in sorted(pids):
    try:
        exe = os.path.basename(os.readlink(f"/proc/{pid}/exe").split(" (deleted)")[0])
        if exe not in ("chrome-headless-shell", "headless_shell", "blood-browser", "chromium"):
            continue
        st = dict(l.rstrip("\n").split(":\t", 1) for l in open(f"/proc/{pid}/status") if ":\t" in l)
        cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(errors="replace")
        ns = {n: os.readlink(f"/proc/{pid}/ns/{n}") for n in NS}
    except (FileNotFoundError, ProcessLookupError):
        continue
    first = first or ns # the browser process, which starts the others
    kind = re.search(r"--type=([\w-]+)", cmd); sub = re.search(r"--utility-sub-type=([\w.]+)", cmd)
    out.append({"name": (kind.group(1) if kind else "browser") + (":" + sub.group(1).split(".")[0] if sub else ""), "exe": exe, "uid": int(st["Uid"].split()[0]),
                "seccomp_filters": int(st.get("Seccomp_filters", 0)), "no_new_privs": st["NoNewPrivs"] == "1", "capabilities": st["CapEff"] != "0" * 16,
                "own_namespaces": [n for n in NS if ns[n] != first[n]], "no_sandbox_flag": "--no-sandbox" in cmd})
if not out:
    sys.exit("BLOCKED: no browser process found")
print(json.dumps({"processes": len(out), "each": out}))
