# yimalloc internals — design notes

Authoritative design documentation for the current implementation.

## Size classes (`src/class.rs`)

`NUM_CLASSES = 88`: 64 linear classes from 16 B to 1024 B in 16 B steps (indices `0..=63`), followed by 24 coarse classes from 1280 B to 65536 B (`64..=87`). `size_class(size)` performs an O(1) lookup via a compile-time `[u8; 4097]` table indexed by `(size + 15) >> 4`.

`class_align(idx)` returns the largest power of two dividing `class_size(idx)` (`1usize << size.trailing_zeros()`, >= 16). `class_for_layout(size, align, max)` rounds `size` up to `align` when `align > 16` and looks up the resulting class when `<= max` (`BIG_MAX = 16384`, classes `0..80`).

## Classical core (`src/classical.rs`)

- **Pages:** 64 KiB, 64 KiB-aligned pages from `std::alloc::System`, with `data_off = align_up(size_of::<PageFull>(), class_align(c))` verified at compile time for both 32-bit and 64-bit targets.
  - Bytes `0..16` (`PageHdr`): immutable header (`magic`, `class`, `data_off`, `stride`) written once before publication.
  - Bytes `16..` (`PageMeta`): strictly disjoint metadata (`in_use`, `capacity`, `in_avail`, `bump`, `end`, `free_list`, `prev_avail`, `next_avail`) accessed exclusively under `CENTRAL[c]`. Separating `PageHdr` and `PageMeta` prevents cross-thread aliasing UB when `debug_check` reads `PageHdr` concurrently with `refill`.
- **Thread cache:** `const`-initialized `UnsafeCell<Tcache>` per thread. Each class `0..80` pairs `Bin { head: usize, space: u32 }` (an underflow countdown from `batch(c)` via `overflowing_sub(1)` to avoid loading `cap` on `dealloc_small`) with a `batch(c)`-block `spares[c]` list (`CAPS[c] = (16384 / class_size).clamp(4, 128)` and `batch(c) = CAPS[c] / 2`), keeping batch transfer and flushing `O(1)`.
- **Thread-exit guard:** `try_arm()` marks `state = DEAD` before calling `exit_guard::arm() -> bool` (avoiding re-entrancy/aliasing during TLS destructor registration on non-glibc targets). If `GUARD.try_with` fails during teardown, the thread stays `DEAD` (uncached) rather than leaking caches.
- **Sharded transfer cache & reclamation:** A 4-shard cache-line padded `TRANSFER[c]` array (`try_lock` across shards) handles O(1) cross-thread `batch(c)` chain handoff up to `(MAX_CHAINS[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS)` chains per shard. Overflow flushes and thread-exit drains fall through to `CENTRAL[c]` and return blocks to their owning 64 KiB pages via `ptr & !0xFFFF`; when `in_use == 0`, excess empty pages are linked via `PageMeta::next_avail` and unmapped via `System.dealloc` *after* dropping `CENTRAL[c]`.
- **Large-object path (`src/lib.rs` + `LargeCache`):** Requests with rounded size > 16384 route to `big_alloc` / `big_alloc_zeroed` / `big_dealloc` backed by `System` (with two sub-buckets per power of two in `(16 KiB ..= 1 MiB]` for `align <= 4096`, `System.alloc_zeroed` on cache misses, and an in-place fast path when `old_sys == new_sys`) and a 16-slot thread-local `LargeCache` capped at 16 MiB (with `large_cache_pop` inlined into `big_alloc` and `large_cache_evict_and_push` split out as `#[cold] #[inline(never)]`), drained on thread exit.

## Feature precedence

Default features are empty (`classical`). When experiment features are enabled for `size <= 16384 && align <= 16`, runtime precedence is:

1. `x-freelist` (64 KiB pages, 64 shards/class with O(1) `tail` tracking, cap 4096 pages)
2. `x-transfer` (alias to `classical`)
3. `x-slab` (64 KiB slabs, atomic bitmaps + remote queue, cap 4096 slabs)
4. `x-arena` (176 KiB chunks, global arena with atomic `[MIN_BASE, MAX_END)` prefilter and sorted `O(log n)` lookup + per-class free lists, cap 1024 chunks)
5. `x-bitmap` (64 KiB pages, 4096-bit inline bitmap, `UnsafeCell` + re-entrancy guard, cap 32 pages/class/thread, non-dereferencing `registry.rs` capped at 50% load factor)
6. `classical` (fallback on experiment null return, and sole route for `align > 16` up to `BIG_MAX`)

## Statistics (`src/stats.rs`)

`stats` is OFF by default (`note_alloc`, `note_dealloc`, `note_realloc` compile to no-ops; `heap_stats()` returns zeros). With `--features stats` (or `cfg(test)`), `LIVE_BYTES`, `LIVE_ALLOCS`, `TOTAL_ALLOCS`, and `TOTAL_DEALLOCS` use relaxed wrapping atomics without CAS loops. `Yimalloc::realloc` adjusts `LIVE_BYTES` via `note_realloc` even on the same-class fast path.
