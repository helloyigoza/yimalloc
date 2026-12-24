# yimalloc

**A pure-Rust general-purpose memory allocator with zero dependencies, a lock-free thread-local fast path, and native Linux and Windows backends.**

`yimalloc` (`0.3.1`) is a drop-in `#[global_allocator]` for Rust and an `LD_PRELOAD` / static-link allocator for C and C++. It has no C sources, no `build.rs`, no `libc` crate, and no external dependencies. MSRV is `1.80`.

```rust
#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;
```

## Result

Measured on this host after the module split: Intel Xeon, 4 vCPUs, Ubuntu 24.04, Linux `6.12.120+`, glibc 2.39, `rustc 1.83.0`. Protocol: `bash benches/run_all.sh --full --rss-compare`, default features, release profile (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`). Full record: [`results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md`](results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md).

Values are medians against `std::alloc::System`. Speedup above `1.0x` means yimalloc is faster.

| Suite | yimalloc | System | Speedup |
|---|---:|---:|---:|
| `alloc_churn` 64 B | 6.228 ns | 10.160 ns | **1.631x** |
| `alloc_churn_aligned` 1024/1024 | 6.154 ns | 64.061 ns | **10.410x** |
| `micro` 64 B | 5.967 ns | 10.262 ns | **1.720x** |
| `mixed` mixed | 36.969 ns | 89.246 ns | **2.414x** |
| `large` 64 KiB | 62.372 ns | 71.456 ns | **1.146x** |
| `multithread` scratch 4T | 297.95 Mops/s | 135.68 Mops/s | **2.196x** |
| `procon` 4T | 24.349 Mops/s | 5.748 Mops/s | **4.236x** |
| `replay` small_churn | 10.642 ns | 23.142 ns | **2.175x** |
| `realloc` grow_shrink | 1795.665 ns | 1187.496 ns | 0.661x |

RSS after `free_all` is **12.38 MiB** for yimalloc and **210.05 MiB** for System. After `post_blowout_purge`, yimalloc settles at **5.73 MiB**.

`realloc grow_shrink` is the measured loss on this host. `large` 8 MiB is `0.987x` versus System.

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

- [`BENCHMARKS.md`](BENCHMARKS.md) — historical campaign tables
- [`TEST_RESULTS.md`](TEST_RESULTS.md) — sanitizer and feature-matrix notes
- [`docs/internals.md`](docs/internals.md) — page, segment, and locking invariants
- [`docs/limitations.md`](docs/limitations.md) — known limits
- [`results/`](results/) — machine-named measurement records

## License

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
