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
| Protocol | `bash benches/run_all.sh --full --rss-compare`, default features, release profile |
| Captured | `2026-12-24T12:05:04Z` |

## Tests

`cargo test` default, `hardening`, `c-abi,hardening`, `profile`, and `x-freelist` passed on this host. `cargo clippy --all-targets -- -D warnings` passed for default features and for the stable full feature list.

## Result vs `std::alloc::System`

Values are medians. Speedup above `1.0x` means yimalloc is faster. For throughput rows, speedup is yimalloc rate divided by System rate.

| Suite | yimalloc | System | Speedup |
|---|---:|---:|---:|
| `alloc_churn` 16 B | 6.178 ns | 10.156 ns | **1.644x** |
| `alloc_churn` 64 B | 6.228 ns | 10.160 ns | **1.631x** |
| `alloc_churn` 1024 B | 6.112 ns | 10.974 ns | **1.795x** |
| `alloc_churn_aligned` 1024/1024 | 6.154 ns | 64.061 ns | **10.410x** |
| `micro` 64 B | 5.967 ns | 10.262 ns | **1.720x** |
| `mixed` mixed | 36.969 ns | 89.246 ns | **2.414x** |
| `large` 64 KiB | 62.372 ns | 71.456 ns | **1.146x** |
| `large` 8 MiB | 12155.522 ns | 12002.180 ns | 0.987x |
| `multithread` scratch 4T | 297.95 Mops/s | 135.68 Mops/s | **2.196x** |
| `procon` 4T | 24.349 Mops/s | 5.748 Mops/s | **4.236x** |
| `replay` small_churn | 10.642 ns | 23.142 ns | **2.175x** |
| `realloc` grow_shrink | 1795.665 ns | 1187.496 ns | 0.661x |
| `realloc` fragmented_rotate | 602.390 ns | 596.137 ns | 0.990x |

`realloc grow_shrink` is the measured loss on this host. `large` 8 MiB and `fragmented_rotate` are within a few percent of System.

## RSS

| Phase | yimalloc RSS | System RSS |
|---|---:|---:|
| allocate | 226484224 B | 211603456 B |
| free_all | 12382208 B | 210046976 B |
| post_blowout_purge | 5726208 B | 214999040 B |

Raw `BENCH|` rows are in `target/bench-results/20261224T120504Z_--full_--rss-compare/`.
