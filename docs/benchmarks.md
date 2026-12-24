# Benchmarks

Current measurement protocol and the `v0.3.1` rival comparison on the Intel Xeon / Ubuntu 24.04 host. Historical campaign tables stay in [`BENCHMARKS.md`](../BENCHMARKS.md). Machine-named records stay in [`results/`](../results/).

## What is compared

`std::alloc::System` on Linux is glibc `malloc`. That is a useful in-process baseline, and it is not the production rival set. The current comparison is:

| Allocator | How it is measured |
|---|---|
| yimalloc native | `alloc=classical` / `yimalloc::benchmark_*` and `#[global_allocator]` |
| glibc 2.39 | `alloc=system` with no `LD_PRELOAD` |
| mimalloc `v3.7.3` | same binaries, `LD_PRELOAD=libmimalloc.so` |
| jemalloc `5.4.0` | same binaries, `LD_PRELOAD=libjemalloc.so` |
| yimalloc preload | same binaries, `LD_PRELOAD=libyimalloc_preload.so` |

Native yimalloc is the Rust API path. The preload row is the ABI-fair C path: every allocator then goes through `malloc`.

## How to run

Build the rival shared libraries, then:

```bash
# smoke counts
bash benches/run_rivals.sh

# full default counts
MIMALLOC_SO=/path/to/libmimalloc.so \
JEMALLOC_SO=/path/to/libjemalloc.so \
  bash benches/run_rivals.sh --full
```

`benches/run_all.sh --full` still runs the in-tree suites against System only. Use `run_rivals.sh` when the question is mimalloc / jemalloc / glibc.

The driver:

1. Compiles the bench binaries once.
2. Runs each suite four times, rotating variant order.
3. Pins the process to the online CPUs with `taskset` when available.
4. Reads native yimalloc from `alloc=classical` and rivals from `alloc=system`.
5. Runs the 7-app suite as `#[global_allocator]` yimalloc and as System under each `LD_PRELOAD`.
6. Writes `target/bench-results/<timestamp>_rivals_<mode>/report.md`.

Environment overrides: `MIMALLOC_SO`, `JEMALLOC_SO`, `YIMALLOC_PRELOAD_SO`. Smoke mode sets `YIMALLOC_BENCH_OPS=20000` and `YIMALLOC_MICRO_ITERS=20000`. `--full` uses each binary's default counts.

## Suites

| Suite | What it stresses | Unit |
|---|---|---|
| `alloc_churn` | 256 live slots, 16..1024 B | ns/op |
| `alloc_churn_aligned` | same loop, `align = size` | ns/op |
| `micro` | alloc+free pairs | ns/op |
| `mixed` | short / long / mixed lifetimes | ns/op |
| `large` | 64 KiB .. 8 MiB, plus `mixed_live_32` | ns/op |
| `multithread` | per-thread scratch and cross-thread free | Mops/s |
| `procon` | producer-consumer, Larson, Vec grow | Mops/s |
| `realloc` | grow/shrink ladder and fragmented rotate | ns/op |
| `latency` | hot/slow p50..p99.99 | ns |
| `rss` | allocate, free_all, purge | bytes |
| `replay` | recorded small/medium/cross-thread traces | ns/op |
| `bench_apps` | seven pure-Rust workloads | ns/op |

Each timed suite uses a discarded warmup and the median of 3 measured rounds. Speedup above `1.0x` means yimalloc is faster. For `multithread` and `procon`, speedup is yimalloc throughput divided by the rival throughput.

## Host for the current record

| Item | Value |
|---|---|
| CPU | Intel Xeon, 4 vCPUs, 1 thread/core, KVM |
| OS | Ubuntu 24.04.5 LTS, Linux `6.12.120+` |
| libc | glibc 2.39 |
| rustc | 1.83.0 |
| Tree | `v0.3.1`, default features, `opt-level = 3`, `lto = "thin"`, `codegen-units = 1` |
| Captured | `2026-12-24T12:20:40Z` |
| Record | [`results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md`](../results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md) |

## Current headline vs mimalloc, jemalloc, glibc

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

Headline geomean: **1.265x** vs mimalloc, **2.035x** vs glibc, **2.393x** vs jemalloc. Without the jemalloc `large` 8 MiB row the jemalloc geomean is **1.467x**. Default jemalloc returns that mapping to the OS, and the bench touches every page.

Measured losses against mimalloc on this host: `multithread` scratch 4T (`0.905x`) and `procon` 4T (`0.616x`). `realloc grow_shrink` loses to glibc (`0.663x`) and wins against mimalloc.

## RSS

| Phase | yimalloc | glibc | mimalloc | jemalloc |
|---|---:|---:|---:|---:|
| allocate | 216.00 MiB | 201.79 MiB | 225.14 MiB | 220.52 MiB |
| free_all | 11.81 MiB | 200.30 MiB | 227.14 MiB | 225.02 MiB |
| post_blowout_purge | 6.01 MiB | 205.02 MiB | 227.30 MiB | 331.85 MiB |

Rival RSS is the default configuration. mimalloc `MIMALLOC_PURGE_DELAY=0` and jemalloc `dirty_decay_ms:0` return more memory than these default rows.

## Rust apps

| Workload | yimalloc | mimalloc | jemalloc | glibc | vs mimalloc |
|---|---:|---:|---:|---:|---:|
| `vec_churn` | 103.537 ns | 107.768 ns | 104.379 ns | 168.848 ns | **1.041x** |
| `json_build` | 2389.496 ns | 2495.129 ns | 2522.633 ns | 2694.311 ns | **1.044x** |
| `hashmap_strings` | 128.280 ns | 125.938 ns | 141.076 ns | 157.503 ns | 0.982x |
| `sort_strings` | 169.679 ns | 170.085 ns | 180.518 ns | 195.434 ns | **1.002x** |
| `live_eviction` | 475.654 ns | 421.874 ns | 460.720 ns | 501.820 ns | 0.887x |
| `box_tree` | 1976.832 ns | 2161.827 ns | 2557.755 ns | 2929.896 ns | **1.094x** |
| `snapshot_clone` | 10644.612 ns | 10863.470 ns | 11007.747 ns | 11601.492 ns | **1.021x** |

App geomean vs mimalloc: **1.008x**. Checksums matched across allocators.

## ABI-fair preload

Default yimalloc preload uses global-dynamic TLS, so each `malloc` / `free` pays `__tls_get_addr`. On this host that path is slower than native yimalloc and slower than mimalloc on small-object churn (`alloc_churn` 64 B: 13.749 vs 6.415 ns). Preload geomean vs mimalloc: **0.850x**. The nightly initial-exec TLS build is documented in [`preload/README.md`](../preload/README.md).

## Reading the numbers

- Compare hosts separately. Core count, libc, and rival versions change the tables.
- Treat a few percent as noise. The harness reports medians, not confidence intervals.
- `large` 8 MiB includes page faults because the bench touches every 4 KiB page.
- Native yimalloc and `LD_PRELOAD` yimalloc answer different questions. Use native for `#[global_allocator]`. Use preload when every allocator must replace `malloc`.
