# yimalloc

**A pure-Rust general-purpose memory allocator — zero dependencies, direct Linux VM syscalls, native Windows `VirtualAlloc`, and a lock-free thread-local fast path.**

`yimalloc` (`0.3.1`) is a drop-in `#[global_allocator]` for Rust and an `LD_PRELOAD` / static-link allocator for C and C++. It contains no C sources, no `build.rs`, no `libc` crate, and **no external dependencies**; MSRV is `1.80`.

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

---

## v0.3.1 Windows Support

`v0.3.1` keeps the `0.3.0` public API and adds a native Windows backend. On Windows `x86_64` / `aarch64` (outside Miri and without `--features system-backing`) small pages come from 2 MiB `VirtualAlloc` segments, large objects reuse sharded bins, and `purge()` decommits warm slices with `MEM_DECOMMIT`. Machine-named measurement records live under [`results/`](results/).

## v0.3.0 Feature Release

`v0.3.0` is an additive release; the default `Yimalloc` allocator keeps the `0.2.1` constants and behavior. Measured numbers below come from the frozen-tree Platform E campaign; full tables are in [`BENCHMARKS.md`](BENCHMARKS.md#platform-e--v030-frozen-tree-5-process-interleaved). Raw campaign logs live under the gitignored `reports/` tree on the measurement host; the published record is `BENCHMARKS.md` and [`TEST_RESULTS.md`](TEST_RESULTS.md).

### Performance (measured, v0.3.0)

Against `glibc 2.43` on the frozen v0.3.0 tree (5-process interleaved, `taskset`-pinned): `alloc_churn` **1.97x**, `micro` **1.71x**, `mixed` **1.37x**, `replay` **3.30x**, `multithread` **4.68x**, `procon` **5.09x** geomean speedups; the 7-app suite is at parity with `System` (**0.9982x**, 2 wins / 5 ties) and **+9.7%** vs `mimalloc` (`1.0968x`). The one measured **lose** is `realloc` (**0.82x** geomean vs glibc; `grow_shrink` 0.59x) — see [`BENCHMARKS.md`](BENCHMARKS.md#platform-e--v030-frozen-tree-5-process-interleaved). RSS: 12T/18T `free_all` returns **99.89% / 99.92%** of peak, and parked live-subtracted overhead is ~3.4x lower than mimalloc (12T: 210,247 KiB vs 707,351 KiB).

### New public APIs

- **Per-thread reclaim:** `yimalloc::purge_current_thread() -> usize` drains only the calling thread's cache (small bins, spare batches, large slots) and returns the bytes released; `yimalloc::trim_current_thread(max_bytes) -> usize` evicts large slots first, then coldest small classes, keeping the thread `ARMED`. Neither touches other threads' caches. Tokio integration:

  ```rust
  let rt = tokio::runtime::Builder::new_multi_thread()
      .on_thread_park(|| { let _ = yimalloc::purge_current_thread(); })
      .build()?;
  ```

- **Semantic preset aliases:** `yimalloc::LowRss` (= `EscapeAgent`), `yimalloc::Balanced` (= `FudChartsApp`), `yimalloc::HighThroughput` (= `FudChartsFootprint`) — type aliases with identical `GlobalAlloc` impls and knobs (zero new statics). Measured per-profile 7-app numbers and the full knob table are in [`docs/profiles.md`](docs/profiles.md).
- **`PooledBuf` v2 / local pools:** `PooledBuf::{into_vec, from_vec, shrink_pool_to}` plus `LocalBufPool` / `LocalPooledBuf` (per-thread `RefCell` pool, `MAX_LOCAL_BUFFERS = 8`); re-exported at the crate root.
- **Optional nightly `allocator-api` feature:** `core::alloc::Allocator` impls for `Yimalloc` and the three profiles, enabling `Vec::new_in`:

  ```rust
  let mut v: Vec<u8, &yimalloc::Yimalloc> = Vec::new_in(&ALLOC);
  ```

  Nightly-only (`feature(allocator_api)`); stable builds are unaffected.

### Hardening tiers

Feature chain: `hardening-quarantine` → `hardening` → `hardening-light`. Costs are measured on the frozen tree (`reports/hardening-tiers-v2.md`, Platform E campaign 5 in [`BENCHMARKS.md`](BENCHMARKS.md)) — all tiers are LOSE on small-op churn by design.

| feature | one-line semantics | measured cost (alloc_churn geomean vs default) |
|---|---|---|
| `hardening-light` | XOR-encoded freelist/chain links + per-page `alloc_bits` double-free bitmap + fork re-key + always-on debug checks; experimental routes disabled | **0.33x** (≈3.0x slower) |
| `hardening` | adds the Guarded Large Cache (16 slots / 2 MiB, payload `mprotect(PROT_NONE)` on free) + SSE2 `0xDF` poison verified on reuse + standalone guard pages | **0.22x** (≈4.5x slower) |
| `hardening-quarantine` | adds a per-thread 512-slot / 128 KiB FIFO quarantine ring (1-in-4 sampling); UAF writes are detected on **quarantine eviction**, not at immediate reuse | **0.18x** (≈5.7x slower) |

`large 64 KiB` under `hardening`/`quarantine` is bimodal by design (GLC hit ≈56–65 ns vs fresh guarded `mmap` ≈40–70 µs).

### Other notes

- **`x-transfer` is a deprecated no-op compatibility flag.** The feature still exists in `Cargo.toml` so old feature lists keep compiling, but it selects no code path (`Route::Transfer` was removed). See `reports/e1-x-transfer.md`.
- **Packaged test suite:** the crates.io tarball deliberately excludes the dev-only `.cargo/config.toml` (`RUST_TEST_THREADS = "1"`), so a few unit tests that snapshot process-global counters need a serial harness: run `RUST_TEST_THREADS=1 cargo test` after `cargo package` extraction (see [`TEST_RESULTS.md`](TEST_RESULTS.md) §7.4).

---

## v0.2.2 Feature Release

`v0.2.2` is an additive release; the default `Yimalloc` allocator keeps the `0.2.1` constants and behavior:

- Opt-in `profile` feature (off by default): per-thread size/alignment histograms, slow-path counters, and safe snapshot/flush/reset API.
- Compile-time application profiles `EscapeAgent`, `FudChartsApp`, and `FudChartsFootprint` with per-profile `Tcache` layout and pool knobs (see [`docs/profiles.md`](docs/profiles.md)).
- Safe `yimalloc::buffer::PooledBuf` reusable buffer API and dependency-free `benches/replay.rs`.
- Added profile, cross-thread, realloc, fork, feature-off, buffer, and app-profile tests.

---

## v0.2.1 Maintenance Release

`v0.2.1` keeps the `0.2.x` public API and focuses on correctness, hardening, and infrastructure:

- Fixed experimental `x-freelist`/`x-slab` fallback pointer classification with per-module non-dereferencing page registries (no reads of classical direct-VM payload as magic headers).
- Fixed the `large_pool_free` cold-path `warm_dirty` underflow, OOM recovery purging of `LARGE_BINS_ARR` and empty small/large segments, aligned `realloc` page-size guards, and `route()` hardening precedence over `x-*` features.
- Hardened C-ABI interior-pointer validation and `malloc_usable_size` bucket reporting, made the `hardening` poison scan branchless/vectorisable, and amortised `HugeCache` clock/lock sampling.
- Added deterministic differential fuzzing, C++17 aligned-allocation smoke coverage, fork/accounting regressions, and refreshed documentation/version metadata. Benchmark tables below remain the measured `v0.2.0` Platform C/B/A campaigns; `v0.2.1` does not claim unmeasured speedups.

---

## Highlights

- **Zero external dependencies.** Standard `cargo`, no native toolchain requirements, MSRV `1.80`, dual-licensed `MIT OR Apache-2.0`.
- **Direct kernel interface on Linux and Windows.** Linux uses inline `asm!` for `mmap`, `munmap`, `madvise`, `mremap`, `getrandom`, and private `futex` on `x86_64` and `aarch64`. Windows uses `VirtualAlloc` / `VirtualFree` / `VirtualProtect` and `WaitOnAddress`. macOS, Miri, and `--features system-backing` still fall back to `std::alloc::System`.
- **Fast path for small and over-aligned allocations.** A `const`-initialized thread-local `UnsafeCell<Tcache>` serves 36 geometric small classes (`<= 16 KiB`) through a 256-byte `SMALL_LUT` — no locks, atomics, or integer division on the hot path. Over-aligned allocations (`align = 64..1024 B`) stay on this same TLS path.
- **Scalable multithreading.** Lock-free Vyukov bounded MPMC `TRANSFER` rings, a 48 MiB sharded `LARGE_BINS_ARR` pool, an `1..8 MiB` `HugeCache`, LA57 radix `SEG_BITMAP`, and sharded `LARGE_MAP` shrinking.
- **Aggressive RSS reclamation.** A 256 KiB per-thread `Tcache` budget, coarse `HugeCache` decay, pool hysteresis, and `purge()` drain and return idle memory.
- **Fork-safe and opt-in hardened.** Futex-backed `ForkMutex` with `.init_array` and `pthread_atfork` hooks; graded `--features hardening-light` / `hardening` / `hardening-quarantine` tiers add XOR link obfuscation, double-free bitmaps, `0xDF` use-after-free poisoning, `PROT_NONE` guard pages + Guarded Large Cache, and an optional FIFO quarantine ring (measured costs in the v0.3.0 section above).
- **C/C++ ABI support.** [`preload/`](preload/) exports 29 symbols, including C23 sized frees and C++14/17 aligned `new`/`delete` overloads. The only libc symbols touched are `pthread_atfork` and `__errno_location` (the preload errno ABI).

---

## Benchmark Results

**Platform E (frozen `v0.3.0` tree)** is the current headline campaign — see [`BENCHMARKS.md`](BENCHMARKS.md#platform-e--v030-frozen-tree-5-process-interleaved). The three earlier measured platforms are preserved below. **Platform C** was the `v0.2.0` headline run; **Platform B** and **Platform A** are the earlier campaigns, kept for comparison. Complete per-case tables, methodology, and raw logs are in [`BENCHMARKS.md`](BENCHMARKS.md), with host details in [`docs/environment.md`](docs/environment.md).

### Cross-Platform Summary

| Platform | Version / Date | Host / OS | Rivals | Headline result |
|---|---|---|---|---|
| **E (current)** | `v0.3.0` / `2026-12-24` | AMD Ryzen 9 9950X, 8-vCPU VMware guest, `glibc 2.43` | `glibc 2.43`, `mimalloc` | **`alloc_churn` `1.97x` vs glibc**; 7-app **`0.9982x` vs System** |
| **C** | `v0.2.0` / `2026-12-14` | 2-vCPU AMD EPYC 9684X, Debian 13, `glibc 2.41`, `rustc 1.100.1` | `glibc 2.41` | **`1.783x` geomean vs glibc** (`29/32` metrics faster) |
| **B** | `v0.2.0` / `2026-11-30` | 2-vCPU Intel Xeon @ 2.30 GHz, Ubuntu 24.04, `glibc 2.39`, `rustc 1.100.0` | `glibc 2.39`, `libmimalloc 2.1.2` | **`1.766x` vs glibc** / **`1.257x` vs mimalloc** (32 metrics) |
| **A (historical)** | `0.1.x` | 8-vCPU AMD Ryzen 9 9950X, Ubuntu 26.04, `glibc 2.43` | `glibc`, `mimalloc 3.2.8`/`3.7.1`, `jemalloc 5.3` | **`924.42 Mops/s` scratch 8T**; `3.89 ns` `alloc_churn 16 B` |

---

### Platform C — `v0.2.0` on 2-vCPU AMD EPYC 9684X Cloud VM (`2026-12-14`)

Measured on the `v0.2.0` tree against `std::alloc::System` (`glibc 2.41`) with `bash benches/run_all.sh --full` (default features, release profile: `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`).

| Environment | Value |
|---|---|
| CPU | AMD EPYC 9684X, **2 vCPUs** online, 1 thread/core, KVM |
| Memory / Caches | 8.3 GiB RAM, no swap / L1d 32 KiB, L1i 32 KiB, L2 1 MiB, L3 96 MiB |
| OS / Kernel | Debian 13 (trixie) / Linux `6.18.66-cloudflare-microvm-2026.12.2` |
| libc / Compiler | `glibc 2.41` / `rustc 1.100.1`, `cargo 1.100.1` (LLVM 23.1.5) |

**Overall:** `yimalloc` is **`1.783x` faster than `glibc 2.41`** across 32 benchmark metrics (geomean), winning **29 of 32** individual metrics.

#### Scorecard by Suite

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

#### Selected Results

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

---

### Platform B — `v0.2.0` on 2-vCPU Intel Xeon @ 2.30 GHz (`2026-11-30`)

Measured on `v0.2.0` vs `glibc 2.39` and `libmimalloc 2.1.2`, including all Rust suites, 12-thread idle RSS, 7 pure-Rust apps, C-ABI `LD_PRELOAD`, and `hardening`/`stats` overheads.

| Benchmark | `yimalloc v0.2.0` | `libmimalloc 2.1.2` | `glibc 2.39` | `yimalloc` vs rivals |
|---|---:|---:|---:|---:|
| Overall 32-metric geomean | baseline | — | — | **`1.257x` vs mimalloc / `1.766x` vs glibc** |
| `alloc_churn` `16–1024 B` + aligned (`10` rows geomean) | `14.76–15.78 ns` | `13.16–19.23 ns` | `23.92–156.58 ns` | **`1.016x` vs mimalloc / `1.996x` vs glibc** |
| `micro` `16–1024 B` + aligned (`5` rows geomean) | `13.93–14.18 ns` | `16.48–26.00 ns` | `20.99–27.44 ns` | **`1.481x` vs mimalloc / `1.665x` vs glibc** |
| `mixed` (`short` / `long` / `mixed` geomean) | `40.2 / 43.4 / 77.7 ns` | `102.2 / 55.9 / 102.8 ns` | `44.8 / 72.6 / 143.8 ns` | **`1.630x` vs mimalloc / `1.722x` vs glibc** |
| `multithread` `scratch` `2T` / `cross_thread_free` `2T` | `124.8 / 12.96 Mops/s` | `117.1 / 7.82 Mops/s` | `43.0 / 4.20 Mops/s` | **`1.277x` vs mimalloc / `2.590x` vs glibc** |
| `procon` (`procon` / `larson` / `vec_grow`, `2T`) | `36.3 / 56.7 / 44.4 Mops/s` | `17.1 / 46.3 / 27.2 Mops/s` | `4.5 / 27.1 / 15.8 Mops/s` | **`1.621x` vs mimalloc / `3.729x` vs glibc** |
| 12-thread idle RSS (`peak HWM` / `after join` / `final`) | `248.5 / 44.3 / 2.14 MiB` | `323.1 / 321.9 / 1.45 MiB` | `296.1 / 2.82 / 2.82 MiB` | Lowest peak HWM; **`-74.6 MiB` vs mimalloc** |
| 7-app pure-Rust total (`threads_reduce` `2T`) | `142.67 ms` (**`3.70 ms`**) | **`132.30 ms`** (`5.53 ms`) | `175.04 ms` (`4.53 ms`) | **`1.215x` vs glibc** / `0.945x` vs mimalloc |
| C-ABI `LD_PRELOAD` (`64 B` / `64 KiB` / `256 KiB`) | `21.1 / 45.9 / 48.9 ns` | `25.5 / 30.8 / 291.2 ns` | `21.3 / 47.1 / 199.6 ns` | **`5.957x` vs mimalloc / `4.083x` vs glibc at `256 KiB`** |

---

### Platform A — Historical `0.1.x` on AMD Ryzen 9 9950X (`8` vCPUs, `taskset -c 0-7`)

Historical `0.1.x` headline numbers, preserved separately from the current `v0.2.0` tree.

| Benchmark | `yimalloc` (`0.1.x`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3+SIMD`) | `jemalloc 5.3` |
|---|---:|---:|---:|---:|---:|
| `alloc_churn` `16 B` / `64 B` (`align=16`) | **3.89 / 4.03 ns** | 5.97 / 6.35 ns | 5.63 / 7.81 ns | 7.01 / 7.31 ns | 9.27 / 7.58 ns |
| `alloc_churn_aligned` `64 B` (`native` / `base`) | **4.32** / 4.80 ns | 13.74 ns | 7.04 ns | 8.88 ns | 11.20 ns |
| `multithread` `scratch` `8T` (Mops/s, higher is better) | **924.42** | 221.34 | 569.66 | 550.46 | 450.23 |
| `procon` `8T` cross-thread Rust (Mops/s) | **204.45** | 17.51 | 87.57 | 47.01 | 83.42 |
| `c_xmalloc` `8T` cross-thread C (`static_v3` / `preload_v3`) | **129.13 / 112.39** | 5.67 | 62.24 | 90.34 / 85.64 | 58.61 |

---

### Trade-Offs Across Platforms

- **Large uncached churn:** `8 MiB` is `0.939x` (Platform C) and `0.90x` (Platform B) versus glibc; `mixed_live_32` is `0.792x` on Platform C. Blocks above `8 MiB` use standalone `mmap`/`munmap` rather than retaining multi-megabyte arenas, trading throughput for lower idle RSS.
- **Cross-class realloc:** `grow_shrink` is `0.721x` on Platform C (and `0.611x` vs glibc on Platform B) versus glibc's in-place coalescing / `mremap` path; on Platform B it remains `1.257x` ahead of mimalloc.
- **Tiny single-threaded `Vec`/`Box` app loops:** on Platform B's 7-app suite, `yimalloc` beats `glibc 2.39` (`142.67 ms` vs `175.04 ms`, `1.215x` geomean) but trails `libmimalloc 2.1.2` slightly (`132.30 ms`, `0.945x`) due to `vec_churn` (`0.705x`), while winning multithreaded `threads_reduce` (`3.70 ms` vs `5.53 ms`, `1.495x`).
- **Scope:** Platform C measured only the in-tree Rust suites against `glibc 2.41`; cross-allocator, C-ABI, 7-app, and 12-thread idle-RSS results come from Platforms A/B as noted above.

Full per-platform tables and methodology: [`BENCHMARKS.md`](BENCHMARKS.md) (Platform C: [here](BENCHMARKS.md#platform-c-v020-on-2-vcpu-amd-epyc-9684x-cloud-vm-2026-12-14), Platform B: [here](BENCHMARKS.md#platform-b-2-vcpu-intel-xeon--230-ghz-vm-v020-2026-11-30)).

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
yimalloc = "0.3.1"
```

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

Enable optional hardening with `features = ["hardening"]`. For Ryzen/Haswell+ (`AVX2`, `BMI1`, `BMI2`, `LZCNT`) deployments, `RUSTFLAGS="-C target-cpu=x86-64-v3"` accelerates small and mixed workloads.

### Compile-time application profiles

Safe (`#![forbid(unsafe_code)]`) consumers can select an app-specialized
compile-time profile with its own per-thread `Tcache` layout and slow-path/OS
pool knobs:

```rust
#![forbid(unsafe_code)]

#[global_allocator]
static ALLOC: yimalloc::profiles::EscapeAgent = yimalloc::profiles::EscapeAgent;
// Also: FudChartsApp, FudChartsFootprint (unit value or ::new()).
```

The default `Yimalloc` profile keeps exact 0.2.1 constants. See
[`docs/profiles.md`](docs/profiles.md) for the full knob table, mechanism,
one-profile-per-process invariant, fork/purge/`profile` semantics, and
consumer notes.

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
| `stats` | No | Per-thread batched counters (lock-free epoch): `heap_stats()`, `reset_stats()`; ≈`+39%` median `alloc_churn` cost, ≈`+3%` MT (Gate D campaign 4). |
| `hardening-light` | No | XOR link obfuscation with fork reseed, atomic `alloc_bits` double-free bitmap, always-on checks; `large_pool`/`LARGE_BINS_ARR` stay enabled, TLS large cache off. |
| `hardening` | No | `hardening-light` plus Guarded Large Cache (`PROT_NONE` payloads), `0xDF` payload poisoning checked on reuse, standalone `PROT_NONE` guard pages. |
| `hardening-quarantine` | No | `hardening` plus a per-thread FIFO quarantine ring (deferred UAF detection on eviction). |
| `c-abi` | No | Pure-Rust `yi_c_*` C allocator entry points backed by LA57 radix `SEG_BITMAP` and sharded `LARGE_MAP`, plus C23 `free_sized`/`free_aligned_sized`. |
| `allocator-api` | No | Nightly-only `core::alloc::Allocator` impls for `Yimalloc` and the profiles (`Vec::new_in`); stable builds must not enable it. |
| `system-backing` | No | Routes all VM operations to `std::alloc::System`. |
| `x-freelist`, `x-slab`, `x-arena`, `x-bitmap` | No | Experimental small-allocator routes behind feature gates when no hardening tier is active. |
| `x-transfer` | No | **Deprecated no-op compatibility flag** (kept so old feature lists compile; selects no code path). |

---

## API & Documentation

- `Yimalloc` / `Yimalloc::new()` — `const`-constructible `GlobalAlloc`. The library never installs itself globally; only `examples/global_smoke.rs` and `tests/global_alloc.rs` opt in.
- `profiles::{EscapeAgent, FudChartsApp, FudChartsFootprint}` — compile-time app profiles (unit-constructible `GlobalAlloc`s safe under `#![forbid(unsafe_code)]`) with distinct `Tcache` layouts and budgets/caps; metadata via `ProfileSpec` / `<Profile>::SPEC`. Preset aliases `LowRss` / `Balanced` / `HighThroughput` select the same three policies. One profile per process.
- `purge_current_thread() -> usize` / `trim_current_thread(max_bytes) -> usize` — reclaim only the calling thread's cache (see the v0.3.0 section above).
- `buffer::{PooledBuf, LocalBufPool, LocalPooledBuf, buffer_pool_stats, clear_buffer_pool}` — reusable pooled buffers with `into_vec` / `from_vec` / `shrink_pool_to` and a per-thread `LocalBufPool`.
- `with_allocator(f)` — thin passthrough retained for API compatibility; the allocator is a stateless ZST with process-global internals.
- `purge() -> usize` — drains `classical::purge_central`, sharded `LARGE_BINS_ARR`, `HugeCache`, and `cabi::purge_shards()`, then issues `MADV_DONTNEED` over warm `SmallSegmentPool` / `LargeSegmentPool` runs. Per-thread caches, experimental modules, and pool hysteresis segments are intentionally not drained; see `docs/limitations.md`.
- `cached_bytes_current_thread()` — current thread-local cache footprint.
- `install_fork_handlers()` / `fork_handlers_installed()` — idempotent `.init_array` + lazy `pthread_atfork` registration; children reset fork mutexes and reseed hardening cookies.
- `benchmark_alloc(size, align)`, `benchmark_dealloc`, `benchmark_realloc` — direct allocator entry points used by the benchmark harness.
- `heap_stats()` / `reset_stats()` — operation and byte counters (`--features stats` or `cfg(test)`).
- `current_rss_bytes()` / `peak_rss_bytes()` — Linux `VmRSS` / `VmHWM` helpers, or Windows working-set counters.

**Further reading**

- [`BENCHMARKS.md`](BENCHMARKS.md) — current Platform E (`v0.3.0`) run and historical Platform A/B/C campaigns.
- [`results/`](results/) — machine-named measurement records, including the Windows `v0.3.1` run.
- [`TEST_RESULTS.md`](TEST_RESULTS.md) — Miri, ASan, TSan, feature-matrix, preload, fuzzer, and packaging results.
- [`docs/internals.md`](docs/internals.md) — page, segment, locking invariants, and feature precedence.
- [`docs/profiles.md`](docs/profiles.md) — compile-time app profiles: knob table, specialization mechanism, invariants, and integration notes.
- [`docs/limitations.md`](docs/limitations.md) — known limitations, Miri bounds, and threat model.
- [`docs/audit-verification.md`](docs/audit-verification.md) and [`docs/remediation-report.md`](docs/remediation-report.md) — audit and remediation reports.
- [`.github/workflows/ci.yml`](.github/workflows/ci.yml) — formatting, clippy, test matrix, MSRV `1.80`, preload smoke tests, and `cargo package`.

---

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
