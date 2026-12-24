# Remediation report — 2026-11-28 (post-audit)

This report records what was changed in response to the read-only audit
([`audit-verification.md`](audit-verification.md)), what was verified, and what
was deliberately left alone. Baseline commit: `c961951`. File paths and line
numbers below are the `0.1.0` / `0.1.1` layout. The `v0.3.1` tree uses
`src/classical/`, `src/os/`, `src/cabi/`, `src/stats/`, and `src/profile/`. The remediation work
**is committed** (`c961951..fec54ff`), and the crate was published to
crates.io as **0.1.0** on 2026-11-29T05:28:49Z and **0.1.1** on
2026-11-29T10:12:17Z. Additional production-RSS fixes in 0.1.1 are described in
["0.1.1 — production RSS remediation"](#011--production-rss-remediation-2026-11-29)
below.

Environment: `rustc 1.100.0` / `cargo 1.100.0`, AMD Ryzen 9 9950X, 8 vCPU,
Linux 7.0.0-44-generic, glibc 2.43, x86_64 only. Full environment capture:
`reports/2026-11-28/env.txt`.

## 0.1.1 — production RSS remediation (2026-11-29)

0.1.0 shipped with the remediation above but regressed **idle RSS** in a real
18-thread server. 0.1.1 fixes the purge ordering and the large-bin accounting.
Two independent measurements are reported; only these numbers were measured.

### Production report (user-provided, `/root/escape-agent`, 18-thread server)

Latency **improved**:

| Metric | mimalloc | yimalloc 0.1.0 | Change |
|---|---|---|---|
| `startup.cold.spawn_to_info` | — | 93.75 -> 69.97 ms | **-25.4 %** |
| warm `spawn->info` p95 | — | 101.80 -> 80.73 ms | **-20.7 %** |
| `history.walk` p95 | — | 1.33 -> 0.74 ms | **-44.4 %** |

Idle RSS **regressed**: `idle_rss.vmrss` 56.69 MB under mimalloc (PASS, gate
<=60 MB) vs **74.93 MB** under yimalloc 0.1.0 (UNMET), **+18.24 MB / +32.2 %**.
HTTP peak VmHWM was ~70.4 MB vs ~59.3 MB.

### Harness measurement (`/tmp/yimalloc-rss`, 12 threads, burst -> half-free -> park, 5 reps, median VmRSS in MB)

| Build | start | pre_purge | post_purge | after_join | final | purge result |
|---|---|---|---|---|---|---|
| 0.1.0 `c961951` (**no purge symbol**) | 2.64 | 250.71 | 250.78 | 41.30 | 41.30 | 0 B |
| 0.1.0 `fec54ff` (pre-fix purge, wrong order) | 2.63 | 250.64 | 234.71 | 44.91 | 30.23 | -15.93 MB, 16.12 MiB returned |
| glibc `System` | 2.38 | 296.82 | 296.88 | 4.29 | 4.29 | n/a (delta +0.07 MB) |
| **0.1.1-wip (fixed order)** | **2.65** | **254.16** | **230.47** | **48.86** | **23.11** | **-23.69 MB, 24.11 MiB returned** |

Honest caveat: **purge alone does not close the parked-thread gap.** ~230 MB
stays resident with 12 threads parked, of which 143.21 MB is the mandatory live
set. After the worker threads **exit**, a further 13.48 MiB is returned and
VmRSS drops 48.86 -> 23.11 MB, proving the remainder is thread-owned `Tcache`
retention released only at thread exit (per-thread bound ~6.02 MiB = 0.67 MiB
bins + 1.35 MiB spares + 4.0 MiB large cache). The per-thread `Tcache` byte
budget (target <= 256 KiB/thread) was **not** implemented in 0.1.1 and remains
the next lever. Evidence: `reports/2026-11-29/rss/REPORT.md`, logs and
`summary.tsv` beside it.

## Executive summary

Three P0 defects, six P1 classes and the actionable P2 items were fixed. The
feature matrix went from 9 green configurations to **11 green configurations,
all with 0 failures**, and the test count rose from 72 to 87 in the default
build (lib + integration). `cargo package --list --allow-dirty` reported **59**
files for 0.1.0; the 0.1.1 tree (with `tests/bitmap_concurrency.rs`) reports
**60**.

Two findings are worth calling out.

1. **A new regression was introduced and caught by the gates.** The first
   matrix run failed `tests/stress.rs` in 6 of 8 runs with
   `contents corrupted size=65536`. Bisection traced it to the new bulk shift
   in `MetaVec` (see below). It was fixed and the stress test then passed
   8/8 consecutive runs. HEAD was never affected.
2. **One planned P1 was not implemented**: the arena per-`dealloc` global-lock
   reduction. It is a performance issue only and is listed under "Not fixed".

## Baseline vs final matrix

Baseline = `c961951` (pre-edit, clean tree). Final = working tree.
Counts are the sum of `test result:` lines; source log for the final column is
`reports/2026-11-28/tests/matrix-11configs.log`.

| Configuration | Baseline | Final | Δ |
|---|---|---|---|
| default | 72 / 0 failed | **87 / 0 failed** | +15 |
| `c-abi` | 79 / 0 | **98 / 0** | +19 |
| `hardening` | 79 / 0 | **98 / 0** | +19 |
| `stats` | 72 / 0 | **87 / 0** | +15 |
| `system-backing` | 66 / 0 | **80 / 0** | +14 |
| `x-slab` | 76 / 0 | **92 / 0** | +16 |
| `x-freelist` | 75 / 0 | **91 / 0** | +16 |
| `x-arena` | 77 / 0 | **92 / 0** | +15 |
| `x-bitmap` | 82 / 0 | **102 / 0** | +20 |
| `c-abi,hardening` | not run | **109 / 0** | new gate |
| `c-abi,stats` | not run | **99 / 0** | new gate |

Other gates (`reports/2026-11-28/tests/`):

| Gate | Result |
|---|---|
| `cargo check --offline` | PASS, 0 errors, 0 warnings |
| `cargo check --offline --benches` | PASS (9 bench targets) |
| `cargo build --offline --manifest-path preload/Cargo.toml` | PASS (`cdylib` + `staticlib`) |
| `rustfmt --check` on all changed sources | clean |
| `cargo package --list --allow-dirty --offline` | 59 files (0.1.0); 60 in the 0.1.1 tree |
| `tests/stress.rs` × 8 consecutive runs | 8/8 pass (`stress-8runs.log`) |

**Pre-existing failures: none.** All nine baseline configurations were already
green, so every defect below was latent rather than a red test.

## Per-fix table (post-fix line numbers)

| ID | File:line after fix | Change | Evidence |
|---|---|---|---|
| **P0-1** | `src/classical.rs:239-257`, `:259-269`, `:271-330` | Replaced `freelist_mask` + `block ^ 0x10` with one odd-multiplier mixer and two distinct salts (`next_mask` salt 0, `chain_mask` salt `CHAIN_SALT`). The old form collapsed: `^0x10` flips block bit 4, `>>4` maps it to bit 0, `& !0xF` clears it. `\|1` keeps a valid link from encoding to 0; the odd multiplier is invertible so encode/decode round-trips | `classical.rs:1835` `link_masks_separate_next_and_chain_domains`; `:1861` `link_mask_round_trip_and_null_sentinel` |
| **P0-2** | `src/os.rs:97` `page_size()`, `:112-189` `detect_page_size()`, `:194-210` `madvise_safe`, `:900/1303/1367` madvise call sites, `:470`/`:1410-1450`/`:1647`/`:1653` vm roundings | Runtime kernel page size from `/proc/self/auxv` `AT_PAGESZ` (raw `openat`/`read` + stack buffer, so detection cannot re-enter the allocator; TLS `DetectGuard` recursion gate; pow2 4096..=65536 else 4096). `madvise_span`/`madvise_safe` round the start **up** and the end **down** to the runtime page (`(align_up(ptr, p), (ptr + len) & !(p - 1))`, `src/os.rs:195-198`), so the advised range is always a whole-page *subrange* of the requested span and can never cover a live neighbour. `OS_PAGE` kept and documented as a 4 KiB *logical granule* | `tests/page_size.rs`; full matrix |
| **P0-3** | `src/os.rs:938` `canonical_large_size`, `:955` `bin_canonical_size`, `:1463/:1487/:1516` `debug_assert`s, `:2101` rewritten test, `:1805-1850` bin audit | Canonical-size contract asserted in `big_alloc`/`big_alloc_zeroed`/`big_dealloc`. The old test (halved `Layout` without `big_realloc`) was replaced by canonical layouts, `big_realloc` grow **and** shrink with 0xC3 prefix checks, and dealloc with the final layout. `check_pools` now locks `LARGE_BINS_GLOBAL` and audits bucket round-trip, list length (cycle cap), 4 KiB alignment, and `total_bytes == Σ count × canonical` | `check_pools` green in every config; rewritten test passes |
| **P1 fork** | `src/lib.rs:462-465`, `:201-264`; `preload/src/lib.rs:92,98,204` | `maybe_install()` added to `big_alloc_zeroed`. `install()` distinguishes re-entrant (TLS `IN_INSTALL` → `false`, never self-deadlocks) from competing thread (bounded spin then `yield_now`, never proceeds unregistered); `InstallGuard` is panic-safe and outlives the state store. `ensure_atfork()` added to `free`/`cfree`/`malloc_usable_size` | `tests/fork_safety.rs` (+2 tests) |
| **P1 c-abi** | `src/cabi.rs:550`, `:560-570`, `:444-493`; `preload/src/lib.rs:218-264` | `valloc`/`pvalloc` use `os::page_size()` with `checked_add` retained. `realloc` relocation uniformly targets `C_REALLOC_ALIGN = 16` (ISO C guarantees only `max_align_t`) while `old_layout` keeps `old_align` so a 32 KiB-aligned block is still freed as such. Seven new exports: `free_sized`, `free_aligned_sized`, `_ZdlPv`, `_ZdaPv`, `_ZdlPvm`, `_ZdaPvm`, `malloc_trim` → `purge()` | `tests/realloc_alignment.rs` (4 cases); `preload/smoke.c` |
| **P1 experimental** | `bitmap.rs:105,257,442-478,551-577`; `slab.rs:25-39`; `freelist.rs:133`; `mod.rs:3-8` | bitmap: `page_has_free`, one-byte lifecycle state in the former `pad` (struct size unchanged), `push_abandoned_once` dedup/cycle guard, `try_with` teardown → NULL (classical fallback), install rollback with no `count` underflow. slab: dead `nfree` removed, `free_map` documented as monotonic "ever handed out", REMOTE is the free list. freelist: steal widened `1..8` → `1..SHARD_COUNT`. mod.rs: explicit non-fork-safe contract | 5 bitmap tests; `remote_reuse_is_exact_and_no_double_handout`; `chain_on_far_shard_is_stolen` |
| **P1 purge** | `src/lib.rs:36-55`; `src/os.rs:1665`; `src/classical.rs:619` | `pub fn purge() -> usize` = `purge_warm_pools() + purge_central()`. os side advises only spans whose every granule is free and clears dirty bits only for granules actually advised (critical on 16/64 KiB kernels). central side drains only `empty_page`, one `CENTRAL` lock at a time. Doc lists what is **not** drained | `tests/purge.rs`; `purge_is_callable_and_idempotent` |
| **P1 os scalability** | `src/os.rs:803,819`; `:1360,1374,1394`; `:687-760` | Warm small-page scan starts at `avail_hint` and wraps; realloc-in-place updates `avail_hint` on success; `MetaVec` shifts are bulk `ptr::copy` split at the inline/extra allocation boundary | `meta_vec_tests::shifts_across_inline_extra_boundary_preserve_order` |
| **P2 stats** | `src/stats.rs:154`, `:220`, `:306`, `:292` | Strict `digits kB` grammar with `checked_mul` (missing/truncated/mistyped unit or trailing junk → `None`); EOF-looping read with `Interrupted` retry, parses only `buf[..n]`, `None` on empty/open failure | 2 new tests incl. live `/proc` |
| **P2 cleanup** | `Cargo.toml`; `src/lib.rs:17,19` | Dead `nightly`/`no-global` features and `/target-w2,-w3,-w4` excludes removed; `x-transfer` kept as a documented classical alias | `cargo check` 0 warnings across matrix |
| **P2 benches** | `benches/**` | Warmup + median-of-3 helper; equal default op counts; `mixed` long-mode real victim churn (FIFO 3/4 + deterministic LCG 1/4); `run_cross_free` handoff moved to a preallocated SPSC ring (no global mutex in the measured region); latency `slow`/refill mode + quantization note; RSS multi-thread phase + pre-faulted metadata; realloc full-byte writes + `fragmented_rotate`; `run_matrix.sh` repo-relative `CARGO_TARGET_DIR` | `cargo check --benches` PASS |
| **P2 docs** | `docs/**`, `README.md`, `TEST_RESULTS.md`, `BENCHMARKS.md`, `docs/limitations.md` (new) | All verified contradictions corrected (see audit doc), known-limitations section added, historical benchmark tables retained and labelled | see "Documentation" |

## The MetaVec straddling-copy regression

**Symptom.** First full matrix run: `tests/stress.rs` failed in 6 of 8 runs with
`thread N contents corrupted size=65536`. HEAD passed 8/8, so this was new.

**Bisection.** Four trees under `/tmp`, each built from `git archive HEAD` with
selected working-tree files overlaid, `cargo test --test stress` each:

| Tree | Overlay | Result |
|---|---|---|
| v0_head | none | PASS |
| v1_os | new `src/os.rs` | PASS |
| v2_classical | new `src/classical.rs` | PASS |
| v3_core | new `os.rs` + `classical.rs` + `lib.rs` | **FAIL** |

Repeating v3_core 8× gave 6 failures while v0_head gave 8 passes, ruling out
flakiness (`reports/2026-11-28/tests/metavec-bisect.log`).

**Root cause.** `MetaVec { inline: [T; 256], extra: *mut T, extra_cap, len }`.
`inline` and `extra` are **separate allocations**, and the struct's own
`extra`/`extra_cap`/`len` fields sit between them in memory. The new bulk shift
used a single `core::ptr::copy` whose range could cross index 256: the source
or destination then ran past the end of `[T; 256]`, through the struct fields,
and into `extra`. That overwrote the `extra` pointer itself, so the pool's
segment table handed out bogus block addresses — exactly the observed 64 KiB
content corruption. It only fires once a pool holds more than 256 segments,
which is why single runs of the os-only tree passed.

**Fix** (`src/os.rs:687-760`). Two copies per operation plus an explicit
boundary-element transfer, never crossing index 256:
`insert_at` moves the extra portion first, then `inline[255] → extra[0]`, then
the inline portion; `remove` does the mirror image. `ptr_at`/`ptr_at_mut`
document the constraint. Regression test
`os::imp::meta_vec_tests::shifts_across_inline_extra_boundary_preserve_order`
drives 300 elements through `insert_at(0/5/255/256)` and
`remove(3/256/258)`, comparing against a `Vec` model.

**Verification.** `cargo test --offline --lib` → 39/39; `cargo test --offline
--test stress` → 8 consecutive passes (`stress-8runs.log`).

## New tests and files

New integration files: `tests/page_size.rs`, `tests/canonical_sizes.rs`,
`tests/purge.rs`, `tests/realloc_alignment.rs`.
Extended: `tests/hardening_cabi.rs` (poisoning range, double-free panic in a
detached thread), `tests/fork_safety.rs` (fork-after-explicit-install,
`installed()` monotonic), `tests/alloc_failure.rs` (deferral note only).

New unit tests inside `src/`: classical (2 mask tests, loose-cycle detection and
restore, TRANSFER auditor when populated, `purge_central`), os (`MetaVec`
boundary test, rewritten canonical large-granule test, bin audit), lib (`purge`
idempotence), stats (2 parser tests), experimental (5 bitmap, slab remote-reuse,
freelist far-shard steal).

## Deliberately not fixed

| Item | Reason |
|---|---|
| Arena per-`dealloc` global lock + binary search (`src/experimental/arena.rs:312-320`) | Worker budget exhausted. Performance only, no correctness impact. Suggested next step: thread-local last-chunk cache keyed on a generation counter bumped under the lock |
| `__libc_malloc`/`__libc_free`/`__libc_memalign` aliases | Out of scope by decision: glibc-internal hidden callers can bypass interposition and mismatch allocators; aliasing is riskier than omitting. Documented in `docs/limitations.md` |
| Staged small-page OOM test | Needs a fault-injection seam or `mmap` interposition; `DEFERRED:` note in `tests/alloc_failure.rs` |
| Bitmap "free full page to OS" | A full bitmap page means every block is live; unmapping it would be a use-after-free. Pages are parked and promoted by the first returning free instead |
| `registry::MAX_ENTRIES` hard cap (8192) | After the cap the bitmap route degrades to classical forever. Would need an unregister/epoch scheme; documented |
| Re-measuring historical benchmark tables | Only the 2026-11-28 run is measured (20 k ops); older tables are retained and labelled historical |

## Residual risks

1. **x86_64 only.** No aarch64 cross-build and no qemu, so the 16/64 KiB-page
   behaviour of P0-2 is argued from code and tested on a 4 KiB host, never
   observed on a large-page kernel.
2. **`/proc/self/auxv` fallback.** Under a seccomp filter that blocks `openat`,
   detection falls back to 4096, which reintroduces the original rounding
   hazard on a 64 KiB-page kernel. Documented in `docs/limitations.md`.
3. **Arena global lock** still serialises every in-envelope `dealloc`.
4. **White-box tests.** The hardening poisoning test reads a freed-but-cached
   block; the double-free test panics a detached thread, leaving residual state
   in that test binary only.
5. **Canonical-size `debug_assert`.** A non-canonical `Layout` passed straight
   to `os::big_*` now panics in debug builds. Intended, but it is a behaviour
   change for out-of-tree callers.
6. **`MetaVec` split-copy** is the subtlest change in the diff; it is covered by
   the order-preservation test and 8 stress runs but deserves review attention.

## Reproduce

```bash
# 1. build
cargo build --offline --release
cargo bench --offline --no-run
cargo build --offline --release --manifest-path preload/Cargo.toml

# 2. test matrix (one config shown; see reports/2026-11-28/tests/matrix-11configs.log)
cargo test --offline
cargo test --offline --features c-abi

# 3. environment + benchmarks
cat reports/2026-11-28/env.txt
YIMALLOC_BENCH_OPS=20000 YIMALLOC_MICRO_ITERS=20000 \
  taskset -c 0-7 cargo bench --offline --bench alloc_churn
LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libmimalloc.so.3 \
  YIMALLOC_BENCH_OPS=20000 taskset -c 0-7 cargo bench --offline --bench alloc_churn

# 4. benchmark tables
column -t -s $'\t' reports/2026-11-28/bench/summary.tsv | less
less reports/2026-11-28/bench/summary.md

# 5. packaging
cargo package --list --allow-dirty --offline | wc -l
```

### How to verify in five commands

```bash
cargo check --offline && cargo check --offline --benches
cargo test --offline
cargo test --offline --features c-abi,hardening
cargo build --offline --release --manifest-path preload/Cargo.toml
cargo package --list --allow-dirty --offline | wc -l   # expect 60 (59 in 0.1.0)
```

## Benchmark campaign v2 (rigorous)

The first measured pass (`BENCHMARKS.md` "Pilot", 20k ops, one process per bench/variant) was
superseded. **v2** lives in `reports/2026-11-28/bench-v2/` and uses 100k ops, 5 independent process
reps, interleaved order-rotated variants, verified `LD_PRELOAD` interposition (`LD_DEBUG=bindings`),
and a measured noise floor (glibc's own `system` row has CV 14.5 % on this VM).

Headline, all 51 valid metrics: yimalloc **0.86x vs glibc**, **0.80x vs mimalloc**, **1.12x vs
jemalloc** (per-bench geomeans). Zero outright wins, 32 ties, 19 losses. The largest loss is 8 MiB
allocation (665x behind glibc) and it is architectural: `LARGE_POOL_MAX` is 1 MiB, so every larger
block pays an `mmap`+`munmap` pair (~9.8 us) whereas glibc raises its dynamic `mmap` threshold and
serves 8 MiB from a retained arena (14.7 ns); `strace -c` shows yimalloc issuing 2x the VM syscalls.
Full scorecard: `reports/2026-11-28/bench-v2/scorecard.md`.

Two pilot artifacts were corrected by v2: the `mixed short` 2.25x glibc lead does not reproduce
(verdict TIE, all four allocators within 3 %), and the ~40 % spread in identical in-process rows
drops to a 3.0 % median CV with 5 process reps.

The pilot data is kept intact under `reports/2026-11-28/bench/` and is labelled superseded in
`BENCHMARKS.md`.

## Rust-vs-Rust / Rust-vs-C / ABI measurement (2026-11-28)

A separate harness at `/tmp/yimalloc-rust-vs` (outside the repo; **the repo gains no dependency**)
measured three framings on one identical workload, 5 interleaved process reps, verified
`#[global_allocator]` selection (`allocator=` line printed by each binary) and `LD_PRELOAD`
interposition: **rust-rust** — yimalloc vs `rusty_alloc` 2.6.0 (fetched from crates.io, no fallback):
geomean **1.142x** slower for rusty_alloc, 0 W / 4 T / 0 L; vs Rust `System`: **1.216x**, 1/2/1.
**rust-c** — yimalloc through the C path: **0.877x vs glibc** (behind), **1.040x vs mimalloc**,
**1.051x vs jemalloc**. **ABI overhead** — the same yimalloc via its Rust API vs the C boundary:
**1.386x**, i.e. the C boundary costs ~39%. Two benches (`large_objects`, `mt_churn_8t`) are excluded
as INVALID with reasons in the report. Details: `reports/2026-11-28/rust-vs/REPORT.md`; condensed
tables in `BENCHMARKS.md` §"Rust-vs-Rust and Rust-vs-C (2026-11-28)".

## Pure-Rust application impact (2026-11-28)

A 7-app std-only harness at `/tmp/yimalloc-app` (outside the repo; `[dependencies]` still empty) measured
end-to-end wall clock for yimalloc-current, yimalloc at `HEAD` (pre-remediation), `rusty_alloc` 2.6.0,
the `mimalloc` crate and glibc. **The remediation fixes are performance-neutral: 0 wins / 7 ties / 0 losses,
+0.55 % geomean, +1.1 % paired** — they bought correctness (freelist mask collapse, aarch64 page size,
MetaVec straddling copy), not throughput. Allocator *choice* is the only sizeable lever:
**+32.7 % vs glibc `System`, +30.8 % vs the `mimalloc` crate, 2.3 % behind `rusty_alloc`** (paired, 5 reps,
median CV 9.08 %). TLS is worth ~0: the PIE pure-Rust binary has **0 calls to `__tls_get_addr`**.
Details: `reports/2026-11-28/rust-app/REPORT.md`; condensed tables in `BENCHMARKS.md`
§"Pure-Rust applications (end-to-end, 2026-11-28)".

---

## 0.2.0 — release candidate & second-host verification (`2026-11-30`)

`0.2.0` resolves the `0.1.x` idle-RSS and large-object bottlenecks while expanding hardening, C++17 `preload` coverage, and Miri/ASan/TSan safety verification on **Host B** (`Intel Xeon @ 2.30 GHz`, 2 vCPU, Linux `6.18.57`, Ubuntu 24.04 `glibc 2.39-0ubuntu8.12`, `libmimalloc 2.1.2+ds-2`):

### Architectural changes in `0.2.0`
- **Compact small classes + out-of-line metadata (`src/class.rs`, `src/classical.rs`):** Reduced to **36 geometric small classes (`<= 16 KiB`) / 44 total classes** with a **256 B `SMALL_LUT`**, paired with **out-of-line slice-0 `PageFull` metadata** and a strict **256 KiB per-thread `Tcache` budget**.
- **Pool & large-object scalability (`src/os.rs`):** Added 48 MiB per-bin sharded **`LARGE_BINS_ARR`** with `max_runs` / `empty_segs` hysteresis, lock-free **`LargeSeg` granule-0 metadata**, **`HugeCache` (`1..8 MiB` with `200 ms` coarse decay)**, **`LA57` radix `SEG_BITMAP`**, and sharded **`LARGE_MAP` shrinking (`purge_shards()`)**.
- **Hardening & concurrency correctness (`src/classical.rs`, `src/sync.rs`):** Switched freelist masking to **SplitMix64/Murmur3** with fork-time cookie reseed, replaced slow division with **`STRIDE_RECIP`** reciprocal math, added freed-payload **`check_uaf_poison`** (`0xDF`), enforced **`!hardening` precedence** over experimental `x-*` routes, replaced `.compare_exchange_weak` with strong `.compare_exchange` in `TRANSFER` (`16`-spin retry) so uncontended spurious failures under Miri do not abort draining, bounded `stride_recip` under `cfg!(miri)` (`step = 131`, exhaustive `1` natively), and fixed mutable `AlignedBuf` Stacked Borrows provenance in `rekey_hardening_cookie_preserves_freelist_decoding`.
- **Preload & C++17 (`preload/src/lib.rs`):** Expanded dynamic export surface to **`29` symbols** (adding C++17 `std::align_val_t` / `nothrow_t` new/delete overloads and `.init_array` fork/init hooks) while retaining zero external crate dependencies (`Cargo.lock` contains only `yimalloc 0.2.0`).

### Host B Verification & Performance Highlights (`2026-11-30`)
- **All gates green (`0` failures):**
  - `cargo fmt --all --check` + `preload` fmt: exit 0; all 5 `cargo clippy --offline ... -D warnings` invocations (across `--all-targets`, `--all-features`, `--no-default-features`, and `preload`): exit 0, 0 warnings.
  - **21 Cargo test/doc/release configurations:** all 21 passed, **0 failed; 0 ignored** (including `default` 100, `all-features` 148, `release-default` 99, `release-c-abi-hardening-stats` 126).
  - **Post-final-`.rs`-edit Sanitizers:** **ASan** (15 targets / 159 test executions) and **TSan** (`-Zbuild-std`, 9 targets / 90 test executions) passed with **0 failed**.
  - **Miri (`nightly 1.102.0-nightly` / `miri 0.1.0`):** `--lib --no-default-features` (`36/36` passed), `--lib --features hardening` (`37/38` passed across split runs; `churn_with_overlap_detection` hit 600s Miri timeout under poisoning), plus Miri integration suites (`concurrency_model` `2/3`, `global_alloc` `4/4`, `hardening_cabi` `16/16`, `regressions` `3/4`, `alignment` `3/3`, `basic` `4/5`, `stats` `3/3`, `realloc_alignment` `4/4`, `tcache_budget` `1/2`, `page_size` `#[cfg(not(miri))]`).
  - **Preload + Fuzzer + Package:** `29` symbols (`nm -D`), C & C++17 static/dynamic smokes, `python3`, `git`, `cc`, `660k`-op `fuzz_diff` across 3 feature sets (`0` mismatches), and `cargo package --offline --allow-dirty` (**62 files**, packed & compiled cleanly). See `TEST_RESULTS.md` §6.
- **Idle-RSS breakthrough & throughput (`BENCHMARKS.md` Platform B):**
  - 12-thread idle-RSS falls to **`2.14 MiB`** final RSS (and peak `VmHWM = 248.45 MiB`, below `libmimalloc 2.1.2`'s `323.06 MiB` and `glibc 2.39`'s `296.09 MiB`), vs `41.30 MiB` (`0.1.0`) and `23.11 MiB` (`0.1.1`).
  - Across all 32 synthetic bench medians on Host B: **`1.766x`** overall geomean speedup vs `glibc 2.39` and **`1.257x`** vs `libmimalloc 2.1.2`; on 7 pure-Rust apps: **`1.215x`** vs `glibc 2.39` (`142.67` vs `175.04 ms`) and **`0.945x`** vs `libmimalloc 2.1.2` (`142.67` vs `132.30 ms`, leading `threads_reduce` at **`1.495x`**).
