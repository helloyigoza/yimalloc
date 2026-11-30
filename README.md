# yimalloc (`0.2.0`) — Pure-Rust General-Purpose Allocator

`yimalloc` is a general-purpose memory allocator written in **100% pure Rust**: zero C sources, no `build.rs`, no `libc` crate dependency, and **zero external crates** (`[dependencies]` and `[dev-dependencies]` are both empty). On Linux (`x86_64` and `aarch64`), it talks directly to the kernel VM via inline `asm!` (`mmap`, `munmap`, `madvise`, `mremap`, `getrandom`, and private `futex`), falling back cleanly to `std::alloc::System` on Windows, macOS, Miri, or `--features system-backing`. The only libc symbols it ever touches are `pthread_atfork` (fork handlers) and `__errno_location` (the `preload/` errno ABI).

Drop it into Rust as `#[global_allocator]` or link [`preload/`](preload/) into C/C++ binaries via `LD_PRELOAD` or static `.a` linking (**29 exported symbols**, including C23 sized frees and C++17 aligned `new`/`delete`).

---

## Why `yimalloc` (`0.2.0`)?

1. **Zero external dependencies & single-crate simplicity**
   - Builds anywhere with standard `cargo`, zero native toolchain requirements (`no build.rs`, `no libc`), MSRV `1.80`, dual-licensed `MIT OR Apache-2.0`.
   - Zero global telemetry or hardening overhead by default (`stats` and `hardening` compile completely out when disabled).

2. **Fast lock-free local cache on both standard & over-aligned allocations**
   - `const`-initialized thread-local `UnsafeCell<Tcache>` handles **`36` geometric small classes (`<= 16 KiB`)** (`44` total classes, indexed via a **`256 B SMALL_LUT`**) with out-of-line slice-0 `PageFull` metadata and zero locks, atomics, or integer division on the fast path.
   - Because small buckets align blocks naturally up to `16 KiB`, over-aligned allocations (`align = 64..1024 B`) take the **exact same TLS fast path** as regular `16 B` allocations (`~14–15 ns/op` on a 2.30 GHz Xeon VM vs `27–157 ns/op` in `glibc 2.39`; `3.74–6.52 ns/op` on Ryzen 9 9950X vs `8.88–14.15 ns/op` in rivals).

3. **Scalable multithreading + sharded large bins & `HugeCache` (`1..8 MiB`)**
   - `TRANSFER[c]` uses cache-line-isolated lock-free Vyukov bounded MPMC rings with nibble-swapped slot indexing to avoid false sharing.
   - `v0.2.0` adds per-bin sharded **`LARGE_BINS_ARR`** (up to **48 MiB** sharded pool capacity) with lock-free `LargeSeg` granule-0 metadata, **`HugeCache` (`1..8 MiB` with `200 ms` coarse decay)**, **`LA57` radix `SEG_BITMAP`**, and sharded **`LARGE_MAP` shrinking (`purge_shards()`)**.
   - On the 2-vCPU Intel Xeon @ 2.30 GHz VM (`v0.2.0`), `yimalloc` achieves a **`1.766x`** overall geomean speedup vs **`glibc 2.39`** and **`1.257x`** vs **`libmimalloc 2.1.2`** across 32 benchmark medians (`1.621x` faster on `procon`, `1.277x` on `multithread`, `2.005x` near-linear 2T scratch scaling). On Host A (Ryzen 9 9950X, `0.1.x`), `yimalloc` reached **924.4 Mops/s** at 8 threads.

4. **Aggressive idle-RSS reclamation (`2.14 MiB` after purge) & 256 KiB `Tcache` budget**
   - `v0.2.0` enforces a **256 KiB per-thread `Tcache` byte budget**, `HugeCache` coarse decay, `max_runs` / `empty_segs` pool hysteresis, and `LARGE_MAP::purge_shards()`.
   - On the 12-thread mixed-churn idle-RSS stress test (`2026-11-30`), `yimalloc 0.2.0` peaks at **`248.45 MiB` `VmHWM`** (below `glibc 2.39`'s `296.09 MiB` and `libmimalloc 2.1.2`'s `323.06 MiB`), releases **`38.50 MiB`** immediately on explicit `purge()`, drops to `44.29 MiB` after thread join, and returns to **`2.14 MiB`** final RSS (`2.82 MiB` `glibc 2.39`, `1.45 MiB` `libmimalloc 2.1.2`) — a **19.3x** reduction from `0.1.0` (`41.30 MiB`) and **10.8x** from `0.1.1` (`23.11 MiB`).

5. **Fork-safe, Miri/ASan/TSan-verified, and opt-in hardened**
   - Custom futex-backed `ForkMutex` + `.init_array` & `pthread_atfork` hooks keep C/C++ `fork()` safe and reseed hardening cookies in the child.
   - Current `0.2.0` tree is verified cleanly under **Miri** (`36/36` default lib, `37/38` hardening lib, integration suites), **ASan** (`15/15` binaries, `159` tests), **TSan** (`-Zbuild-std`, `9/9` binaries, `90` tests), **21 Cargo matrix configs**, `660k`-op **`fuzz_diff`**, and `29`-symbol C/C++17 **`preload`** smokes ([`TEST_RESULTS.md`](TEST_RESULTS.md) §6).
   - `--features hardening` adds SplitMix64/Murmur3 XOR link obfuscation, atomic per-page `alloc_bits` double-free bitmaps, `STRIDE_RECIP` fast slot division, `0xDF` payload poisoning **checked on reuse (`check_uaf_poison`)**, `PROT_NONE` guard pages, and `!hardening` feature precedence.

### Honest Trade-Offs (When Another Allocator Fits Better)

- **Large uncached churn (`> 8 MiB`):** `0.2.0` extends pooled/cached reuse up to `8 MiB` (`HugeCache`), but blocks above `8 MiB` still hit standalone kernel `mmap` + `munmap` (~`28.6 us` vs `25.8 us` in `glibc 2.39`, `0.90x` on Host B) to avoid hoarding multi-megabyte arenas indefinitely.
- **Single-threaded tiny `Vec`/`Box` app loops vs `libmimalloc 2.1.2`:** Across 7 pure-Rust apps on Host B (`2026-11-30`), `yimalloc 0.2.0` beats `glibc 2.39` cleanly (`142.67 ms` vs `175.04 ms`, **`1.215x`** geomean), while trailing `libmimalloc 2.1.2` slightly overall (`132.30 ms`, `0.945x`) due to `vec_churn` (`0.705x`) while winning multithreaded `threads_reduce` (`3.70 ms` vs `5.53 ms`, **`1.495x`**).

---

## Headline Benchmarks

Full cross-host tables (`BENCHMARKS.md`), methodology, and logs are in [`BENCHMARKS.md`](BENCHMARKS.md) and [`docs/environment.md`](docs/environment.md).

### Platform B — `v0.2.0` on 2-vCPU Intel Xeon @ 2.30 GHz (`2026-11-30`)

| Benchmark | `yimalloc v0.2.0` | `libmimalloc 2.1.2` | `glibc 2.39` | `ym` vs rival |
|---|---:|---:|---:|---:|
| Overall 32-bench geomean | baseline | — | — | **`1.257x` vs mi / `1.766x` vs glibc** |
| `alloc_churn` `16–1024 B` + aligned (`10` rows geomean) | `14.76–15.78 ns` | `13.16–19.23 ns` | `23.92–156.58 ns` | **`1.016x` vs mi / `1.996x` vs glibc** |
| `micro` `16–1024 B` + aligned (`5` rows geomean) | `13.93–14.18 ns` | `16.48–26.00 ns` | `20.99–27.44 ns` | **`1.481x` vs mi / `1.665x` vs glibc** |
| `mixed` (`short` / `long` / `mixed` geomean) | `40.2 / 43.4 / 77.7 ns` | `102.2 / 55.9 / 102.8 ns` | `44.8 / 72.6 / 143.8 ns` | **`1.630x` vs mi / `1.722x` vs glibc** |
| `multithread` `scratch` `2T` / `cross_thread_free` `2T` | `124.8 / 12.96 Mops/s` | `117.1 / 7.82 Mops/s` | `43.0 / 4.20 Mops/s` | **`1.277x` vs mi / `2.590x` vs glibc** |
| `procon` (`procon` / `larson` / `vec_grow`, `2T`) | `36.3 / 56.7 / 44.4 Mops/s` | `17.1 / 46.3 / 27.2 Mops/s` | `4.5 / 27.1 / 15.8 Mops/s` | **`1.621x` vs mi / `3.729x` vs glibc** |
| 12-thread idle-RSS (`peak HWM` / `after join` / `final`) | `248.5 / 44.3 / 2.14 MiB` | `323.1 / 321.9 / 1.45 MiB` | `296.1 / 2.82 / 2.82 MiB` | Lowest peak HWM; **-74.6 MiB vs mi** |
| 7-app pure-Rust total (`threads_reduce` 2T) | `142.67 ms` (**`3.70 ms`**) | **`132.30 ms`** (`5.53 ms`) | `175.04 ms` (`4.53 ms`) | **`1.215x` vs glibc** / `0.945x` vs mi |
| C-ABI `LD_PRELOAD` (`64 B` / `64 KiB` / `256 KiB`) | `21.1 / 45.9 / 48.9 ns` | `25.5 / 30.8 / 291.2 ns` | `21.3 / 47.1 / 199.6 ns` | **`5.957x` vs mi / `4.083x` vs glibc at `256 KiB`** |

### Platform A — Historical `0.1.x` Headline on AMD Ryzen 9 9950X (`8` vCPUs, `taskset -c 0-7`)

| Benchmark | `yimalloc` (`0.1.x`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3+SIMD`) | `jemalloc 5.3` |
|---|---:|---:|---:|---:|---:|
| `alloc_churn` `16 B` / `64 B` (`align=16`) | **3.89 / 4.03 ns** | 5.97 / 6.35 ns | 5.63 / 7.81 ns | 7.01 / 7.31 ns | 9.27 / 7.58 ns |
| `alloc_churn_aligned` `64 B` (`native` / `base`) | **4.32** / 4.80 ns | 13.74 ns | 7.04 ns | 8.88 ns | 11.20 ns |
| `multithread` `scratch` `8T` (Mops/s, higher is better) | **924.42** | 221.34 | 569.66 | 550.46 | 450.23 |
| `procon` 8T cross-thread Rust (Mops/s) | **204.45** | 17.51 | 87.57 | 47.01 | 83.42 |
| `c_xmalloc` 8T cross-thread C (`static_v3` / `preload_v3`) | **129.13 / 112.39** | 5.67 | 62.24 | 90.34 / 85.64 | 58.61 |

---

## Architecture Overview (`v0.2.0`)

```text
  alloc(size, align) / dealloc(ptr, layout)
         |
         v
  class_for_layout(size, align, 16384)  [256 B SMALL_LUT, 36 geometric small / 44 total]
         |
         +--> Some(c) : <= 16 KiB & natural align covers `align`
         |       |
         |       v
         |    thread cache (`UnsafeCell<Tcache>`, 256 KiB per-thread budget, 0 locks / 0 div)
         |       | miss / over budget
         |       v
         |    TRANSFER[c] (sharded Vyukov MPMC rings, nibble-swapped slots)
         |       | full / empty
         |       v
         |    CENTRAL[c] (ForkMutex, out-of-line slice-0 `PageFull`, `STRIDE_RECIP`, `check_uaf_poison`)
         |       | empty 64 KiB slices
         |       v
         |    os::SmallSegmentPool (`empty_segs` hysteresis, MADV_DONTNEED + unmap) / System fallback
         |
         +--> None : rounded size > 16384 (big-object path)
                 |
                 v
              Tcache.large (disabled under `hardening`)
                 | miss
                 v
              os::LARGE_BINS_ARR (48 MiB sharded bins, `(16 KiB..1 MiB]`, lock-free LargeSeg granule-0 meta)
                 |
                 +--> 1..8 MiB : os::HugeCache (200 ms coarse decay)
                 +--> > 8 MiB  : standalone mmap / mremap (+ PROT_NONE guards if `hardening`)
```

---

## Quickstart

### Rust (`#[global_allocator]`)

Add `yimalloc` to your `Cargo.toml`:

```toml
[dependencies]
yimalloc = "0.2"
# Or from source:
# yimalloc = { path = "../yimalloc" }
```

Declare the global allocator once in your binary crate (with opt-in hardening if desired, e.g. `features = ["hardening"]`):

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

For Ryzen/Haswell+ (`AVX2`, `BMI1`, `BMI2`, `LZCNT`) deployments, compiling with `RUSTFLAGS="-C target-cpu=x86-64-v3"` accelerates throughput across small/mixed loops.

### C / C++ Drop-in (`preload/`)

Build `libyimalloc_preload.so` (`LD_PRELOAD`) and `libyimalloc_preload.a` (`staticlib`):

```bash
cargo build --manifest-path preload/Cargo.toml --release

# Dynamic interposition:
LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so ./your_app

# Static linking (eliminates PLT jumps and global-dynamic TLS __tls_get_addr):
gcc -O3 app.c $PWD/preload/target/release/libyimalloc_preload.a -lpthread -ldl -lm
```

**Packaging note — where the C symbols actually live.** The crates.io tarball (`62` files) ships `src/cabi.rs` but **no** `preload/` (`preload/Cargo.toml` is `publish = false`):

- Rust consumers enabling `c-abi` get the Rust-callable `yimalloc::cabi::yi_c_*` entry points (`yi_c_malloc`, `yi_c_calloc`, `yi_c_free`, `yi_c_realloc`, `yi_c_reallocarray`, `yi_c_posix_memalign`, `yi_c_aligned_alloc`, `yi_c_malloc_aligned`, `yi_c_valloc`, `yi_c_pvalloc`, `yi_c_malloc_usable_size`, `yi_c_malloc_trim`). `src/cabi.rs` contains no `#[no_mangle]`, so these are **not** unmangled C symbols and cannot be interposed or called as libc `malloc`.
- Building `preload/` from source exports **`29` dynamic symbols** (`cargo build --release --manifest-path preload/Cargo.toml`): the 12 standard C names (`malloc`, `free`, `cfree`, `calloc`, `realloc`, `reallocarray`, `posix_memalign`, `aligned_alloc`, `memalign`, `valloc`, `pvalloc`, `malloc_usable_size`), `malloc_trim`, C23 `free_sized` / `free_aligned_sized`, and 14 C++14/17 `operator new` / `operator delete` overloads (including sized delete and `std::align_val_t` / `std::nothrow_t` aligned variants).

---

## Feature Flags

| Feature | Default? | Effect |
|---|---|---|
| `stats` | no | Enables global atomic counters (`heap_stats()`, `reset_stats()`). |
| `hardening` | no | SplitMix64/Murmur3 XOR link obfuscation with fork reseed, `STRIDE_RECIP` slot indexing, atomic `alloc_bits` double-free bitmap, `0xDF` payload poisoning checked via `check_uaf_poison`, `PROT_NONE` guard pages on standalone mappings, disabled `Tcache.large`, and `!hardening` precedence over `x-*` routes. |
| `c-abi` | no | Pure-Rust `yi_c_*` C allocator entry points via `LA57` radix `SEG_BITMAP` + sharded `LARGE_MAP` (no `#[no_mangle]`; preload wrappers are repo-only). |
| `system-backing` | no | Routes every VM operation straight to `std::alloc::System`. |
| `x-freelist` / `x-slab` / `x-arena` / `x-bitmap` / `x-transfer` | no | Experimental small-allocator routes kept behind feature gates when `!hardening` (`x-bitmap` includes thread-exit page abandon/reclaim; `x-transfer` forwards to `classical`). |

## API & Further Reading

- `Yimalloc` / `Yimalloc::new()` — `const`-constructible `GlobalAlloc`. The library never installs itself as the process global allocator; only `examples/global_smoke.rs` and `tests/global_alloc.rs` opt in with `#[global_allocator]`.
- `with_allocator(f)` — thin passthrough kept for API compatibility (the allocator is a stateless ZST; internals are process-global).
- `purge() -> usize` — drains caches from the highest level down before issuing OS advice: (1) `classical::purge_central`, (2) sharded `LARGE_BINS_ARR` (`48 MiB` pool), (3) `HugeCache` (`1..8 MiB`), (4) `cabi::purge_shards()` (`LARGE_MAP` shrink), and (5) `MADV_DONTNEED` over warm `SmallSegmentPool` / `LargeSegmentPool` runs.
- **Verification & audit reports:** [`docs/audit-verification.md`](docs/audit-verification.md) (baseline audit) and [`docs/remediation-report.md`](docs/remediation-report.md) (`0.1.0`, `0.1.1`, and `0.2.0` remediation & second-host report).
- `install_fork_handlers()` / `fork_handlers_installed()` — idempotent `.init_array` + lazy `pthread_atfork` registration (child processes reset fork mutexes and reseed hardening cookies).
- `benchmark_alloc(size, align)` / `unsafe benchmark_dealloc(p, size, align)` / `unsafe benchmark_realloc(p, old, align, new)` — direct allocator entry points.
- `cabi::yi_c_*` (`--features c-abi`) — unsized C-ABI primitives powering [`preload/`](preload/); includes `yi_c_malloc_trim`.
- [`preload/`](preload/) — 29 exported symbols (`cdylib` + `staticlib`, **repo-only**).
- `heap_stats()` / `reset_stats()` — global operation/byte counters (active under `--features stats` or `cfg(test)`).
- `current_rss_bytes()` / `peak_rss_bytes()` — parses `VmRSS` / `VmHWM` from `/proc/self/status` on Linux.
- [`BENCHMARKS.md`](BENCHMARKS.md) — Platform A (`9950X`, `0.1.x`) and Platform B (`2-vCPU Xeon VM`, `v0.2.0` vs `glibc 2.39` & `libmimalloc 2.1.2`) benchmarks.
- [`TEST_RESULTS.md`](TEST_RESULTS.md) — `0.1.x` logs (§1–§5) plus full `0.2.0` Miri, ASan, TSan, 21-config matrix, C/C++17 preload, fuzzer, and package results (§6).
- [`docs/internals.md`](docs/internals.md) — `v0.2.0` internal page/segment/locking invariants and feature precedence.
- [`docs/limitations.md`](docs/limitations.md) — known limitations, Miri interpreter bounds, and threat model.
- [`.github/workflows/ci.yml`](.github/workflows/ci.yml) — fmt, clippy `-D warnings`, test matrix, release/hardening, MSRV 1.80, `preload` build + smoke test, `cargo package`.

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
