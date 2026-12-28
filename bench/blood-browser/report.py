#!/usr/bin/env python3
"""Tables from the records of run.sh. Refuses a run that did not reach its end."""
import collections, json, pathlib, statistics as st, sys


def rows(path):
    out = [json.loads(line) for line in open(path)]
    if not any("end" in r for r in out):
        sys.exit(f"{path}: the run did not finish")
    return out


def table(rs):
    arms, pages = collections.defaultdict(list), collections.defaultdict(lambda: collections.defaultdict(list))
    for r in rs:
        if "arm" in r:
            arms[r["arm"]].append(r)
            page = pages[r["page"]]  # listed even when every arm failed on it
            if r["ok"]:
                page[r["arm"]].append(r["ms"])
    print(f"{'arm':28}{'n':>6}{'failed':>8}{'median':>9}{'p90':>9}{'ready':>8}{'pages median':>14}")
    for a, x in arms.items():
        ms = sorted(r["ms"] for r in x if r["ok"])
        if not ms:
            print(f"{a:28}{len(x):6}{len(x):8}")
            continue
        ready = [r["ready"] for r in x if r.get("ready")]
        per_page = st.median(st.median(v[a]) for v in pages.values() if v[a])
        print(f"{a:28}{len(x):6}{len(x) - len(ms):8}{st.median(ms):9.1f}{ms[int(.9 * (len(ms) - 1))]:9.1f}{st.median(ready) if ready else 0:8.1f}{per_page:14.1f}")
    return arms, pages


def density(out):
    f = pathlib.Path(out, "load", "rows.jsonl")
    if f.exists():
        rs = rows(f)
        print(f"\n== load (a fresh browser for every page, N pages at a time)\n{'arm':22}{'N':>5}{'pages/s':>9}{'failed':>8}{'median ms':>11}{'p90':>8}{'peak GiB':>10}{'CPU':>6}{'replay cores':>14}{'loop':>6}")
        for r in (r for r in rs if "loaded" in r):
            parts = [p for p in rs if p.get("load_part") == r["loaded"] and p["n"] == r["n"]]
            done = [d for p in parts for d in p["done"]]
            ms = sorted(d["ms"] for d in done if "ms" in d)
            print(f"{r['loaded']:22}{r['n']:5}{len(ms) / r['secs']:9.1f}{len(done) - len(ms):8}{st.median(ms) if ms else 0:11.0f}{ms[int(.9 * (len(ms) - 1))] if ms else 0:8.0f}{r['peak'] / 1024:10.1f}{r['cpu']:6.0%}{r['replay']:14.1f}{max(p['loop'] for p in parts):6.0%}")
    for name in ("fill-huge", "fill"):
        f = pathlib.Path(out, name, "rows.jsonl")
        if f.exists():
            rs = rows(f)
            print(f"\n== {name} (browsers open at the same time, within the budget; opened and peak are before some were closed to fit)")
            print(f"{'arm':22}{'open':>6}{'GiB':>8}{'MiB each':>10}{'shared MiB':>12}{'opened':>8}{'peak GiB':>10}{'all drew again':>16}{'retried':>9}{'median ms':>11}")
            for r in (r for r in rs if "filled" in r):
                last = [x for x in rs if x.get("fill") == r["filled"]][-1]
                now, top = r["mib"] + r["huge"], r["peak"]["mib"] + r["peak"]["huge"]
                again = sum(x.get("retried") == r["filled"] for x in rs)
                print(f"{r['filled']:22}{r['n']:6}{now / 1024:8.1f}{(now - last['shared']) / r['n']:10.0f}{last['shared']:12.0f}{r['all']:8}{top / 1024:10.1f}{str(r['drew']) + ' of ' + str(r['all']):>16}{again:9}{r.get('ms') or 0:11.0f}" + (f"  stopped: {last['failed']}" if last.get("failed") else ""))


def main(out):
    density(out)
    for name in ("tune", "sites", "blood"):
        f = pathlib.Path(out, name, "rows.jsonl")
        if not f.exists():
            continue
        rs = rows(f)
        print(f"\n== {name} (ms from start to a complete PNG)")
        arms, pages = table(rs)
        if name == "tune":
            continue
        pic = collections.defaultdict(dict)
        for r in rs:
            if r.get("visual") is not None:
                pic[r["page"]][r.get("picture") or r["arm"]] = r["visual"]
        cols = list(arms) + ["blood-default-wait", "reference again"]
        print("\nper page: median ms, then agreement with host Chromium's picture (1 = same)")
        for p, v in pages.items():
            if name == "blood" and all(pic[p].get(c, 0) >= .99 for c in cols):
                continue
            print(f"{p[:44]:46}" + " ".join(f"{a}={st.median(v[a]):.0f}" if v[a] else f"{a}=FAILED" for a in arms) + "\n" + " " * 8 + " ".join(f"{c}={pic[p][c]:.3f}" if c in pic[p] else f"{c}=none" for c in cols))
        for c in cols:
            print(f"pictures at 0.99 or more: {c:22}{sum(q.get(c, 0) >= .99 for q in pic.values())} of {len(pages)}")
        waited = [r["ms"] for r in rs if r.get("picture") == "blood-default-wait" and "ms" in r]
        if waited:
            print(f"blood-default-wait: median {st.median(waited):.1f} ms over {len(waited)} pages, one pass")
        for a, x in arms.items():
            for e, n in collections.Counter((r["page"], r["error"][:110]) for r in x if not r["ok"]).items():
                print("failed:", a, *e, f"x{n}")
    f = pathlib.Path(out, "memory", "rows.jsonl")
    if f.exists():
        rs = rows(f)
        print("\n== memory (MiB)")
        for a in dict.fromkeys(r["peak"] for r in rs if "peak" in r):
            v = [r["rss"] for r in rs if r.get("peak") == a and r.get("rss")]
            print(f"{a}: peak resident of the largest process, median of {len(v)} pages {st.median(v):.0f}, most {max(v):.0f}")
        for a in dict.fromkeys(r["held"] for r in rs if "held" in r):
            v = [r for r in rs if r.get("held") == a]
            lo, hi = v[0], v[-1]
            per = [(hi[k] - lo[k]) / (hi["n"] - lo["n"]) for k in ("mib", "huge", "reserved")]
            print(f"{a}: each added clone {per[0] + per[1]:.0f} ({per[1]:.0f} of it 2 MiB pages), and {per[2]:.0f} more reserved; from {lo['n']} to {hi['n']} clones holding {lo['page']}")


main(sys.argv[1])
