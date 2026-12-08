#!/bin/bash
# Reproduces #2380 with the real strace: a traced child that is group-stopped, continued,
# stopped and killed in a loop can make strace 6.8's PTRACE_LISTEN fail with EIO, and strace exits
# 1 with the command killed and no status. `ci-trigger-paths.py record` then runs the command
# again, up to ATTEMPTS runs.
#
# Not a gate: the death is a kernel race. When it happens it takes 7 to 46 ms; in 2 of 8
# actionlint jobs (#2396) it did not happen in 20 s. The gate holds the rerun logic with a fake
# strace (scripts/test-ci-stack-scope.py, record_under_fake_strace) and the real tracer with a
# SIGKILL it can cause on demand.
#
# Usage: scripts/probe-strace-ptrace-listen.sh [TRIES]   (needs strace; default 5 tries)
# Prints, per try, the exit status of record, the runs it made and the seconds taken.
set -u
tries=${1:-5}
here=$(cd "$(dirname "$0")" && pwd)
command -v strace >/dev/null || { echo "probe: strace is not installed" >&2; exit 2; }
# shellcheck disable=SC2016  # the command runs in its own shell
loop='echo run >> "$PROBE_RUNS"; end=$(( $(date +%s) + 20 )); while [ $(date +%s) -lt $end ]; do
  sleep 30 >/dev/null 2>&1 & p=$!; kill -STOP $p; kill -CONT $p; kill -STOP $p; kill -KILL $p; done'
for i in $(seq "$tries"); do
  dir=$(mktemp -d)
  start=$EPOCHREALTIME
  PROBE_RUNS="$dir/runs" CI_TRIGGER_READS="$dir" python3 -I "$here/ci-trigger-paths.py" record --job probe -- sh -c "$loop" 2>"$dir/err"
  rc=$?
  end=$EPOCHREALTIME
  printf 'try %d: exit %d, %d runs, %.1f s, PTRACE_LISTEN in stderr: %s\n' "$i" "$rc" "$(wc -w < "$dir/runs")" \
    "$(awk -v a="$start" -v b="$end" 'BEGIN{print b-a}')" "$(grep -c PTRACE_LISTEN "$dir/err")"
  rm -rf "$dir"
done
