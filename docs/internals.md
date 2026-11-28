# yimalloc internals — design notes

Authoritative design documentation for the current implementation.

## Size classes (`src/class.rs`)

`NUM_CLASSES = 88`: 64 linear classes from 16 B to 1024 B in 16 B steps (indices `0..=63`), followed by 24 coarse classes from 1280 B to 65536 B (`64..=87`). `size_class(size)` performs an O(1) lookup via a compile-time `[u8; 4097]` table indexed by `(size + 15) >> 4`.

`class_align(idx)` returns the largest power of two dividing `class_size(idx)` (`1usize << size.trailing_zeros()`, >= 16). `class_for_layout(size, align, max)` rounds `size` up to `align` when `align > 16` and looks up the resulting class when `<= max` (`BIG_MAX = 16384`, classes `0..80`).

## OS virtual memory backend (`src/os.rs`)

On Linux (`x86_64` and `aarch64`), default builds bypass `std::alloc::System` / `glibc` and talk directly to the kernel via inline-`asm!` syscalls (`SYS_mmap`, `SYS_mprotect`, `SYS_munmap`, `SYS_mremap`, `SYS_madvise`). Non-Linux targets, Miri, and `--features system-backing` fall back cleanly to `std::alloc::System`.

- **Small 64 KiB page pool (`SmallSegmentPool`):** Maps 2 MiB-aligned segments divided into 32 x 64 KiB slices, caches up to `MAX_WARM_SMALL_SLICES = 64` warm slices with `avail_hint` tracking, decommits empty pages eagerly via `madvise(MADV_DONTNEED)`, and calls `munmap` on fully empty segments when `segs_len > 2`. Under `--features c-abi`, `SEG_BITMAP` (`8 MiB` virtual reservation covering the 47-bit VA space) tracks active small slices lock-free for O(1) headerless pointer identification.
- **Large bins & segment pool (`LargeBins` + `LargeSegmentPool`):** Large objects in `(16 KiB ..= 1 MiB]` (capped at `LARGE_BIN_MAX_BYTES = 32 MiB`) use 12 size buckets over 4 KiB-granule segments (`MAX_WARM_LARGE_GRANULES = 4096`), maintaining `free_count`, word-level `find_contiguous_run`, `MADV_DONTNEED` decommit, full-segment `munmap`, and an in-place realloc fast path when trailing free granules suffice.
- **Standalone allocations:** Requests above `1 MiB` (or outside pooled bounds) allocate directly via `mmap` / `mremap`. When `--features hardening` is enabled, standalone mappings are bracketed by non-accessible `PROT_NONE` guard pages.

## Classical core (`src/classical.rs`)

- **Pages:** 64 KiB, 64 KiB-aligned pages with `data_off = align_up(size_of::<PageFull>(), class_align(c))` verified at compile time for both 32-bit and 64-bit targets.
  - Bytes `0..16` (`PageHdr`): immutable header (`magic`, `class`, `data_off`, `stride`) written once before publication.
  - Bytes `16..` (`PageMeta`): strictly disjoint metadata (`in_use`, `capacity`, `in_avail`, `bump`, `end`, `free_list`, `prev_avail`, `next_avail`) accessed exclusively under `CENTRAL[c]`. Separating `PageHdr` and `PageMeta` prevents cross-thread aliasing UB when `debug_check` reads `PageHdr` concurrently with `refill`.
- **Thread cache:** `const`-initialized `UnsafeCell<Tcache>` per thread. Each class `0..80` pairs `Bin { head: usize, space: u32 }` (an underflow countdown from `batch(c)` via `overflowing_sub(1)` to avoid loading `cap` on `dealloc_small`) with a `batch(c)`-block `spares[c]` list (`CAPS[c] = (16384 / class_size).clamp(4, 128)` and `batch(c) = CAPS[c] / 2`), keeping batch transfer and flushing `O(1)`.
- **Thread-exit guard:** `try_arm()` marks `state = DEAD` before calling `exit_guard::arm() -> bool` (avoiding re-entrancy/aliasing during TLS destructor registration on non-glibc targets). If `GUARD.try_with` fails during teardown, the thread stays `DEAD` (uncached) rather than leaking caches.
- **Lock-free sharded transfer cache & reclamation:** A 4-shard cache-line padded `TRANSFER[c]` array of lock-free Vyukov bounded MPMC rings (`TRANSFER_RING_CAP = 16`, capacity `(MAX_CHAINS[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS)` with `MAX_SHARD_CHAINS = 8`) handles O(1) cross-thread `batch(c)` chain handoff. Overflow flushes and thread-exit drains fall through to `CENTRAL[c]` (cached chains capped at `MAX_CHAINS[c].min(2)`) and return blocks to their owning 64 KiB pages via `ptr & !0xFFFF`; when `in_use == 0`, excess empty pages are linked via `PageMeta::next_avail` and returned via `os::free_small_page` *after* dropping `CENTRAL[c]`.
- **Large-object path (`src/lib.rs` / `src/os.rs`):** Requests with rounded size > 16384 route to `big_alloc` / `big_alloc_zeroed` / `big_dealloc` backed by `os::*` (directly `SmallSegmentPool` / `LargeBins` / `LargeSegmentPool` / standalone `mmap` on Linux, or `LargeCache` 16-slot / 16 MiB over `std::alloc::System` under `--features system-backing`, non-Linux, or Miri).

## Security hardening (`--features hardening`)

Off by default so default release builds run at maximum throughput. Enabling `--features hardening` turns on:
- **XOR freelist encoding (`freelist_mask`):** Intrusive next pointers are obfuscated with `HARDENING_COOKIE` and keep low bit `1` (preserving null `0` as the empty-list sentinel), with alignment validation on decode.
- **Release-mode validation & double-free detection:** `debug_check` and page `magic`/class checks in `return_blocks_to_pages` stay active in release builds, and duplicate frees in `bins`/`spares` panic immediately.
- **Freed payload poisoning & guard pages:** Freed blocks are poisoned with `0xDF` over `[16..bsize]`, and standalone large `mmap` regions gain `PROT_NONE` guard pages on both ends.

## C ABI & preload library (`src/cabi.rs`, `preload/`)

Enabling `--features c-abi` exports pure-Rust unsized C allocator entry points (`yi_c_malloc`, `yi_c_calloc`, `yi_c_free`, `yi_c_realloc`, `yi_c_reallocarray`, `yi_c_posix_memalign`, `yi_c_aligned_alloc`, `yi_c_valloc`, `yi_c_pvalloc`, `yi_c_malloc_usable_size`, `yi_c_malloc_aligned`). Small pointers resolve headerlessly in O(1) using `os::seg_bitmap_contains_small_page` and `classical::cabi_small_info`, while large allocations are tracked in a 64-shard `LARGE_MAP` backed by `os::vm_alloc_raw` / `os::vm_free_raw`.

`preload/` exposes standard C symbol names (`malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`) and builds both:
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
