#!/usr/bin/env bash
# Post-fix full benchmark matrix driver (PREPARED, run only after core stabilises).
#
# Variants: classical, x-freelist, x-transfer, x-slab, x-arena, x-bitmap,
#           classical+stats (observability cost row).
# Suites:   alloc_churn, multithread, procon, latency, rss, mixed, large, realloc, micro, replay.
# Full mode: YIMALLOC_BENCH_OPS=200000, YIMALLOC_MICRO_ITERS=5000000.
# Quick:     --quick => YIMALLOC_BENCH_OPS=20000 (micro uses the same reduced count).
#
# Usage:
#   bash benches/run_matrix.sh              # full, all variants
#   bash benches/run_matrix.sh --quick      # smoke
#   CARGO_TARGET_DIR=/custom bash benches/run_matrix.sh   # override target dir
#
# Every run is teed to target/bench-results/postfix/<variant>/<suite>.log, and
# all `BENCH|` lines are appended to target/bench-results/postfix/all.bench.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
OUT="target/bench-results/postfix"
mkdir -p "$OUT"

QUICK=0
if [[ "${1:-}" == "--quick" ]]; then
  QUICK=1
elif [[ $# -gt 0 ]]; then
  echo "usage: $0 [--quick]" >&2
  exit 2
fi

if [[ $QUICK -eq 1 ]]; then
  OPS=20000
  MICRO=20000
else
  OPS=200000
  MICRO=5000000
fi

VARIANTS=(
  "classical|--no-default-features"
  "x-freelist|--no-default-features --features x-freelist"
  "x-transfer|--no-default-features --features x-transfer"
  "x-slab|--no-default-features --features x-slab"
  "x-arena|--no-default-features --features x-arena"
  "x-bitmap|--no-default-features --features x-bitmap"
  "classical+stats|--no-default-features --features stats"
)
SUITES=(alloc_churn multithread procon latency rss mixed large realloc micro replay)

export YIMALLOC_BENCH_OPS="$OPS"
export YIMALLOC_MICRO_ITERS="$MICRO"
: > "$OUT/all.bench"

for entry in "${VARIANTS[@]}"; do
  variant="${entry%%|*}"
  flags="${entry#*|}"
  mkdir -p "$OUT/$variant"
  echo "=== variant=$variant flags=$flags ops=$OPS micro=$MICRO ==="
  for suite in "${SUITES[@]}"; do
    log="$OUT/$variant/$suite.log"
    # shellcheck disable=SC2086
    if cargo bench --bench "$suite" $flags > "$log" 2>&1; then
      status=OK
    else
      status=FAIL
    fi
    grep '^BENCH|' "$log" >> "$OUT/all.bench" || true
    echo "$status $variant/$suite (log: $log)"
  done
done

echo "# matrix complete; BENCH| lines: $(wc -l < "$OUT/all.bench") -> $OUT/all.bench"
