#!/usr/bin/env python3
"""abq.py W M ITYPE: the A/B and the bisect, run by ab.sh once the host is ready.

Each revision gets a worktree of M's repository at /mnt/fcvm-btrfs/ab-src/<sha9>, built with its own
`make build`, `make setup-default` and `make bench-chromium-request-build`. A 60 s warm-up run then makes
its snapshot (TAG=ab-<sha9>), before the next revision's image build replaces the shared image name. The
warm-up is never scored.

A measured job is one module run (`make fleet-renders-bench` in the revision's tree) after a minute that
was 99% idle or more. It writes $W/results/<job>/ (the run's rows, samples, summary, teardown, host
record, analysis.json from renders_analyze.py and result.json), then the done marker $W/done/<job>.
A job whose marker exists is read back, not run again, so a restarted queue resumes. A failed try is
moved whole to $W/failed/ and run again, up to three tries.

Order:
1. A/B: rounds 1 and 2, each O-one, O-alone, N-one, N-alone (O = 6bb1c47c7, N = 8f213f769).
2. Without a one-fcvm regression of 40 ms or more (mean of N's two medians minus O's), stop.
3. Otherwise the threshold is the midpoint. A revision is bad when its one-fcvm median is above it; a
   median within a quarter of the gap of the threshold is measured a second time and the two averaged.
   #2211's merge (901d453c1) is classified first, then its first parent, then the first-parent commits
   between the last good and the first bad are bisected. A revision that does not build is skipped.
4. Confirm: rounds 1 and 2 of P-one, C-one (C = the first bad merge, P = its first parent).
$W/bisect.json holds the state after every step; every decision is a `BISECT` line in job.log.
"""
import json
import os
import shutil
import statistics
import subprocess
import sys
import time

W, M, ITYPE = sys.argv[1], sys.argv[2], sys.argv[3]
OLD = "6bb1c47c772be53339d7e0ebcca10fb9624ad0ea"
NEW = "8f213f7695d259b149570249eb824c59b247bf59"
FIRST = "901d453c1"  # Merge pull request #2211 (one Firecracker for every profile)
KITESURF_REV = "f964846eb3cf3437abe93a64cd858c0f71938200"  # recorded in host records; no engine runs here
REGIMES = {
    "one": ("MAX_FCVM=4 MAX_ENGINES=0 LEVELS=1,0 SECONDS_RUN=180", 30),
    "alone": ("MAX_FCVM=40 MAX_ENGINES=0 LEVELS=16,0 SECONDS_RUN=300", 60),
}
WARM = "MAX_FCVM=4 MAX_ENGINES=0 LEVELS=1,0 SECONDS_RUN=60"
SRCROOT = os.environ.get("ABQ_SRCROOT", "/mnt/fcvm-btrfs/ab-src")
RUNROOT = os.environ.get("ABQ_RUNROOT", "/mnt/fcvm-btrfs/ab-runs")
BC = os.path.join(M, "bench", "chromium")
FAKE = os.environ.get("ABQ_FAKE")
L = os.path.join(W, "logs")
for d in ("done", "results", "failed", "logs"):
    os.makedirs(os.path.join(W, d), exist_ok=True)
os.makedirs(SRCROOT, exist_ok=True)
os.makedirs(RUNROOT, exist_ok=True)
STATE = os.path.join(W, "bisect.json")
state = json.load(open(STATE)) if os.path.exists(STATE) else {"classified": {}, "broken": []}


def log(line):
    print(f"{line} ({time.strftime('%H:%M:%S', time.gmtime())})", flush=True)


def save():
    tmp = STATE + ".tmp"
    with open(tmp, "w") as f:
        json.dump(state, f, indent=1)
    os.replace(tmp, STATE)


def end(why):
    save()
    log(f"JOB-END-R ({why}) {time.strftime('%c', time.gmtime())}")
    os.sync()
    sys.exit(0)


def sh(cmd, logname, cwd=None):
    with open(os.path.join(L, logname), "ab") as out:
        return subprocess.run(["bash", "-c", f". $HOME/.cargo/env; {cmd}"], cwd=cwd, stdout=out,
                              stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL).returncode


def git(*args):
    return subprocess.run(["git", "-C", M, *args], check=True, capture_output=True, text=True).stdout.strip()


def tree(sha):
    return os.path.join(SRCROOT, sha[:9])


def prep(sha):
    """Build a revision and make its snapshot. False when it does not build."""
    s9 = sha[:9]
    marker = os.path.join(W, "done", f"prep-{s9}")
    if os.path.exists(marker):
        return open(marker).read().startswith("ok")
    d = tree(sha)
    if not os.path.isdir(d):
        subprocess.run(["git", "-C", M, "worktree", "add", "-f", "--detach", d, sha], check=True,
                       capture_output=True)
    log(f"=== PREP {s9}: build, setup-default, image, warm-up")
    t0 = time.time()
    rc = sh("make build && make setup-default && make bench-chromium-request-build", f"prep-{s9}.log", cwd=d)
    if rc == 0:
        out = os.path.join(RUNROOT, f"warm-{s9}")
        shutil.rmtree(out, ignore_errors=True)
        subprocess.run(["sudo", "rm", "-f", out + ".status.json"])
        reset_vm_state(f"prep {s9}")
        rc = sh(f"env {WARM} TAG=ab-{s9} OUT={out} make fleet-renders-bench", f"prep-{s9}.log", cwd=d)
        if rc == 0 and not os.path.exists(os.path.join(out, "summary.json")):
            rc = 99
    ok = rc == 0
    with open(marker, "w") as f:
        f.write(f"{'ok' if ok else 'failed'} rc={rc} {round(time.time() - t0)} s\n")
    log(f"{'STEP-OK' if ok else 'STEP-FAILED'} prep {s9} rc={rc} in {round(time.time() - t0)} s")
    if not ok and sha not in state["broken"]:
        state["broken"].append(sha)
        save()
    return ok


def reset_vm_state(why):
    """Remove the per-boot VM state directory before a run, when no VM is running and it holds no VM's
    state. Revisions disagree on its layout: 8e16052ce (state layout 3) migrates it on first use, and an
    older fcvm then refuses it ("marked as layout 3, and this fcvm reads and writes layout 2 only"). With no
    VM running it holds only empty buckets, the layout marker and the sweep stamp, and fcvm makes it again."""
    if FAKE:
        return
    if subprocess.run(["pgrep", "-x", "fcvm|firecracker"], capture_output=True).returncode == 0:
        log(f"STEP-FAILED {why}: an fcvm or firecracker process is running; the VM state is left as it is")
        return
    import glob
    for d in glob.glob("/mnt/fcvm-btrfs/run*/boot-*/state"):
        files = [os.path.join(r, f) for r, _, fs in os.walk(d) for f in fs]
        live = [f for f in files if os.path.basename(f) not in ("layout", "sweep.lock", "sweep.stamp")]
        if live:
            log(f"STEP-FAILED {why}: {d} holds {len(live)} state files ({live[0]}); left as it is")
            continue
        layout = open(os.path.join(d, "layout")).read().strip() if os.path.exists(os.path.join(d, "layout")) else "-"
        shutil.rmtree(d)
        log(f"VALIDATE {why}: removed the empty VM state directory {d} (layout {layout})")


def stat_line():
    return [int(x) for x in open("/proc/stat").readline().split()[1:]]


def quiet(job):
    for attempt in range(1, 11):
        a = stat_line()
        time.sleep(60)
        b = stat_line()
        d = [y - x for x, y in zip(a, b)]
        idle = 100.0 * (d[3] + d[4]) / sum(d)
        procs = subprocess.run(["pgrep", "-c", "-x", "fcvm|firecracker"], capture_output=True, text=True).stdout.strip() or "0"
        free = open("/sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages").read().strip()
        load = " ".join(open("/proc/loadavg").read().split()[:3])
        line = (f"{job}: idle {idle:.2f}% of {os.cpu_count()} CPUs over the 60 s ending "
                f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())}; load average {load}; "
                f"fcvm or firecracker processes {procs}; free 2 MiB pages {free}")
        with open(os.path.join(W, "results", "quiet-before.txt"), "a") as f:
            f.write(line + "\n")
        log(f"VALIDATE quiet before {line}")
        if idle >= 99.0:
            return True
    return False


def measure(job, sha, kind):
    """One measured run. Returns its result.json, or None after three failed tries."""
    if FAKE:  # a dry run of the order and the bisect: ABQ_FAKE=<index of the first bad first-parent commit>
        allfp = [OLD] + git("rev-list", "--first-parent", "--reverse", f"{OLD}..{NEW}").split()
        ms = 300.0 + (100.0 if sha in allfp and allfp.index(sha) >= int(FAKE) else 0.0) + (5.0 if kind == "alone" else 0.0)
        if os.environ.get("ABQ_FAKE_KERNEL") and uname().startswith("7.3.8"):
            ms += 100.0
        log(f"RATE {job} {sha[:9]} {kind}: median {ms} ms on {uname()} (fake)")
        state.setdefault("fake_kab", {})[job] = {"median_ms": ms}
        return {"median_ms": ms}
    res_dir = os.path.join(W, "results", job)
    if os.path.exists(os.path.join(W, "done", job)):
        return json.load(open(os.path.join(res_dir, "result.json")))
    if not prep(sha):
        return None
    args, skip = REGIMES[kind]
    s9 = sha[:9]
    out = os.path.join(RUNROOT, job)
    for attempt in range(1, 4):
        if not quiet(job):
            log(f"STEP-FAILED {job}: no quiet minute in ten")
        reset_vm_state(job)
        log(f"=== RUN {job} ({s9} {kind}, try {attempt}): {args}")
        rc = sh(f"env {args} TAG=ab-{s9} OUT={out} make fleet-renders-bench", f"run-{job}.log", cwd=tree(sha))
        if rc == 0 and os.path.exists(os.path.join(out, "summary.json")):
            break
        log(f"STEP-FAILED {job} try {attempt} rc={rc}: discarded whole, run again")
        if os.path.exists(out):
            subprocess.run(["sudo", "mv", out, os.path.join(W, "failed", f"{job}-try{attempt}.{int(time.time())}")])
        subprocess.run(["sudo", "rm", "-f", out + ".status.json"])
    else:
        return None
    sh(f"python3 {BC}/renders_host_record.py {out} --source {sha} --kitesurf {KITESURF_REV} "
       f"--instance-type {ITYPE} --arguments '{args} TAG=ab-{s9}'", f"run-{job}.log")
    an = subprocess.run(["python3", f"{BC}/renders_analyze.py", out, "--skip-s", str(skip), "--json"],
                        capture_output=True, text=True)
    analysis = json.loads(an.stdout)
    fc = analysis["sides"]["fcvm"]
    result = {"job": job, "sha": sha, "kind": kind, "arguments": args, "skip_s": skip,
              "median_ms": fc["median_ms"], "p90_ms": fc["p90_ms"], "mean_ms": fc["mean_ms"],
              "renders": fc["renders"], "renders_per_s": fc["renders_per_s"], "failed": fc["failed"],
              "cpu_ms_per_render": fc["cpu_ms_per_render"], "page_median_ms": fc.get("page_median_ms")}
    os.makedirs(res_dir, exist_ok=True)
    for name in ("renders.jsonl", "samples.jsonl", "summary.json", "teardown.json", "host-record.txt"):
        if os.path.exists(os.path.join(out, name)):
            shutil.copy(os.path.join(out, name), res_dir)
    if os.path.isdir(os.path.join(out, "logs", "clones")):
        shutil.copytree(os.path.join(out, "logs", "clones"), os.path.join(res_dir, "clones"), dirs_exist_ok=True)
    json.dump(analysis, open(os.path.join(res_dir, "analysis.json"), "w"), indent=1)
    json.dump(result, open(os.path.join(res_dir, "result.json"), "w"), indent=1)
    os.sync()
    with open(os.path.join(W, "done", job), "w") as f:
        f.write(time.strftime("%FT%TZ", time.gmtime()) + "\n")
    log(f"RATE {job} {s9} {kind}: median {fc['median_ms']} ms, p90 {fc['p90_ms']} ms, "
        f"{fc['renders_per_s']}/s, {fc['renders']} renders, {fc['failed']} failed")
    return result



K736 = "7.3.6-fcvm-7cd36237ae64"  # the renders-20261128 host kernel, which 6bb1c47c7's install-host-kernel builds


def uname():
    if FAKE:
        return state.get("fake_kernel") or open(os.path.join(W, "expected-kernel")).read().strip()
    return os.uname().release


def kernel_ab():
    """O (6bb1c47c7) on 7.3.6 against O on 7.3.8, one boot each, 7.3.6, 7.3.8, 7.3.6, 7.3.8, the one and
    alone regimes on each. A boot whose jobs are not done and that runs another kernel makes GRUB's default
    that boot's kernel (kboot.sh: GRUB_DEFAULT, renders.conf's boot line, update-grub, and a check of the
    entry GRUB will boot), writes $W/boot-expect for ab.sh's kernel check, enables ab-job.service and
    reboots; ab.sh starts this queue again after the boot, and the jobs already done are read back."""
    k738 = open(os.path.join(W, "expected-kernel")).read().strip()
    plan = [(1, K736), (2, k738), (3, K736), (4, k738)]
    if not FAKE and not os.path.exists(f"/boot/vmlinuz-{K736}"):
        if not prep(OLD):
            end("6bb1c47c7 does not build; no kernel A/B")
        log(f"=== KERNEL install {K736} from 6bb1c47c7's tree")
        rc = sh("make install-host-kernel", "kinstall-736.log", cwd=tree(OLD))
        if rc != 0 or not os.path.exists(f"/boot/vmlinuz-{K736}"):
            end(f"STEP-FAILED install of {K736} rc={rc}")
        log(f"STEP-OK installed {K736}")
    for n, ver in plan:
        jobs = [(f"kab{n}-{kind}", kind) for kind in ("one", "alone")]
        if all(os.path.exists(os.path.join(W, "done", j)) for j, _ in jobs):
            continue
        if uname() != ver:
            log(f"=== KERNEL boot {n}: rebooting into {ver} (running {uname()})")
            with open(os.path.join(W, "boot-expect"), "w") as f:
                f.write(ver + "\n")
            if FAKE:
                state["fake_kernel"] = ver
                save()
            else:
                rc = sh(f"bash {os.path.dirname(os.path.abspath(__file__))}/kboot.sh {M} {ver}", "kboot.log")
                if rc != 0:
                    end(f"STEP-FAILED kboot.sh {ver} rc={rc}")
                subprocess.run(["sudo", "systemctl", "enable", "ab-job.service"], check=True)
                save()
                os.sync()
                log(f"STEP-OK rebooting into {ver} for kernel boot {n}")
                subprocess.run(["sudo", "systemctl", "reboot"])
                sys.exit(0)
        for job, kind in jobs:
            if measure(job, OLD, kind) is None:
                end(f"kernel A/B job {job} failed")
    med = {}
    for n, ver in plan:
        r = json.load(open(os.path.join(W, "results", f"kab{n}-one", "result.json"))) if not FAKE else state["fake_kab"][f"kab{n}-one"]
        med.setdefault(ver, []).append(r["median_ms"])
    kgap = statistics.fmean(med[k738]) - statistics.fmean(med[K736])
    state.update({"kernel_one_ms": med, "kernel_gap_ms": round(kgap, 1)})
    save()
    log(f"BISECT kernel A/B, fcvm 6bb1c47c7, one-fcvm medians: {K736} {med[K736]}, {k738} {med[k738]}, gap {kgap:.1f} ms")
    if kgap >= 40:
        log(f"BISECT the kernel moves the median: bisect Linux v7.3.6..v7.3.8 (stable) together with fcvm's host "
            f"patches and config between 6bb1c47c7 and 8f213f769 (kernel/patches-arm64-host, kernel/*host*, "
            f"rootfs-config.toml [kernel_profiles.nested.arm64.host_kernel])")
    else:
        log("BISECT neither the source nor the kernel alone moves the one-fcvm median by 40 ms on this box")
    end("queue finished (kernel A/B)")

# 1. A/B
med = {"O": [], "N": []}
for rnd in (1, 2):
    for arm, sha in (("O", OLD), ("N", NEW)):
        for kind in ("one", "alone"):
            r = measure(f"ab{rnd}-{arm}-{kind}", sha, kind)
            if r is None:
                end(f"A/B job ab{rnd}-{arm}-{kind} failed")
            if kind == "one":
                med[arm].append(r["median_ms"])
old, new = statistics.fmean(med["O"]), statistics.fmean(med["N"])
gap = new - old
state.update({"old_one_ms": med["O"], "new_one_ms": med["N"], "gap_ms": round(gap, 1)})
save()
log(f"BISECT A/B one-fcvm medians: O {med['O']} N {med['N']}, gap {gap:.1f} ms")
if gap < 40:
    log(f"BISECT no one-fcvm regression of 40 ms or more between {OLD[:9]} and {NEW[:9]} on this kernel "
        f"(gap {gap:.1f} ms): the kernel A/B follows")
    kernel_ab()
thr = old + gap / 2
state["threshold_ms"] = round(thr, 1)
save()

# 2. bisect
fp = git("rev-list", "--first-parent", "--reverse", f"{OLD}..{NEW}").split()
fp = [OLD] + fp  # fp[0] good, fp[-1] bad
lo, hi = 0, len(fp) - 1
state["first_parent"] = len(fp)


def classify(i):
    sha = fp[i]
    if sha in state["classified"]:
        return state["classified"][sha]["bad"]
    ms = []
    r = measure(f"bi-{sha[:9]}-1", sha, "one")
    if r is None:
        return None
    ms.append(r["median_ms"])
    if abs(ms[0] - thr) < gap / 4:
        r = measure(f"bi-{sha[:9]}-2", sha, "one")
        if r is not None:
            ms.append(r["median_ms"])
    m = statistics.fmean(ms)
    bad = m > thr
    state["classified"][sha] = {"index": i, "medians": ms, "bad": bad}
    save()
    log(f"BISECT {sha[:9]} (first-parent {i} of {len(fp) - 1}): one-fcvm {ms} -> {'bad' if bad else 'good'} "
        f"(threshold {thr:.1f} ms)")
    return bad


def narrow(i):
    global lo, hi
    if not lo < i < hi:
        return
    bad = classify(i)
    if bad is None:
        if fp[i] not in state["broken"]:
            state["broken"].append(fp[i])
            save()
        return
    if bad:
        hi = i
    else:
        lo = i


FOCUS = "f69d10878"  # Merge pull request #2469 (restore-time gateway route): the clone logs' lead
named = False
focus = git("rev-parse", FOCUS)
if focus in fp:
    k = fp.index(focus)
    pc = {"P": [], "C": []}
    for rnd in (1, 2):
        for arm, sha in (("P", fp[k - 1]), ("C", focus)):
            r = measure(f"fo{rnd}-{arm}-one", sha, "one")
            if r is not None:
                pc[arm].append(r["median_ms"])
    if pc["P"] and pc["C"]:
        d = statistics.fmean(pc["C"]) - statistics.fmean(pc["P"])
        for arm, i in (("P", k - 1), ("C", k)):
            m = statistics.fmean(pc[arm])
            state["classified"][fp[i]] = {"index": i, "medians": pc[arm], "bad": m > thr}
        state.update({"focus": focus, "focus_P_ms": pc["P"], "focus_C_ms": pc["C"], "focus_gap_ms": round(d, 1)})
        save()
        log(f"BISECT focus {focus[:9]} against its parent {fp[k - 1][:9]}: one-fcvm P {pc['P']} C {pc['C']}, "
            f"C minus P {d:.1f} ms of the A/B's {gap:.1f} ms")
        if d >= 0.8 * gap:
            lo, hi, named = k - 1, k, True
            log(f"BISECT named: {focus[:9]} accounts for {d:.1f} of {gap:.1f} ms; the rest of the bisect is skipped")

first = git("rev-parse", FIRST)
if not named and first in fp:
    j = fp.index(first)
    narrow(j)
    narrow(j - 1)
while not named and hi - lo > 1:
    mid = (lo + hi) // 2
    order = sorted(range(lo + 1, hi), key=lambda k: (abs(k - mid), k))
    tried = False
    for k in order:
        if fp[k] in state["broken"]:
            continue
        before = (lo, hi)
        narrow(k)
        tried = True
        if (lo, hi) != before:
            break
    if not tried or (lo, hi) == before:
        log(f"BISECT stuck: every revision between {fp[lo][:9]} and {fp[hi][:9]} is broken or unclassifiable")
        break
state.update({"good": fp[lo], "bad": fp[hi]})
save()
subj = git("log", "-1", "--format=%s", fp[hi])
log(f"BISECT first bad first-parent commit {fp[hi][:9]} ({subj}); last good {fp[lo][:9]}")

# 4. confirm (the focus jobs already are P,C,P,C when the focus is named)
if hi - lo == 1 and not named:
    for rnd in (1, 2):
        for arm, sha in (("P", fp[lo]), ("C", fp[hi])):
            measure(f"cf{rnd}-{arm}-one", sha, "one")

# 5. the fix, arm F, against N: one-fcvm, N,F,N,F. The fix's commit is written to $W/fix-sha (a sha on a
# pushed branch of origin) from the dev host; the queue waits for it up to FIX_WAIT_S, and `none` skips it.
FIX_WAIT_S = 5 * 3600
fixf = os.path.join(W, "fix-sha")
waited = 0
if not os.path.exists(fixf):
    log(f"BISECT waiting up to {FIX_WAIT_S // 3600} h for the fix's commit in {fixf}")
while not os.path.exists(fixf) and waited < FIX_WAIT_S:
    time.sleep(60)
    waited += 60
fix = open(fixf).read().strip() if os.path.exists(fixf) else ""
if fix and fix != "none":
    if not FAKE:
        subprocess.run(["git", "-C", M, "fetch", "-q", "origin", fix], check=True)
    fix = git("rev-parse", fix)
    nf = {"N": [], "F": []}
    for rnd in (1, 2):
        for arm, sha in (("N", NEW), ("F", fix)):
            r = measure(f"fx{rnd}-{arm}-one", sha, "one")
            if r is not None:
                nf[arm].append(r["median_ms"])
    state.update({"fix": fix, "fix_N_ms": nf["N"], "fix_F_ms": nf["F"]})
    save()
    log(f"BISECT fix {fix[:9]} against N {NEW[:9]}: one-fcvm N {nf['N']} F {nf['F']}")
else:
    log("BISECT no fix commit given; arm F not run")
end("queue finished")
