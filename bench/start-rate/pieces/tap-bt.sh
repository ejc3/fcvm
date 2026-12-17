#!/usr/bin/env bash
# Stands in for perf as the driver's --perf-cmd: runs tap.bt over the phase the driver would
# have run `perf stat` over, writing next to the file perf was told to write (-o FILE).
# It answers the driver's `--control fifo:CTL,ACK` channel as perf does: each line read from
# CTL (enable, disable) is acknowledged with "ack" on ACK. bpftrace runs from the start, so
# the trace is not cut to the window. The driver stops it with SIGINT, which makes bpftrace
# print its maps.
out=
ctl=
ack=
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out=$2; shift ;;
    --control) spec=${2#fifo:}; ctl=${spec%%,*}; ack=${spec#*,}; shift ;;
  esac
  shift
done
[ -n "$out" ] || { echo "tap-bt.sh: no -o FILE among the arguments" >&2; exit 2; }
sudo -n bpftrace -o "${out%.csv}.bt" "$(dirname "$0")/tap.bt" &
bt=$!
stop() { kill -INT "$bt" 2> /dev/null; wait "$bt"; exit $?; }
trap stop INT
if [ -n "$ctl" ]; then
  exec 3<> "$ctl" 4<> "$ack"
  # The first answer waits for bpftrace to have attached its probes: tap.bt's BEGIN writes
  # the marker once they are, which is after it has compiled the program and opened its
  # output file. An answer before that would put the start of the window ahead of the tracer.
  attached=
  for _ in $(seq 1 1200); do
    if grep -qs '^tap-bt: probes attached$' "${out%.csv}.bt"; then attached=1; break; fi
    kill -0 "$bt" 2> /dev/null || break
    sleep 0.1
  done
  if [ -z "$attached" ]; then
    echo "tap-bt.sh: bpftrace did not attach its probes within 120 s" >&2
    kill -INT "$bt" 2> /dev/null
    wait "$bt"
    exit 1
  fi
  while read -r _ <&3; do
    kill -0 "$bt" 2> /dev/null || { wait "$bt"; exit 1; }
    echo ack >&4
  done
fi
wait "$bt"
