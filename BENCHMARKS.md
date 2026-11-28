# Benchmark Results

Environment:
- **CPU / Pinning:** `x86_64`, `taskset -c 0-7` (8 vCPUs), Linux `7.0.0-43-generic`
- **Compiler:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Baseline Build:** `cargo bench --no-default-features` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `stats` disabled)
- **System Allocators Compared (`LD_PRELOAD` on `alloc=system`):**
  - `glibc` (`std::alloc::System` default)
  - `mimalloc v3.2` (`/usr/lib/x86_64-linux-gnu/libmimalloc.so.3`)
  - `jemalloc` (`/usr/lib/x86_64-linux-gnu/libjemalloc.so.2`)

Unless noted otherwise, `yimalloc (classical)` and `glibc` figures come from `taskset -c 0-7 bash benches/run_all.sh --no-default-features --full`, while `mimalloc` and `jemalloc` columns come from `LD_PRELOAD` runs on the same compiled release binaries under `taskset -c 0-7`.

## 1. Alloc Churn (`alloc_churn`, 200k ops, 256 live slots, median of 3 rounds)

| Size (B) | `classical` | `glibc` | `mimalloc v3.2` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 | **4.171 ns** (239.77 Mops/s) | 6.559 ns (152.45 Mops/s) | 8.729 ns (114.56 Mops/s) | 6.760 ns (147.94 Mops/s) |
| 32 | **4.675 ns** (213.89 Mops/s) | 9.707 ns (103.02 Mops/s) | 8.195 ns (122.03 Mops/s) | 11.201 ns (89.28 Mops/s) |
| 64 | **4.294 ns** (232.90 Mops/s) | 9.149 ns (109.30 Mops/s) | 8.340 ns (119.90 Mops/s) | 10.495 ns (95.29 Mops/s) |
| 128 | **4.210 ns** (237.54 Mops/s) | 9.459 ns (105.72 Mops/s) | 9.313 ns (107.38 Mops/s) | 10.112 ns (98.89 Mops/s) |
| 256 | **4.411 ns** (226.70 Mops/s) | 9.105 ns (109.83 Mops/s) | 9.410 ns (106.27 Mops/s) | 11.797 ns (84.76 Mops/s) |
| 512 | **4.150 ns** (240.96 Mops/s) | 8.839 ns (113.14 Mops/s) | 9.314 ns (107.37 Mops/s) | 11.694 ns (85.51 Mops/s) |
| 1024 | **4.344 ns** (230.20 Mops/s) | 9.148 ns (109.31 Mops/s) | 12.058 ns (82.93 Mops/s) | 17.287 ns (57.85 Mops/s) |

## 2. Micro Alloc+Free Pairs (`micro`, 5M iters, median of 3 rounds, ns/op)

| Size (B) | `classical` | `glibc` | `mimalloc v3.2` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 | **3.181 ns** | 3.210 ns | 3.523 ns | 3.389 ns |
| 64 | **3.192 ns** | 7.244 ns | 6.033 ns | 10.977 ns |
| 1024 | **3.209 ns** | 7.260 ns | 8.800 ns | 9.381 ns |

## 3. Multithreaded Scaling (`multithread`, 64 B, 12.8M pairs total, Mops/s)

| Threads | `classical` scratch | `glibc` scratch | `mimalloc v3.2` scratch | `jemalloc` scratch | `classical` cross-thread free |
|---:|---:|---:|---:|---:|---:|
| 1 | **559.73** | 41.72 | 186.99 | 179.53 | 15.11 |
| 2 | **1102.87** | 85.44 | 346.14 | 206.92 | 14.02 |
| 4 | **1531.49** | 142.95 | 147.32 | 372.84 | 12.87 |
| 8 | **2161.38** | 216.29 | 776.32 | 645.12 | 16.85 |

## 4. Producer-Consumer, Larson & Vec-Grow (`procon`, 8 threads, Mops/s)

| Scenario | Ops | `classical` | `glibc` | `mimalloc v3.2` | `jemalloc` |
|---|---:|---:|---:|---:|---:|
| `procon` (4 pairs SPSC) | 2M | **476.68** | 19.02 | 163.63 | 209.41 |
| `larson` (8 workers) | 2M | 143.16 | **152.55** | 87.66 | 131.29 |
| `vec_grow` (8 workers) | 5M | **317.49** | 149.75 | 196.55 | 125.46 |

## 5. Mixed Workload (`mixed`, 100k ops/round, median of 3 interleaved A/B rounds)

| Mode | `classical` | `glibc` | `mimalloc v3.2` | `jemalloc` |
|---|---:|---:|---:|---:|
| `short` | **12.787 ns** (78.21 Mops/s, peak Δ 401 KB) | 18.613 ns (53.73 Mops/s, peak Δ 139 KB) | 40.461 ns (24.72 Mops/s, peak Δ 287 KB) | 62.301 ns (16.05 Mops/s, peak Δ 115 KB) |
| `long` | **41.240 ns** (24.25 Mops/s, peak Δ 6.83 MB) | 49.867 ns (20.05 Mops/s, peak Δ 5.19 MB) | 74.399 ns (13.44 Mops/s, peak Δ 7.55 MB) | 88.774 ns (11.27 Mops/s, peak Δ 4.43 MB) |
| `mixed` | **16.507 ns** (60.58 Mops/s, peak Δ 2.42 MB) | 34.441 ns (29.04 Mops/s, peak Δ 2.55 MB) | 46.832 ns (21.35 Mops/s, peak Δ 2.68 MB) | 86.994 ns (11.50 Mops/s, peak Δ 1.47 MB) |

## 6. Large Objects (`large`, 20k ops, median of 3 rounds, ns/op)

| Size / Pattern | `classical` | `glibc` | `mimalloc v3.2` | `jemalloc` |
|---|---:|---:|---:|---:|
| `64 KiB` | 7.705 ns (129.79 Mops/s) | 15.105 ns | **6.832 ns** (146.37 Mops/s) | 142.987 ns |
| `256 KiB` | **7.729 ns** (129.38 Mops/s) | 12.675 ns | 12.320 ns (81.17 Mops/s) | 131.696 ns |
| `1 MiB` | **9.035 ns** (110.69 Mops/s) | 13.550 ns | 230.129 ns | 140.581 ns |
| `8 MiB` | **7.485 ns** (133.61 Mops/s) | 15.413 ns | 299.210 ns | 6139.359 ns |
| `mixed_live_32` | **8.225 ns** (121.58 Mops/s) | 27.760 ns | 148.179 ns | 922.770 ns |

## 7. Realloc Grow/Shrink Ladder (`realloc`, `64..65536`, 50k ops, median of 3)

| Allocator | `grow_shrink` median | Notes |
|---|---:|---|
| `glibc` | **194.850 ns** | In-place chunk coalescing / `mremap` |
| `classical` | 499.108 ns | Same-class fast path; cross-class copy |
| `mimalloc v3.2` | 948.503 ns | Cross-class reallocation |
| `jemalloc` | 1077.409 ns | Cross-class reallocation |

## 8. Tail Latency (`latency`, 100k samples, ns)

| Size | Allocator | p50 | p99 | p999 | p9999 | max |
|---:|---|---:|---:|---:|---:|---:|
| 64 B | `classical` | 20 | **30** | **30** | **200** | 13,420 |
| 64 B | `glibc` | 20 | 30 | 40 | 210 | **7,310** |
| 64 B | `mimalloc v3.2` | 20 | 40 | 60 | 270 | 259,163 |
| 64 B | `jemalloc` | 20 | 30 | 90 | 2,020 | 75,021 |
| 1024 B | `classical` | 20 | **30** | **30** | **200** | 12,770 |
| 1024 B | `glibc` | 20 | 30 | 40 | 210 | 47,901 |
| 1024 B | `mimalloc v3.2` | 20 | 40 | 40 | 340 | **6,330** |
| 1024 B | `jemalloc` | 20 | 60 | 120 | 250 | 7,580 |

## 9. Memory Footprint & Reclamation (`rss`, `YIMALLOC_BENCH_OPS=200000`, 16..4096 B, 411.21 MB live at allocate)

| Allocator / Config | `allocate` RSS (frag) | `free_every_other` RSS (frag) | `refill_holes` peak RSS (frag) | `free_all` RSS | `small_churn_done` RSS |
|---|---:|---:|---:|---:|---:|
| `classical` | 516.15 MB (1.255x) | 507.42 MB (2.478x) | 517.61 MB (1.261x) | 28.03 MB | 28.15 MB |
| `glibc` | 420.07 MB (1.022x) | 418.47 MB (2.043x) | 420.08 MB (1.024x) | 416.88 MB | 416.88 MB |
| `mimalloc v3.2` (default) | 457.08 MB (1.112x) | 458.69 MB (2.240x) | 462.40 MB (1.127x) | 462.40 MB | 462.44 MB |
| `mimalloc v3.2` (`MIMALLOC_PURGE_DELAY=0`) | 457.08 MB (1.112x) | 455.35 MB (2.223x) | 457.49 MB (1.115x) | **4.66 MB** | **3.62 MB** |
| `jemalloc` (default) | 459.73 MB (1.118x) | 461.34 MB (2.253x) | 469.14 MB (1.143x) | 367.89 MB | 367.89 MB |
| `jemalloc` (`MALLOC_CONF=dirty_decay_ms:0`) | 459.65 MB (1.118x) | 390.74 MB (1.908x) | 459.71 MB (1.120x) | 14.05 MB | 13.30 MB |

Default-mode `run_all.sh --full` (`100k` blocks, 205.61 MB live): `classical` reached 259.61 MB (`1.263x`) at `allocate`, 262.34 MB (`1.279x`) at `refill_holes`, and returned to `21.50 MB` at `free_all`.

## 10. Experimental Routes & Rejected A/B Experiments

### Experimental Feature Variants (measured on baseline `eb638d1`, `YIMALLOC_BENCH_OPS=20000`, `taskset -c 0-7`)
- `x-freelist`: `procon` 30.314 Mops/s, `larson` 8.384 Mops/s, `vec_grow` 28.633 Mops/s; `rss` 55.6 MB peak / 55.9 MB `free_all`
- `x-arena`: `procon` 5.558 Mops/s, `larson` 10.879 Mops/s, `vec_grow` 10.635 Mops/s; `rss` 47.8 MB peak / 48.2 MB `free_all`
- `x-bitmap`: `procon` 32.169 Mops/s, `larson` 9.079 Mops/s, `vec_grow` 67.812 Mops/s; `rss` 56.7 MB peak / 29.3 MB `free_all`

### Rejected A/B Changes on `classical` (measured in isolated experiments and excluded)
1. **Computed `bit_class_index` (`leading_zeros`) instead of `SIZE_TO_CLASS` 4 KiB LUT:** Slower on `alloc_churn` `16 B` (`6.314 ns` vs `4.769 ns`) and `mixed` (`17.565 ns` vs `13.471 ns`).
2. **Expanding `LargeCache` from 16 slots / 16 MiB to 32 slots / 64 MiB:** Regressed `mixed` `short` (`15.693 ns` vs `11.819 ns`).
3. **Expanding `TRANSFER_SHARDS` from 4 to 8:** Regressed `procon` (`190.447 Mops/s` vs `277.624 Mops/s`).
4. **Multi-page `PagePool` (256 KiB / 512 KiB segments over `System`):** Reduced `rss` peak (`516.1 MB` -> `467.7–474.6 MB`), but increased `free_all` retained RSS (`28.0 MB` -> `42.5–67.5 MB`) because `std::alloc::System` cannot `madvise(MADV_DONTNEED)` individual empty 64 KiB pages inside partially-pinned multi-page segments.
