"""Tables from the records of min.sh.

    table.py guard DIR [--base ARM]     ms, CPU, pages written and pictures by arm, and each arm against --base, page by page
    table.py pages DIR ARM [--base ARM] one arm of a guard run page by page, slowest against the base first
    table.py alone|clones|stack DIR     memory by arm
    table.py isolation DIR              each arm's processes and what confines them
    table.py kinds DIR ARM              one browser's private dirty and Pss by process and kind of mapping, page drawn
    table.py dump FILE                  Chromium's own account of its allocators, by process, beside the kernel's"""
import argparse, collections, json, random, statistics as st, sys

ap = argparse.ArgumentParser(); ap.add_argument("mode"); ap.add_argument("dir"); ap.add_argument("arm", nargs="?"); ap.add_argument("--base")
a = ap.parse_args(); med = st.median; MB = 1024


def rows():
    r = [json.loads(l) for l in open(a.dir + "/rows.jsonl")]
    if not any("end" in x for x in r):
        sys.exit("BLOCKED: the run in " + a.dir + " did not finish")
    return r


def p90(v):
    v = sorted(v); return v[min(len(v) - 1, int(.9 * len(v)))]


def table(head, body):
    w = [max(len(str(r[i])) for r in [head, *body]) for i in range(len(head))]
    for r in [head, *body]:
        print("  ".join(str(c).ljust(w[i]) if not i else str(c).rjust(w[i]) for i, c in enumerate(r)))


def guard():
    r = rows(); runs = [x for x in r if "arm" in x]; arms = list(dict.fromkeys(x["name"] for x in r[0]["arms"])); base = a.base or arms[0]; keys = ["ms", "cpu", "own"]
    by = collections.defaultdict(lambda: collections.defaultdict(list))
    for x in runs:
        if x["ok"]:
            for k in keys:
                if k in x: by[x["arm"], k][x["page"]].append(x[k])
    body = []
    for arm in arms:
        mine = [x for x in runs if x["arm"] == arm]; vis = [x["visual"] for x in r if x.get("picture", "").rsplit("/", 1)[0] == arm]
        c = [arm, len(mine), sum(not x["ok"] for x in mine)]
        for k in keys:
            v = by[arm, k]; c.append(f"{st.mean(med(q) for q in v.values()):.1f}" if v else "-")
            if k == "ms": c.append(f"{p90([z for q in v.values() for z in q]):.1f}" if v else "-")
        body.append(c + [f"{sum(q >= .99 for q in vis)}/{len(vis)}", f"{min(vis):.4f}" if vis else "-"])
    table(["arm", "runs", "failed", "ms", "p90 ms", "CPU ms", "own MiB", "pictures >=.99", "worst"], body)
    rnd = random.Random(1); print(f"\nagainst {base}: geometric mean over pages of the ratio of medians, 95% interval by resampling runs"); body = []
    for arm in arms:
        if arm == base: continue
        c = [arm]
        for k in keys:
            m, b = by[arm, k], by[base, k]; pg = [p for p in m if p in b]
            if not pg: c.append("-"); continue
            f = lambda pick: st.geometric_mean(med(pick(m[p])) / med(pick(b[p])) for p in pg)
            s = sorted(f(lambda v: rnd.choices(v, k=len(v))) for _ in range(1000)); c.append(f"{100 * f(lambda v: v) - 100:+.1f}% [{100 * s[25] - 100:+.1f}, {100 * s[974] - 100:+.1f}]")
        body.append(c)
    if body: table(["arm", *keys], body)


def pages():
    r = rows(); base = a.base or r[0]["arms"][0]["name"]; by = collections.defaultdict(list); vis = collections.defaultdict(list); body = []
    for x in r:
        if "arm" in x and x["ok"]: by[x["arm"], x["page"]].append(x)
        if x.get("picture", "").rsplit("/", 1)[0] == a.arm: vis[x.get("page")].append(x["visual"])
    rnd = random.Random(1)
    for page in dict.fromkeys(p for _, p in by):
        c = []
        for k in ("ms", "cpu"):
            m, b = ([x[k] for x in by[n, page]] for n in (a.arm, base)); q = sorted(med(rnd.choices(m, k=len(m))) / med(rnd.choices(b, k=len(b))) for _ in range(1000))
            c += [med(m) / med(b), f"{med(b):.1f}", f"{med(m):.1f}", f"{100 * med(m) / med(b) - 100:+.1f}% [{100 * q[25] - 100:+.1f}, {100 * q[974] - 100:+.1f}]"]
        body.append([c[0], page, *c[1:4], *c[5:]])
    table(["page", base + " ms", "ms", "change", base + " CPU", "CPU", "change"], [x[1:] for x in sorted(body, reverse=True)])


def alone():
    r = [x for x in rows() if "alone" in x]; g = collections.defaultdict(list); body = []
    for x in r:
        if x.get("error"): print("FAILED", x["alone"], x["page"], x["error"]); continue
        g[x["page"], x["alone"]].append(x)
    for (p, arm), v in g.items():
        body.append([p, arm, len(v)] + [f"{med(x[t][f] for x in v) / MB:.1f}" for t in ("idle", "drawn", "closed") for f in ("Pss", "Private_Dirty")] + [f"{med(x['drawn']['Pss'] - x['drawn']['Pss_Dirty'] for x in v) / MB:.1f}" if "Pss_Dirty" in v[0]["drawn"] else "-", f"{med(x['drawn']['Shared_Dirty'] for x in v) / MB:.1f}", f"{med(x['anon_top'] for x in v) / MB:.1f}", len(v[0]["drawn"]["procs"])])
    table(["page", "arm", "n", "idle PSS", "dirty", "drawn PSS", "dirty", "closed PSS", "dirty", "drawn clean", "drawn sh.dirty", "top anon+shm", "procs"], body)


def slopes(name, cols):
    g = collections.defaultdict(list); body = []
    for x in rows():
        if name in x: g[x["page"], x[name]].append(x)
    for (p, arm), v in g.items():
        body.append([p, arm, len(v)] + [f"{med(x[c] for x in v):.1f} ({min(x[c] for x in v):.1f}-{max(x[c] for x in v):.1f})" for c in cols])
    table(["page", "arm", "n", *cols], body)


def isolation():
    body = []
    for x in rows():
        if "isolation" not in x: continue
        g = collections.Counter((q["name"], q["seccomp_filters"], q["no_new_privs"], q["capabilities"], "+".join(q["own_namespaces"]) or "none", "off" if q["no_sandbox_flag"] else "-") for q in x["each"])
        body += [[x["isolation"], x["processes"], f"{n} x {k[0]}", *k[1:]] for k, n in g.items()]
    table(["arm", "processes", "process", "seccomp filters", "no new privileges", "capabilities", "namespaces of its own", "sandbox flag"], body)


def kinds():
    r = [x for x in rows() if x.get("alone") == a.arm and not x.get("error")]
    for page in dict.fromkeys(x["page"] for x in r):
        mine = [x for x in r if x["page"] == page]; g = collections.defaultdict(lambda: [0, 0, 0, 0])
        for x in mine:
            for q in x["drawn"]["procs"]:
                for k, v in q["kinds"].items():
                    for i, f in enumerate(("Private_Dirty", "Shared_Dirty", "Pss", "Rss")): g[q["name"], k][i] += v[f] / MB / len(mine)
        print("\n" + page); names = list(dict.fromkeys(n for n, _ in g)); body = []
        for n in names:
            body.append([n + " (all)"] + [f"{sum(v[i] for (m, _), v in g.items() if m == n):.1f}" for i in range(4)])
            body += [["   " + k] + [f"{x:.1f}" for x in v] for (m, k), v in sorted(g.items(), key=lambda z: -z[1][2]) if m == n and max(v[0], v[2]) >= .3]
        table(["process / mapping", "private dirty", "shared dirty", "Pss", "Rss"], body)


def dump():
    d = json.load(open(a.dir)); names = {e["pid"]: e["args"]["name"] for e in d["events"] if e.get("name") == "process_name"}
    for e in d["events"]:
        al = e.get("args", {}).get("dumps", {}).get("allocators") if e.get("ph") == "v" else None
        if not al: continue
        print(f"\n{names.get(e['pid'], '?')} {e['pid']}  totals {json.dumps(e['args']['dumps'].get('process_totals', {}))[:300]}"); body = []
        for n, v in al.items():
            at = v.get("attrs", {}); g = lambda k: int(at[k]["value"], 16) / 1048576 if k in at and at[k].get("type") == "scalar" else None
            s, u = g("size"), g("allocated_objects_size")
            if s and s >= .3 and n.count("/") <= 3 and "0x" not in n.split("/")[0]: body.append([n, f"{s:.2f}", "-" if u is None else f"{u:.2f}"])
        table(["allocator", "MiB", "live objects"], sorted(body))


{"guard": guard, "isolation": isolation, "pages": pages, "alone": alone, "kinds": kinds, "dump": dump, "clones": lambda: slopes("clones", ["each", "own_each"]), "stack": lambda: slopes("stack", ["each", "dirty_each", "mib_each"])}[a.mode]()
