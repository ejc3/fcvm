#!/usr/bin/env bash
# Write perf-top.txt (top self-time frames, idle excluded) and perf-comm.txt into each cell
# under ROOT that has a perf.data. A cell is skipped only when both exist; both are published
# together, so a failed second report leaves neither and the cell is redone.
# Usage: perftop.sh ROOT [LIMIT]
set -uo pipefail
root=$1
limit=${2:-25}
status=0
for data in "$root"/*/perf.data; do
  [ -e "$data" ] || continue
  cell=$(dirname "$data")
  [ -s "$cell/perf-top.txt" ] && [ -s "$cell/perf-comm.txt" ] && continue
  top=$(mktemp "$cell/.perf-top.XXXXXX") || { status=1; continue; }
  comm=$(mktemp "$cell/.perf-comm.XXXXXX") || { rm -f "$top"; status=1; continue; }
  # Self time by command and symbol; the idle loop (swapper's default_idle_call, cpu_do_idle)
  # is not work. The limit is a sed that reads all its input, so an upstream grep never meets
  # a closed pipe under pipefail. Each report is captured whole before it is filtered, so a perf that failed
  # is seen as a failure and not as an empty list.
  if report=$(sudo perf report -i "$data" --no-children --sort comm,sym --stdio -g none --percent-limit 0.3 2>/dev/null) \
    && [ -n "$report" ] \
    && grep -v '^#' <<< "$report" | grep -v '^$' | grep -vE 'swapper|cpu_do_idle|default_idle_call|arch_cpu_idle|do_idle' \
      | sed -n "1,${limit}p" | awk '{$1=$1; print}' > "$top" \
    && report=$(sudo perf report -i "$data" --no-children --sort comm --stdio -g none 2>/dev/null) \
    && [ -n "$report" ] \
    && grep -v '^#' <<< "$report" | grep -v '^$' | sed -n '1,20p' > "$comm" \
    && [ -s "$top" ] && [ -s "$comm" ]; then
    if ! { mv -f "$top" "$cell/perf-top.txt" && mv -f "$comm" "$cell/perf-comm.txt"; }; then
      echo "perftop.sh: publishing $cell failed; removing what was published" >&2
      rm -f "$top" "$comm" "$cell/perf-top.txt" "$cell/perf-comm.txt"
      status=1
    fi
  else
    echo "perftop.sh: perf report failed for $cell; nothing published" >&2
    rm -f "$top" "$comm"
    status=1
  fi
done
exit $status
