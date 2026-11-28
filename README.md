# yimalloc — pure-Rust allocator

`yimalloc` is an experimental general-purpose allocator written entirely in Rust: no C sources, no `build.rs`, no `libc` crate, and no runtime dependency except the standard library. The crate does **not** install a global allocator for you; downstream crates declare the `#[global_allocator]` static themselves.

## Design overview

```text
  alloc(size, align) / dealloc(ptr, layout)
         |
         v
  class_for_layout(size, align, 16384)
         |
         +--> Some(c) : size <= 16384 & natural align covers `align`
         |       |
         |       v
         |    thread cache (`UnsafeCell<Tcache>`, const-init TLS, 0 locks / 0 div)
         |       | miss / over cap
         |       v
         |    CENTRAL[c] (cache-line padded Mutex: O(1) chain stack + page reclaim)
         |       | empty pages (`in_use == 0`) returned to System (1 kept per class)
         |       v
         |    std::alloc::System (64 KiB aligned pages)
         |
         +--> None : rounded size > 16384 (big-object path)
                 |
                 v
              16-slot thread-local `LargeCache` (<= 16 MiB) -> std::alloc::System
```

### Key engineering properties

- **Zero-overhead fast path:** `alloc_small` and `dealloc_small` touch only thread-local memory (`const`-initialized `UnsafeCell<Tcache>` with an explicit TLS exit guard on glibc Linux) — no atomics, no `RefCell` borrow checks, no page-header loads, and no runtime division.
- **Natural alignment routing:** `classical` pages place blocks of class `c` at `data_off >= class_align(c)` (`trailing_zeros` of `class_size(c)`), so over-aligned requests up to 16 KiB share the fast path via `class::class_for_layout`.
- **Automatic empty-page reclamation:** Excess flushed chains and thread-exit drains return blocks to their owning 64 KiB pages under `CENTRAL[c]`. Once `in_use == 0` (zero live or cached blocks), excess empty pages are returned via `System.dealloc`, cutting post-`free_all` RSS by ~95% (535.7 MB → 26.8 MB in `benches/rss.rs`).
- **Large-object reuse cache:** Allocations above 16 KiB route directly to `std::alloc::System` (with two-sub-bucket-per-power-of-two sizing in `16 KiB..1 MiB`) backed by a 16-slot thread-local cache up to 16 MiB.

## Quickstart

```toml
[dependencies]
yimalloc = { path = "../yimalloc" }
```

Install as `#[global_allocator]` in your binary:

```rust
#[global_allocator]
static A: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

## Feature flags

| Feature | Default? | Effect |
|---|---|---|
| `stats` | no | Compile in global counters (`heap_stats()`); off = max speed, on = observability. |
| `x-freelist` | no | Experimental mimalloc-style sharded free lists (highest precedence). |
| `x-transfer` | no | Placeholder alias to classical. |
| `x-slab` | no | Experimental snmalloc-style 64 KiB slabs with bitset free maps. |
| `x-arena` | no | Experimental talc-style arena (176 KiB chunks, capped at 1024 chunks). |
| `x-bitmap` | no | Experimental bitmap shards over 64 KiB pages (capped at 32 pages/class/thread). |
| `nightly` / `no-global` | no | Reserved / legacy no-op. |

## API

- `Yimalloc` / `Yimalloc::new()` — `const`-constructible `GlobalAlloc`.
- `with_allocator(f)` — runs `f` against the internal allocator instance.
- `benchmark_alloc(size, align)` / `benchmark_dealloc(p, size, align)` / `benchmark_realloc(p, old, align, new)` — direct allocator entry points.
- `heap_stats()` / `reset_stats()` — global operation/byte counters (active under `--features stats` or `cfg(test)`).
- `current_rss_bytes()` / `peak_rss_bytes()` — parses `VmRSS` / `VmHWM` from `/proc/self/status` on Linux.

## Benchmarks & verification

See [`BENCHMARKS.md`](BENCHMARKS.md) for complete measured comparisons against **glibc (`System`)**, **`mimalloc v3` (`libmimalloc.so.3`)**, and **`jemalloc` (`libjemalloc.so.2`)**, and [`docs/internals.md`](docs/internals.md) for internal invariants.

## License

Licensed under either Apache-2.0 or MIT at your option.
