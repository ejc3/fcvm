#!/usr/bin/env bash
# post.sh: the campaign the box kept (cb/test-logs/<id>) into the tree, the way 837f6543e put renders-20261128 there.
# Stage A (default): copy runs, carry transforms.json over, records.py move into the records checkout.
# Stage B (after the records commit is pushed): records.py manifest, the summary, the reference file, old campaign out.
set -euo pipefail
H=$(dirname "$(readlink -f "$0")"); T=${POST_TREE:-/home/ubuntu/src/fcvm-rr2}; BC=$T/bench/chromium; REC=${POST_RECORDS:-/home/ubuntu/src/fcvm-bench-records}
ID=$(cat "$H/cb/campaign-id"); K=$H/cb/test-logs/$ID; OUT=$BC/results/$ID; OLD=renders-20261128
RUNS="search-a held-a search-b search-c alone-fcvm alone-kitesurf one-fcvm one-kitesurf held-b bm-default-1 bm-default-38 bm-opt-1 bm-opt-38 bm-opt2-1 bm-opt2-38 bm-default2-1 bm-default2-38"
case "${1:-A}" in
A)
  [ ! -e "$OUT" ] || { echo "$OUT exists"; exit 1; }
  mkdir -p "$OUT"
  for r in $RUNS; do
    [ -f "$K/$r/summary.json" ] && [ -f "$K/$r/host-record.txt" ] || { echo "run $r incomplete"; exit 1; }
    mkdir "$OUT/$r"
    for f in renders.jsonl samples.jsonl summary.json teardown.json host-record.txt; do cp "$K/$r/$f" "$OUT/$r/"; done
  done
  cp "$K/kitesurf-bundles.txt" "$K/quiet-before.txt" "$K/teardown-check.json" "$OUT/"
  cp "$BC/results/$OLD/transforms.json" "$OUT/"
  cd "$T"
  # records.py move reads the index, and .gitignore keeps the raw rows out of it: stage the curated files, then force
  # exactly the raw files it moves (records.RENDERS_RAW, the two files per run copied above). manifest unstages them.
  git add -- "bench/chromium/results/$ID"
  RAW=$(for r in $RUNS; do echo "bench/chromium/results/$ID/$r/renders.jsonl"; echo "bench/chromium/results/$ID/$r/samples.jsonl"; done)
  git add -f -- $RAW
  MOVED=$(python3 bench/chromium/records.py move --campaign "$ID" --records "$REC" $(for r in $RUNS; do echo "bench/chromium/results/$ID/$r"; done))
  [ -n "$MOVED" ] || { echo "records.py move moved nothing"; exit 1; }
  [ "$(sort <<<"$MOVED")" = "$(sort <<<"$RAW")" ] || { echo "records.py move moved $(wc -l <<<"$MOVED") files, not the $(wc -l <<<"$RAW") staged raw files"; exit 1; }
  echo "moved $(wc -l <<<"$MOVED") raw files into $REC"
  ;;
B)
  [ -e "$BC/results/records-$ID.json" ] || (cd "$T" && python3 bench/chromium/records.py manifest --campaign "$ID" --records "$REC" $(for r in $RUNS; do echo "bench/chromium/results/$ID/$r"; done))
  FCVM_BENCH_RECORDS=$REC python3 "$BC/renders_campaign.py" "$OUT" --name "$ID" \
    --regime held=held-a,skip=60 --regime held-2=held-b,skip=60 \
    --regime search=search-a,skip=30,last=300 --regime search-2=search-b,skip=30,last=300 --regime search-3=search-c,skip=30,last=300 \
    --regime alone-fcvm=alone-fcvm,skip=60 --regime alone-kitesurf=alone-kitesurf,skip=60 \
    --regime one-fcvm=one-fcvm,skip=30 --regime one-kitesurf=one-kitesurf,skip=30 \
    --regime bundle-default-1=bm-default-1,skip=30 --regime bundle-default-38=bm-default-38,skip=30 \
    --regime bundle-opt-1=bm-opt-1,skip=30 --regime bundle-opt-38=bm-opt-38,skip=30 \
    --regime bundle-opt-1-b=bm-opt2-1,skip=30 --regime bundle-opt-38-b=bm-opt2-38,skip=30 \
    --regime bundle-default-1-b=bm-default2-1,skip=30 --regime bundle-default-38-b=bm-default2-38,skip=30 \
    --out "$BC/results/$ID-summary.json"
  git -C "$T" rm -r -q "bench/chromium/results/$OLD" "bench/chromium/results/$OLD-summary.json" "bench/chromium/results/records-$OLD.json"
  python3 "$BC/renders_reference.py"
  ;;
esac
