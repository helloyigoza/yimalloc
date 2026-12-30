# Changelog

All notable changes to `yimalloc` are documented here. This project follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
[Semantic Versioning](https://semver.org/).

## [0.4.0] - 2026-12-30

### Added
- Modular `#![forbid(unsafe_code)]` manual controller API (`yimalloc::control`):
  `AllocatorController`, `YimallocController`, `NoopController`, `TrimPolicy`
  (with `BLOCKING_TASK`, `WORKER_STOP`, and `PARKING` presets), `PurgeReport`,
  `ThreadTrimReport`, `ThreadBudget`, and RAII `ScopedThreadTrim` (drop- and
  unwind-safe trimming).
- Adaptive budget- and RSS-driven reclamation (`BudgetPolicy`, `PressureLevel`,
  `ReclaimOutcome`, `AdaptiveController`) with zero-syscall fast path when
  within budget (`maybe_trim_current_thread` for Tokio `on_thread_park`,
  `reclaim_if_pressured` for periodic memory governors).
- `yimalloc::purge_with_report() -> PurgeReport` for structured per-stage global
  reclaim reporting (`purge()` now delegates to it).
- `yimalloc::clear_buffer_pool_bytes() -> usize` (returns released `PooledBuf`
  capacity; `clear_buffer_pool()` delegates to it).

### Fixed
- **Windows `#[global_allocator]` stack-overflow crash:** added Win32 FLS
  backing (`src/classical/win_tls.rs` using `FlsAlloc` / `FlsGetValue` /
  `FlsSetValue` + direct `VirtualAlloc`) for `Tcache` and `CURRENT_TC`,
  eliminating the `std::thread_local!` (`os::Value`) `Box::new` infinite
  recursion on `x86_64-pc-windows-gnu` (verified live under `wine64`).
- Windows `src/os/windows/large/`: fixed submodule visibility (`pub(in super::super)`
  and `super::super::small::`).
- Windows large-bin memory safety: pooled allocations now always map
  `bin_canonical_size(bin_idx)` and account `LARGE_BIN_TOTAL_BYTES` / per-bin
  caps using the canonical bin size (preventing short-block reuse and counter
  underflow); `try_shrink_standalone` now refuses partial `MEM_DECOMMIT` on
  large-pool layouts so pooled blocks stay fully committed.
- Silenced Windows-only unused-import and hardening dead-code warnings across
  `src/classical/mod.rs`, `src/os/windows/large/bins.rs`, and
  `src/os/windows/vm.rs`.

## [0.3.1] - 2026-12-24

### Added
- Native Windows VM backend (`src/os/windows/`): `VirtualAlloc` 2 MiB small
  segments, `MEM_DECOMMIT` purge, large-bin reuse, huge-cache retention, and
  `hardening` guard pages. `--features system-backing` still selects the
  `std::alloc::System` fallback.
- Windows `WaitOnAddress` / `WakeByAddressSingle` wait path for `ForkMutex`.
- Windows RSS helpers via `K32GetProcessMemoryInfo`.
- Native Windows CI job and `results/` machine-named benchmark records.
- `benches/run_rivals.sh` and `tools/summarize_rivals.py` compare native
  yimalloc with mimalloc, jemalloc, glibc, and yimalloc `LD_PRELOAD` on the
  same bench binaries.
- [`docs/benchmarks.md`](docs/benchmarks.md) documents the rival protocol,
  suites, and the current Xeon host tables.

### Changed
- `src/os.rs` is now a module tree: `linux`, `windows`, and `fallback` share
  one `imp` surface.
- Source files are split so each stays at most 500 lines.
- README **Result** tables now report mimalloc `v3.7.3`, jemalloc `5.4.0`, and
  glibc `2.39` on this host. `std::alloc::System` stays the in-process glibc
  baseline beside those rivals.
- Current docs now point at the modular `src/` layout and the `v0.3.1` rival
  record. Historical audit and campaign files keep their original paths.
- Crate version is `0.3.1`.

## [0.3.0] - 2026-12-24

### Added
- Public per-thread reclaim API: `yimalloc::purge_current_thread()` (returns
  bytes released) and `yimalloc::trim_current_thread(max_bytes)`
  (faz1-verification box).
- C-ABI sized free: `yi_c_free_sized` / `yi_c_free_aligned_sized` plus six
  `preload/` sized-free exports that forward caller size/alignment; the true
  block class is read from the `PageHdr`, never from the size hint, so
  wrong-size hints cannot corrupt a bin. Export surface stays at 29 symbols
  (reports/e5-cabi.md).
- Nightly-only `allocator-api` feature: `core::alloc::Allocator` impls for
  `Yimalloc` and the three application profiles (faz5-status box).
- Preset type aliases `LowRss`, `Balanced`, `HighThroughput` (aliases of the
  existing profiles — zero new statics) (faz5-status box).
- Extended differential shadow fuzz `tests/differential_extended.rs`: four
  profiles, 50,000 ops/profile, interleaved purge/trim, plus a C-ABI section
  (faz5-status box).
- `PooledBuf` v2: `into_vec`, `from_vec`, `shrink_pool_to(max_retained_bytes)`,
  plus thread-local `LocalBufPool` / `LocalPooledBuf`
  (`MAX_LOCAL_BUFFERS = 8`), re-exported at the crate root
  (release-master-plan box).
- `benches/replay.rs` gained a `System` A/B baseline
  (`common::sys_alloc` / `common::sys_dealloc`), warmup, and a three-round
  median with checksum matching; wired into `benches/run_all.sh` /
  `benches/run_matrix.sh` (release-master-plan box).
- Regression tests `tests/buffer_regressions.rs`, `tests/buffer_v2.rs`,
  `tests/profile_cabi.rs` and `examples/buffer_pool.rs`.

### Changed
- Single unified non-generic `Tcache` engine replaces the per-profile
  macro-generated engines; one `PROFILE_HOOKS_SLOTS` hook table drives profile
  dispatch and `fork_rekey_all_tcaches` (faz1-verification box).
- `stats` hot path (v3): one combined flush score (single add + compare +
  branch), `#[cold]` out-of-line reset/flush, lock-free `STATS_EPOCH` (zero
  `Mutex`); batching semantics and a tighter ≤~64 KiB drift bound preserved
  (experiments-status box).
- `preload/`: optional nightly `-Z tls-model=initial-exec` deployment recipe
  documented in `scripts/build_preload.sh` (58 → 12 `__tls_get_addr` call
  sites; not a default build flag — IE TLS fails with multiple late
  `dlopen`s) (reports/e5-cabi.md).
- CI `lint` job enforces that the root and `preload/` package versions match.

### Fixed
- Sized free never derives the bin class from the caller's size hint; the real
  class comes from `PageHdr` (`cabi_small_info`), so wrong-size hints never
  corrupt a bin class (reports/e5-cabi.md).
- `HugeCache` no longer holds memory forever on large-only (>8 MiB) traffic:
  stale cached granules decay (~18.9 MB retained pre-fix drops to ~2.59 MB
  after 350 ms) (reports/e2-e3.md).
- Hardening v2 `big_alloc_zeroed_for` explicitly zeroes standalone/GLC blocks
  (`zlen = zero_len.min(layout.size())`), so the Guarded Large Cache cannot
  hand out dirty bytes on reuse (reports/hardening-tiers-v2.md).
- `PooledBuf` drop guard: zero-capacity buffers are no longer returned to the
  pool, and `acquire(min_cap)` picks the smallest sufficient buffer (best fit)
  instead of first fit (release-master-plan box).
- C-ABI `profile` accounting hooks on small paths fire exactly once per
  operation (no double counting on fallback paths) (release-master-plan box).

### Performance (measured)
- Faz 0, 7-app geomean: 1.2342x vs `System`, 0.9680x vs mimalloc (within
  ~3.2% of mimalloc overall) (reports/faz0-baseline/apps-summary.md). The
  `vec_churn` harness bug inflated its gap: after the harness fix (bounded
  96-slot pool) `vec_churn` measures 98.19 ns/op, ~14x faster than the
  buggy-harness 1393 ns/op (reports/vec-churn-calibration.md).
- 12T/18T burst→park RSS: `free_all` returns 99.89–99.92%; true allocator
  residual after final purge is ~0.95–1.13 MiB; parked live-subtracted
  overhead is ~3.4x smaller than mimalloc (205 vs 696 MiB at 12T);
  `purge_current_thread()` saves ~9.5 MiB (12T) / ~13.6 MiB (18T) while parked
  (reports/faz0-baseline/rss-park.md).
- Multithread `scratch` 4T: 12.37 → ~86–161 Mops/s (pre-v2 → v2)
  (experiments-status box). stats v3 single-thread overhead vs stats-OFF:
  +59.6% → +36.7% — still above the ≤10% goal; stated honestly
  (experiments-status box).
- Faz 1: unused-profile TLS footprint is 0 B (per-profile TLS `.tdata`
  1144→1400 B, `.tbss` 34→49 B); hit path 74/72 instructions vs 76/78 baseline
  (faz1-verification box).
- C-ABI: the strict `tt`-latency KPI vs glibc was NOT met (glibc 3.80 ns p10
  vs 6.63 ns preload baseline; 5.33 ns with IE TLS), while `lar` remains
  ~2.5–2.9x faster than glibc (reports/e5-cabi.md).

### Security (hardening tiers)
- `hardening-light` — cheap tier: XOR-encoded links, per-page `alloc_bits`,
  always-on `debug_check`, fork re-keying, experimental routes disabled;
  `large_pool` stays enabled and the TLS large cache is off. `large` ≥256 KiB
  is TIE/WIN (8 MiB 0.95x, 1 MiB 0.98x, 256 KiB 1.07x); 64 KiB 1.60x
  (52→84 ns); `alloc_churn` loses 1.9–3.0x (reports/hardening-tiers-v2.md).
- `hardening` (v2) — adds guarded extents with `PROT_NONE` guard pages and a
  16-slot / 2 MiB Guarded Large Cache (256 KiB max entry) plus SSE2 `0xDF`
  use-after-free poison verified on reuse. Reference benches measured
  `large 64 KiB` ~134,000 ns → ~17,257 ns; the final campaign on this host is
  bimodal (GLC hit ~56–65 ns vs fresh guarded `mmap` ~40–70 µs) and claims no
  latency win; `alloc_churn` loses 1.9–4.9x (reports/hardening-tiers-v2.md).
- `hardening-quarantine` — delayed use-after-free detection (512-slot /
  128 KiB ring, 1-in-4 sampling); `alloc_churn` loses 2.7–7.2x
  (reports/hardening-tiers-v2.md).
- Merged-tree verification green across all tier configs (tests passed/failed:
  `hardening-light` 180/0, `c-abi hardening-light` 199/0, `hardening` 188/0,
  `c-abi hardening` 207/0, `hardening-quarantine` 189/0,
  `c-abi hardening-quarantine` 208/0, release `c-abi hardening stats` 208/0);
  `fork_safety` 30/30; Miri subset green on XOR/re-key paths
  (reports/hardening-tiers-v2.md).

### Removed
- `x-transfer` routing (`Route::Transfer` and the `transfer` module) is
  removed; the `x-transfer` cargo feature remains as a deprecated no-op
  compatibility flag (reports/e1-x-transfer.md).
- The unused `src/experimental/transfer.rs` stub is no longer packaged.

### Experimental notes (NO-GO / rejected, listed honestly)
- `MADV_FREE` / two-stage reclamation (E2): no ≥15% `mixed_live_32` win;
  pre-purge RSS ~23.7 MB higher (reports/e2-e3.md).
- `HugeCache` best-fit (E3-A), 16 MiB `HugeCache` (E3-B), THP on ≥2 MiB
  (E3-C): rejected or tie — no measured win (reports/e2-e3.md).
- Per-bin large-byte counters (E8b): sharded counter slower (+4.7% median
  same-bin) (reports/e2-e3.md).
- `batch`/`CAPS` allocator variants (V1/V2/V3) after the `vec_churn` harness
  fix: no ≥15% win; V3 exceeds the 256 KiB bin budget
  (reports/vec-churn-calibration.md).
- E5c gating of the interior-pointer check (rejected — breaks a required
  release test) and E5b global-dynamic-TLS `small_seg_cache` (slower on the
  default GD TLS) (reports/e5-cabi.md).
- E1 removal of the `x-transfer` placeholder: feature kept as a deprecated
  no-op (see Removed).
- Faz 2 chain-limit variants (V2-only / V6) are **NO-GO and not merged**: the
  -58% `central_lock/1k` / `refill/1k` counter win is real (3/3 deterministic
  reps on the post-hardening tree), but `rss` `free_all` release drops to
  93.61% (14.57 MB vs 12.31 MB reference, +2.26 MB retained in TRANSFER
  rings), below the project's hard `free_all >= 94%` red line; a shard-limit
  sensitivity sweep (clamp 8/10/12/14) gives 93.64/93.61/93.61/93.61%, and a
  V1 revert does not fix it (V2-only already excludes V1). L1 (single-TLS
  cross-class realloc) is NO-GO too (below the ±7% noise floor). Neither
  `v6-classical.patch` nor `v2only-classical.patch` is applied; both are kept
  as v0.4.0 candidates ("purge-time TRANSFER-ring drain" could make the
  shard-limit win RSS-neutral, but needs a concurrency-safe drain)
  (reports/faz2-v6-l1.md §9; faz2-v6-l1-results box).

## [0.2.2] - 2026-12-17

### Added
- Opt-in `profile` feature (off by default): per-thread size/alignment
  histograms, slow-path counters, and safe snapshot/flush/reset API
  (`yimalloc::profile`).
- Compile-time application profiles `EscapeAgent`, `FudChartsApp`, and
  `FudChartsFootprint` with per-profile `Tcache` layout and slow-path/OS pool
  knobs, documented in `docs/profiles.md`; default `Yimalloc` constants and
  behavior are unchanged.
- Safe `#![forbid(unsafe_code)]` reusable buffer API (`yimalloc::buffer`,
  `PooledBuf` and pool stats).
- Dependency-free `benches/replay.rs` replay benchmark.
- Tests covering profile accounting, cross-thread/realloc/fork behavior,
  feature-off stubs, buffer pooling, and application profiles.

### Changed
- Documentation updated for the profile feature, application profiles, and
  buffer pool API.

## [0.2.1] - 2026-12-15

### Fixed
- Experimental `x-freelist` and `x-slab` dealloc fallback no longer masks a
  pointer to its page base and reads it as a `PageHdr` magic; each module now
  owns an independent lock-free `PageRegistry` so classical direct-VM pages
  (whose base contains user payload) are forwarded without a data race or
  false-magic corruption.
- `os::large_pool_free` cold-path segment unmap no longer subtracts a dirty
  count that includes just-added `warm_delta` granules from `pool.warm_dirty`;
  this removes the accounting underflow/mismatch on failed `madvise` or
  large-kernel-page edge granules.
- `route()` now gives `hardening` precedence over every `x-*` feature, keeping
  C-ABI `realloc` decisions and benchmark allocator labels consistent with
  `raw_alloc`/`raw_dealloc`.
- `fork_support` installation state and installer PID are packed into one
  `AtomicU64`, closing the fork-child race window between the state CAS and PID
  store.
- OOM recovery now drains `LARGE_BINS_ARR`, fully empty large segments, and
  fully empty small segments (in addition to `HugeCache`) before retrying
  `mmap`.
- C-ABI `cabi_small_info` validates header magic, class, stride, data offset,
  and exact block-start alignment, rejecting interior pointers passed to
  `free`/`realloc`/`malloc_usable_size`.
- `yi_c_malloc_usable_size` reports the rounded bucket/page capacity for
  `1..=8 MiB` big allocations instead of only the requested size.
- Non-pooled `large_pool_try_realloc_in_place` invariant paths keep
  `free_counts`/`max_runs` mirrors exact; `large_pool_free` and in-place shrink
  preserve segment state for fragmented runs.
- `big_realloc`/`try_big_realloc_in_place` compare alignment against the
  runtime kernel page size instead of hardcoded 4 KiB, restoring `mremap`
  fast paths while preserving alignment guarantees on 16/64 KiB-page kernels.
- `MetaVec` releases its external metadata mapping when the segment table
  shrinks back into the inline array.
- `preload/` C++17 aligned `operator new` validates power-of-two alignments
  (nothrow returns null; throwing aborts with `errno`), and the documented OOM
  abort policy is explicit.

### Changed
- `check_uaf_poison` scans poison words in a branchless OR-accumulating loop
  to enable LLVM auto-vectorisation.
- `HugeCache` pop/push sample the coarse clock every 16 operations; small-page
  decay checks are amortised every 64 allocations and use `try_lock`, removing
  per-allocation syscall/global-lock contention.
- `GlobalAlloc::realloc` and `alloc_zeroed` reuse precomputed size classes and
  route small/big directly, avoiding duplicate `class_for_layout` work; both
  carry `#[inline]`.
- `preload/` hot C-ABI entry points no longer execute an atfork atomic check
  per call; slow paths and `.init_array` install handlers, with map operations
  calling `maybe_install()` when needed.
- Removed crate-wide clippy suppressions from `src/lib.rs`; moved/cleaned
  experimental lint suppressions and reduced experimental static class tables
  from 96 to `NUM_CLASSES` (44).
- Runtime page/granule/clock constants cleaned up (`OS_PAGE_SHIFT`,
  `SYS_CLOCK_GETTIME`, `CLOCK_MONOTONIC_COARSE`).

### Added
- Regression tests for fake-magic classical fallback, `warm_dirty` cold unmap,
  OOM cache purge, C-ABI interior pointers and usable sizes, and hardening
  route precedence.
- `tests/differential_fuzz.rs` deterministic shadow-model fuzzer (Rust and
  C-ABI).
- `preload/smoke_cpp17.cpp` C++17 aligned `new`/`delete` smoke test.
- `CHANGELOG.md`, cross-target CI checks, and updated docs/comments.

## [0.2.0] - 2026-11-30

### Added
- Direct Linux VM pools (`SmallSegmentPool`, `LARGE_BINS_ARR`,
  `LargeSegmentPool`, `HugeCache`), out-of-line slice-0 `PageFull` metadata,
  `STRIDE_RECIP` indexing, `x-bitmap`/`x-arena`/`x-freelist`/`x-slab` routes,
  C-ABI `SEG_BITMAP`/`LARGE_MAP` and `preload/` C/C++ symbols, hardening with
  XOR links, per-page alloc bits, poison checks, guard pages, and fork reseed.
- 48 MiB sharded large-bin cache, 1..8 MiB `HugeCache`, 256 KiB per-thread
  `Tcache` budget, runtime kernel-page detection, LA57 radix segment bitmap,
  and extensive invariant/fork/benchmark coverage.

## [0.1.1] - 2026-11-29

### Fixed
- Purge ordering and large-bin accounting; idle-RSS remediation documented in
  `docs/remediation-report.md`.

## [0.1.0] - 2026-11-29

### Added
- Initial public release: pure-Rust size-class allocator with per-thread
  caches, fork-safe mutexes, `stats`/`hardening`/`c-abi` features and
  dependency-free benchmarks.
