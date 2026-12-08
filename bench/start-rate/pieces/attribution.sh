#!/usr/bin/env bash
# Kernel attribution pass for pieces: one cell per piece with kernel.bt running over it
# (rtnl_mutex hold and wait, RCU syncs, netns cleanup, KVM VM create and destroy, CoW and
# userfaultfd faults, KVM exits by class, execs).
# The tracer is kernel.bt, or kernel-kprobe.bt on a kernel without BTF (tracer.sh).
# Timings from these cells are not measurements: the tracers cost CPU.
# Usage: attribution.sh OUT_ROOT PIECE[,PIECE...]   (env: C, N, ALIVE, plus matrix.sh's)
set -uo pipefail
out_root=$1
pieces=$2
C=${C:-128}; N=${N:-1000}; ALIVE=${ALIVE:-1000}
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../../.."
source "$here/matrix.sh"  # quiet()
mkdir -p "$out_root"
tracer_bt=$("$here/tracer.sh") || exit 1
failed=0
for piece in ${pieces//,/ }; do
  cell="$out_root/$piece-c$C-n$N-a$ALIVE"
  # A cell is done when the tracer ran and exited cleanly over it, not when summary.json
  # exists: a bpftrace that failed to attach leaves a summary and no trace.
  [ "$(cat "$cell.done" 2> /dev/null)" = "$(basename "$tracer_bt")" ] && continue
  rm -rf "$cell" "$cell.bt" "$cell.done"
  sudo bpftrace "$tracer_bt" > "$cell.bt" 2>&1 &
  bt=$!
  sleep 5
  if ! kill -0 "$bt" 2> /dev/null; then
    wait "$bt"
    echo "FAIL: $piece: bpftrace exited before the cell started (status $?); see $cell.bt"
    failed=1
    continue
  fi
  echo "=== $(date -u +%H:%M:%S) attribution $piece C=$C N=$N ALIVE=$ALIVE"
  make --no-print-directory bench-start-pieces PIECE="$piece" OUT="$cell" COUNT="$N" \
    START_PIECES="${START_PIECES:-$PWD/target/release/start-pieces}" \
    CONCURRENCY="$C" ALIVE="$ALIVE" SNAPSHOT_DIR="${SNAPSHOT_DIR:-}" FIRECRACKER="${FIRECRACKER:-}" \
    UFFD_SOCKET="${UFFD_SOCKET:-}" ARGS="--steady-secs 5" > "$cell.log" 2>&1
  echo "exit=$?"
  # The kernel destroys the cell's namespaces after its last process has exited, under
  # rtnl_mutex: the tracer stays until that has finished, or it misses most of the teardown.
  quiet "the end of $piece's namespace cleanup" || echo "WARN: $piece: namespace cleanup still running, its hold is cut short"
  sudo kill -INT "$bt"
  wait "$bt"
  tracer=$?
  sudo chown "$(id -u):$(id -g)" "$cell.bt" 2>/dev/null
  if [ "$tracer" -eq 0 ] && [ -s "$cell.bt" ] && [ -f "$cell/summary.json" ]; then
    basename "$tracer_bt" > "$cell.done"
  else
    echo "FAIL: $piece: tracer status $tracer, summary.json $([ -f "$cell/summary.json" ] && echo present || echo missing); not marked done"
    failed=1
  fi
done
[ "${failed:-0}" -eq 0 ] || exit 1
echo ATTRIBUTION-DONE
