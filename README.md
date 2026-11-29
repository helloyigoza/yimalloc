# yimalloc — Pure-Rust General-Purpose Allocator

`yimalloc` is a general-purpose memory allocator written in **100% pure Rust**: zero C sources, no `build.rs`, no `libc` crate dependency, and **zero external crates** (`[dependencies]` is empty). On Linux (`x86_64` and `aarch64`), it talks directly to the kernel VM via inline `asm!` (`mmap`, `munmap`, `madvise`, `mremap`, `getrandom`, and private `futex`), falling back cleanly to `std::alloc::System` on Windows, macOS, Miri, or `--features system-backing`. The only libc symbols it ever touches are the ones a `#[global_allocator]` or `LD_PRELOAD` library must use on a glibc target: `pthread_atfork` (fork handlers) and `__errno_location` (the `preload/` errno ABI).

Drop it into Rust as `#[global_allocator]` or link [`preload/`](preload/) into C/C++ binaries via `LD_PRELOAD` or static `.a` linking.

---

## Why `yimalloc`?

1. **Zero external dependencies & single-crate simplicity**
   - Builds anywhere with standard `cargo`, zero native toolchain requirements (`no build.rs`, `no libc`), MSRV `1.80`, dual-licensed `MIT OR Apache-2.0`.
   - Zero global telemetry overhead by default (`stats` and `hardening` compile completely out when disabled).

2. **Fast lock-free local cache on both standard & over-aligned allocations**
   - `const`-initialized thread-local `UnsafeCell<Tcache>` handles small classes (`16 B ..= 16 KiB`) with zero locks, zero atomics, zero division, and zero page-header loads on the fast path.
   - Because small buckets align blocks naturally up to `16 KiB` (`data_off = align_up(size_of::<PageFull>(), class_align(c))`; `PageFull` is 64 B — `PageHdr` 16 B + `PageMeta` 48 B — or 576 B with `hardening`'s 64 × 8 B `alloc_bits`), over-aligned allocations (`align = 64..1024 B`) take the **exact same TLS fast path** as regular `16 B` allocations (`3.74–6.52 ns/op` vs `8.88–14.15 ns/op` in `glibc`, `mimalloc`, and `jemalloc`).

3. **Built for multithreaded scaling & cross-thread producer-consumer workloads**
   - `TRANSFER[c]` uses 4 cache-line-isolated lock-free Vyukov bounded MPMC rings (`TRANSFER_RING_CAP = 16`) with nibble-swapped slot indexing (`ring_slot_idx`) to prevent adjacent-slot false sharing.
   - On AMD Ryzen 9 9950X (`taskset -c 0-7`), `yimalloc` reaches **924.4 Mops/s** at 8 threads (`scratch`, vs `mimalloc v3.7.1` `550.5`, `mimalloc v3.2.8` `569.7`, `jemalloc` `450.2`, `glibc` `221.3`), **204.5 Mops/s** on Rust producer-consumer (`procon`, **4.3x faster** than `mimalloc v3.7.1`, **11.7x** than `glibc`), and leads every tested allocator on cross-thread C `c_xmalloc` (**129.1 Mops/s** static / **112.4 Mops/s** `LD_PRELOAD` vs `90.3 / 85.6 Mops/s` on `mimalloc v3.7.1`).

4. **Automatic memory reclamation without purge-delay tuning**
   - Empty 64 KiB pages, whole 2 MiB `SmallSegmentPool` segments (32 × 64 KiB slices each), and 4 KiB-granule `LargeSegmentPool` runs eagerly decommit via `MADV_DONTNEED` and `munmap`; `yimalloc::purge()` additionally drains the central free lists and the global large-bin cache before advising the warm OS-level pools on demand (see the `purge()` entry under [API & Further Reading](#api--further-reading)).
   - Under the 200k-block (`392.2 MiB` live peak) `rss` benchmark, `yimalloc` drops from `440.7 MiB` peak to **`22.5 MiB`** on `free_all` with **zero environment flags**—while default `glibc` (`397.6 MiB`), `mimalloc v3.2.8` (`441.0 MiB`), `mimalloc v3.7.1` (`448.9 MiB`), and `jemalloc` (`350.7 MiB`) keep memory mapped until tuned with `MIMALLOC_PURGE_DELAY=0` or `dirty_decay_ms:0`. That `22.5 MiB` is a *measured* post-`free_all` RSS, not the sum of the caches: the four bounded small-object caches account for ≈`15.2 MiB` statically (arithmetic in [`docs/internals.md`](docs/internals.md)), and the difference is mostly the 16 MiB (`MAX_WARM_LARGE_GRANULES` × 4 KiB) dirty reservoir plus page-table/allocator overhead.

5. **Fork-safe, sanitizer-verified, and opt-in hardened**
   - Custom futex-backed `ForkMutex` + `pthread_atfork` hooks keep C/C++ `fork()` safe under concurrent threads, preserving `EINVAL`/`ENOMEM` `errno` semantics.
   - Verified clean under **Miri**, **AddressSanitizer**, and **ThreadSanitizer** (`-Z build-std`) in the runs recorded in [`TEST_RESULTS.md`](TEST_RESULTS.md) §3. Those runs are **pre-change**: they predate the 0.1.1 `src/` edits and are not claimed to cover the current tree.
   - `--features hardening` enables an atomic per-page `alloc_bits` bitmap (catching immediate, `A->B->A` non-consecutive, `16 B`, and cross-thread double frees), XOR-encoded freelist/chain pointers, `0xDF` poisoning of the freed payload (bytes `16..bsize` only, and never for the `16 B` class), and `PROT_NONE` guard pages around standalone `mmap` regions.

### Honest Trade-Offs (When Another Allocator Fits Better)

- **Large uncached churn (`> 4 MiB`):** To keep per-thread memory hoarding strictly bounded, `Tcache.large` caches at most `8` slots / `4 MiB`; the shared 12-bin `LargeBins` cache covers `(16 KiB ..= 1 MiB]` objects (`LARGE_POOL_MAX = 1 MiB`) with a `LARGE_BIN_MAX_BYTES = 8 MiB` total byte cap. Workloads pinning `> 4 MiB` of varying-size buffers (`8 MiB` blocks or randomized `mixed_live_32`) fall back to standalone kernel `mmap` + `MADV_DONTNEED` (anything above `1 MiB` is never pooled) (`3.3–10.1 us/op` vs `0.66–0.91 us/op` in `mimalloc v3.7.1`).
- **C `LD_PRELOAD` raw throughput vs `mimalloc v3.7.1`:** On C-ABI-heavy `c_threadtest` (`1621–1939` vs `1212–1289 Mops/s`), `c_larson` (`1104` vs `563`), and `c_mixed_cabi` (`156` vs `86`), `mimalloc v3.7.1` leads due to headerless-vs-C-ABI dispatch (`SEG_BITMAP` + `LARGE_MAP`) when invoked via `malloc`/`free` rather than Rust `GlobalAlloc`.

---

## Headline Benchmarks (Ryzen 9 9950X, `taskset -c 0-7`)

Full tables across all 9 Rust suites, ISA targets (`baseline` / `x86-64-v3` / `native`), RSS configs, `hardening`/`stats` costs, and C `staticlib`/`LD_PRELOAD` runs are in [`BENCHMARKS.md`](BENCHMARKS.md).

| Benchmark | `yimalloc` | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3+SIMD`) | `jemalloc 5.3` |
|---|---:|---:|---:|---:|---:|
| `alloc_churn` `16 B` (`align=16`, lower is better) | **3.89 ns** | 5.97 ns | 5.63 ns | 7.01 ns | 9.27 ns |
| `alloc_churn` `64 B` (`align=16`, lower is better) | **4.03 ns** | 6.35 ns | 7.81 ns | 7.31 ns | 7.58 ns |
| `alloc_churn` `1024 B` (`v3` / `base`, lower is better) | **4.36** / 6.24 ns | 10.47 ns | 8.34 ns | 8.92 ns | 7.42 ns |
| `alloc_churn_aligned` `64 B` (`native` / `base`) | **4.32** / 4.80 ns | 13.74 ns | 7.04 ns | 8.88 ns | 11.20 ns |
| `mixed` `short` / `mixed` (`native` / `base`, ns/op) | **11.07 / 13.53 ns** *(16.16 / 22.70)* | 17.05 / 39.31 ns | 106.83 / 87.52 ns | 67.55 / 68.55 ns | 63.87 / 73.78 ns |
| `multithread` `scratch` `8T` (Mops/s, higher is better) | **924.42** | 221.34 | 569.66 | 550.46 | 450.23 |
| `procon` 8T cross-thread Rust (Mops/s, higher is better) | **204.45** | 17.51 | 87.57 | 47.01 | 83.42 |
| `rss` `free_all` after `392 MiB` peak (default env, MiB) | **22.5 MiB** | 397.6 MiB | 441.0 MiB | 448.9 MiB | 350.7 MiB |
| `c_xmalloc` 8T cross-thread C (`static_v3` / `preload_v3`, Mops/s) | **129.13 / 112.39** | 5.67 | 62.24 | 90.34 / 85.64 | 58.61 |
| `c_threadtest` 8T C (`static_base` / `preload_ie+v3`, Mops/s) | 1289.32 / 1212.47 | 308.15 | 1191.76 | **1939.02 / 1620.99** | 1250.88 |

---

## Architecture Overview

```text
  alloc(size, align) / dealloc(ptr, layout)
         |
         v
  class_for_layout(size, align, 16384)
         |
         +--> Some(c) : rounded size <= 16384 & natural align covers `align`
         |       |
         |       v
         |    thread cache (`UnsafeCell<Tcache>`, const-init TLS, 0 locks / 0 div)
         |       | miss / over cap
         |       v
         |    TRANSFER[c] (4 shards, Vyukov MPMC rings, 16 x 16 B slots each)
         |       | full / empty
         |       v
         |    CENTRAL[c] (ForkMutex: O(1) chain stack, max 2 chains + page reclaim)
         |       | empty 64 KiB slices
         |       v
         |    os::SmallSegmentPool (2 MiB segments = 32 x 64 KiB, MADV_DONTNEED + unmap) / System fallback
         |
         +--> None : rounded size > 16384 (big-object path)
                 |
                 v
              Tcache.large (up to 8 slots / 4 MiB, disabled under `hardening`)
                 | miss / > 4 MiB
                 v
              os::LargeBins (12 buckets, LARGE_POOL_MAX = 1 MiB served, 8 MiB total cap)
                 -> standalone mmap / mremap (+ PROT_NONE guards if `hardening`)
```

---

## Quickstart

### Rust (`#[global_allocator]`)

Add `yimalloc` to your `Cargo.toml`:

```toml
[dependencies]
yimalloc = "0.1"
# Or from source:
# yimalloc = { path = "../yimalloc" }
```

Declare the global allocator once in your binary crate (with opt-in hardening if desired, e.g. `features = ["hardening"]`):

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

For Ryzen/Haswell+ (`AVX2`, `BMI1`, `BMI2`, `LZCNT`) deployments, compiling with `RUSTFLAGS="-C target-cpu=x86-64-v3"` accelerates `128..1024 B` churn (`4.08–4.75 ns`) and `mixed` workloads (`14.97 ns` `v3`, `13.53 ns` `native`).

### C / C++ Drop-in (`preload/`)

Build `libyimalloc_preload.so` (`LD_PRELOAD`) and `libyimalloc_preload.a` (`staticlib`):

```bash
cargo build --manifest-path preload/Cargo.toml --release

# Dynamic interposition:
LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so ./your_app

# Static linking (eliminates PLT jumps and global-dynamic TLS __tls_get_addr):
gcc -O3 app.c $PWD/preload/target/release/libyimalloc_preload.a -lpthread -ldl -lm
```

**Packaging note — where the C symbols actually live.** The crates.io tarball ships `src/cabi.rs` but **no** `preload/` (`preload/Cargo.toml` is `publish = false`):

- Rust consumers enabling `c-abi` get the Rust-callable `yimalloc::cabi::yi_c_*` entry points (`yi_c_malloc`, `yi_c_calloc`, `yi_c_free`, `yi_c_realloc`, `yi_c_reallocarray`, `yi_c_posix_memalign`, `yi_c_aligned_alloc`, `yi_c_malloc_aligned`, `yi_c_valloc`, `yi_c_pvalloc`, `yi_c_malloc_usable_size`, `yi_c_malloc_trim`). `src/cabi.rs` contains no `#[no_mangle]`, so these are **not** unmangled C symbols and cannot be interposed or called as libc `malloc`.
- The standard C names (`malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`) plus the C-only convenience exports `free_sized`, `free_aligned_sized`, `_ZdlPv`, `_ZdaPv`, `_ZdlPvm`, `_ZdaPvm`, and `malloc_trim` ship **only** when building `preload/` from a repository checkout: `cargo build --release --manifest-path preload/Cargo.toml` produces `preload/target/release/libyimalloc_preload.so` (and `.a`), used as `LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so ./your_app`.
- Those seven convenience symbols are **not** in the crates.io tarball; only the `yi_c_*` Rust API above ships there.

---

## Feature Flags

| Feature | Default? | Effect |
|---|---|---|
| `stats` | no | Enables global atomic counters (`heap_stats()`, `reset_stats()`). |
| `hardening` | no | Per-page atomic `alloc_bits` double-free bitmap (`A->B->A` & cross-thread), XOR freelist/chain masking, `0xDF` poisoning of bytes `16..bsize`, disabled `Tcache.large`, `PROT_NONE` guard pages on standalone mappings. |
| `c-abi` | no | Pure-Rust Rust-callable `yi_c_*` C allocator entry points via 48-bit VA `SEG_BITMAP` + `LARGE_MAP` (no `#[no_mangle]`; preload wrappers are repo-only). |
| `system-backing` | no | Routes every VM operation straight to `std::alloc::System` (there is no separate large cache on this path). |
| `x-freelist` / `x-slab` / `x-arena` / `x-bitmap` / `x-transfer` | no | Experimental small-allocator routes kept behind feature gates (`x-bitmap` includes thread-exit page abandon/reclaim; `x-transfer` is a 22-line alias that forwards to `classical`). |

## API & Further Reading

- `Yimalloc` / `Yimalloc::new()` — `const`-constructible `GlobalAlloc`. The library never installs itself as the process global allocator; only `examples/global_smoke.rs` and `tests/global_alloc.rs` opt in with `#[global_allocator]`.
- `with_allocator(f)` — thin passthrough kept for API compatibility (the allocator is a stateless ZST; internals are process-global).
- `purge() -> usize` — drains caches from the highest level down, each stage before the OS advice that reclaims what it frees: (1) `classical::purge_central` unmaps every retained `Central::empty_page`; (2) `os::purge_large_bins` drains all 12 `LARGE_BINS_GLOBAL` buckets (8 MiB warm cap) back through the warm pool; (3) `os::purge_warm_pools` issues `MADV_DONTNEED` for `SmallSegmentPool` dirty free slices and fully-free `LargeSegmentPool` granules. It does **not** drain the `TRANSFER` rings, per-thread `Tcache` bins/spares, `Tcache.large`, any experimental module's state, one fully-empty hysteresis segment per OS pool, or standalone huge `mmap`s (already returned at `free`), so one call may return less than the process's total cached bytes; a second call normally returns 0. The return value is an upper bound, not an RSS measurement: stage 2's blocks are advised by stage 3 in the same call, so their bytes can be counted twice (`src/lib.rs::purge`).
- **Documentation of the 2026-11 audit and fixes:** [`docs/audit-verification.md`](docs/audit-verification.md) (claim-by-claim verdicts against `c961951`) and [`docs/remediation-report.md`](docs/remediation-report.md) (what changed, gates, residual risks). Measured results: `BENCHMARKS.md` §"Measured 2026-11-28".
- `install_fork_handlers()` / `fork_handlers_installed()` — idempotent `pthread_atfork` registration and its status. On Linux the crate registers handlers automatically from a `.init_array` process constructor and lazily from `classical::try_arm`, `big_alloc`, and `big_alloc_zeroed`, so `#[global_allocator]` users need no setup; this API covers static links where the constructor object is dropped. A re-entrant (same-thread) call from inside `pthread_atfork` returns `false` immediately; a competing thread waits (bounded spin, then `yield_now`) until installation completes rather than running unregistered.
- `benchmark_alloc(size, align)` / `unsafe benchmark_dealloc(p, size, align)` / `unsafe benchmark_realloc(p, old, align, new)` — direct allocator entry points.
- `cabi::yi_c_*` (`--features c-abi`) — unsized C-ABI primitives powering [`preload/`](preload/); includes `yi_c_malloc_trim`.
- [`preload/`](preload/) also exports `malloc_trim(pad)` (returns 1 when `purge()` released memory, 0 otherwise), C23 `free_sized`/`free_aligned_sized`, and sized C++ `operator delete` — **repository builds only; none of these are in the crates.io tarball** (see the packaging note under *C / C++ Drop-in*).
- `heap_stats()` / `reset_stats()` — global operation/byte counters (active under `--features stats` or `cfg(test)`).
- `current_rss_bytes()` / `peak_rss_bytes()` — parses `VmRSS` / `VmHWM` from `/proc/self/status` on Linux.
- [`BENCHMARKS.md`](BENCHMARKS.md) — complete Rust + C + RSS benchmark suite results, plus methodology caveats.
- [`TEST_RESULTS.md`](TEST_RESULTS.md) — lint, unit/integration matrix, C smoke tests, and (pre-change, clearly labelled) Miri/ASan/TSan runs.
- [`docs/internals.md`](docs/internals.md) — internal page/segment/locking invariants and feature precedence.
- [`docs/limitations.md`](docs/limitations.md) — known limitations and threat model.
- [`.github/workflows/ci.yml`](.github/workflows/ci.yml) — fmt, clippy `-D warnings`, 12-configuration test matrix, release/hardening, MSRV 1.80, `preload` build + C smoke test, `cargo package`.

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
