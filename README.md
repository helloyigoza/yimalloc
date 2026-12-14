# yimalloc

**A pure-Rust general-purpose memory allocator — zero dependencies, direct Linux VM syscalls, and a lock-free thread-local fast path.**

`yimalloc` (`0.2.0`) is a drop-in `#[global_allocator]` for Rust and an `LD_PRELOAD` / static-link allocator for C and C++. It contains no C sources, no `build.rs`, no `libc` crate, and no external dependencies.

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

---

## Highlights

- **Zero external dependencies.** Standard `cargo`, no native toolchain requirements, MSRV `1.80`, dual-licensed `MIT OR Apache-2.0`.
- **Direct kernel interface on Linux.** Uses inline `asm!` for `mmap`, `munmap`, `madvise`, `mremap`, `getrandom`, and private `futex` on `x86_64` and `aarch64`. Falls back to `std::alloc::System` on Windows, macOS, Miri, or with `--features system-backing`.
- **Fast path for small and over-aligned allocations.** A `const`-initialized thread-local `UnsafeCell<Tcache>` serves 36 geometric small classes (`<= 16 KiB`) through a 256-byte `SMALL_LUT` — no locks, atomics, or integer division on the hot path. Over-aligned allocations (`align = 64..1024 B`) stay on this same TLS path.
- **Scalable multithreading.** Lock-free Vyukov bounded MPMC `TRANSFER` rings, a 48 MiB sharded `LARGE_BINS_ARR` pool, an `1..8 MiB` `HugeCache`, LA57 radix `SEG_BITMAP`, and sharded `LARGE_MAP` shrinking.
- **Aggressive RSS reclamation.** A 256 KiB per-thread `Tcache` budget, coarse `HugeCache` decay, pool hysteresis, and `purge()` drain and return idle memory.
- **Fork-safe and opt-in hardened.** Futex-backed `ForkMutex` with `.init_array` and `pthread_atfork` hooks; `--features hardening` adds XOR link obfuscation, double-free bitmaps, `0xDF` use-after-free poisoning checks, and `PROT_NONE` guard pages.
- **C/C++ ABI support.** [`preload/`](preload/) exports 29 symbols, including C23 sized frees and C++14/17 aligned `new`/`delete` overloads. The only libc symbols touched are `pthread_atfork` and `__errno_location` (the preload errno ABI).

---

## Performance Snapshot

Measured on the current `v0.2.0` tree against `std::alloc::System` (`glibc 2.41`) with `bash benches/run_all.sh --full` (default features, release profile: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`).

| Host / Toolchain | Value |
|---|---|
| CPU | AMD EPYC 9684X, **2 vCPUs** online, 1 thread/core, KVM |
| Memory / Caches | 8.3 GiB RAM, no swap / L1d 32 KiB, L1i 32 KiB, L2 1 MiB, L3 96 MiB |
| OS / Kernel | Debian 13 (trixie) / Linux `6.18.66-cloudflare-microvm-2026.12.2` |
| libc / Compiler | `glibc 2.41` / `rustc 1.100.1`, `cargo 1.100.1` (LLVM 23.1.5) |

**Overall:** `yimalloc` is **`1.783x` faster than `glibc 2.41`** across 32 benchmark metrics (geomean), winning **29 of 32** individual metrics.

### Scorecard by Suite

Values are geomean speedups over `glibc 2.41`; **above `1.0x` means `yimalloc` is faster**.

| Suite | Metrics | Geomean | Result |
|---|---:|---:|---|
| `alloc_churn` (`16..1024 B` + over-aligned) | 10 | **2.290x** | Faster |
| `micro` (`16/64/1024 B` + over-aligned) | 5 | **1.575x** | Faster |
| `mixed` (`short` / `long` / `mixed`) | 3 | **1.997x** | Faster |
| `large` (`64 KiB..8 MiB` + `mixed_live_32`) | 5 | 1.006x | Parity (3 wins, 2 losses) |
| `realloc` (`grow_shrink`, `fragmented_rotate`) | 2 | 0.901x | Mixed (1 win, 1 loss) |
| `multithread` (`1T`/`2T` scratch + cross-thread free) | 4 | **2.183x** | Faster |
| `procon` (`procon`, `larson`, `vec_grow`, `2T`) | 3 | **2.657x** | Faster |
| **Overall** | **32** | **1.783x** | **29 wins / 3 losses** |

### Selected Results

| Workload | `yimalloc` | `glibc 2.41` | Speedup |
|---|---:|---:|---:|
| `alloc_churn` 64 B (`align=16`) | 6.283 ns/op | 9.897 ns/op | **1.575x** |
| `alloc_churn` 1024 B (`align=16`) | 6.297 ns/op | 9.849 ns/op | **1.564x** |
| `alloc_churn_aligned` 256/256 | 6.352 ns/op | 56.007 ns/op | **8.817x** |
| `alloc_churn_aligned` 1024/1024 | 6.282 ns/op | 63.300 ns/op | **10.076x** |
| `mixed long` (`4096` live) | 15.696 ns/op | 34.097 ns/op | **2.172x** |
| `mixed mixed` (`4096` live) | 31.202 ns/op | 85.584 ns/op | **2.743x** |
| `multithread scratch` `2T` | 267.22 Mops/s | 97.49 Mops/s | **2.741x** |
| `multithread cross_thread_free` `2T` | 26.99 Mops/s | 13.30 Mops/s | **2.029x** |
| `procon` `2T` | 86.255 Mops/s | 16.375 Mops/s | **5.267x** |
| `large` 64 KiB | 45.806 ns/op | 56.607 ns/op | **1.236x** |
| `large` 8 MiB | 11,326.493 ns/op | 10,639.965 ns/op | 0.939x |
| `realloc grow_shrink` | 2,217.137 ns/op | 1,597.649 ns/op | 0.721x |

**Latency:** `p50` is timer-floor limited at `30 ns` for both allocators, while `p99` favors `yimalloc` (`40 ns` vs `50 ns` across tested sizes/modes). Extreme tails are noisier: a single `64 B hot` run recorded a `620 µs` max outlier for `yimalloc` versus `11 µs` for glibc.

**Memory:** `100k` random blocks (`196.09 MiB` live) peak at `217.23 MiB` RSS (`1.108x`), return to **`11.53 MiB`** on `free_all` (94.7% released), and settle at **`5.43 MiB`** after `post_blowout_purge`.

### Trade-Offs

- **Large uncached churn:** `8 MiB` is `0.939x` and `mixed_live_32` is `0.792x` versus glibc. Blocks above `8 MiB` use standalone `mmap`/`munmap` rather than retaining multi-megabyte arenas, trading throughput for lower idle RSS.
- **Cross-class realloc:** `grow_shrink` is `0.721x` versus glibc's in-place coalescing / `mremap` path.
- **Scope:** this host's run covered the in-tree Rust suites against `glibc 2.41` only. Historical results against `libmimalloc`/`jemalloc`, C-ABI `LD_PRELOAD`, pure-Rust apps, 12-thread idle RSS, and `hardening`/`stats` overheads are documented in [`BENCHMARKS.md`](BENCHMARKS.md).

Full per-case tables and methodology: [`BENCHMARKS.md`](BENCHMARKS.md#platform-c-v020-on-2-vcpu-amd-epyc-9684x-cloud-vm-2026-12-14).

---

## Architecture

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

### Rust

```toml
[dependencies]
yimalloc = "0.2"
```

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

Enable optional hardening with `features = ["hardening"]`. For Ryzen/Haswell+ (`AVX2`, `BMI1`, `BMI2`, `LZCNT`) deployments, `RUSTFLAGS="-C target-cpu=x86-64-v3"` accelerates small and mixed workloads.

### C / C++ (`preload/`)

```bash
cargo build --manifest-path preload/Cargo.toml --release

# Dynamic interposition:
LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so ./your_app

# Static linking (avoids PLT jumps and global-dynamic TLS __tls_get_addr):
gcc -O3 app.c $PWD/preload/target/release/libyimalloc_preload.a -lpthread -ldl -lm
```

**C symbols and packaging.** The crates.io package ships `src/cabi.rs` but not `preload/` (`publish = false`). With `--features c-abi`, Rust callers get `yimalloc::cabi::yi_c_*` entry points (`yi_c_malloc`, `yi_c_calloc`, `yi_c_free`, `yi_c_realloc`, `yi_c_posix_memalign`, `yi_c_aligned_alloc`, `yi_c_malloc_usable_size`, `yi_c_malloc_trim`, and related functions). `src/cabi.rs` does not use `#[no_mangle]`, so these are not unmangled libc symbols. Building `preload/` from source exports 29 dynamic symbols: the standard C allocation names, `malloc_trim`, C23 `free_sized` / `free_aligned_sized`, and 14 C++14/17 `operator new` / `operator delete` overloads.

---

## Feature Flags

| Feature | Default | Effect |
|---|---|---|
| `stats` | No | Global atomic counters: `heap_stats()`, `reset_stats()`. |
| `hardening` | No | XOR link obfuscation with fork reseed, `STRIDE_RECIP` slot indexing, atomic `alloc_bits` double-free bitmap, `0xDF` payload poisoning checked on reuse, `PROT_NONE` guard pages, disabled `Tcache.large`; takes precedence over `x-*` routes. |
| `c-abi` | No | Pure-Rust `yi_c_*` C allocator entry points backed by LA57 radix `SEG_BITMAP` and sharded `LARGE_MAP`. |
| `system-backing` | No | Routes all VM operations to `std::alloc::System`. |
| `x-freelist`, `x-slab`, `x-arena`, `x-bitmap`, `x-transfer` | No | Experimental small-allocator routes behind feature gates when `!hardening`. |

---

## API & Documentation

- `Yimalloc` / `Yimalloc::new()` — `const`-constructible `GlobalAlloc`. The library never installs itself globally; only `examples/global_smoke.rs` and `tests/global_alloc.rs` opt in.
- `with_allocator(f)` — thin passthrough retained for API compatibility; the allocator is a stateless ZST with process-global internals.
- `purge() -> usize` — drains `classical::purge_central`, sharded `LARGE_BINS_ARR`, `HugeCache`, and `cabi::purge_shards()`, then issues `MADV_DONTNEED` over warm `SmallSegmentPool` / `LargeSegmentPool` runs.
- `cached_bytes_current_thread()` — current thread-local cache footprint.
- `install_fork_handlers()` / `fork_handlers_installed()` — idempotent `.init_array` + lazy `pthread_atfork` registration; children reset fork mutexes and reseed hardening cookies.
- `benchmark_alloc(size, align)`, `benchmark_dealloc`, `benchmark_realloc` — direct allocator entry points used by the benchmark harness.
- `heap_stats()` / `reset_stats()` — operation and byte counters (`--features stats` or `cfg(test)`).
- `current_rss_bytes()` / `peak_rss_bytes()` — Linux `VmRSS` / `VmHWM` helpers.

**Further reading**

- [`BENCHMARKS.md`](BENCHMARKS.md) — current Platform C run and historical Platform A/B campaigns.
- [`TEST_RESULTS.md`](TEST_RESULTS.md) — Miri, ASan, TSan, feature-matrix, preload, fuzzer, and packaging results.
- [`docs/internals.md`](docs/internals.md) — page, segment, locking invariants, and feature precedence.
- [`docs/limitations.md`](docs/limitations.md) — known limitations, Miri bounds, and threat model.
- [`docs/audit-verification.md`](docs/audit-verification.md) and [`docs/remediation-report.md`](docs/remediation-report.md) — audit and remediation reports.
- [`.github/workflows/ci.yml`](.github/workflows/ci.yml) — formatting, clippy, test matrix, MSRV `1.80`, preload smoke tests, and `cargo package`.

---

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
