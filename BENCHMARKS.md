# Benchmark Results

Environment:
- **CPU / Pinning:** AMD Ryzen 9 9950X (8 vCPUs online `0-7`, `taskset -c 0-7`), Linux `7.0.0-43-generic`
- **Compiler:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Baseline Build:** `cargo bench --no-default-features` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `stats` disabled, portable `x86-64` baseline)
- **System Allocators Compared (`LD_PRELOAD` on `alloc=system`):**
  - `glibc` (`std::alloc::System` default)
  - `mimalloc v3.2.8` (`/usr/lib/x86_64-linux-gnu/libmimalloc.so.3`, baseline x86-64 build from distro package)
  - `jemalloc` (`/usr/lib/x86_64-linux-gnu/libjemalloc.so.2`)

Unless noted otherwise, `yimalloc (classical)` and `glibc` Rust columns come from `taskset -c 0-7 bash benches/run_all.sh --no-default-features --full`, while `mimalloc` and `jemalloc` Rust columns come from `LD_PRELOAD` runs on the same compiled release binaries under `taskset -c 0-7`.

## 1. Alloc Churn (`alloc_churn`, 200k ops, 256 live slots, median of 3 rounds)

| Size (B) | `classical` | `glibc` | `mimalloc v3.2.8` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 | **6.120 ns** (163.41 Mops/s)* | 10.804 ns | 5.278 ns (189.45 Mops/s) | 8.393 ns |
| 32 | **4.960 ns** (201.62 Mops/s) | 9.772 ns | 8.180 ns (122.25 Mops/s) | 9.942 ns |
| 64 | **4.370 ns** (228.84 Mops/s) | 8.964 ns | 9.381 ns (106.60 Mops/s) | 11.061 ns |
| 128 | **4.581 ns** (218.28 Mops/s) | 9.591 ns | 7.857 ns (127.28 Mops/s) | 11.247 ns |
| 256 | **4.945 ns** (202.21 Mops/s) | 8.964 ns | 7.583 ns (131.88 Mops/s) | 10.844 ns |
| 512 | **4.331 ns** (230.89 Mops/s) | 9.064 ns | 9.008 ns (111.01 Mops/s) | 12.297 ns |
| 1024 | **4.259 ns** (234.80 Mops/s) | 8.840 ns | 10.983 ns (91.05 Mops/s) | 10.964 ns |

*\*Isolated A/B run on the same binary measured `classical` `16 B` at `4.976 ns` (`baseline`) and `3.975 ns` (`-C target-cpu=x86-64-v3`), vs `5.278 ns` for `mimalloc`.*

## 2. Micro Alloc+Free Pairs (`micro`, 5M iters, median of 3 rounds, ns/op)

| Size (B) | `classical` | `glibc` | `mimalloc v3.2.8` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 | 3.246 ns | **2.940 ns** | 3.272 ns | 3.516 ns |
| 64 | **3.037 ns** | 7.024 ns | 5.930 ns | 9.521 ns |
| 1024 | **3.149 ns** | 6.904 ns | 8.127 ns | 9.292 ns |

## 3. Multithreaded Scaling (`multithread`, 64 B, 12.8M pairs total, Mops/s)

| Threads | `classical` scratch | `glibc` scratch | `mimalloc v3.2.8` scratch | `jemalloc` scratch | `classical` cross-thread free |
|---:|---:|---:|---:|---:|---:|
| 1 | **570.44** | 44.78 | 203.77 | 203.21 | 19.82 |
| 2 | **871.70** | 82.25 | 435.24 | 387.83 | 19.05 |
| 4 | **976.09** | 134.61 | 588.52 | 732.03 | 17.25 |
| 8 | **1975.27** | 235.02 | 1021.95 | 944.66 | 20.02 |

## 4. Producer-Consumer, Larson & Vec-Grow (`procon`, 8 threads, Mops/s)

| Scenario | Ops | `classical` | `glibc` | `mimalloc v3.2.8` | `jemalloc` |
|---|---:|---:|---:|---:|---:|
| `procon` (4 pairs SPSC) | 2M | **246.84** | 16.72 | 159.45 | 192.32 |
| `larson` (8 workers) | 2M | 144.34 | 140.71 | 116.04 | **169.36** |
| `vec_grow` (8 workers) | 5M | **302.50** | 190.10 | 267.78 | 169.27 |

## 5. Mixed Workload (`mixed`, 100k ops/round, median of 3 interleaved A/B rounds)

| Mode | `classical` | `glibc` | `mimalloc v3.2.8` | `jemalloc` |
|---|---:|---:|---:|---:|
| `short` | **12.562 ns** (79.61 Mops/s, peak Δ 373 KB) | 16.214 ns (61.67 Mops/s, peak Δ 139 KB) | 109.269 ns (9.15 Mops/s, peak Δ 569 KB) | 54.975 ns (18.19 Mops/s, peak Δ 168 KB) |
| `long` | 65.172 ns (15.34 Mops/s, peak Δ 6.19 MB) | **32.086 ns** (31.17 Mops/s, peak Δ 3.48 MB) | 73.870 ns (13.54 Mops/s, peak Δ 5.87 MB) | 104.816 ns (9.54 Mops/s, peak Δ 4.12 MB) |
| `mixed` | **16.196 ns** (61.75 Mops/s, peak Δ 324 KB) | 29.152 ns (34.30 Mops/s, peak Δ 2.81 MB) | 90.694 ns (11.03 Mops/s, peak Δ 3.06 MB) | 67.240 ns (14.87 Mops/s, peak Δ 0 B) |

## 6. Large Objects (`large`, 20k ops, median of 3 rounds, ns/op)

Direct VM pooling (`SmallSegmentPool` + `LargeBins` / `LargeSegmentPool`) brings `256 KiB` and `1 MiB` ahead of `mimalloc v3.2.8`:

| Size / Pattern | `classical` | `glibc` | `mimalloc v3.2.8` | `jemalloc` |
|---|---:|---:|---:|---:|
| `64 KiB` | **7.591 ns** (131.73 Mops/s) | 12.783 ns | 10.071 ns (99.30 Mops/s) | 134.119 ns |
| `256 KiB` | **7.794 ns** (128.30 Mops/s) | 10.697 ns | 11.121 ns (89.92 Mops/s) | 199.379 ns |
| `1 MiB` | **6.309 ns** (158.50 Mops/s) | 10.812 ns | 223.001 ns (4.48 Mops/s) | 241.351 ns |
| `8 MiB` | **7.011 ns** (142.64 Mops/s) | 11.377 ns | 295.303 ns (3.39 Mops/s) | 6221.736 ns |
| `mixed_live_32` | **12.415 ns** (80.55 Mops/s) | 847.158 ns | 138.851 ns (7.20 Mops/s) | 936.521 ns |

## 7. Realloc Grow/Shrink Ladder (`realloc`, `64..65536`, 50k ops, median of 3)

| Allocator | `grow_shrink` median | Notes |
|---|---:|---|
| `glibc` | **175.247 ns** | In-place chunk coalescing / `mremap` |
| `classical` | 455.218 ns | Same-class fast path; `LargeSegmentPool` trailing-granule grow |
| `mimalloc v3.2.8` | 874.767 ns | Cross-class reallocation |
| `jemalloc` | 972.925 ns | Cross-class reallocation |

## 8. Tail Latency (`latency`, 100k samples, ns)

| Size | Allocator | p50 | p99 | p999 | p9999 | max |
|---:|---|---:|---:|---:|---:|---:|
| 64 B | `classical` | 20 | **30** | **30** | 210 | 759,759 |
| 64 B | `glibc` | 20 | 30 | 40 | **160** | 19,350 |
| 64 B | `mimalloc v3.2.8` | 20 | 50 | 60 | 230 | 50,071 |
| 64 B | `jemalloc` | 20 | 30 | 80 | 700 | **10,870** |
| 1024 B | `classical` | 20 | **30** | **30** | **100** | 31,241 |
| 1024 B | `glibc` | 20 | 30 | 40 | 110 | **8,770** |
| 1024 B | `mimalloc v3.2.8` | 30 | 40 | 60 | 4,290 | 161,552 |
| 1024 B | `jemalloc` | 20 | 50 | 70 | 210 | 13,840 |

## 9. Memory Footprint & Reclamation (`rss`, `YIMALLOC_BENCH_OPS=200000`, 16..4096 B, 411.21 MB live)

With `SmallSegmentPool` + `LargeBins`, `yimalloc` matches `mimalloc` and `jemalloc` peak RSS while immediately reclaiming empty pages without requiring purge-delay tuning (`460.89 MB` vs prior `516.15 MB` over `System`):

| Allocator / Config | `allocate` RSS (frag) | `free_every_other` RSS (frag) | `refill_holes` peak RSS (frag) | `free_all` RSS | `small_churn_done` RSS |
|---|---:|---:|---:|---:|---:|
| `classical` | 460.89 MB (1.121x) | 456.99 MB (2.231x) | 462.15 MB (1.126x) | 23.60 MB | 23.87 MB |
| `glibc` | 420.08 MB (1.022x) | 418.48 MB (2.043x) | 420.09 MB (1.024x) | 416.89 MB | 416.89 MB |
| `mimalloc v3.2.8` (default) | 457.08 MB (1.112x) | 458.69 MB (2.240x) | 462.41 MB (1.127x) | 462.41 MB | 462.44 MB |
| `mimalloc v3.2.8` (`MIMALLOC_PURGE_DELAY=0`) | 457.09 MB (1.112x) | 455.36 MB (2.223x) | 457.50 MB (1.115x) | **4.67 MB** | **3.63 MB** |
| `jemalloc` (default) | 459.72 MB (1.118x) | 461.34 MB (2.253x) | 469.14 MB (1.143x) | 367.88 MB | 367.88 MB |
| `jemalloc` (`MALLOC_CONF=dirty_decay_ms:0`) | 459.74 MB (1.118x) | 390.83 MB (1.908x) | 459.79 MB (1.120x) | 14.14 MB | 13.38 MB |

Default-mode `run_all.sh --full` (`100k` blocks, 205.61 MB live): `classical` reached `231.89 MB` (`1.128x`) at `allocate`, `234.30 MB` (`1.142x`) at `refill_holes`, and returned to `21.22 MB` at `free_all`.

## 10. C ABI Linking Modes & ISA Experiments (Ryzen 9 9950X)

### Static C Linking vs `LD_PRELOAD` (C benchmark suite, Mops/s, higher is better)

Standard C shared libraries built with stable `rustc` use `global-dynamic` TLS (`__tls_get_addr@PLT`) and PLT jumps for `malloc`/`free`. Linking `libyimalloc_preload.a` statically (or using `-Z tls-model=initial-exec` on nightly) eliminates both bottlenecks:

| Allocator / Link Mode | `c_threadtest` | `c_xmalloc` | `c_larson` | `c_mixed_cabi` |
|---|---:|---:|---:|---:|
| `yimalloc` (`staticlib` `.a`, stable) | **949.54** | **281.63** | 185.97 | **89.31** |
| `yimalloc` (`LD_PRELOAD`, stable) | 626.41 | 241.68 | **204.88** | 59.20 |
| `yimalloc` (`LD_PRELOAD`, nightly `initial-exec` + `x86-64-v3`) | 793.80 | **326.85** | 175.87 | **92.17** |
| `mimalloc v3.2.8` (`LD_PRELOAD`) | 910.13 | 136.61 | 96.61 | 56.66 |
| `jemalloc` (`LD_PRELOAD`) | 567.36 | 74.18 | 131.19 | 35.93 |
| `glibc` | 820.95 | 21.04 | 66.64 | 23.93 |

### CPU Target Flags on Rust Benches (`baseline` vs `x86-64-v3` vs `native` `znver5`)

- `alloc_churn` median across `16..1024 B`:
  - `baseline` (`x86-64`): `4.976 / 4.954 / 4.730 / 4.438 / 4.484 / 4.698 / 4.391 ns`
  - `x86-64-v3`: **`3.975 / 4.190 / 3.972 / 4.110 / 4.193 / 4.060 / 3.836 ns`** (`238.5–260.7 Mops/s`)
  - `native` (`znver5`): `4.944 / 4.235 / 4.731 / 4.731 / 4.546 / 5.736 / 4.889 ns`
- `large` (`64K / 256K / 1M / 8M / mixed_live_32`, ns/op): `native` lowered `64K` and `256K` further to `4.788 / 4.959 ns` (vs `baseline` `6.884 / 6.940 ns`).

## 11. Experimental Routes & Rejected A/B Experiments

### Rejected A/B Changes on `classical` (measured in isolated experiments and excluded)
1. **Computed `bit_class_index` (`leading_zeros`) instead of `SIZE_TO_CLASS` 4 KiB LUT:** Slower on `alloc_churn` `16 B` (`6.314 ns` vs `4.769 ns`) and `mixed` (`17.565 ns` vs `13.471 ns`).
2. **Expanding `LargeCache` from 16 slots / 16 MiB to 32 slots / 64 MiB:** Regressed `mixed` `short` (`15.693 ns` vs `11.819 ns`).
3. **Expanding `TRANSFER_SHARDS` from 4 to 8:** Regressed `procon` (`190.447 Mops/s` vs `277.624 Mops/s`).
