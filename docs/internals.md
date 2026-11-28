# yimalloc internals — design notes

Authoritative design documentation for the current implementation.

## Size classes (`src/class.rs`)

`NUM_CLASSES = 88`: 64 linear classes from 16 B to 1024 B in 16 B steps (indices `0..=63`), followed by 24 coarse classes from 1280 B to 65536 B (`64..=87`). `size_class(size)` performs an O(1) lookup via a compile-time `[u8; 4097]` table indexed by `(size + 15) >> 4`.

`class_align(idx)` returns the largest power of two dividing `class_size(idx)` (`1usize << size.trailing_zeros()`, >= 16). `class_for_layout(size, align, max)` rounds `size` up to `align` when `align > 16` and looks up the resulting class when `<= max` (`BIG_MAX = 16384`, classes `0..80`).

## OS virtual memory backend (`src/os.rs`)

On Linux (`x86_64` and `aarch64`), default builds bypass `std::alloc::System` / `glibc` and talk directly to the kernel via inline-`asm!` syscalls (`SYS_mmap`, `SYS_mprotect`, `SYS_munmap`, `SYS_mremap`, `SYS_madvise`). Non-Linux targets, Miri, and `--features system-backing` fall back cleanly to `std::alloc::System`.

- **Small 64 KiB page pool (`SmallSegmentPool`):** Maps 2 MiB-aligned segments divided into 32 x 64 KiB slices, caches up to `MAX_WARM_SMALL_SLICES = 64` warm slices with `avail_hint` tracking, decommits empty pages eagerly via `madvise(MADV_DONTNEED)`, and calls `munmap` on fully empty segments when `segs_len > 1` (one segment is kept resident as hysteresis; the warm and cold free paths agree on this threshold). Segments are kept sorted by base address, so the free path locates its segment by binary search — O(log n) instead of a linear scan — and removal is order-preserving (`MetaVec::insert_at` / `remove`). Allocation still scans segment metadata for a free slice starting at `avail_hint`, so the per-page cost is O(segments) in the worst case (all segments but one full); acceptable because each page also pays an `mmap`/fault cost, but a free-slice index would be the next scalability step for very large heaps. Under `--features c-abi`, `SEG_BITMAP` (`16 MiB` lazy virtual reservation covering 48-bit user VA space, compatible with Linux `x86_64` and `aarch64` `TTBR0`) tracks active small slices lock-free for O(1) headerless pointer identification; `alloc_small_page` validates `set_seg_bitmap` success cleanly before publishing a page.
- **Large bins & segment pool (`LargeBins` + `LargeSegmentPool`):** Large objects in `(16 KiB ..= 1 MiB]` (total cached pool bytes capped at `LARGE_BIN_MAX_BYTES = 8 MiB`) use 12 size buckets over 4 KiB-granule segments (`MAX_WARM_LARGE_GRANULES`), maintaining `free_count`, word-level `find_contiguous_run`, `MADV_DONTNEED` decommit (including trailing decommit on in-place shrink), full-segment `munmap`, and an in-place realloc fast path when trailing free granules suffice.
- **Standalone allocations & `mremap`:** Requests above `1 MiB` (or outside pooled bounds) allocate directly via `mmap` / `mremap` (`try_big_realloc_in_place` uses `raw_mremap(..., may_move: false)` when unguarded). When `--features hardening` is enabled, standalone mappings are bracketed by non-accessible `PROT_NONE` guard pages.

## Synchronization & fork safety (`src/sync.rs`)

Global allocator locks (`SmallSegmentPool`, `LargeSegmentPool`, `CENTRAL[c]`, `LARGE_MAP`, `x-bitmap::ABANDONED_LOCK`) use `ForkMutex<T>` (`AtomicU32` + direct Linux `SYS_futex` wait/wake on `x86_64`/`aarch64` non-Miri builds, yielding fallback elsewhere). Unlike `std::sync::Mutex`, `ForkMutex` supports `lock_raw` / `unlock_raw` / `unlock_fork_child` so the crate can install `pthread_atfork(atfork_prepare, atfork_parent, atfork_child)` and reset locks across `fork()` without glibc lock poisoning or deadlocks.

Handlers are registered by the crate itself, not by the embedding application: Linux builds include a `.init_array` constructor, and every allocator slow path (`classical::try_arm`, `big_alloc`) additionally calls `fork_support::maybe_install()` so registration survives static links where the constructor object is dropped. `yimalloc::install_fork_handlers()` exposes the same registration for callers that want to force it, and `fork_handlers_installed()` reports the state. Registration is once per process (`AtomicU8` state machine that never blocks re-entrant allocators); `preload/` delegates to it instead of registering a second handler set, which would acquire every `ForkMutex` twice in `prepare`. Note that the experimental modules' own locks (`freelist::SHARDS`, `slab::REMOTE/CURRENT`, `arena::ARENA/FREE`, `bitmap::ABANDONED_LOCK`) are outside this protocol, so a fork child must not allocate through those routes while another thread holds them.

## Classical core (`src/classical.rs`)

- **Pages:** 64 KiB, 64 KiB-aligned pages with `data_off = align_up(size_of::<PageFull>(), class_align(c))` verified at compile time for both 32-bit and 64-bit targets.
  - Bytes `0..16` (`PageHdr`): immutable header (`magic`, `class`, `data_off`, `stride`) written once before publication.
  - Bytes `16..` (`PageMeta`): strictly disjoint metadata (`in_use`, `capacity`, `in_avail`, `bump`, `end`, `free_list`, `prev_avail`, `next_avail`, plus `#[cfg(feature = "hardening")] alloc_bits: [AtomicU64; 64]`) accessed under `CENTRAL[c]` (except lock-free atomic `alloc_bits` updates). Separating `PageHdr` and `PageMeta` prevents cross-thread aliasing UB when `debug_check` reads `PageHdr` concurrently with `refill`.
- **Thread cache:** `const`-initialized `UnsafeCell<Tcache>` per thread. Each class `0..80` pairs `Bin { head: usize, space: u32 }` (an underflow countdown from `batch(c)` via `overflowing_sub(1)` to avoid loading `cap` on `dealloc_small`) with a `batch(c)`-block `spares[c]` list (`CAPS[c] = (16384 / class_size).clamp(4, 128)` and `batch(c) = CAPS[c] / 2`), keeping batch transfer and flushing `O(1)`. `Tcache.large` holds up to `LARGE_SLOTS = 8` / `MAX_LARGE_BYTES = 4 MiB` (disabled under `--features hardening`).
- **Thread-exit guard & re-entrancy safety:** `try_arm()` marks `state = DEAD` before calling `exit_guard::arm() -> bool`. In `flush_slow`, `FRESH` threads detach the triggering block from `bin.head` and reset `bin.space = 0` before calling `try_arm()` so re-entrant `__cxa_thread_atexit_impl` (`calloc(1, 32)`) allocations cannot touch an uninitialized countdown or corrupt `len + space == batch(c)`. If `GUARD.try_with` fails during teardown, the thread stays `DEAD` (uncached).
- **Lock-free sharded transfer cache & reclamation:** A 4-shard cache-line padded `TRANSFER[c]` array of lock-free Vyukov bounded MPMC rings (`TRANSFER_RING_CAP = 16`, capacity `(MAX_CHAINS[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS)` with `MAX_SHARD_CHAINS = 8`) handles O(1) cross-thread `batch(c)` chain handoff. `ring_slot_idx` swaps the lower 2 bits and bits `2..4` so consecutive producers/consumers hit distinct 64-byte cache lines (`8 B` slots), eliminating ring-slot false sharing. Overflow flushes and thread-exit drains fall through to `CENTRAL[c]` (cached chains capped at `MAX_CHAINS[c].min(2)`) and return blocks to their owning 64 KiB pages via `ptr & !0xFFFF`; when `in_use == 0`, excess empty pages are linked via `PageMeta::next_avail` and returned via `os::free_small_page` *after* dropping `CENTRAL[c]`.
- **Large-object path (`src/lib.rs` / `src/os.rs`):** Requests with rounded size > 16384 route to `big_alloc` / `big_alloc_zeroed` / `big_dealloc` / `try_realloc_in_place` backed by `os::*` (directly `SmallSegmentPool` / `LargeBins` / `LargeSegmentPool` / standalone `mmap` on Linux, or `LargeCache` over `std::alloc::System` under `--features system-backing`, non-Linux, or Miri).

## Security hardening (`--features hardening`)

Off by default so default release builds run at maximum throughput. Enabling `--features hardening` turns on:
- **XOR freelist & chain encoding (`freelist_mask`):** Intrusive `next` pointers and transfer `chain_link` pointers (`^ 0x10`) are obfuscated with `HARDENING_COOKIE` and keep low bit `1` (preserving `0` as empty sentinel), with pointer/alignment validation on decode.
- **Per-page atomic allocation bitmap (`alloc_bits`):** Every 64 KiB page tracks live-block bits across up to 4096 slots (`16 B` minimum class). `alloc_small` sets the bit and `dealloc_small` atomically clears it, catching immediate, `A->B->A` non-consecutive, `16 B`, and cross-thread double frees cleanly (including disabling `Tcache.large` and validating page `magic`/class checks in `return_blocks_to_pages`).
- **Freed payload poisoning & guard pages:** Freed blocks are poisoned with `0xDF` over `[size_of::<usize>()..bsize]` (or `[16..bsize]`), and standalone large `mmap` regions gain `PROT_NONE` guard pages on both ends.

## C ABI & preload library (`src/cabi.rs`, `preload/`)

Enabling `--features c-abi` exports pure-Rust unsized C allocator entry points (`yi_c_malloc`, `yi_c_calloc`, `yi_c_free`, `yi_c_realloc`, `yi_c_reallocarray`, `yi_c_posix_memalign`, `yi_c_aligned_alloc`, `yi_c_valloc`, `yi_c_pvalloc`, `yi_c_malloc_usable_size`, `yi_c_malloc_aligned`). Small pointers resolve headerlessly in O(1) using `os::seg_bitmap_contains_small_page` and `classical::cabi_small_info`, routing fast paths directly through `classical::alloc_small(stride, c)` / `dealloc_small(ptr, stride, c)` for symmetric `--features stats` accounting. `yi_c_realloc` keeps small realloc alignment at `C_REALLOC_ALIGN = 16` (preserving shrink and pooled/mremap transitions) and updates `LARGE_MAP` in-place or via allocate-before-free (preserving old pointers on OOM). Large allocations are tracked in a 64-shard `LARGE_MAP` (`ForkMutex`).

`preload/` exposes standard C symbol names (`malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`), preserves `ENOMEM`/`EINVAL` `errno` via `__errno_location()` on Linux, delegates `pthread_atfork` registration to the crate's single registration point (`yimalloc::install_fork_handlers`, cached in a local atomic so the `malloc` hot path only pays one relaxed load), and builds both:
- `cdylib` (`libyimalloc_preload.so`) for `LD_PRELOAD` interposition.
- `staticlib` (`libyimalloc_preload.a`) for direct C/C++ static linking without PLT indirection or dynamic TLS (`__tls_get_addr`).

## Feature precedence

Default features are empty (`classical` over `os.rs`). When experiment features are enabled for `size <= 16384 && align <= 16`, runtime precedence is:

1. `x-freelist` (64 KiB pages, 64 shards/class with O(1) `tail` tracking, cap 4096 pages)
2. `x-transfer` (alias to `classical`)
3. `x-slab` (64 KiB slabs, atomic bitmaps + remote queue, cap 4096 slabs)
4. `x-arena` (176 KiB chunks, global arena with atomic `[MIN_BASE, MAX_END)` prefilter and sorted `O(log n)` lookup + per-class free lists, cap 1024 chunks)
5. `x-bitmap` (64 KiB pages, 4096-bit inline bitmap, `UnsafeCell` + re-entrancy guard, cap 32 pages/class/thread, non-dereferencing `registry.rs` capped at 50% load factor)
6. `classical` (fallback on experiment null return, and sole route for `align > 16` up to `BIG_MAX`)

## Statistics (`src/stats.rs`)

`stats` is OFF by default (`note_alloc`, `note_dealloc`, `note_realloc` compile to no-ops; `heap_stats()` returns zeros). With `--features stats` (or `cfg(test)`), `LIVE_BYTES`, `LIVE_ALLOCS`, `TOTAL_ALLOCS`, and `TOTAL_DEALLOCS` use relaxed wrapping atomics without CAS loops. `Yimalloc::realloc` adjusts `LIVE_BYTES` via `note_realloc` even on the same-class fast path.
