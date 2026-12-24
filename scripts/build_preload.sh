#!/usr/bin/env bash
# Build the yimalloc LD_PRELOAD cdylib and optionally verify it interposes libc malloc.
#
# Usage:
#   bash scripts/build_preload.sh            # offline release build -> <target-dir>/release/libyimalloc_preload.so
#   bash scripts/build_preload.sh --online   # allow network index access
#   bash scripts/build_preload.sh --no-smoke # skip LD_PRELOAD smoke check
#
# Env:
#   CARGO_TARGET_DIR  build root (default: preload/target)
#   IE_TLS=1          OPT-IN nightly-only initial-exec TLS build; see preload/README.md
#
# Note: never runs timed workloads and never takes the bench lock; purely a build helper.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PRELOAD_DIR="${REPO_ROOT}/preload"
TARGET_DIR="${CARGO_TARGET_DIR:-${PRELOAD_DIR}/target}"
OFFLINE_FLAG="--offline"
DO_SMOKE=1
IE_TLS="${IE_TLS:-0}"
EXPECTED_T_SYMBOLS=29

for arg in "$@"; do
  case "$arg" in
    --online) OFFLINE_FLAG="" ;;
    --offline) OFFLINE_FLAG="--offline" ;;
    --no-smoke) DO_SMOKE=0 ;;
    -h|--help)
      sed -n '2,13p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown arg: $arg" >&2
      exit 2
      ;;
  esac
done

SO_PATH="${TARGET_DIR}/release/libyimalloc_preload.so"

if [[ "${IE_TLS}" == "1" ]]; then
  # OPT-IN, nightly-only: turns the default global-dynamic TLS (a __tls_get_addr
  # call on every malloc/free) into initial-exec TLS. Measured: __tls_get_addr
  # call sites 58 -> 12, zero on the malloc/free hot paths (reports/e5-cabi.md).
  # `-C tls-model` does not exist; `-Z tls-model=initial-exec` is nightly-only
  # (RUSTC_BOOTSTRAP=1 on a nightly toolchain). NOT a general-purpose LD_PRELOAD:
  # a late `dlopen` of more than one IE libyimalloc_preload.so copy fails with
  # "cannot allocate memory in static TLS block". Process-start LD_PRELOAD and
  # static `.a` links only.
  echo "WARNING: IE_TLS=1 -> RUSTFLAGS='-Z tls-model=initial-exec'; nightly toolchain required, opt-in only, unsafe with late dlopen of multiple IE .so copies" >&2
  export RUSTC_BOOTSTRAP=1
  export RUSTFLAGS="-Z tls-model=initial-exec ${RUSTFLAGS:-}"
fi

echo "==> Building yimalloc-preload in ${PRELOAD_DIR} (target dir: ${TARGET_DIR})"
if [[ -n "${OFFLINE_FLAG}" ]]; then
  cargo build --release ${OFFLINE_FLAG} --manifest-path "${PRELOAD_DIR}/Cargo.toml"
else
  cargo build --release --manifest-path "${PRELOAD_DIR}/Cargo.toml"
fi

if [[ ! -f "${SO_PATH}" ]]; then
  echo "ERROR: expected cdylib not found at ${SO_PATH}" >&2
  exit 1
fi

echo "==> Built: ${SO_PATH}"
ls -lh "${SO_PATH}"

echo "==> Export surface check"
t_count="$(nm -D --defined-only "${SO_PATH}" 2>/dev/null | grep -c ' T ' || true)"
t_count="${t_count:-0}"
echo "exported T symbols: ${t_count} (expected ${EXPECTED_T_SYMBOLS})"
if [[ "${t_count}" -ne "${EXPECTED_T_SYMBOLS}" ]]; then
  echo "WARNING: exported T symbol count ${t_count} != ${EXPECTED_T_SYMBOLS} (CI asserts ${EXPECTED_T_SYMBOLS})" >&2
fi

echo "==> TLS check (__tls_get_addr call sites)"
if command -v objdump >/dev/null 2>&1; then
  tls_sites="$(objdump -d "${SO_PATH}" 2>/dev/null | grep -c '__tls_get_addr' || true)"
  echo "__tls_get_addr call sites: ${tls_sites:-0} (objdump -d)"
else
  tls_sites="$(nm -D "${SO_PATH}" 2>/dev/null | grep -c '__tls_get_addr' || true)"
  echo "__tls_get_addr dynamic refs: ${tls_sites:-0} (nm -D; objdump unavailable)"
fi
if [[ "${IE_TLS}" == "1" ]]; then
  echo "  IE_TLS=1: expect ~12 sites (libstd panicking/cleanup TLS only, 0 in malloc/free)"
else
  echo "  default global-dynamic TLS: expect several dozen sites (50 measured on v0.2.3); set IE_TLS=1 for the nightly initial-exec build"
fi

if [[ "${DO_SMOKE}" -eq 1 ]]; then
  echo "==> LD_PRELOAD smoke check (non-timed)"
  LD_PRELOAD="${SO_PATH}" python3 - <<'PY'
import ctypes
libc = ctypes.CDLL(None)
libc.malloc.restype = ctypes.c_void_p
libc.malloc.argtypes = [ctypes.c_size_t]
libc.free.argtypes = [ctypes.c_void_p]
ptrs = [libc.malloc(64 + i * 128) for i in range(200)]
assert all(ptrs), "malloc returned NULL under LD_PRELOAD"
for p in ptrs:
    libc.free(p)
print("LD_PRELOAD smoke OK")
PY
fi
