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
#   bash benches/run_all.sh                              # fast smoke (YIMALLOC_BENCH_OPS=20000)
#   bash benches/run_all.sh --full                       # full runs (per-binary default counts)
#   bash benches/run_all.sh --features x-freelist        # one feature variant, fast
#   bash benches/run_all.sh --features x-freelist --full # feature variant, full
#   bash benches/run_all.sh --no-default-features        # classical fallback
#   YIMALLOC_BENCH_OPS_SCALE=0.01 bash benches/run_all.sh --full  # fractional full
#
# Every BENCH| line is machine-readable: BENCH|suite=...|alloc=...|key=value...
# Raw logs: target/bench-results/<timestamp>/<bench>.log plus all.log and summary.txt.
set -euo pipefail

cd "$(dirname "$0")/.."

BENCHES=(alloc_churn micro multithread procon mixed large realloc latency rss)
TAG=$(printf '%s' "${*:-default}" | tr -c '[:alnum:]_=-' '_')
OUT="target/bench-results/$(date -u +%Y%m%dT%H%M%SZ)_${TAG}"
mkdir -p "$OUT"

MODE=fast
OPS=20000
MICRO=20000
FEATURE_ARGS=()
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
    *)
      echo "usage: $0 [--full] [--features NAME] [--no-default-features]" >&2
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

# Consolidated summary: median ns/op lines plus latency/rss/scaling highlights.
{
  echo "# consolidated $(date -u +%FT%TZ) mode=$MODE"
  echo "# Legend: BENCH|suite|alloc|... parse these lines for BENCHMARKS.md"
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=alloc_churn' | grep 'stat=median' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=micro' | grep 'stat=median' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=large' | grep 'stat=median' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=mixed' | grep 'ns_per_op' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=multithread' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=procon' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=latency' | grep -E 'metric=p(50|99|999|9999)\|' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=rss' || true
  grep -h '^BENCH|' $(find "$OUT" -maxdepth 1 -name '*.log' ! -name all.log) | grep 'suite=realloc' || true
} > "$OUT/summary.txt"

cat "$OUT/summary.txt"
echo "# full logs: $OUT"
