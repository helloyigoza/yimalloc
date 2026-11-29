#!/bin/bash
# RSS campaign runner — OUTSIDE the repo build dirs; logs go to the report dir.
set -u
REPS=${REPS:-5}
OUT=/root/yimalloc/reports/2026-11-29/rss
mkdir -p "$OUT"

# config:binary-dir:label
CONFIGS=(
  "010:/tmp/yimalloc-rss/t-010/release/yv-rss"
  "fec:/tmp/yimalloc-rss/t-fec/release/yv-rss"
  "sys:/tmp/yimalloc-rss/t-sys/release/yv-rss"
  "wip:/tmp/yimalloc-rss/t-wip/release/yv-rss"
)

for entry in "${CONFIGS[@]}"; do
  name=${entry%%:*}
  bin=${entry##*:}
  if [ ! -x "$bin" ]; then
    echo "SKIP $name: missing $bin" >&2
    continue
  fi
  for rep in $(seq 1 "$REPS"); do
    log="$OUT/${name}.r${rep}.log"
    echo ">>> $name rep $rep -> $log"
    # fresh process per rep; pin to all available CPUs (0-7 physically present)
    taskset -c 0-11 "$bin" "$name" >"$log" 2>&1
    rc=$?
    echo "rc=$rc" >>"$log"
    tail -3 "$log" | sed 's/^/    /'
  done
done
echo "DONE"
