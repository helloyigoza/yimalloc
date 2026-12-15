# yimalloc internals — design notes (`v0.2.1`)

Authoritative design documentation for the current `0.2.1` implementation (structural design introduced in `0.2.0`; `0.2.1` adds correctness/perf fixes listed in `CHANGELOG.md`).

## Size classes (`src/class.rs`)

`v0.2.1` (since `v0.2.0`) uses **`36` geometric small classes** (`<= 16 KiB`) out of **`44` total size classes**, indexed via a compact **256 B `SMALL_LUT`** lookup table rather than a 4 KiB linear table. `class_align(idx)` returns the natural power-of-two alignment dividing `class_size(idx)` (`>= 16`), and `class_for_layout(size, align, max)` rounds `size` up to `align` when `align > 16` before mapping to a class `<= max` (`BIG_MAX = 16384`).

## OS virtual memory backend (`src/os.rs`)

On Linux (`x86_64` and `aarch64`), default builds bypass `std::alloc::System` / `glibc` and talk directly to the kernel via inline-`asm!` syscalls (`SYS_mmap`, `SYS_mprotect`, `SYS_munmap`, `SYS_mremap`, `SYS_madvise`, `SYS_getrandom`, `SYS_futex`). Non-Linux targets, Miri, and `--features system-backing` fall back cleanly to `std::alloc::System`.

- **Small 64 KiB page pool (`SmallSegmentPool`):** Maps 2 MiB-aligned segments divided into 32 x 64 KiB slices, keeps **out-of-line slice-0 `PageFull` metadata** decoupled from slice 0 payload alignment constraints, caches warm slices, eagerly decommits empty pages via `madvise(MADV_DONTNEED)`, and calls `munmap` on fully empty segments respecting **`empty_segs`** hysteresis. Under `--features c-abi`, `SEG_BITMAP` uses an **`LA57` radix** structure to track active small slices lock-free for O(1) headerless pointer identification.
- **Sharded large bins & segment pool (`LARGE_BINS_ARR` + `LargeSegmentPool`):** Pooled large objects in `(16 KiB ..= 1 MiB]` use per-bin sharded **`LARGE_BINS_ARR`** (up to **48 MiB** sharded pool capacity) backed by lock-free **`LargeSeg` granule-0 metadata**, maintaining `max_runs` / `empty_segs` hysteresis, `MADV_DONTNEED` decommit (including trailing decommit on in-place shrink), full-segment `munmap`, and in-place `mremap`/trailing-granule realloc fast paths.
- **Medium/huge cache (`HugeCache`) & standalone allocations:** Objects in **`1..8 MiB`** are cached in **`HugeCache`** with **200 ms coarse decay** before returning via `munmap`; requests above `8 MiB` allocate and free directly via `mmap` / `mremap` (`mprotect` `PROT_NONE` guard pages bracket standalone mappings when `--features hardening` is active).

## Synchronization & fork safety (`src/sync.rs`)

Global allocator locks (`SmallSegmentPool`, `LargeSegmentPool`, `CENTRAL[c]`, `LARGE_MAP`, etc.) use `ForkMutex<T>` (`AtomicU32` + direct Linux `SYS_futex` wait/wake on `x86_64`/`aarch64` non-Miri builds, yielding fallback elsewhere). `install_fork_handlers()` registers `pthread_atfork(atfork_prepare, atfork_parent, atfork_child)` once per process from a `.init_array` process constructor and lazily on slow paths; in the child, `atfork_child` resets fork mutexes and reseeds the hardening cookie so child processes never inherit parent XOR masks or deadlocked mutex state. Experimental modules (`x-*`) still use `std::sync::Mutex` and remain outside the `atfork` protocol.

## Classical core (`src/classical.rs`)

- **Out-of-line slice-0 `PageFull` metadata:** Each 64 KiB page separates its immutable `PageHdr` and mutable `PageMeta` (plus `alloc_bits` under `--features hardening`), using `STRIDE_RECIP` fast reciprocal division instead of hardware integer division when mapping interior pointers to block indices during free/hardening validation.
- **256 KiB per-thread `Tcache` budget:** Thread-local `UnsafeCell<Tcache>` handles small allocations (`<= 16 KiB`) with zero locks/atomics on the fast path, enforcing a **256 KiB per-thread byte budget** (evicting excess blocks back to `TRANSFER` / `CENTRAL` rather than retaining multi-megabyte per-thread small caches across idle threads) alongside `Tcache.large`.
- **Thread-exit guard & lock-free `TRANSFER` reclamation:** `try_arm()` guards TLS teardown against re-entrant `__cxa_thread_atexit_impl` allocations. `TRANSFER[c]` uses cache-line-padded Vyukov bounded MPMC rings (`compare_exchange` on uncontended Miri-safe retry paths and nibble-swapped slot indexing). Overflow flushes and `purge()` reclaim `CENTRAL[c]` empty pages, drain sharded `LARGE_BINS_ARR`, shrink `LARGE_MAP` shards (`purge_shards()` under `c-abi`), flush `HugeCache`, and issue `MADV_DONTNEED` over warm OS pools (verified dropping 12-thread mixed-churn idle RSS to **2.14 MiB** on Host B vs `41.30 MiB` in `0.1.0` and `23.11 MiB` in `0.1.1`).

## Security hardening (`--features hardening`)

Off by default so release builds preserve zero-overhead throughput. Enabling `--features hardening` activates:
- **SplitMix64 / Murmur3 cookie & XOR freelist encoding (`mix_mask`):** Intrusive word-0 `next` and word-1 `chain_link` pointers are XOR-obfuscated using strong SplitMix64/Murmur3 mixing seeded per process and reseeded on `fork()`.
- **Per-page atomic allocation bitmap (`alloc_bits`):** Catches immediate, `A->B->A` non-consecutive, `16 B`, and cross-thread double frees cleanly using lock-free `AtomicU64` bitmaps and `STRIDE_RECIP` slot indexing.
- **Use-after-free `0xDF` poisoning + `check_uaf_poison` & guard pages:** Freed payloads (`16..stride` / `bsize`) are poisoned with `0xDF` and **verified (`check_uaf_poison`) on reallocation**, catching stale writes before block reuse; standalone mappings also receive `PROT_NONE` guard pages.

## C ABI & preload library (`src/cabi.rs`, `preload/`)

Enabling `--features c-abi` provides Rust-callable `yimalloc::cabi::yi_c_*` C allocator primitives backed by the **`LA57` radix `SEG_BITMAP`** for O(1) headerless small-pointer lookup and sharded **`LARGE_MAP`** (with `purge_shards()` reclamation during `purge()` / `malloc_trim()`).

`preload/` (`publish = false`, repo-only) exports **`29` dynamic symbols** (`nm -D`), including:
- 15 C/C23/POSIX symbols: `malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`, `malloc_trim`, `free_sized`, `free_aligned_sized`.
- 14 C++14/17 symbols: `_ZdlPv`, `_ZdaPv`, `_ZdlPvm`, `_ZdaPvm`, `_ZdlPvSt11align_val_t`, `_ZdaPvSt11align_val_t`, `_ZdlPvmSt11align_val_t`, `_ZdaPvmSt11align_val_t`, `_ZdlPvSt11align_val_tRKSt9nothrow_t`, `_ZdaPvSt11align_val_tRKSt9nothrow_t`, `_ZnwmSt11align_val_t`, `_ZnamSt11align_val_t`, `_ZnwmSt11align_val_tRKSt9nothrow_t`, `_ZnamSt11align_val_tRKSt9nothrow_t`.

`preload/` installs `.init_array` fork/init hooks once per process, sets `ENOMEM`/`EINVAL` via `__errno_location()`, and builds both `cdylib` (`libyimalloc_preload.so`) and `staticlib` (`libyimalloc_preload.a`).

## Feature precedence

Default features are empty (`classical` over `os.rs`). In `0.2.0`/`0.2.1`, `!hardening` feature precedence prevents experimental routes from bypassing `classical` hardening invariants when `--features hardening` (or `--all-features`) is enabled; when `!hardening`, experimental routes (`x-freelist`, `x-transfer`, `x-slab`, `x-arena`, `x-bitmap`) follow their priority order for `size <= 16384 && align <= 16`, falling back to `classical`.

## Statistics (`src/stats.rs`)

`stats` is OFF by default (`note_alloc`, `note_dealloc`, `note_realloc` compile to no-ops; `heap_stats()` returns zeros). With `--features stats` (or `cfg(test)`), `LIVE_BYTES`, `LIVE_ALLOCS`, `TOTAL_ALLOCS`, and `TOTAL_DEALLOCS` use relaxed wrapping atomics without CAS loops.
