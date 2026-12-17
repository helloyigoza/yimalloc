# Changelog

All notable changes to `yimalloc` are documented here. This project follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
[Semantic Versioning](https://semver.org/).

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
