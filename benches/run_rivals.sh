#!/usr/bin/env bash
# Compare yimalloc with glibc, mimalloc, and jemalloc on the same binaries.
#
# The in-tree benches already time two routes in one process:
#   alloc=classical  yimalloc native API
#   alloc=system     std::alloc::System, which is malloc on Linux
# LD_PRELOAD replaces that malloc path, so mimalloc / jemalloc / yimalloc-preload
# are measured on the exact same loops as glibc.
#
# Usage:
#   bash benches/run_rivals.sh                 # smoke counts
#   bash benches/run_rivals.sh --full          # default full counts
#   MIMALLOC_SO=... JEMALLOC_SO=... bash benches/run_rivals.sh --full
#
# Required rival libraries (override with env):
#   MIMALLOC_SO   default: first existing libmimalloc.so under /tmp or /usr
#   JEMALLOC_SO   default: first existing libjemalloc.so under /tmp or /usr
set -euo pipefail

cd "$(dirname "$0")/.."

MODE=fast
OPS=20000
MICRO=20000
while [[ $# -gt 0 ]]; do
  case "$1" in
    --full)
      MODE=full
      OPS=""
      MICRO=""
      shift
      ;;
    *)
      echo "usage: $0 [--full]" >&2
      exit 2
      ;;
  esac
done

find_lib() {
  local override="$1"
  shift
  if [[ -n "$override" && -f "$override" ]]; then
    printf '%s\n' "$override"
    return 0
  fi
  local candidate
  for candidate in "$@"; do
    if [[ -f "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  return 1
}

MIMALLOC_SO="$(find_lib "${MIMALLOC_SO:-}" \
  /tmp/yimalloc-rivals/mimalloc-build/libmimalloc.so \
  /usr/lib/x86_64-linux-gnu/libmimalloc.so.3 \
  /usr/lib/x86_64-linux-gnu/libmimalloc.so \
  /usr/local/lib/libmimalloc.so)" || {
  echo "mimalloc shared library not found; set MIMALLOC_SO" >&2
  exit 1
}
JEMALLOC_SO="$(find_lib "${JEMALLOC_SO:-}" \
  /tmp/yimalloc-rivals/jemalloc-install/lib/libjemalloc.so \
  /usr/lib/x86_64-linux-gnu/libjemalloc.so.2 \
  /usr/lib/x86_64-linux-gnu/libjemalloc.so \
  /usr/local/lib/libjemalloc.so)" || {
  echo "jemalloc shared library not found; set JEMALLOC_SO" >&2
  exit 1
}

YI_PRELOAD="${YIMALLOC_PRELOAD_SO:-$PWD/preload/target/release/libyimalloc_preload.so}"
if [[ ! -f "$YI_PRELOAD" ]]; then
  bash scripts/build_preload.sh --online --no-smoke
fi
if [[ ! -f "$YI_PRELOAD" ]]; then
  echo "yimalloc preload library missing: $YI_PRELOAD" >&2
  exit 1
fi

TAG=$(printf '%s' "${MODE}" | tr -c '[:alnum:]_=-' '_')
OUT="target/bench-results/$(date -u +%Y%m%dT%H%M%SZ)_rivals_${TAG}"
mkdir -p "$OUT"

{
  echo "date_utc=$(date -u +%FT%TZ)"
  echo "mode=$MODE"
  echo "mimalloc=$MIMALLOC_SO"
  echo "jemalloc=$JEMALLOC_SO"
  echo "yimalloc_preload=$YI_PRELOAD"
  echo "rustc=$(rustc --version)"
  echo "uname=$(uname -srm)"
  ldd --version | grep -m 1 .
  if command -v strings >/dev/null; then
    strings "$MIMALLOC_SO" | grep -E -m 3 'mimalloc v?[0-9]' || true
  fi
} | tee "$OUT/env.txt"

echo "=== compiling bench binaries ===" | tee -a "$OUT/all.log"
cargo bench --no-run --offline 2>&1 | tee -a "$OUT/all.log"

find_bin() {
  local name="$1"
  local match
  match="$(ls -1 "target/release/deps/${name}-"* 2>/dev/null | grep -v '\.d$' | grep -m 1 . || true)"
  if [[ -z "$match" || ! -x "$match" ]]; then
    echo "missing bench binary for $name" >&2
    exit 1
  fi
  printf '%s\n' "$match"
}

BENCHES=(alloc_churn micro multithread procon mixed large realloc latency rss replay)
declare -A BINS=()
for bench in "${BENCHES[@]}"; do
  BINS[$bench]="$(find_bin "$bench")"
done

export YIMALLOC_BENCH_OPS="${YIMALLOC_BENCH_OPS:-$OPS}"
if [[ -z "$YIMALLOC_BENCH_OPS" ]]; then unset YIMALLOC_BENCH_OPS; fi
export YIMALLOC_MICRO_ITERS="${YIMALLOC_MICRO_ITERS:-$MICRO}"
if [[ -z "$YIMALLOC_MICRO_ITERS" ]]; then unset YIMALLOC_MICRO_ITERS; fi

PIN=()
if command -v taskset >/dev/null && [[ "$(nproc)" -ge 1 ]]; then
  PIN=(taskset -c "0-$(( $(nproc) - 1 ))")
fi

run_one() {
  local variant="$1"
  local bench="$2"
  local log="$OUT/${variant}_${bench}.log"
  local -a cmd=("${PIN[@]}" "${BINS[$bench]}")
  echo "=== $variant $bench ===" | tee -a "$OUT/all.log"
  case "$variant" in
    glibc)
      "${cmd[@]}" >"$log" 2>&1
      ;;
    mimalloc)
      LD_PRELOAD="$MIMALLOC_SO" "${cmd[@]}" >"$log" 2>&1
      ;;
    jemalloc)
      LD_PRELOAD="$JEMALLOC_SO" "${cmd[@]}" >"$log" 2>&1
      ;;
    yimalloc-preload)
      LD_PRELOAD="$YI_PRELOAD" "${cmd[@]}" >"$log" 2>&1
      ;;
    *)
      echo "unknown variant $variant" >&2
      exit 1
      ;;
  esac
  cat "$log" >>"$OUT/all.log"
}

# Rotate variant order per suite so one allocator is not always first.
VARIANTS=(glibc mimalloc jemalloc yimalloc-preload)
idx=0
for bench in "${BENCHES[@]}"; do
  for offset in 0 1 2 3; do
    variant="${VARIANTS[$(( (idx + offset) % 4 ))]}"
    run_one "$variant" "$bench"
  done
  idx=$((idx + 1))
done

echo "=== rss system baselines ===" | tee -a "$OUT/all.log"
YIMALLOC_RSS_IMPL=system "${PIN[@]}" "${BINS[rss]}" >"$OUT/glibc_rss_system.log" 2>&1
LD_PRELOAD="$MIMALLOC_SO" YIMALLOC_RSS_IMPL=system "${PIN[@]}" "${BINS[rss]}" >"$OUT/mimalloc_rss_system.log" 2>&1
LD_PRELOAD="$JEMALLOC_SO" YIMALLOC_RSS_IMPL=system "${PIN[@]}" "${BINS[rss]}" >"$OUT/jemalloc_rss_system.log" 2>&1
LD_PRELOAD="$YI_PRELOAD" YIMALLOC_RSS_IMPL=system "${PIN[@]}" "${BINS[rss]}" >"$OUT/yimalloc-preload_rss_system.log" 2>&1

echo "=== rust app suite ===" | tee -a "$OUT/all.log"
cargo build --manifest-path tools/bench-apps/Cargo.toml --release --offline --features alloc-yimalloc \
  --target-dir tools/bench-apps/target/yimalloc 2>&1 | tee -a "$OUT/all.log"
cargo build --manifest-path tools/bench-apps/Cargo.toml --release --offline \
  --target-dir tools/bench-apps/target/system 2>&1 | tee -a "$OUT/all.log"
YI_APP="tools/bench-apps/target/yimalloc/release/bench_apps"
SYS_APP="tools/bench-apps/target/system/release/bench_apps"
"${PIN[@]}" "$YI_APP" >"$OUT/app_yimalloc.log" 2>&1
"${PIN[@]}" "$SYS_APP" >"$OUT/app_glibc.log" 2>&1
LD_PRELOAD="$MIMALLOC_SO" "${PIN[@]}" "$SYS_APP" >"$OUT/app_mimalloc.log" 2>&1
LD_PRELOAD="$JEMALLOC_SO" "${PIN[@]}" "$SYS_APP" >"$OUT/app_jemalloc.log" 2>&1
LD_PRELOAD="$YI_PRELOAD" "${PIN[@]}" "$SYS_APP" >"$OUT/app_yimalloc-preload.log" 2>&1

python3 tools/summarize_rivals.py "$OUT" | tee "$OUT/report.md"
echo "# full logs: $OUT"
