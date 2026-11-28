# yimalloc — pure-Rust allocator

`yimalloc` is a general-purpose allocator written entirely in Rust: no C sources, no `build.rs`, no `libc` crate, and zero external crate dependencies. On Linux (`x86_64` and `aarch64`), it talks directly to the kernel VM (`mmap`/`munmap`/`madvise`/`mremap` via inline `asm!`), falling back to `std::alloc::System` on other targets, Miri, or `--features system-backing`. The library crate does **not** install a global allocator for you; downstream crates declare the `#[global_allocator]` static themselves (or use `preload/` for C/C++ binaries).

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
         |    TRANSFER[c] (4-shard lock-free Vyukov bounded MPMC rings)
         |       | full / empty
         |       v
         |    CENTRAL[c] (Mutex: O(1) chain stack, max 2 chains + page reclaim)
         |       | empty 64 KiB slices
         |       v
         |    os::SmallSegmentPool (2 MiB segments, MADV_DONTNEED + unmap) / System fallback
         |
         +--> None : rounded size > 16384 (big-object path)
                 |
                 v
              os::LargeBins (12 buckets <= 1 MiB over LargeSegmentPool)
                 -> standalone mmap/mremap (+ PROT_NONE guards if `hardening`)
```

### Key engineering properties

- **Zero-overhead fast path:** `alloc_small` and `dealloc_small` touch only thread-local memory (`const`-initialized `UnsafeCell<Tcache>` with a two-list `head`/`spare` split for O(1) batch transfer/flush and a TLS exit guard) — no atomics, no `RefCell` borrow checks, no page-header loads, and no runtime division.
- **Natural alignment routing:** `classical` pages place blocks of class `c` at `data_off = align_up(size_of::<PageFull>(), class_align(c))`, so over-aligned requests up to 16 KiB share the fast path via `class::class_for_layout`.
- **Direct OS VM pooling & eager reclamation (`src/os.rs`):** 64 KiB small pages carve out of 2 MiB `mmap` segments (`SmallSegmentPool`) and `(16 KiB..=1 MiB]` objects pool inside 4 KiB-granule segments (`LargeBins` + `LargeSegmentPool`) with `madvise(MADV_DONTNEED)` decommit, full-segment `munmap`, and in-place realloc extension.
- **Lock-free cross-thread handoff:** `TRANSFER[c]` uses 4 cache-line padded lock-free Vyukov bounded MPMC rings (`TRANSFER_RING_CAP = 16`), decoupling producer-consumer handoffs from `CENTRAL[c]`.
- **Optional hardening & C ABI:** `--features hardening` adds XOR freelist masking, release pointer/class checks, immediate double-free panics, `0xDF` poisoning, and `PROT_NONE` guard pages. `--features c-abi` adds O(1) headerless C `malloc`/`free`/`realloc`/`malloc_usable_size` support via `SEG_BITMAP` + `LARGE_MAP`.

## Quickstart

### Rust (`#[global_allocator]`)

```toml
[dependencies]
yimalloc = { path = "../yimalloc" }
```

Install as `#[global_allocator]` in your binary:

```rust
#[global_allocator]
static A: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

### C / C++ drop-in (`preload/`)

Build `libyimalloc_preload.so` (`LD_PRELOAD`) and `libyimalloc_preload.a` (`staticlib`):

```bash
cargo build --manifest-path preload/Cargo.toml --release
# Dynamic interposition:
LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so ./your_app
# Or link statically to eliminate PLT and global-dynamic TLS (__tls_get_addr) overhead:
gcc -O3 app.c $PWD/preload/target/release/libyimalloc_preload.a -lpthread -ldl -lm
```

*(Optional ISA tuning: default builds stay portable `x86-64`, while targeting `-C target-cpu=x86-64-v3` on Haswell/Zen 3+ CPUs improves hot churn paths further.)*

## Feature flags

| Feature | Default? | Effect |
|---|---|---|
| `stats` | no | Compile in global counters (`heap_stats()`); off = max speed, on = observability. |
| `hardening` | no | XOR freelist masking, release validation, double-free panics, `0xDF` poison, `PROT_NONE` guards. |
| `c-abi` | no | Pure-Rust `yi_c_*` C allocator symbols with headerless small-block `SEG_BITMAP` + `LARGE_MAP`. |
| `system-backing` | no | Route VM backing through `std::alloc::System` + `LargeCache` instead of direct Linux syscalls. |
| `x-freelist` | no | Experimental mimalloc-style sharded free lists (highest precedence). |
| `x-transfer` | no | Placeholder alias to classical. |
| `x-slab` | no | Experimental snmalloc-style 64 KiB slabs with bitset free maps. |
| `x-arena` | no | Experimental talc-style arena (176 KiB chunks, capped at 1024 chunks). |
| `x-bitmap` | no | Experimental bitmap shards over 64 KiB pages (capped at 32 pages/class/thread). |
| `nightly` / `no-global` | no | Reserved / legacy no-op. |

## API

- `Yimalloc` / `Yimalloc::new()` — `const`-constructible `GlobalAlloc`.
- `with_allocator(f)` — runs `f` against the internal allocator instance.
- `benchmark_alloc(size, align)` / `unsafe benchmark_dealloc(p, size, align)` / `unsafe benchmark_realloc(p, old, align, new)` — direct allocator entry points.
- `cabi::yi_c_*` (`--features c-abi`) — unsized C-ABI primitives powering `preload/`.
- `heap_stats()` / `reset_stats()` — global operation/byte counters (active under `--features stats` or `cfg(test)`).
- `current_rss_bytes()` / `peak_rss_bytes()` — parses `VmRSS` / `VmHWM` from `/proc/self/status` on Linux.

## Benchmarks & verification

See [`BENCHMARKS.md`](BENCHMARKS.md) for measured comparisons against **glibc**, **`mimalloc v3.2.8`**, and **`jemalloc`** (including C `staticlib` vs `LD_PRELOAD` and `x86-64-v3` ISA experiments), [`TEST_RESULTS.md`](TEST_RESULTS.md) for unit, Miri, ASan, TSan, and concurrency model-check runs, and [`docs/internals.md`](docs/internals.md) for internal invariants.

## License

Licensed under either Apache-2.0 or MIT at your option.
