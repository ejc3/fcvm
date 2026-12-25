#!/usr/bin/env python3
"""Percentiles of every stage in potatobench.py's cycles.jsonl files.

  summarize.py OUT/cycles.jsonl [...]      one table per file, as JSON and as text; a file with
                                           arms (potatobench.py --arm) gets a table per arm and
                                           one with the arms' p50 / p99 side by side
"""
import json, sys

STAGES = [
    ("ball_in_ms", "ball in (host to VM, connect + send + ack)"),
    ("throw_send_ms", "throw (VM to host sink, connect + send + ack)"),
    ("snapshot_ms", "sleep: fcvm snapshot create, whole command"),
    ("create_setup_ms", "  setup before the boundary (locks, staging)"),
    ("create_boundary_to_disk_ms", "  close network gate + pause + memory save"),
    ("boundary_prepare_ms", "    prepare (the guest closes its network gate)"),
    ("boundary_save_ms", "    VMM state and memory save"),
    ("vmm_pause_ms", "    pause (Firecracker)"),
    ("vmm_save_ms", "    memory save (Firecracker)"),
    ("boundary_disk_ms", "  disk copy"),
    ("create_disk_and_resume_ms", "  disk subvolume + resume + reopen gate"),
    ("memory_ms", "  memory written over the parent's"),
    ("create_finish_ms", "  finish (that write, or punch zero runs, and publish)"),
    ("teardown_ms", "sleep: teardown (SIGTERM to exit)"),
    ("processes_ms", "  the VM's processes gone"),
    ("network_ms", "  its network removed"),
    ("disk_ms", "  its directories removed"),
    ("restore_to_listen_ms", "wake: fcvm snapshot run to ball port accepting"),
    ("restore_to_hello_ms", "wake: fcvm snapshot run to first guest report"),
    ("wake_network_ms", "  routed network setup"),
    ("wake_disk_ms", "  disk subvolume snapshot"),
    ("wake_vmm_to_loaded_ms", "  Firecracker start + snapshot load"),
    ("wake_guest_to_ack_ms", "  guest restore until fc-agent acknowledges"),
    ("cycle_ms", "whole cycle (ball in to awake again)"),
    ("cycle_cpu_ms", "CPU time of the host for the cycle, less its idle use"),
]


def pct(xs, p):
    xs = sorted(xs)
    if not xs:
        return None
    k = (len(xs) - 1) * p / 100.0
    lo, hi = int(k), min(int(k) + 1, len(xs) - 1)
    return round(xs[lo] + (xs[hi] - xs[lo]) * (k - lo), 1)


def arms_of(path):
    """The file's rows by arm, in the order the arms appear; one unnamed arm without arms."""
    arms = {}
    for line in open(path):
        r = json.loads(line)
        for part in ("processes", "network", "disk"):
            if isinstance(r.get(part + "_us"), (int, float)):
                r[part + "_ms"] = r[part + "_us"] / 1000
        arms.setdefault(r.get("arm", ""), []).append(r)
    return arms


def summarize(path, rows):
    out = {"file": path, "cycles": len(rows), "proof_ok": sum(r.get("proof_ok") is True for r in rows),
           "kinds": sorted({r.get("create_kind") for r in rows}), "stages": {}}
    for key, _ in STAGES:
        xs = [r[key] for r in rows if isinstance(r.get(key), (int, float))]
        if xs:
            out["stages"][key] = {"n": len(xs), "p50": pct(xs, 50), "p90": pct(xs, 90), "p99": pct(xs, 99),
                                  "max": round(max(xs), 1)}
    w = [r["diff_written_bytes"] / 2**20 for r in rows if r.get("diff_written_bytes")]
    if w:
        out["diff_written_mib"] = {"p50": pct(w, 50), "p99": pct(w, 99), "max": round(max(w), 1)}
    return out


def print_stages(s):
    print(f"\n{s['file']}{' arm ' + s['arm'] if s['arm'] else ''}: {s['cycles']} cycles, "
          f"proof ok {s['proof_ok']}, snapshot kinds {s['kinds']}")
    print(f"{'stage':58s} {'p50':>8s} {'p90':>8s} {'p99':>8s} {'max':>8s}")
    for key, label in STAGES:
        st = s["stages"].get(key)
        if st:
            print(f"{label:58s} {st['p50']:8.1f} {st['p90']:8.1f} {st['p99']:8.1f} {st['max']:8.1f}")
    if "diff_written_mib" in s:
        d = s["diff_written_mib"]
        print(f"{'memory written per sleep, MiB':58s} {d['p50']:8.1f} {'':8s} {d['p99']:8.1f} {d['max']:8.1f}")


def print_arms(summaries):
    """The arms side by side: p50 / p99 of each stage."""
    print(f"\n{'p50 / p99':58s} " + " ".join(f"{s['arm']:>17s}" for s in summaries))
    for key, label in STAGES:
        sts = [s["stages"].get(key) for s in summaries]
        if any(sts):
            print(f"{label:58s} " + " ".join(f"{st['p50']:8.1f} /{st['p99']:7.1f}" if st else " " * 17 for st in sts))


def main():
    for path in sys.argv[1:]:
        summaries = [dict(summarize(path, rows), arm=arm) for arm, rows in arms_of(path).items()]
        for s in summaries:
            print(json.dumps(s))
        if len(summaries) > 1:
            print_arms(summaries)
        else:
            for s in summaries:
                print_stages(s)


if __name__ == "__main__":
    main()
