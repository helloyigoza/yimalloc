# Intel Xeon / Ubuntu 24.04 / Linux 6.12 / v0.3.1

Machine-named measurement record for the modularized `v0.3.1` tree on this host.

## Host

| Item | Value |
|---|---|
| CPU | Intel(R) Xeon(R) Processor, 4 vCPUs, 1 thread/core, KVM |
| RAM | 15 GiB |
| OS | Ubuntu 24.04.5 LTS, Linux `6.12.120+`, `x86_64` |
| libc | glibc 2.39 |
| rustc | `1.83.0 (90b35a623 2024-11-26)` |
| Rivals | mimalloc `v3.7.3`, jemalloc `5.4.0` |
| Protocol | `bash benches/run_rivals.sh --full`, default features, release profile |
| Captured | `2026-12-24T12:20:40Z` |

## Comparison method

`std::alloc::System` on this Linux host is glibc `malloc`. mimalloc and jemalloc are measured by running the same compiled bench binaries under `LD_PRELOAD`, which interposes the `alloc=system` route. Native yimalloc is the `alloc=classical` route, median across the four interleaved process runs.

## Tests

`cargo test` default, `hardening`, `c-abi,hardening`, `profile`, and `x-freelist` passed on this host. `cargo clippy --all-targets -- -D warnings` passed for default features and for the stable full feature list.

## Result vs mimalloc, jemalloc, and glibc

Values are medians. Speedup above `1.0x` means yimalloc is faster. For throughput rows, speedup is yimalloc rate divided by the rival rate.

| Suite | yimalloc | mimalloc | jemalloc | glibc | vs mimalloc | vs jemalloc | vs glibc |
|---|---:|---:|---:|---:|---:|---:|---:|
| `alloc_churn` 64 B | 6.254 ns | 6.415 ns | 7.323 ns | 10.163 ns | **1.026x** | **1.171x** | **1.625x** |
| `alloc_churn_aligned` 1024/1024 | 6.130 ns | 15.872 ns | 13.799 ns | 64.457 ns | **2.589x** | **2.251x** | **10.516x** |
| `micro` 64 B | 5.973 ns | 7.014 ns | 8.166 ns | 10.248 ns | **1.174x** | **1.367x** | **1.716x** |
| `mixed` mixed | 35.233 ns | 69.215 ns | 78.176 ns | 87.081 ns | **1.964x** | **2.219x** | **2.472x** |
| `large` 64 KiB | 61.968 ns | 79.333 ns | 363.673 ns | 73.842 ns | **1.280x** | **5.869x** | **1.192x** |
| `large` 8 MiB | 11990.042 ns | 12972.362 ns | 2336631.245 ns | 11920.888 ns | **1.082x** | **194.881x** | 0.994x |
| `multithread` scratch 4T | 291.94 Mops/s | 322.48 Mops/s | 376.73 Mops/s | 137.20 Mops/s | 0.905x | 0.775x | **2.128x** |
| `procon` 4T | 25.38 Mops/s | 41.18 Mops/s | 40.67 Mops/s | 6.05 Mops/s | 0.616x | 0.624x | **4.197x** |
| `replay` small_churn | 5.876 ns | 5.963 ns | 6.600 ns | 14.070 ns | **1.015x** | **1.123x** | **2.394x** |
| `realloc` grow_shrink | 1794.564 ns | 3914.511 ns | 2220.703 ns | 1190.083 ns | **2.181x** | **1.237x** | 0.663x |

Headline geomean: **1.265x** vs mimalloc, **2.035x** vs glibc, **2.393x** vs jemalloc. Without the jemalloc `large` 8 MiB row, the jemalloc geomean is **1.467x**. Default jemalloc returns that 8 MiB mapping to the OS, so the timed loop pays page faults on every touch.

Losses against mimalloc: `multithread` scratch 4T and `procon` 4T. `realloc grow_shrink` loses to glibc and wins against mimalloc and jemalloc.

## ABI-fair `LD_PRELOAD`

| Suite | yimalloc-preload | mimalloc | jemalloc | glibc | vs mimalloc |
|---|---:|---:|---:|---:|---:|
| `alloc_churn` 64 B | 13.749 ns | 6.415 ns | 7.323 ns | 10.163 ns | 0.467x |
| `micro` 64 B | 14.691 ns | 7.014 ns | 8.166 ns | 10.248 ns | 0.477x |
| `mixed` mixed | 46.776 ns | 69.215 ns | 78.176 ns | 87.081 ns | **1.480x** |
| `multithread` scratch 4T | 245.55 Mops/s | 322.48 Mops/s | 376.73 Mops/s | 137.20 Mops/s | 0.761x |
| `procon` 4T | 21.67 Mops/s | 41.18 Mops/s | 40.67 Mops/s | 6.05 Mops/s | 0.526x |
| `realloc` grow_shrink | 1776.677 ns | 3914.511 ns | 2220.703 ns | 1190.083 ns | **2.203x** |

Preload geomean vs mimalloc: **0.850x**. Default yimalloc preload uses global-dynamic TLS, so each `malloc`/`free` pays `__tls_get_addr`. Native yimalloc uses the Rust API and skips that ABI path.

## RSS

| Phase | yimalloc | yimalloc-preload | glibc | mimalloc | jemalloc |
|---|---:|---:|---:|---:|---:|
| allocate | 216.00 MiB | 216.34 MiB | 201.79 MiB | 225.14 MiB | 220.52 MiB |
| free_all | 11.81 MiB | 15.21 MiB | 200.30 MiB | 227.14 MiB | 225.02 MiB |
| post_blowout_purge | 6.01 MiB | 18.77 MiB | 205.02 MiB | 227.30 MiB | 331.85 MiB |

Rival RSS is the default configuration. mimalloc and jemalloc can return more memory if purge delay / dirty decay is set to zero.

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

Raw logs: `target/bench-results/20261224T122040Z_rivals_full/`.
