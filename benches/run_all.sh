#!/usr/bin/env bash
# yimalloc benchmark driver (dependency-free harness, harness = false).
#
# README / exact commands:
#   cargo bench --bench alloc_churn
#   cargo bench --bench multithread
#   cargo bench --bench mixed
#   cargo bench --bench large
#   cargo bench --bench realloc
#   cargo bench --bench latency
#   cargo bench --bench rss
#   cargo bench --bench replay
#   bash benches/run_all.sh                              # fast smoke (YIMALLOC_BENCH_OPS=20000)
#   bash benches/run_all.sh --full                       # full runs (per-binary default counts)
#   bash benches/run_all.sh --features x-freelist        # one feature variant, fast
#   bash benches/run_all.sh --features x-freelist --full # feature variant, full
#   bash benches/run_all.sh --no-default-features        # classical fallback
#   bash benches/run_all.sh --full --rss-compare         # also emit system RSS baseline
#   YIMALLOC_BENCH_OPS_SCALE=0.01 bash benches/run_all.sh --full  # fractional full
#   bash benches/run_rivals.sh --full                    # mimalloc / jemalloc / glibc
#
# Every BENCH| line is machine-readable: BENCH|suite=...|alloc=...|key=value...
# Raw logs: target/bench-results/<timestamp>/<bench>.log plus all.log and summary.txt.
set -euo pipefail

cd "$(dirname "$0")/.."

BENCHES=(alloc_churn micro multithread procon mixed large realloc latency rss replay)
TAG=$(printf '%s' "${*:-default}" | tr -c '[:alnum:]_=-' '_')
OUT="target/bench-results/$(date -u +%Y%m%dT%H%M%SZ)_${TAG}"
mkdir -p "$OUT"

MODE=fast
OPS=20000
MICRO=20000
FEATURE_ARGS=()
RSS_COMPARE=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --full)
      MODE=full
      OPS=""
      MICRO=""
      shift
      ;;
    --features)
      [[ $# -ge 2 ]] || { echo "--features needs a value" >&2; exit 2; }
      FEATURE_ARGS+=(--features "$2")
      shift 2
      ;;
    --no-default-features)
      FEATURE_ARGS+=(--no-default-features)
      shift
      ;;
    --rss-compare)
      RSS_COMPARE=1
      shift
      ;;
    *)
      echo "usage: $0 [--full] [--features NAME] [--no-default-features] [--rss-compare]" >&2
      exit 2
      ;;
  esac
done

echo "# yimalloc bench run $(date -u +%FT%TZ) mode=$MODE features=${FEATURE_ARGS[*]:-default} out=$OUT" | tee "$OUT/all.log"
echo "# rustc=$(rustc --version) uname=$(uname -srm)" | tee -a "$OUT/all.log"

export YIMALLOC_BENCH_OPS="${YIMALLOC_BENCH_OPS:-$OPS}"
if [[ -z "$YIMALLOC_BENCH_OPS" ]]; then unset YIMALLOC_BENCH_OPS; fi
export YIMALLOC_MICRO_ITERS="${YIMALLOC_MICRO_ITERS:-$MICRO}"
if [[ -z "$YIMALLOC_MICRO_ITERS" ]]; then unset YIMALLOC_MICRO_ITERS; fi

for bench in "${BENCHES[@]}"; do
  echo "=== running $bench ===" | tee -a "$OUT/all.log"
  cargo bench --bench "$bench" "${FEATURE_ARGS[@]}" 2>&1 | tee "$OUT/$bench.log" | tee -a "$OUT/all.log"
done

if [[ "$RSS_COMPARE" -eq 1 ]]; then
  echo "=== running rss (system baseline) ===" | tee -a "$OUT/all.log"
  YIMALLOC_RSS_IMPL=system cargo bench --bench rss "${FEATURE_ARGS[@]}" 2>&1 \
    | tee "$OUT/rss_system.log" | tee -a "$OUT/all.log"
fi

bench_lines() {
  local f
  for f in "$OUT"/*.log; do
    [[ -f "$f" ]] || continue
    [[ "$(basename "$f")" == "all.log" ]] && continue
    grep -h '^BENCH|' "$f" || true
  done
}

# Consolidated summary: median ns/op lines plus latency/rss/scaling highlights.
{
  echo "# consolidated $(date -u +%FT%TZ) mode=$MODE"
  echo "# Legend: BENCH|suite|alloc|... parse these lines for BENCHMARKS.md"
  bench_lines | grep 'suite=alloc_churn' | grep 'stat=median' || true
  bench_lines | grep 'suite=micro' | grep 'stat=median' || true
  bench_lines | grep 'suite=large' | grep 'stat=median' || true
  bench_lines | grep 'suite=mixed' | grep 'stat=median' || true
  bench_lines | grep 'suite=multithread' || true
  bench_lines | grep 'suite=procon' || true
  bench_lines | grep 'suite=latency' | grep -E 'metric=p(50|99|999|9999)\|' || true
  bench_lines | grep 'suite=rss' || true
  bench_lines | grep 'suite=realloc' || true
  bench_lines | grep 'suite=replay' | grep 'stat=median' || true
} > "$OUT/summary.txt"

cat "$OUT/summary.txt"
echo "# full logs: $OUT"
