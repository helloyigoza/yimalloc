# yimalloc

**A pure-Rust general-purpose memory allocator with zero dependencies, a lock-free thread-local fast path, and native Linux and Windows backends.**

`yimalloc` (`0.3.1`) is a drop-in `#[global_allocator]` for Rust and an `LD_PRELOAD` / static-link allocator for C and C++. It has no C sources, no `build.rs`, no `libc` crate, and no external dependencies. MSRV is `1.80`.

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

## Result

Measured on this host: Intel Xeon, 4 vCPUs, Ubuntu 24.04, Linux `6.12.120+`, glibc 2.39, `rustc 1.83.0`. Protocol: `bash benches/run_rivals.sh --full`, default features, release profile (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`). Method and full tables: [`docs/benchmarks.md`](docs/benchmarks.md). Machine record: [`results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md`](results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md).

The in-tree harness times yimalloc against `std::alloc::System` in the same process. On Linux that System path is glibc `malloc`. This run keeps the same binaries and measures the production rivals by replacing `malloc` with `LD_PRELOAD`:

- mimalloc `v3.7.3` (upstream release build)
- jemalloc `5.4.0`
- glibc `2.39`
- yimalloc `LD_PRELOAD` (`preload/target/release/libyimalloc_preload.so`)

Native yimalloc is the Rust API / `#[global_allocator]` path. Speedup above `1.0x` means yimalloc is faster.

| Suite | yimalloc | mimalloc | jemalloc | glibc | vs mimalloc |
|---|---:|---:|---:|---:|---:|
| `alloc_churn` 64 B | 6.254 ns | 6.415 ns | 7.323 ns | 10.163 ns | **1.026x** |
| `alloc_churn_aligned` 1024/1024 | 6.130 ns | 15.872 ns | 13.799 ns | 64.457 ns | **2.589x** |
| `micro` 64 B | 5.973 ns | 7.014 ns | 8.166 ns | 10.248 ns | **1.174x** |
| `mixed` mixed | 35.233 ns | 69.215 ns | 78.176 ns | 87.081 ns | **1.964x** |
| `large` 64 KiB | 61.968 ns | 79.333 ns | 363.673 ns | 73.842 ns | **1.280x** |
| `large` 8 MiB | 11990.042 ns | 12972.362 ns | 2336631.245 ns | 11920.888 ns | **1.082x** |
| `multithread` scratch 4T | 291.94 Mops/s | 322.48 Mops/s | 376.73 Mops/s | 137.20 Mops/s | 0.905x |
| `procon` 4T | 25.38 Mops/s | 41.18 Mops/s | 40.67 Mops/s | 6.05 Mops/s | 0.616x |
| `replay` small_churn | 5.876 ns | 5.963 ns | 6.600 ns | 14.070 ns | **1.015x** |
| `realloc` grow_shrink | 1794.564 ns | 3914.511 ns | 2220.703 ns | 1190.083 ns | **2.181x** |

Headline geomean: **1.265x** vs mimalloc, **2.035x** vs glibc, **2.393x** vs jemalloc. The jemalloc geomean is pulled up by `large` 8 MiB: default jemalloc returns that mapping to the OS, so every alloc/free pays page faults. Without that row the jemalloc geomean is **1.467x**.

Measured losses against mimalloc on this host: `multithread` scratch 4T (`0.905x`) and `procon` 4T (`0.616x`). `realloc grow_shrink` still loses to glibc (`0.663x`) and wins against mimalloc.

RSS after `free_all`: yimalloc **11.81 MiB**, glibc **200.30 MiB**, mimalloc **227.14 MiB**, jemalloc **225.02 MiB**. After `post_blowout_purge`, yimalloc settles at **6.01 MiB**. Rival RSS is the default configuration, without `MIMALLOC_PURGE_DELAY=0` or jemalloc `dirty_decay_ms:0`.

The 7-app Rust suite geomean is **1.008x** vs mimalloc (`vec_churn` 103.537 vs 107.768 ns; `live_eviction` 475.654 vs 421.874 ns).

`LD_PRELOAD` yimalloc pays the malloc ABI and default global-dynamic TLS, so its small-object churn is slower than native yimalloc and slower than mimalloc (`alloc_churn` 64 B: 13.749 vs 6.415 ns). That ABI-fair preload table is in the machine record.

Earlier campaigns remain in [`BENCHMARKS.md`](BENCHMARKS.md) and [`results/`](results/).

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

Optional hardening: `features = ["hardening"]`.

### Compile-time profiles

```rust
#![forbid(unsafe_code)]

#[global_allocator]
static ALLOC: yimalloc::profiles::EscapeAgent = yimalloc::profiles::EscapeAgent;
```

Also available: `FudChartsApp`, `FudChartsFootprint`, and the aliases `LowRss`, `Balanced`, and `HighThroughput`. See [`docs/profiles.md`](docs/profiles.md).

### C / C++

```bash
cargo build --manifest-path preload/Cargo.toml --release
LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so ./your_app
```

## Architecture

```text
alloc(size, align)
    |
    +--> small / over-aligned within 16 KiB
    |       thread-local Tcache  ->  transfer rings  ->  central pages  ->  OS segments
    |
    +--> larger objects
            large bins / huge cache / standalone mapping
```

Linux uses direct `mmap` / `munmap` / `madvise` / `mremap` syscalls. Windows uses `VirtualAlloc`. Other hosts, Miri, and `--features system-backing` use `std::alloc::System`.

The crate is split so each source file stays at most 500 lines:

- `src/dispatch/` — routing and `GlobalAlloc`
- `src/classical/` — size classes, thread cache, transfer rings
- `src/os/` — Linux, Windows, and fallback VM backends
- `src/cabi/`, `src/profile/`, `src/stats/`, `src/buffer/` — optional surfaces

## API

- `Yimalloc` — default `GlobalAlloc`
- `purge()` — release global caches back to the OS
- `purge_current_thread()` / `trim_current_thread(max_bytes)` — reclaim only the calling thread
- `buffer::{PooledBuf, LocalBufPool}` — reusable safe buffers
- `heap_stats()` / `reset_stats()` — `--features stats`
- `install_fork_handlers()` — Linux `pthread_atfork` registration

## Features

| Feature | Default | Effect |
|---|---|---|
| `stats` | No | Operation counters |
| `profile` | No | Per-thread histograms and slow-path counters |
| `hardening-light` | No | XOR freelist links and double-free checks |
| `hardening` | No | Adds poisoning and guard pages |
| `hardening-quarantine` | No | Adds a deferred quarantine ring |
| `c-abi` | No | `yi_c_*` entry points |
| `allocator-api` | No | Nightly `Allocator` impls |
| `system-backing` | No | Route VM operations to `System` |
| `x-freelist`, `x-slab`, `x-arena`, `x-bitmap` | No | Experimental small-object routes |

## Documentation

- [`docs/benchmarks.md`](docs/benchmarks.md) — current rival protocol and this host's tables
- [`BENCHMARKS.md`](BENCHMARKS.md) — historical campaign tables
- [`TEST_RESULTS.md`](TEST_RESULTS.md) — sanitizer and feature-matrix notes
- [`docs/internals.md`](docs/internals.md) — page, segment, and locking invariants
- [`docs/limitations.md`](docs/limitations.md) — known limits
- [`docs/environment.md`](docs/environment.md) — host and toolchain records
- [`results/`](results/) — machine-named measurement records

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
