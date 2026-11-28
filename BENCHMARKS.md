# Benchmark Results

Environment & Methodology:
- **CPU / Pinning:** AMD Ryzen 9 9950X (8 vCPUs online `0-7`, `taskset -c 0-7`), Linux `7.0.0-43-generic`
- **Compiler:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Baseline Build:** `cargo bench --no-default-features` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `stats` and `hardening` disabled, portable `x86-64` baseline)
- **Methodology Controls:**
  - `alloc_churn` and `micro` measure standard **`align = 16 B`** allocations as their primary suites and report over-aligned (`align = size`) in separate `*_aligned` suites.
  - All timed allocation loops use `#[inline(never)]` anti-DCE wrappers and `std::hint::black_box`.
  - `large` `mixed_live_32` cycles across 24 randomized distinct sizes (`128..1600 KiB`, ~20.25 MiB live span) decoupled from slot eviction order so it genuinely stresses cache misses past `Tcache.large` (`4 MiB`).
  - `latency` warms 10,000 samples before measuring 100k–200k pairs (note: Linux `Instant::now()` resolution floors p50 readings near 20 ns).
- **System Allocators Compared (`LD_PRELOAD` on `alloc=system`):**
  - `glibc` (`std::alloc::System` default)
  - `mimalloc v3.2.8` (`/usr/lib/x86_64-linux-gnu/libmimalloc.so.3`)
  - `mimalloc v3.7.1` (upstream tag `v3.7.1` compiled from `src/static.c` with `-O3 -fvisibility=hidden -ftls-model=initial-exec -fno-builtin-malloc`: both `base` and `-march=x86-64-v3 -DMI_OPT_SIMD=1`)
  - `jemalloc 5.3` (`/usr/lib/x86_64-linux-gnu/libjemalloc.so.2`)

Unless noted otherwise, `yimalloc` (`baseline`) and `glibc` Rust numbers come from `taskset -c 0-7 bash benches/run_all.sh --no-default-features --full`, and `LD_PRELOAD` comparisons run against those exact compiled binaries under `taskset -c 0-7`.

## 1. Alloc Churn (`alloc_churn`, 200k ops, 256 live slots, median of 3 rounds)

### Standard alignment (`align = 16 B`, ns/op — lower is better)

| Size (B) | `yimalloc` (`base`) | `yimalloc` (`v3`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`base`) | `mimalloc v3.7.1` (`v3`) | `jemalloc` |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 16 | **3.886 ns** (257.3 Mops/s) | 4.193 ns | 5.973 ns | 5.632 ns | 11.242 ns | 7.010 ns | 9.272 ns |
| 32 | **4.382 ns** (228.2 Mops/s) | 5.417 ns | 6.786 ns | 5.746 ns | 11.114 ns | 6.995 ns | 7.262 ns |
| 64 | **4.030 ns** (248.1 Mops/s) | 4.425 ns | 6.346 ns | 7.813 ns | 5.937 ns | 7.311 ns | 7.576 ns |
| 128 | 4.769 ns (209.7 Mops/s) | **4.076 ns** (245.3 Mops/s) | 9.482 ns | 6.422 ns | 6.370 ns | 8.085 ns | 7.076 ns |
| 256 | 5.937 ns (168.4 Mops/s) | **4.750 ns** (210.5 Mops/s) | 10.779 ns | 8.670 ns | 6.020 ns | 8.248 ns | 7.696 ns |
| 512 | 6.208 ns (161.1 Mops/s) | **4.496 ns** (222.4 Mops/s) | 10.890 ns | 7.245 ns | 6.498 ns | 8.036 ns | 7.623 ns |
| 1024 | 6.237 ns (160.3 Mops/s) | **4.363 ns** (229.2 Mops/s) | 10.466 ns | 8.343 ns | 7.814 ns | 8.915 ns | 7.415 ns |

### Over-aligned (`alloc_churn_aligned`, `align = size`, ns/op)

Because `yimalloc` aligns blocks naturally within every small bucket up to `16 KiB`, over-aligned allocations stay on the zero-lock TLS fast path:

| Size & Align (B) | `yimalloc` (`base`) | `yimalloc` (`v3`) | `yimalloc` (`native`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3`) | `jemalloc` |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 64 B | 4.801 ns | 5.548 ns | **4.321 ns** | 13.739 ns | 7.039 ns | 8.879 ns | 11.195 ns |
| 256 B | 6.516 ns | 4.395 ns | **4.211 ns** | 14.146 ns | 8.013 ns | 9.452 ns | 10.579 ns |
| 1024 B | 4.816 ns | **4.178 ns** | **4.178 ns** | 10.173 ns | 11.469 ns | 12.048 ns | 13.213 ns |

## 2. Micro Alloc+Free Pairs (`micro`, 5M iters, median of 3 rounds, ns/op)

| Suite / Size | `yimalloc` (`base`) | `yimalloc` (`v3`) | `yimalloc` (`native`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`base` / `v3`) | `jemalloc` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `micro` `16 B` (`align=16`) | 4.540 | 4.045 | **3.992** | 7.218 | 6.343 | 5.579 / 6.436 | 9.183 |
| `micro` `64 B` (`align=16`) | 4.638 | 4.224 | **4.005** | 7.089 | 6.418 | 5.046 / 6.169 | 8.811 |
| `micro` `1024 B` (`align=16`) | 4.449 | 4.108 | **3.995** | 6.850 | 6.900 | 5.997 / 7.549 | 9.212 |
| `micro_aligned` `64 B` | 4.463 | 3.860 | **3.744** | 8.916 | 7.591 | 8.159 / 10.771 | 10.835 |
| `micro_aligned` `1024 B` | 4.335 | **3.888** | 4.278 | 8.912 | 10.174 | 8.479 / 10.530 | 12.194 |

## 3. Multithreaded Scaling (`multithread`, 64 B, 12.8M pairs total, Mops/s — higher is better)

| Threads | `yimalloc` (`base`) | `yimalloc` (`v3`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3`) | `jemalloc` | `yimalloc` cross-thread free |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | **190.38** | **209.00** | 38.79 | 143.16 | 142.78 | 137.50 | 18.05 |
| 2 | **387.43** | 364.04 | 76.41 | 219.90 | 232.92 | 177.97 | 17.61 |
| 4 | **776.91** | 711.24 | 126.31 | 339.17 | 479.94 | 421.40 | 15.82 |
| 8 | **924.42** | 735.96 | 221.34 | 569.66 | 550.46 | 450.23 | 16.80 |

## 4. Producer-Consumer, Larson & Vec-Grow (`procon`, 8 threads, Mops/s — higher is better)

Nibble-swapped lock-free Vyukov `TRANSFER` slots (`ring_slot_idx`) eliminate cache-line false sharing on producer-consumer handoff:

| Scenario | Ops | `yimalloc` (`base`) | `yimalloc` (`v3`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`base` / `v3`) | `jemalloc` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `procon` (4 pairs SPSC) | 2M / 200k* | **204.45** | 172.72 | 17.51 | 87.57 | 68.40 / 47.01 | 83.42 |
| `larson` (8 workers) | 2M / 200k* | **142.82** | 82.36 | 142.42 | 64.20 | 49.37 / 46.25 | 74.87 |
| `vec_grow` (8 workers) | 5M / 500k* | **236.39** | 184.28 | 140.66 | 116.34 | 106.78 / 126.13 | 68.25 |

*\*`run_all.sh --full` (`base`) ran at 2M/5M scale; `v3` and `LD_PRELOAD` runs used `YIMALLOC_BENCH_OPS=200000` (each reported `achieved_ops` as throughput `Mops/s`).*

## 5. Mixed Workload (`mixed`, `100k`/`200k` ops/round, median of 3 interleaved rounds, ns/op)

| Mode | `yimalloc` (`base`) | `yimalloc` (`v3`) | `yimalloc` (`native`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3`) | `jemalloc` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `short` | 16.162 ns | 14.418 ns | **11.065 ns** | 17.046 ns | 106.834 ns | 67.551 ns | 63.870 ns |
| `long` | 82.904 ns | 44.440 ns | 36.224 ns | 38.803 ns | 53.664 ns | 91.985 ns | 72.781 ns |
| `mixed` | 22.695 ns | 14.970 ns | **13.525 ns** | 39.310 ns | 87.517 ns | 68.546 ns | 73.777 ns |

*(Baseline `mixed` ran 100k ops via `run_all.sh --full`; `v3`, `native`, and `LD_PRELOAD` ran with `YIMALLOC_BENCH_OPS=200000`.)*

## 6. Large Objects (`large`, median of 3 rounds, ns/op)

Inside `Tcache.large` (`<= 4 MiB`, `8` slots), `yimalloc` serves cached large blocks in single-digit nanoseconds. Above `4 MiB` (`8 MiB` + 16 B layout wrapper exceeds the `8 MiB` pooled bin cap, and randomized 24-size `mixed_live_32` spans ~20.25 MiB), allocations intentionally hit `LargeBins` / `mmap` + `MADV_DONTNEED` rather than hoarding megabytes per thread:

| Size / Pattern | `yimalloc` (`base`) | `yimalloc` (`v3`) | `yimalloc` (`native`) | `glibc` | `mimalloc v3.2.8` | `mimalloc v3.7.1` (`v3`) | `jemalloc` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `64 KiB` | 13.197 ns | 8.746 ns | **7.344 ns** | 15.869 ns | 12.034 ns | 22.903 ns | 142.632 ns |
| `256 KiB` | 8.362 ns | 9.919 ns | **7.740 ns** | 22.369 ns | 13.137 ns | 292.376 ns | 213.909 ns |
| `1 MiB` | 13.738 ns | 9.677 ns | **8.174 ns** | 17.049 ns | 217.928 ns | 421.319 ns | 231.885 ns |
| `8 MiB` | 10,091.359 ns | 10,244.284 ns | 10,485.131 ns | **13.852 ns** | 337.808 ns | 910.960 ns | 6,392.778 ns |
| `mixed_live_32` | 3,281.567 ns | 3,584.251 ns | 3,544.540 ns | **102.716 ns** | 296.754 ns | 663.193 ns | 470.500 ns |

## 7. Realloc Grow/Shrink Ladder (`realloc`, `64..65536`, median of 3 rounds)

| Allocator | `grow_shrink` median | Notes |
|---|---:|---|
| `glibc` | **166.170 ns** | In-place chunk coalescing / `mremap` |
| `yimalloc` (`base` / `v3` / `native`) | 432.332 / 476.733 / 453.528 ns | Same-class no-op; `LargeSegmentPool` trailing-granule grow & shrink |
| `mimalloc v3.2.8` | 990.795 ns | Cross-class reallocation |
| `jemalloc 5.3` | 1,095.491 ns | Cross-class reallocation |
| `mimalloc v3.7.1` (`v3` / `base`) | 1,474.537 / 1,517.418 ns | Cross-class reallocation |

## 8. Tail Latency (`latency`, 100k–200k samples after 10k warmup, ns)

| Size | Allocator | p50 | p99 | p999 | p9999 | max |
|---:|---|---:|---:|---:|---:|---:|
| 64 B | `yimalloc` (`base`) | **20** | **30** | **40** | 200 | 143,531 |
| 64 B | `glibc` | **20** | **30** | **40** | **80** | 20,551 |
| 64 B | `mimalloc v3.2.8` | 30 | 50 | 70 | 100 | **11,630** |
| 64 B | `mimalloc v3.7.1` (`v3`) | **20** | 40 | 60 | 220 | 36,901 |
| 64 B | `jemalloc` | 30 | 40 | 140 | 12,930 | 428,245 |
| 1024 B | `yimalloc` (`base`) | **20** | **30** | **40** | **210** | 85,741 |
| 1024 B | `yimalloc` (`v3`) | **20** | **30** | **40** | **100** | 14,940 |
| 1024 B | `glibc` | **20** | **30** | **40** | 210 | **660** |
| 1024 B | `mimalloc v3.2.8` | 30 | 50 | 60 | 500 | 472,656 |
| 1024 B | `mimalloc v3.7.1` (`v3`) | 30 | 50 | 70 | 250 | 9,740 |
| 1024 B | `jemalloc` | 30 | 60 | 80 | **200** | 16,020 |

## 9. Memory Footprint & Reclamation (`rss`, `YIMALLOC_BENCH_OPS=200000`, `16..4096 B`, 392.2 MiB live)

`yimalloc` matches allocator peak RSS and automatically reclaims ~95% of peak RSS on `free_all` with **zero purge-delay flags**, whereas default `glibc`, `mimalloc`, and `jemalloc` retain 351–449 MiB resident unless explicitly tuned:

| Allocator / Config | `allocate` RSS (frag) | `free_every_other` RSS (frag) | `refill_holes` RSS (frag) | `free_all` RSS | `small_churn_done` RSS |
|---|---:|---:|---:|---:|---:|
| `yimalloc` (default, 0 flags) | 439.5 MiB (1.121x) | 435.8 MiB (2.231x) | 440.7 MiB (1.126x) | **22.5 MiB** (`23.6 MB`) | **22.8 MiB** (`23.9 MB`) |
| `glibc` | 400.6 MiB (1.022x) | 399.1 MiB (2.043x) | 400.6 MiB (1.024x) | 397.6 MiB (`416.9 MB`) | 397.6 MiB (`416.9 MB`) |
| `mimalloc v3.2.8` (default) | 435.9 MiB (1.112x) | 437.4 MiB (2.240x) | 441.0 MiB (1.127x) | 441.0 MiB (`462.4 MB`) | 441.0 MiB (`462.5 MB`) |
| `mimalloc v3.2.8` (`PURGE_DELAY=0`) | 435.9 MiB (1.112x) | 434.3 MiB (2.223x) | 436.3 MiB (1.115x) | **4.44 MiB** (`4.66 MB`) | **3.45 MiB** (`3.62 MB`) |
| `mimalloc v3.7.1 v3` (default) | 444.9 MiB (1.134x) | 446.9 MiB (2.288x) | 448.9 MiB (1.147x) | 448.9 MiB (`470.7 MB`) | 448.9 MiB (`470.7 MB`) |
| `mimalloc v3.7.1 v3` (`PURGE_DELAY=0`) | 444.9 MiB (1.134x) | 443.6 MiB (2.271x) | 443.9 MiB (1.134x) | **7.38 MiB** (`7.73 MB`) | **4.73 MiB** (`4.96 MB`) |
| `jemalloc 5.3` (default) | 438.3 MiB (1.118x) | 439.8 MiB (2.252x) | 447.3 MiB (1.143x) | 350.7 MiB (`367.8 MB`) | 350.7 MiB (`367.8 MB`) |
| `jemalloc 5.3` (`dirty_decay_ms:0`) | 438.4 MiB (1.118x) | 372.6 MiB (1.908x) | 438.4 MiB (1.120x) | 13.40 MiB (`14.05 MB`) | 12.68 MiB (`13.30 MB`) |

*(Note: 1 MiB = 1,048,576 B; values in parentheses show decimal MB. In `run_all.sh --full` default `100k` blocks = 196.1 MiB live, `yimalloc` peaked at `223.4 MiB` (`1.142x`) and returned to `20.2 MiB` (`21.2 MB`) on `free_all`.)*

## 10. C ABI Linking Modes (`staticlib` `.a` vs `LD_PRELOAD` `.so`) & Feature Overheads

### 8-Thread C Benchmark Suite (median of 3 runs, Mops/s — higher is better)

On C workloads (`c_threadtest` 64B batch churn, `c_xmalloc` 4-pair cross-thread SPSC ring `32..2048 B`, `c_larson` 1024-slot random `16..1024 B`, `c_mixed_cabi` mixed small/medium/`calloc`/`realloc`/`aligned_alloc`/`malloc_usable_size`), `yimalloc` leads every tested allocator on cross-thread `c_xmalloc` while static linking (`.a`) or `initial-exec` TLS removes dynamic PLT/TLS bottlenecks:

| Allocator / Build | `c_threadtest` | `c_xmalloc` | `c_larson` | `c_mixed_cabi` |
|---|---:|---:|---:|---:|
| `yimalloc` (`staticlib` `.a`, `x86-64-v3`) | 1256.45 | **129.13** | 562.73 | 81.17 |
| `yimalloc` (`staticlib` `.a`, baseline) | 1289.32 | 98.97 | 555.51 | 80.46 |
| `yimalloc` (`LD_PRELOAD`, nightly `initial-exec + v3`) | 1212.47 | 102.28 | 509.68 | 86.05 |
| `yimalloc` (`LD_PRELOAD`, stable `x86-64-v3`) | 733.33 | 112.39 | 447.14 | 77.57 |
| `yimalloc` (`LD_PRELOAD`, stable baseline) | 697.25 | 110.76 | 467.32 | 82.24 |
| `mimalloc v3.7.1` (`static .o`, `v3+SIMD`) | **1939.02** | 90.34 | 898.20 | 141.91 |
| `mimalloc v3.7.1` (`LD_PRELOAD`, `v3+SIMD`) | 1620.99 | 85.64 | **1104.06** | **156.17** |
| `mimalloc v3.7.1` (`LD_PRELOAD`, base) | 1476.09 | 86.16 | 913.66 | 130.64 |
| `mimalloc v3.2.8` (`LD_PRELOAD`) | 1191.76 | 62.24 | 658.23 | 150.40 |
| `jemalloc 5.3` (`LD_PRELOAD`) | 1250.88 | 58.61 | 551.74 | 62.62 |
| `glibc` | 308.15 | 5.67 | 559.87 | 70.60 |

### Opt-in `hardening` & `stats` Feature Costs (`alloc_churn`, `align = 16 B`, ns/op)

Default builds pay zero overhead (`3.886 / 4.030 / 6.237 ns` at `16 / 64 / 1024 B`). Opting into safety or global telemetry measures as:

| Feature Profile | `16 B` | `64 B` | `1024 B` | `64 B` (`align=64`) | `1024 B` (`align=1024`) |
|---|---:|---:|---:|---:|---:|
| Default (`--no-default-features`) | **3.886 ns** | **4.030 ns** | **6.237 ns** | **4.801 ns** | **4.816 ns** |
| `--features hardening` (atomic `alloc_bits` double-free bitmap, XOR freelist, poisoning, guard pages) | 14.526 ns | 17.106 ns | 20.153 ns | 16.215 ns | 18.785 ns |
| `--features stats` (3 global atomics per alloc & free) | 28.713 ns | 30.495 ns | 28.415 ns | 29.255 ns | 31.870 ns |
