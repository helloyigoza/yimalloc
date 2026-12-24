# yimalloc internals — design notes (`v0.3.1`)

Authoritative design documentation for the current `0.3.1` implementation (structural design introduced in `0.2.0`; `0.2.1`/`0.2.3` added correctness/perf fixes listed in `CHANGELOG.md`; `0.3.0` replaces the per-profile macro engines with one unified engine and adds graded hardening tiers, `stats` v2/v3, and `profile` v2). Deep measurement detail lives under `reports/`.

## Unified engine architecture (`v0.3.0`, `src/classical/` + `src/profiles/`)

- **One non-generic `Tcache` engine + `PolicyParams`.** `src/classical/` defines a single `Tcache` struct (`large: [LargeSlot; MAX_LARGE_SLOTS]` with a runtime `large_slots`) and one set of non-generic slow-path functions that read per-profile constants from a `&'static PolicyParams` (caps, batches, budgets, warm-pool caps, `HugeCache` cap/decay, `large_slots`). The `define_tcache_engine!` macro expansions of `0.2.x` are gone, so there is exactly one machine-code copy of the slow paths and no per-profile `.text` bloat (faz1-verification box; `reports/`).
- **Per-profile tiny TLS cells + cold hook registry.** Each profile keeps its own const-initialised `thread_local!` `UnsafeCell<Tcache>` (a few lines per profile, not a 450-line expansion), and `static PROFILE_HOOKS_SLOTS: [AtomicUsize; 4]` holds `*const ProfileHooks` fn-pointer tables (`cached_bytes`, `purge_current_thread`, `trim_current_thread`, `fork_rekey`) registered on a thread's first arm. Unused profiles keep no reachable TLS/code references, and `cached_bytes_current_thread()`/`fork_rekey_all_tcaches()` walk the registry instead of statically touching all four cells. `CURRENT_TC` (`Cell<*mut Tcache>`) tracks the armed cache for the calling thread so `purge_current_thread`/`trim_current_thread` can act without a TLS lookup on the fast path.
- **Tcache bitmasks.** `Tcache` carries `armed_mask` (armed small classes), `spare_mask` (classes with a full spare batch), and `large_mask` (occupied large slots), so eviction/flush/trim scan only occupied slots instead of iterating every class/slot; `flush_coldest` and the large-slot pop/push use the masks directly (`src/classical/`).
- **`purge()` policy drift fixed.** `purge()` and the OOM reclaim path (`os::purge_cached_va_on_oom` via `active_purge_large_bins()`) drain the **active** profile's central/large-bin state; `0.2.x` helpers could drain the default `Yimalloc` policy while a profile was armed (faz1-verification box).

## Size classes (`src/class.rs`)

`v0.2.1` (since `v0.2.0`) uses **`36` geometric small classes** (`<= 16 KiB`) out of **`44` total size classes**, indexed via a compact **256 B `SMALL_LUT`** lookup table rather than a 4 KiB linear table. `class_align(idx)` returns the natural power-of-two alignment dividing `class_size(idx)` (`>= 16`), and `class_for_layout(size, align, max)` rounds `size` up to `align` when `align > 16` before mapping to a class `<= max` (`BIG_MAX = 16384`).

## OS virtual memory backend (`src/os/`)

The OS layer is a module tree with one shared `imp` surface. Linux (`src/os/linux/`, `x86_64` and `aarch64`) talks directly to the kernel via inline-`asm!` syscalls (`SYS_mmap`, `SYS_mprotect`, `SYS_munmap`, `SYS_mremap`, `SYS_madvise`, `SYS_getrandom`, `SYS_futex`). Windows (`src/os/windows/`) uses `VirtualAlloc` / `VirtualFree` / `VirtualProtect`, 2 MiB small segments, large-bin reuse, and `MEM_DECOMMIT` purge. Miri, `--features system-backing`, and remaining hosts use `src/os/fallback.rs` (`std::alloc::System`).

- **Small 64 KiB page pool (`SmallSegmentPool`):** Maps 2 MiB-aligned segments divided into 32 x 64 KiB slices, keeps **out-of-line slice-0 `PageFull` metadata** decoupled from slice 0 payload alignment constraints, caches warm slices, eagerly decommits empty pages via `madvise(MADV_DONTNEED)`, and calls `munmap` on fully empty segments respecting **`empty_segs`** hysteresis. Under `--features c-abi`, `SEG_BITMAP` uses an **`LA57` radix** structure to track active small slices lock-free for O(1) headerless pointer identification.
- **Sharded large bins & segment pool (`LARGE_BINS_ARR` + `LargeSegmentPool`):** Pooled large objects in `(16 KiB ..= 1 MiB]` use per-bin sharded **`LARGE_BINS_ARR`** (up to **48 MiB** sharded pool capacity) backed by lock-free **`LargeSeg` granule-0 metadata**, maintaining `max_runs` / `empty_segs` hysteresis, `MADV_DONTNEED` decommit (including trailing decommit on in-place shrink), full-segment `munmap`, and in-place `mremap`/trailing-granule realloc fast paths.
- **Medium/huge cache (`HugeCache`) & standalone allocations:** Objects in **`1..8 MiB`** are cached in **`HugeCache`** with **200 ms coarse decay** before returning via `munmap`; requests above `8 MiB` allocate and free directly via `mmap` / `mremap` (`mprotect` `PROT_NONE` guard pages bracket standalone mappings when `--features hardening` is active).

## Synchronization & fork safety (`src/sync.rs`)

Global allocator locks (`SmallSegmentPool`, `LargeSegmentPool`, `CENTRAL[c]`, `LARGE_MAP`, etc.) use `ForkMutex<T>` (`AtomicU32` + direct Linux `SYS_futex` wait/wake on `x86_64`/`aarch64` non-Miri builds, yielding fallback elsewhere). `install_fork_handlers()` registers `pthread_atfork(atfork_prepare, atfork_parent, atfork_child)` once per process from a `.init_array` process constructor and lazily on slow paths; in the child, `atfork_child` resets fork mutexes and reseeds the hardening cookie so child processes never inherit parent XOR masks or deadlocked mutex state. Experimental modules (`x-*`) still use `std::sync::Mutex` and remain outside the `atfork` protocol.

## Classical core (`src/classical/`)

- **Out-of-line slice-0 `PageFull` metadata:** Each 64 KiB page separates its immutable `PageHdr` and mutable `PageMeta` (plus `alloc_bits` under `--features hardening`), using `STRIDE_RECIP` fast reciprocal division instead of hardware integer division when mapping interior pointers to block indices during free/hardening validation.
- **256 KiB per-thread `Tcache` budget:** Thread-local `UnsafeCell<Tcache>` handles small allocations (`<= 16 KiB`) with zero locks/atomics on the fast path, enforcing a **256 KiB per-thread byte budget** (evicting excess blocks back to `TRANSFER` / `CENTRAL` rather than retaining multi-megabyte per-thread small caches across idle threads) alongside `Tcache.large`.
- **Thread-exit guard & lock-free `TRANSFER` reclamation:** `try_arm()` guards TLS teardown against re-entrant `__cxa_thread_atexit_impl` allocations. `TRANSFER[c]` uses cache-line-padded Vyukov bounded MPMC rings (`compare_exchange` on uncontended Miri-safe retry paths and nibble-swapped slot indexing). Overflow flushes and `purge()` reclaim `CENTRAL[c]` empty pages, drain sharded `LARGE_BINS_ARR`, shrink `LARGE_MAP` shards (`purge_shards()` under `c-abi`), flush `HugeCache`, and issue `MADV_DONTNEED` over warm OS pools (verified dropping 12-thread mixed-churn idle RSS to **2.14 MiB** on Host B vs `41.30 MiB` in `0.1.0` and `23.11 MiB` in `0.1.1`).

## Security hardening tiers (`--features hardening-light|hardening|hardening-quarantine`)

Off by default so release builds preserve zero-overhead throughput. The `0.3.0` feature chain is
`hardening-quarantine = ["hardening"]` → `hardening = ["hardening-light"]`; semantics per tier are
listed in `reports/hardening-tiers-v2.md` §3:

- **`hardening-light`** — SplitMix64/Murmur3 cookie & XOR freelist/chain encoding (`mix_mask` /
  `next_mask` / `chain_mask`, reseeded on `fork()` via `reseed_hardening_cookie_after_fork` +
  `fork_rekey_all_tcaches` over `PROFILE_HOOKS_SLOTS`), per-page atomic `alloc_bits` double-free
  bitmap with `STRIDE_RECIP` slot indexing, `debug_check` promoted to always-on, strict page-return
  asserts, and experimental `x-*` routes disabled (`has_experiment()` false). `large_pool` /
  `LARGE_BINS_ARR` stay enabled; only the **TLS** large cache (`Tcache.large`) is disabled.
- **`hardening`** — everything above plus the **Guarded Large Cache (GLC)**: 16 slots / 2 MiB total /
  256 KiB max entry of standalone guarded extents (`mmap` + `PROT_NONE` guard pages) whose payload is
  `mprotect(PROT_NONE)` on free and `mprotect(RW)` on an exact `(req, align)` hit; SSE2 `0xDF` payload
  poison on free (`fill_uaf_poison`) verified on reuse (`check_uaf_poison`, panics on corruption);
  `big_alloc_zeroed_for` explicitly zeroes standalone/GLC blocks; GLC participates in the atfork lock
  order and is drained by `purge_huge_cache()` / `purge()` / OOM reclaim.
- **`hardening-quarantine`** — everything above plus a standalone per-thread FIFO quarantine ring
  `QUAR_TLS` (512 slots, 128 KiB budget, `QUAR_MAX_STRIDE = 2048`, 1-in-4 sampling). A deferred block
  skips `set_next`/bin push (payload stays pure `0xDF`) and is returned to its owning page on ring
  eviction after a poison check; `quar_flush_to_pages()` runs at thread exit, `purge_central`/
  `purge_current_thread` entry, and atfork prepare/child (after the CENTRAL fork-child unlock).
  UAF writes are therefore detected **on quarantine eviction**, not at immediate reuse
  (`tests/quarantine.rs`; `docs/limitations.md`).

Measured costs (frozen-tree Gate D campaign 5): `alloc_churn` geomean 0.33x / 0.22x / 0.18x vs default
for light / hardening / quarantine; `hardening-light` is a wash on `large` ≥256 KiB but 0.65x at
64 KiB, while `hardening`/`quarantine` large rows are bimodal (GLC hit ≈56–65 ns vs fresh guarded
`mmap` ≈40–70 µs). See `reports/release-gate/platform-e.md`, [`docs/benchmarks.md`](benchmarks.md), and `BENCHMARKS.md`.

## C ABI & preload library (`src/cabi/`, `preload/`)

Enabling `--features c-abi` provides Rust-callable `yimalloc::cabi::yi_c_*` C allocator primitives backed by the **`LA57` radix `SEG_BITMAP`** for O(1) headerless small-pointer lookup and sharded **`LARGE_MAP`** (with `purge_shards()` reclamation during `purge()` / `malloc_trim()`).

`preload/` (`publish = false`, repo-only) exports **`29` dynamic symbols** (`nm -D`), including:
- 15 C/C23/POSIX symbols: `malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`, `malloc_trim`, `free_sized`, `free_aligned_sized`.
- 14 C++14/17 symbols: `_ZdlPv`, `_ZdaPv`, `_ZdlPvm`, `_ZdaPvm`, `_ZdlPvSt11align_val_t`, `_ZdaPvSt11align_val_t`, `_ZdlPvmSt11align_val_t`, `_ZdaPvmSt11align_val_t`, `_ZdlPvSt11align_val_tRKSt9nothrow_t`, `_ZdaPvSt11align_val_tRKSt9nothrow_t`, `_ZnwmSt11align_val_t`, `_ZnamSt11align_val_t`, `_ZnwmSt11align_val_tRKSt9nothrow_t`, `_ZnamSt11align_val_tRKSt9nothrow_t`.

`preload/` installs `.init_array` fork/init hooks once per process, sets `ENOMEM`/`EINVAL` via `__errno_location()`, and builds both `cdylib` (`libyimalloc_preload.so`) and `staticlib` (`libyimalloc_preload.a`).

## Feature precedence

Default features are empty (`classical` over `src/os/`). Any active hardening tier (`hardening-light` / `hardening` / `hardening-quarantine`) disables the experimental `x-*` routes so hardening invariants can never be bypassed; otherwise the experimental routes (`x-freelist`, `x-slab`, `x-arena`, `x-bitmap`) follow their priority order for `size <= 16384 && align <= 16`, falling back to `classical`. `x-transfer` is a **deprecated no-op compatibility flag** (kept so old feature lists compile; it selects no route — `reports/e1-x-transfer.md`).

## Statistics (`src/stats/`, `--features stats`) and profiling (`src/profile/`, `--features profile`)

Both features are OFF by default and compile to nothing in the default build.

- **`stats` v2/v3 — per-thread batched counters.** Each thread buffers deltas in a const-initialised
  TLS `UnsafeCell<ThreadStats>` (no lazy-init wrapper on the hot path) and flushes them in batches
  into four cache-line-padded global `AtomicUsize` counters. `v3` uses a single combined **flush
  score**: every operation adds 1 point and every full KiB of touched bytes adds one more (capped),
  so one add + compare + branch covers both the op and byte bounds (≈64 KiB worst-case buffered
  volume). A separate tiny TLS exit guard flushes remaining deltas on thread exit. `reset_stats()`
  is lock-free: `STATS_EPOCH` (no `Mutex` anywhere in `stats`, so `fork()` children never inherit a
  held lock) is bumped and global counters zeroed; threads lazily discard stale pre-reset buffers.
  `heap_stats()` merges globals with the calling thread's unflushed deltas (exact on that thread;
  bounded drift for other live threads). Measured cost: ≈+39% median `alloc_churn`, ≈+3% MT
  (`reports/release-gate/platform-e.md` campaign 4).
- **`profile` v2 — epoch reset + dependency-free reporters.** Per-thread histograms and slow-path
  counters stay non-atomic; committed totals are `AtomicU64` arrays updated by
  `flush_profile_thread()`/thread exit. `reset_profile()` zeroes committed totals and advances a
  `PROFILE_EPOCH` seqlock (even = active, odd = resetting); other live threads discard unflushed
  pre-reset local histograms on their next hook/flush/snapshot, and overlapped commits roll their
  deltas back. `ProfileSnapshot`/`HeapHistogram` gain `Display`, `format_summary()`,
  `write_tsv()` (3-column `section\tmetric\tvalue`), `derived_metrics()`, and `top_size_classes()`.
  `fork_reset_child()` uses a dedicated non-spinning child path (`fork_reset()`), keeping the
  `pthread_atfork` child handler lock-free (`tests/profile.rs` fork test unchanged).
  See `reports/release-gate/miri-sanitizers.md` (TSan 0 races on `stats_batch`/`profile_v2`).
