# Benchmark Results

**Current headline:** `v0.3.1` on Intel Xeon, 4 vCPUs, Ubuntu 24.04, compared with mimalloc `v3.7.3`, jemalloc `5.4.0`, and glibc `2.39`. Protocol and tables: [`docs/benchmarks.md`](docs/benchmarks.md). Machine record: [`results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md`](results/intel-xeon-ubuntu-24.04-linux-v0.3.1.md). Reproduce with `bash benches/run_rivals.sh --full`.

This document keeps the earlier campaign tables, separated by host:

- **Platform A (Sections §1–§10, plus Campaign v2 / Rust-App / Idle-RSS 0.1.x):** AMD Ryzen 9 9950X (`8` vCPUs online `0-7`, `taskset -c 0-7`), Linux `7.0.0-43-generic` / `7.0.0-44-generic`, Ubuntu 26.04 `glibc 2.43`, measured on `0.1.0` / `0.1.1` (`cargo bench --no-default-features`).
- **Platform B ([`v0.2.0` on 2-vCPU Intel Xeon VM](#platform-b-2-vcpu-intel-xeon--230-ghz-vm-v020-2026-11-30)):** Intel Xeon @ 2.30 GHz (`2` vCPUs, `Linux 6.18.57 #1-NixOS`, Ubuntu 24.04 `glibc 2.39-0ubuntu8.12`, `libmimalloc2.0 2.1.2+ds-2`), measured cleanly unloaded on the **`v0.2.0`** tree (`2026-11-30`) against both `glibc 2.39` and `libmimalloc 2.1.2` across all Rust suites, `12`-thread idle-RSS, 7 pure-Rust apps, C-ABI `LD_PRELOAD`, and `--features hardening`/`stats`.
- **Platform C ([`v0.2.0` on 2-vCPU AMD EPYC 9684X Cloud VM](#platform-c-v020-on-2-vcpu-amd-epyc-9684x-cloud-vm-2026-12-14)):** `v0.2.0` headline run (`2026-12-14`), Debian 13 `glibc 2.41`, default features, all nine Rust suites (`bash benches/run_all.sh --full`) against `std::alloc::System` only.
- **Platform E ([`v0.3.0` frozen tree](#platform-e--v030-frozen-tree-5-process-interleaved)):** historical `v0.3.0` run (`2026-12-24`), AMD Ryzen 9 9950X 8-vCPU guest, `glibc 2.43`, 5-process interleaved suites against `std::alloc::System`, plus the 7-app campaign against `System` and `mimalloc`.
- **Windows `v0.3.1`:** Intel Xeon Platinum 8559C, 4 vCPU, Windows Server 2022, native `VirtualAlloc` backend. Machine-named record: [`results/intel-xeon-platinum-8559c-windows-server-2022-v0.3.1.md`](results/intel-xeon-platinum-8559c-windows-server-2022-v0.3.1.md).

### Platform A Environment & Methodology (`0.1.x`, Ryzen 9 9950X)
- **CPU / Pinning:** AMD Ryzen 9 9950X (8 vCPUs online `0-7`, `taskset -c 0-7`), Linux `7.0.0-43-generic`
- **Compiler:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Baseline Build:** `cargo bench --no-default-features` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `stats` and `hardening` disabled, portable `x86-64` baseline)
- **Methodology Controls:**
  - `alloc_churn` and `micro` measure standard **`align = 16 B`** allocations as their primary suites and report over-aligned (`align = size`) in separate `*_aligned` suites.
  - All timed allocation loops use `#[inline(never)]` anti-DCE wrappers and `std::hint::black_box`.
  - `large` `mixed_live_32` cycles across 24 randomized distinct sizes (`128..1600 KiB`, ~20.25 MiB live span) decoupled from slot eviction order so it genuinely stresses cache misses past `Tcache.large` (`4 MiB` in `0.1.x`).
  - `latency` warms 10,000 samples before measuring 100k–200k pairs (note: Linux `Instant::now()` resolution floors p50 readings near 20 ns).
- **System Allocators Compared (`LD_PRELOAD` on `alloc=system`):**
  - `glibc` (`std::alloc::System` default)
  - `mimalloc v3.2.8` (`/usr/lib/x86_64-linux-gnu/libmimalloc.so.3`)
  - `mimalloc v3.7.1` (upstream tag `v3.7.1` compiled from `src/static.c` with `-O3 -fvisibility=hidden -ftls-model=initial-exec -fno-builtin-malloc`: both `base` and `-march=x86-64-v3 -DMI_OPT_SIMD=1`)
  - `jemalloc 5.3` (`/usr/lib/x86_64-linux-gnu/libjemalloc.so.2`)

Unless noted otherwise, Platform A `yimalloc` (`baseline`) and `glibc` Rust numbers come from `taskset -c 0-7 bash benches/run_all.sh --no-default-features --full`, and `LD_PRELOAD` comparisons run against those exact compiled binaries under `taskset -c 0-7`.

### Methodology caveats

- Harness: each suite performs an unmeasured warmup pass (10% of iterations in `common::time_ops`, 10% in `micro`) and reports the **median of 3** measured A/B-interleaved rounds (`ROUNDS = 3` in `benches/*.rs`); treat ±few-% differences as noise.
- Op counts are equalized between `yimalloc` and `System` inside each binary, but not across hosts or build variants: Platform A (`8` vCPU) multithread/procon tests scale up to `8` threads whereas Platform B (`2` vCPU) scales automatically to `2` threads (`available_parallelism()`). Thread counts are listed in every table.
- Latency: `Instant::now()` quantization (~10–15 ns on Linux) floors hot/slow `p50` readings near 20–40 ns; compare shapes rather than timer floors.
- Cross-thread handoff: `multithread` cross-thread free and `procon` measure SPSC handoff alongside allocation cost; they are not comparable to single-thread `ns/op` tables.
- RSS: `rss` (`benches/rss.rs`) includes the harness's own pre-faulted bookkeeping `Vec`; allocator-only idle comparisons are measured cleanly by the standalone `12`-thread idle-RSS harness under Platform B and `reports/2026-11-29/rss/`.
- Platform A tables (§1–§10, v2, rust-app, idle-RSS 0.1.x) remain verbatim historical runs; **`v0.2.0` measurements are preserved in [Platform B](#platform-b-2-vcpu-intel-xeon--230-ghz-vm-v020-2026-11-30) and [Platform C](#platform-c-v020-on-2-vcpu-amd-epyc-9684x-cloud-vm-2026-12-14) below.**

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

Inside `Tcache.large` (`<= 4 MiB`, `8` slots), `yimalloc` serves cached large blocks in single-digit nanoseconds. Above `4 MiB` (`8 MiB` objects exceed `LARGE_POOL_MAX = 1 MiB`, so they always take the standalone `mmap` path; randomized 24-size `mixed_live_32` spans ~20.25 MiB), allocations intentionally hit `mmap` + `MADV_DONTNEED` rather than hoarding megabytes per thread:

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

---


---


---

## Pure-Rust applications (end-to-end, 2026-11-28)

Full method, per-app min/max/CV, TLS A/B and the `mimalloc`-crate analysis:
[`reports/2026-11-28/rust-app/REPORT.md`](reports/2026-11-28/rust-app/REPORT.md).
Raw: `rust-app/logs/` (25 logs = 5 allocators x 5 interleaved reps), `raw.tsv`, `summary.tsv`,
`totals.tsv`, `paired.tsv`, `tls/disasm.txt`, `mi-ffi.txt`, `synth/logs/` (20 logs).
**Every number is parsed from a saved log; none is hand-typed.**

**Why this section exists.** The sections below measure *allocation loops*, where allocation is 100 % of
the work. Applications are different: allocation is a small fraction of wall time. This section answers the
practical question — in a **pure Rust program** (one `#[global_allocator]`, no C ABI, no preload), how much
does the allocator actually change total runtime?

**Harness.** `/tmp/yimalloc-app`, outside the repo (**the repo stays zero-dependency**). 7 std-only apps run
sequentially in one process: `hashmap_strings`, `vec_churn`, `json_build`, `btreemap_order`,
`sort_strings`, `threads_reduce` (8 threads), `live_eviction`. Identical source for all variants via a
compile-time feature switch, separate `CARGO_TARGET_DIR` per variant, fixed xorshift64 seeds,
`black_box` + `static` sink so nothing can be elided. `YVA_SCALE=7`, single-thread apps pinned to CPU 0,
`threads_reduce` pinned 0-7, **5 interleaved process reps with rotated variant order**. Noise floor:
**median CV 9.08 %** over 35 (app, variant) cells.

**Correctness gates.** All 5 allocators produced **exactly one distinct checksum for each of the 7 apps**
(175 rows). A counting build measured **9.48 M allocations / 5.20 GB** across the 7 apps, proving the
allocator was genuinely called — checksums alone cannot prove that.

### Per-app medians (ms) and ratios

| app | yimalloc | yim-HEAD | rusty_alloc | mimalloc crate | glibc System | ym/glibc | ym/HEAD | ym/rusty | ym/mimalloc |
|---|---|---|---|---|---|---|---|---|---|
| `hashmap_strings` | 731.8 | 748.2 | 897.6 | 1241.2 | 987.9 | 1.350 | 1.022 | 1.227 | 1.696 |
| `vec_churn` | 179.5 | 190.0 | 206.2 | 280.2 | 283.0 | 1.576 | 1.058 | 1.149 | 1.561 |
| `json_build` | 52.5 | 53.2 | 41.8 | 37.0 | 47.5 | 0.905 | 1.013 | 0.796 | 0.705 |
| `btreemap_order` | 293.7 | 283.3 | 302.4 | 364.5 | 366.6 | 1.248 | 0.965 | 1.030 | 1.241 |
| `sort_strings` | 133.8 | 130.5 | 111.7 | 116.8 | 155.0 | 1.159 | 0.975 | 0.835 | 0.874 |
| `threads_reduce` | 9.2 | 9.0 | 10.9 | 12.1 | 10.5 | 1.148 | 0.987 | 1.191 | 1.320 |
| `live_eviction` | 65.7 | 67.0 | 64.5 | 86.0 | 143.8 | 2.190 | 1.021 | 0.982 | 1.310 |

Ratio **>1 means yimalloc is faster**. **`json_build` is the consistent loss** (0.705 vs the mimalloc crate,
0.796 vs `rusty_alloc`, 0.905 vs glibc): many small `String` allocations feeding one growing buffer.
`sort_strings` also loses to both pure-Rust rivals (0.835 / 0.874).

### Geomean over the 7 apps, and the paired end-to-end test

| comparison | geomean | yimalloc advantage | W/T/L |
|---|---|---|---|
| vs `System` (glibc 2.43) | **1.3206x** | **+32.06 %** | 3W / 3T / 1L |
| vs `mimalloc` crate 0.1.52 | **1.1960x** | **+19.60 %** | 2W / 4T / 1L |
| vs `rusty_alloc` 2.6.0 | 1.0173x | +1.73 % | 0W / 5T / 2L |
| vs yimalloc-HEAD (pre-remediation) | 1.0055x | +0.55 % | **0W / 7T / 0L** |

**Paired per-rep totals** (rival / yimalloc, same rep index — robust to the one cold first rep):
`System` **1.3274** (yimalloc faster in **5/5** reps), `mimalloc` crate **1.3081** (**5/5**),
yimalloc-HEAD 1.0110 (3/5, TIE), `rusty_alloc` **0.9766** (2/5 — yimalloc **2.3 % slower**).

### Verdict

Allocator choice changes a pure-Rust program's total runtime by **~2-33 %**, not by multiples: the
allocation-time share is only **3-22 %** per app (estimate from 7.6-10.1 ns/op x allocation count).
yimalloc beats glibc by **~33 %** and the `mimalloc` crate by **~31 %** end-to-end, is **~2 % behind**
`rusty_alloc`, and the remediation fixes are **performance-neutral** (0/7/0) — they bought correctness, not
speed. In the allocation-only synthetic loop the same comparison is **+70.7 %** vs the mimalloc crate,
which is exactly the difference between measuring an allocator and measuring a program.

**Rust-league caveat, stated explicitly.** `libmimalloc-sys` alone does not implement `GlobalAlloc`, so the
correct comparison is the `mimalloc` crate. Its `MiMalloc` calls `mi_malloc_aligned`/`mi_free` through a GOT
slot (**23 + 88 call sites** found by `objdump`), and `libmimalloc-sys` compiles C with `cc` to plain object
files, so **no LTO can inline across that boundary**. Those numbers therefore include a Rust->C FFI call per
allocation; that cost is **not** attributed to the mimalloc core, and the earlier `LD_PRELOAD` mimalloc
numbers belong to the separate **C-boundary route** framing, not this one.

### TLS/ABI lever: worth ~0 in pure Rust

The PIE pure-Rust binary imports `U __tls_get_addr@GLIBC_2.3` but has **0 call sites**, **no PLT stub** and
**no dynamic relocation** for it; the non-PIE build drops the import entirely, and nightly
`-Z tls-model=initial-exec` also compiles to 0 calls. yimalloc's thread cache is reached with inline
`%fs`-relative accesses (14 total). A/B deltas (non-PIE -3.75 % on yimalloc but -0.04 % on `System`, all
ranges overlapping => TIE) are code-layout noise. **There is no dynamic TLS call on the pure-Rust path to
optimise**, so the C-ABI TLS/ABI levers cannot pay off here.

**Deferred, not claimed:** the optional preload hot-path optimisation was not implemented (the user's
question excludes the C ABI, and the gate was not met). No optimisation is claimed and nothing was reverted.

---

## Rust-vs-Rust and Rust-vs-C (2026-11-28)

Full tables, method and exclusions: [`reports/2026-11-28/rust-vs/REPORT.md`](reports/2026-11-28/rust-vs/REPORT.md).
Raw: `rust-vs/logs/` (30 logs), `raw.tsv` (180 rows), `summary.tsv`, `geomeans.tsv`.

**Definitions.** *rust-rust* = pure-Rust allocator vs pure-Rust allocator on an identical Rust
workload (`#[global_allocator]` on both sides). *rust-c* = Rust workload whose allocation route
goes through libc `malloc`, with yimalloc interposed as an LD_PRELOAD cdylib. *ABI overhead* =
the same yimalloc, reached via the Rust API vs via the C/preload boundary.

**Method.** Harness at `/tmp/yimalloc-rust-vs` (**outside the repo — the repo stays
zero-dependency**). One identical workload source, compile-time allocator switch; xorshift64 with
fixed seeds; `YVB_OPS=200000`; `taskset -c 0-7`; `timeout 120`; **5 interleaved process reps** with
deterministic per-rep variant rotation; 30 logs, all exit 0, 0 timeouts. TIE = min–max ranges
overlap. Measured noise floor: **median CV 9.58%** (36 cells) on this shared 8-vCPU VM.

**`rusty_alloc 2.6.0` was really used** — fetched from crates.io (index HTTP 200) and compiled;
no FALLBACK. Its presence is printed by the binary itself (`allocator=rusty_alloc-2.6.0`).

### rust-rust: yimalloc vs `rusty_alloc` 2.6.0

| comparison | geomean | W/T/L |
|---|---|---|
| yimalloc vs `rusty_alloc` 2.6.0 | **1.142x** (0/4/0) | |
| yimalloc vs Rust `System` (anchor) | **1.216x** (1/2/1) | |

**Verdict:** yimalloc is **~14% faster than rusty_alloc 2.6.0** on the median of 4 valid benches
and **~22% faster than the Rust `System` anchor**, but every per-bench comparison is a TIE at this
host's noise level — the direction is consistent (0 losses to rusty_alloc) without being
statistically separable bench-by-bench. That is an honest "ahead, not proven per-bench".

### rust-c: yimalloc through the C allocation path

| comparison | geomean | W/T/L |
|---|---|---|
| yimalloc (C path) vs glibc 2.43 | **0.877x** (0/3/1) | |
| yimalloc (C path) vs mimalloc 3.2 | **1.040x** (1/3/0) | |
| yimalloc (C path) vs jemalloc 2 | **1.051x** (1/2/1) | |

**Verdict:** through the C boundary yimalloc is at **parity-to-slightly-ahead of mimalloc (+4.0%)**
and **jemalloc (+5.1%)**, but **~12% behind glibc** — the reverse of the Rust-native framing,
because the C path adds the preload wrapper cost on top of the same allocator.

### ABI overhead: yimalloc Rust API vs yimalloc through the C boundary

| comparison | cost factor | W/T/L |
|---|---|---|
| Rust API vs C boundary | **1.386x** (2/2/0) | |

**Verdict:** reaching yimalloc through the C ABI/preload boundary costs **~39% more wall time**
(geomean 1.386x; 2 wins / 2 ties / 0 losses for the Rust API). The overhead is PLT indirection +
`__tls_get_addr` + the preload shim's size→bucket hash lookup, and it is large enough to explain
why the rust-c framing loses to glibc while the rust-rust framing beats `System`.

### Where yimalloc loses

| framing | bench | yimalloc | rival | verdict |
|---|---|---|---|---|
| rust-rust | realloc_ladder | 519.745 ns/op | sys-glibc 379.901 ns/op | **0.731x** |
| rust-c | realloc_ladder | 575.977 ns/op | sys-glibc 379.901 ns/op | **0.660x** |
| rust-c | churn_mixed | 18.166 ns/op | jemalloc-c 15.332 ns/op | **0.844x** |

**Excluded (with reasons, not hidden).** `large_objects` is INVALID: LLVM elided the
alloc/write/free loop in the `sys` build (0.176–0.192 ns/op identical across four different
allocators ⇒ 468 ns for 2600 allocations), so only yimalloc/rusty_alloc really allocated.
`mt_churn_8t` is INVALID: harness SPSC-ring livelock, per-rep values bimodal, CV > 6000%.
Large-object behaviour is not left unmeasured — the `strace`-verified bench-v2 result
(8 MiB: 665x behind glibc, `LARGE_POOL_MAX = 1 MiB`) stands.

**Checksums.** Every bench produced exactly one distinct checksum across all six variants
(e.g. `churn_fixed` = 2630925), proving identical arithmetic. Checksums cannot prove the
allocator was called — stated explicitly because they did not catch the elided `large_objects` loop.

---

## Measured 2026-11-28 — rigorous campaign (v2)

This supersedes the pilot section below. Full protocol, per-metric tables and exclusions:
[`reports/2026-11-28/bench-v2/scorecard.md`](reports/2026-11-28/bench-v2/scorecard.md).
Raw data: `bench-v2/logs/` (180 logs), `raw.tsv` (2320 rows), `summary-v2.tsv` (51 valid metrics).

**Method.** 9 benches x 4 variants x **5 independent process reps**, one process per run, variants
interleaved and order-rotated between reps, `YIMALLOC_BENCH_OPS=100000` identical for every variant,
`taskset -c 0` (single-thread) / `-c 0-7` (multithread+procon), 1 warmup + 3 harness rounds, median of
the 5 process medians, `timeout 120` (0 timeouts).

**Interposition was proven, not assumed.** The bench binary defines no allocator symbols;
`LD_DEBUG=bindings` resolves `malloc`/`free`/`calloc`/`realloc` to `libc.so.6` (glibc),
`libyimalloc_preload.so` (yimalloc), `libmimalloc.so.3` (mimalloc 3.2) and `libjemalloc.so.2`
(jemalloc). Proof files: `bench-v2/proof/`.

**Noise floor:** glibc's own `system` row has **CV 14.5 %** across 5 processes on this shared
8-vCPU VM (min 5.90 / max 8.21 ns). Differences below ~15 % are therefore reported as TIE, using
min–max range overlap.

### Headline: overall geomean advantage (per-bench geomeans, then geomean across benches)

| comparison | all 51 valid metrics | excl. `large` 8 MiB | excl. all of `large` |
|---|---|---|---|
| yimalloc vs **glibc** | **0.864x** | 0.973x | 1.197x |
| yimalloc vs **mimalloc** | **0.800x** | 0.861x | 0.914x |
| yimalloc vs **jemalloc** | **1.118x** | 1.156x | 1.051x |

**Reading this:** `1.000x` = parity. yimalloc is **behind glibc (~14 %)** and **behind mimalloc (~20 %)**
overall, and **ahead of jemalloc (~12 %)**. Removing the single worst confounded row (8 MiB) moves
vs-glibc to ~parity; removing `large` entirely (yimalloc's weakest area) puts yimalloc ~20 % ahead of
glibc and ~5 % ahead of jemalloc, still ~9 % behind mimalloc. There is **no** subset of the data in
which yimalloc leads mimalloc.

### Win / tie / loss (vs the best rival on each metric, 51 valid metrics)

| WIN | TIE | LOSE | INVALID |
|---|---|---|---|
| 0 | 32 | 19 | 0 |

**Zero outright wins.** 32 of 51 metrics are ties inside the host's noise band; 19 are losses.

### Per-bench geomean (valid metrics, `1.0` = parity with that rival)

| bench | vs glibc | vs mimalloc | vs jemalloc | metrics |
|---|---|---|---|---|
| alloc_churn | 0.925 | 0.738 | 0.902 | 10 |
| micro | 0.773 | 0.818 | 1.117 | 5 |
| mixed | 1.009 | 0.860 | 0.925 | 3 |
| large | 0.088 | 0.316 | 1.731 | 5 |
| multithread | 2.212 | 0.667 | 0.754 | 4 |
| procon | 2.639 | 1.563 | 1.369 | 3 |
| realloc | 1.010 | 0.878 | 1.347 | 1 |
| latency | 0.830 | 1.120 | 1.090 | 20 |

### Where yimalloc loses (real magnitudes)

| metric | yim | best rival | ratio | conservative |
|---|---|---|---|---|
| large `ns_per_op|size=8388608` | 9804.3680 | glibc 14.7220 | **0.002x** | 0.001x |
| large `ns_per_op|pattern=mixed_live_32` | 3148.3060 | glibc 80.5040 | **0.026x** | 0.021x |
| large `ns_per_op|size=262144` | 32.6720 | mimalloc 13.4910 | **0.413x** | 0.380x |
| large `ns_per_op|size=65536` | 30.7110 | mimalloc 13.0900 | **0.426x** | 0.364x |
| large `ns_per_op|size=1048576` | 31.8800 | glibc 14.4640 | **0.454x** | 0.306x |
| alloc_churn `ns_per_op|size=16|align=16` | 8.4710 | mimalloc 4.9330 | **0.582x** | 0.425x |
| multithread `ops_per_s|scenario=scratch|threads=4` | 317442823.4630 | mimalloc 514681987.2480 | **0.617x** | 0.428x |
| alloc_churn `ns_per_op|size=64|align=16` | 9.6420 | mimalloc 5.9720 | **0.619x** | 0.464x |
| alloc_churn `ns_per_op|size=32|align=16` | 8.8640 | mimalloc 5.6040 | **0.632x** | 0.493x |
| mixed `ns_per_op|mode=mixed` | 91.9600 | mimalloc 60.4190 | **0.657x** | 0.536x |

**8 MiB is a 665x loss, and it is architectural, not noise.** `strace -c` shows yimalloc issuing
~2x the `mmap`/`munmap` calls of glibc (396 760 vs 198 398 `munmap`) because `LARGE_POOL_MAX` is
1 MiB: every larger block pays a fresh `mmap`+`munmap` pair (~9.8 us) and the memory goes back to
the OS. glibc instead raises its dynamic `mmap` threshold and serves 8 MiB from a retained heap
arena (14.7 ns). yimalloc is trading speed for RSS here — the same design that makes `free_all`
RSS low makes large-object churn slow.

**Small-object hot path is ~1.5–1.7x behind mimalloc** (8.47 vs 4.93 ns at 16 B), consistent across
all 5 reps; that is a genuine per-operation cost, not measurement noise.

**Where yimalloc does well:** `procon` 2.6x and `multithread` 2.2x ahead of glibc, `mixed` at parity
with glibc, and modestly ahead of jemalloc on `realloc`, `micro` and `latency` tails.

### Corrections to the pilot

* **`mixed short` was a pilot artifact.** The pilot's glibc 2.25x lead does **not** reproduce: with 5
  reps and 100k ops the four allocators are within 3 % (yim 5.585, glibc 5.566, mimalloc 5.454,
  jemalloc 5.624 ns) and the verdict is **TIE**. `short` mode is immediate free of every allocation,
  so it measures pure per-op alloc/free cost, which is dominated by the harness's own loop.
* **The ~40 % spread in identical in-process rows was pilot noise.** The pilot had 1 process rep; with
  5 reps the in-process `impl=yimalloc` route has a **median CV of 3.0 %** across preload variants
  (10 of 64 metrics exceed 10 %, all in `multithread`/`latency-max`/`procon-8t` where thread
  scheduling dominates). Identical-code rows are therefore trustworthy at this rep count.
* **Sub-nanosecond rows are gone from the comparison.** `realloc/grow_shrink` still prints a
  ~0.001 ns System row (harness artifact); it is **excluded**, not reported.

### Not measured / not comparable

* `rss` emits only `alloc=classical` — **no interposable row**, so RSS is not compared across allocators.
* `multithread --scenario=cross_thread_free` emits no System row — excluded from comparison.
* `x-*` feature routes, aarch64/16K/64K-page kernels, forced-THP and turbo control were not measured.
* cpufreq governor, turbo and `/sys/fs/cgroup/cpu.max` were **unreadable** in this VM, so frequency
  scaling could not be pinned; this is the main reason the noise band is ~15 % rather than ~2 %.

---

### Pilot (20k ops, 1 process rep) — superseded, kept for audit trail


**These are the only measured numbers in this file.** Every value below was produced on
2026-11-28 on the machine recorded in `reports/2026-11-28/env.txt` and is traceable to a raw
log in `reports/2026-11-28/bench/`. Numbers in all sections *above* this one are **historical,
pre-remediation** and were not re-measured.

### Environment

```
# Environment — yimalloc benchmark/verification run
date_utc: 2026-11-29T02:04:04Z
git_head: c961951
git_dirty_files: 38
uname: Linux 153-56-168-85 7.0.0-44-generic #44-Ubuntu SMP PREEMPT_DYNAMIC Fri Nov  6 02:38:04 UTC 2026 x86_64 GNU/Linux
nproc: 8
cpu_model: AMD Ryzen 9 9950X 16-Core Processor
thp: always [madvise] never
libc: ldd (Ubuntu GLIBC 2.43-2ubuntu2.7) 2.43
rustc: rustc 1.100.0 (0ef1bc386 2026-11-09)
cargo: cargo 1.100.0 (3acc79c0c 2026-11-05)
mimalloc: /usr/lib/x86_64-linux-gnu/libmimalloc.so.3
jemalloc: /usr/lib/x86_64-linux-gnu/libjemalloc.so.2
taskset: /usr/bin/taskset
bench_policy: harness-internal warmup=1 round + 3 measured rounds (median) where implemented; LD_PRELOAD variant switching; taskset -c 0-7
```

### Variants and method

* `glibc` — no `LD_PRELOAD`; `system` rows use glibc 2.43 `malloc`.
* `yimalloc-preload` — `LD_PRELOAD=preload/target/release/libyimalloc_preload.so`.
* `mimalloc` — `LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libmimalloc.so.3` (mimalloc 3.2).
* `jemalloc` — `LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libjemalloc.so.2`.
* Every bench binary prints **two routes**: `impl=yimalloc` (yimalloc's in-process classical
  route, identical in all four runs) and `impl=system` (the `std::alloc` path that LD_PRELOAD
  interposes — this is the allocator comparison).
* Harness policy: 1 warmup round + 3 measured rounds, median reported (`stat=median`);
  `latency`/`rss` emit a single distribution/phase snapshot instead.
* Command shape, `taskset -c 0-7`, `--offline`:

```bash
YIMALLOC_BENCH_OPS=20000 YIMALLOC_MICRO_ITERS=20000 taskset -c 0-7 \
  cargo bench --offline --bench <bench>
# add LD_PRELOAD=<lib>.so for the preload variants
```

Operation counts were reduced to 20 000 (harness default 200 000) to stay inside the run
budget; that makes absolute ns/op noisier than a full run but the variants are directly
comparable because they used identical counts.

### alloc_churn

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| ns_per_op size=16 | 10.005 | 13.904 | 5.189 | 6.976 |
| ns_per_op size=64 | 10.835 | 11.408 | 5.431 | 11.562 |
| ns_per_op size=256 | 11.662 | 13.149 | 6.521 | 12.001 |
| ns_per_op size=1024 | 10.961 | 9.843 | 7.807 | 8.258 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| ns_per_op size=16 | 6.044 | 5.578 | 3.649 | 3.689 |
| ns_per_op size=64 | 6.260 | 3.875 | 3.584 | 6.442 |
| ns_per_op size=256 | 6.857 | 6.617 | 3.859 | 5.533 |
| ns_per_op size=1024 | 6.201 | 4.294 | 4.041 | 3.901 |

### micro

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| ns_per_op size=16 | 5.056 | 8.511 | 7.303 | 8.782 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| ns_per_op size=16 | 4.852 | 3.637 | 5.242 | 4.897 |

### large

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| ns_per_op size=65536 | 12.779 | 34.513 | 20.539 | 140.643 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| ns_per_op size=65536 | 8.621 | 12.851 | 15.312 | 12.719 |

### mixed

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| ns_per_op mode=short | 5.636 | 6.526 | 6.122 | 5.420 |
| ns_per_op mode=long | 57.581 | 45.810 | 45.039 | 35.263 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| ns_per_op mode=short | 12.680 | 12.265 | 16.106 | 16.337 |
| ns_per_op mode=long | 44.826 | 36.997 | 47.949 | 33.969 |

### multithread

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| ops_per_s threads=1 scratch | 40150443.713 | 93092913.127 | 154233535.841 | 143089343.645 |
| ops_per_s threads=4 scratch | 117973317.938 | 251049947.760 | 294157593.552 | 366282651.738 |
| ops_per_s threads=8 scratch | 153229130.342 | 327217351.314 | 426054142.827 | 423729655.183 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| ops_per_s threads=1 scratch | 208975531.741 | 132991323.979 | 208099323.206 | 224826699.014 |
| ops_per_s threads=4 scratch | 412177925.618 | 563334411.591 | 430446995.665 | 796243720.250 |
| ops_per_s threads=8 scratch | 395634910.577 | 437411983.653 | 625325792.295 | 537339648.194 |

### procon

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| mops scenario=procon threads=8 | 13.233 | 108.426 | 64.524 | 63.452 |
| mops scenario=larson threads=8 | 58.009 | 70.871 | 41.685 | 45.852 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| mops scenario=procon threads=8 | 87.074 | 17.527 | 124.876 | 99.858 |
| mops scenario=larson threads=8 | 63.162 | 65.359 | 72.769 | 68.140 |

### realloc

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| ns_per_op pattern=grow_shrink | **0.001** ⚠ | **0.001** ⚠ | **0.002** ⚠ | **0.001** ⚠ |
| ns_per_op pattern=fragmented_rotate | 233.991 | 176.690 | 175.362 | 245.651 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| ns_per_op pattern=grow_shrink | 1116.868 | 1097.197 | 1151.010 | 1045.169 |
| ns_per_op pattern=fragmented_rotate | 212.898 | 220.414 | 227.587 | 219.624 |

### latency

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|
| p50 hot size=64 | 30 | 30 | 30 | 30 |
| p99 hot size=64 | 40 | 40 | 50 | 40 |

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| p50 hot size=64 | 20 | 20 | 20 | 20 |
| p99 hot size=64 | 30 | 30 | 30 | 30 |

### rss

**`system` route (the allocator comparison)**

| metric | glibc | yimalloc-preload | mimalloc | jemalloc |
|---|---|---|---|---|

**`yimalloc` in-process route** (same code in every column; spread is noise)

| metric | glibc-run | yimalloc-preload-run | mimalloc-run | jemalloc-run |
|---|---|---|---|---|
| rss_bytes after free_all (1 thread) | 49803264 | 50356224 | 50286592 | 52613120 |

### Invalid measurements (reported, not silently dropped)

`realloc` / `grow_shrink` / `system` reports **0.001–0.002 ns** for all four preload
allocators. A `realloc` that grows and copies cannot complete in a picosecond, so this is a
harness artifact (the System step ladder does not time the same work), not a result. Those
four rows are marked `INVALID_SUB_NS` in `reports/2026-11-28/bench/summary.tsv` and shown as ⚠.
The `fragmented_rotate` realloc pattern is valid for both routes.

### Caveats

* **x86_64 only, 4 KiB pages.** No aarch64 cross-build and no qemu were run, so the
  large-page-kernel behaviour fixed in this cycle is untested on real 16/64 KiB kernels.
* Single host, single run per bench/variant (the harness medians internally); no
  cross-machine or cross-boot comparison.
* `larson` is reported as `scenario=larson` inside `procon`; `vec_grow` exists only in the raw logs.
* Only the default (classical) build was measured; `x-*` feature routes were not benchmarked.
* RSS after `free_all` still includes the retained warm pools; `yimalloc::purge()` was not
  invoked in the rss bench.
* Historical tables above remain as previously measured and are not comparable to these rows.

Machine-readable form: `reports/2026-11-28/bench/summary.tsv`; per-bench narrative:
`reports/2026-11-28/bench/summary.md`.


## Idle-RSS campaign, 0.1.0 vs 0.1.1 (2026-11-29)

Separate harness (`/tmp/yimalloc-rss`, source kept in
`reports/2026-11-29/rss/harness-main.rs.txt`): 12 worker threads on 8 CPUs,
burst -> half-free -> park -> `purge()` -> join, 5 process reps, median
`VmRSS` in MB. Full logs and per-category runs: `reports/2026-11-29/rss/`.

This campaign answers one question only: **does the 0.1.1 `purge()` ordering fix
actually return pages to the OS?** It is not a throughput benchmark.

| Build | start | pre_purge | post_purge | after_join | final |
|---|---:|---:|---:|---:|---:|
| 0.1.0 `c961951` (no `purge` symbol) | 2.64 | 250.71 | 250.78 | 41.30 | 41.30 |
| 0.1.0 `fec54ff` (pre-fix purge order) | 2.63 | 250.64 | 234.71 | 44.91 | 30.23 |
| `0.1.1` RC (fixed order) | 2.65 | 254.16 | 230.47 | 48.86 | **23.11** |
| glibc `System` (reference) | 2.38 | 296.82 | 296.88 | 4.29 | 4.29 |

| Build | pre -> post | purge bytes returned | after_join -> final |
|---|---:|---:|---:|
| 0.1.0 `c961951` | **+0.06 MB** | 0 B | 0.00 |
| 0.1.0 `fec54ff` | −15.93 MB | 16.12 MiB | −14.68 MB |
| `0.1.1` RC | **−23.69 MB** | **24.11 MiB** | −25.75 MB |

Per-rep pre->post deltas (kB) for the 0.1.1 RC: −24256, −24160, −24016, −24096,
−24256. `purge1` returns everything; `purge2`/`purge3` return 0 B (the pre-fix
build still returned 64 KiB on `purge2`, i.e. leftover work).

**Caveat, stated plainly:** `purge()` alone does not close the parked-thread
gap. ~230 MB stays resident with 12 threads parked, of which 143.21 MB is the
mandatory live set; after the threads exit, a further 13.48 MiB is returned.
The purgeable improvement is localised to the `large` category: after purge
84.24 vs 92.25 MB (−8.0 MB) and at `final` 3.15 vs 11.16 MB (−8.0 MB), matching
the extra 8 MiB returned (`24.00` vs `16.00` MiB, i.e. the
`LARGE_BIN_MAX_BYTES = 8 MiB` cap). `small` and `medium` show no purge effect in
either build — their retention is per-thread `Tcache`, which is design and is
released only at thread exit. Byte-level evidence:
`reports/2026-11-29/rss/REPORT.md`.

---

## Platform B: 2-vCPU Intel Xeon @ 2.30 GHz VM (`v0.2.0`, 2026-11-30)

All measurements in this section ran cleanly unloaded on **Host B** (`v0.2.0` release tree) after all verification gates completed (`rustc 1.100.0`, `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `--no-default-features`).

### Host B Hardware & Environment Summary (paired alongside Host A 9950X)

| Property | Host A (`0.1.x` Campaign) | Host B (`v0.2.0` Campaign, current) |
|---|---|---|
| CPU Model | `AMD Ryzen 9 9950X 16-Core Processor` | `Intel(R) Xeon(R) CPU @ 2.30GHz` (`family 6, model 63`) |
| Online vCPUs | **8** (`0-7`, `1` thread/core) | **2** (`0-1`, `2` cores/socket, `1` thread/core) |
| Cache Hierarchy | Hidden in VMware guest | L1d `32 KiB`, L1i `32 KiB`, L2 `256 KiB`, L3 `45 MiB` |
| RAM / Swap / THP | `15 GiB` / `9.9 GiB` / `always [madvise] never` | `7.8 GiB` / `8.0 GiB` / `always [madvise] never` |
| Kernel / OS | `Linux 7.0.0-43/44` (Ubuntu 26.04) | `Linux 6.18.57 #1-NixOS` (Ubuntu 24.04.5 LTS) |
| `glibc` baseline | `2.43` | `2.39-0ubuntu8.12` |
| `mimalloc` rival | `3.2.8` & custom `3.7.1` (`v3+SIMD`) | `libmimalloc2.0 2.1.2+ds-2` (`LD_PRELOAD` `/usr/lib/x86_64-linux-gnu/libmimalloc.so.2`) |
| Multithread sweep | Scales automatically up to **8 threads** | Scales automatically up to **2 threads** (`available_parallelism()`) |

### Overall Geomean Scorecard (32 throughput/latency medians across 7 interleaved suites)

Each suite uses interleaved A/B rounds inside the same binary process (median of 3 measured rounds after warmup), testing `yimalloc v0.2.0` once directly against `glibc 2.39` (`std::alloc::System`) and once against `LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libmimalloc.so.2` (`2.1.2+ds-2`). Values **`> 1.0x` mean `yimalloc v0.2.0` is faster**:

| Suite | Metrics (`n`) | `yimalloc v0.2.0` vs `glibc 2.39` | `yimalloc v0.2.0` vs `libmimalloc 2.1.2` |
|---|---:|---:|---:|
| `alloc_churn` (`16..1024` + aligned) | 10 | **`1.996x`** | **`1.016x`** |
| `micro` (`16/64/1024` + aligned) | 5 | **`1.665x`** | **`1.481x`** |
| `mixed` (`short` / `long` / `mixed`) | 3 | **`1.722x`** | **`1.630x`** |
| `large` (`64K..8M` + `mixed_live_32`) | 5 | `0.965x` | **`1.257x`** |
| `realloc` (`grow_shrink`, `fragmented_rotate`) | 2 | `0.790x` | **`1.085x`** |
| `multithread` (`1T`/`2T` scratch + cross-thread) | 4 | **`2.590x`** | **`1.277x`** |
| `procon` (`procon`, `larson`, `vec_grow`, `2T`) | 3 | **`3.729x`** | **`1.621x`** |
| **Overall Geomean** | **32** | **`1.766x`** | **`1.257x`** |

---

### B.1 Single-Thread Churn & Micro (`alloc_churn`, `micro`, ns/op — lower is better)

| Suite / Workload | `yimalloc` (vs glibc run) | `glibc 2.39` | `ym / glibc` | `yimalloc` (vs mi run) | `libmimalloc 2.1.2` | `ym / mi` |
|---|---:|---:|---:|---:|---:|---:|
| `alloc_churn 16 B` (`align=16`) | 15.777 ns | 25.435 ns | **1.612x** | 14.990 ns | **13.163 ns** | 0.878x |
| `alloc_churn 32 B` (`align=16`) | 15.307 ns | 25.140 ns | **1.642x** | 14.963 ns | **13.585 ns** | 0.908x |
| `alloc_churn 64 B` (`align=16`) | 14.992 ns | 24.057 ns | **1.605x** | 15.023 ns | **13.643 ns** | 0.908x |
| `alloc_churn 128 B` (`align=16`) | 14.975 ns | 23.958 ns | **1.600x** | 14.809 ns | **14.297 ns** | 0.965x |
| `alloc_churn 256 B` (`align=16`) | 15.044 ns | 23.919 ns | **1.590x** | 14.756 ns | **13.761 ns** | 0.933x |
| `alloc_churn 512 B` (`align=16`) | 15.334 ns | 24.028 ns | **1.567x** | 14.954 ns | **14.002 ns** | 0.936x |
| `alloc_churn 1024 B` (`align=16`) | **15.069 ns** | 24.159 ns | **1.603x** | **14.886 ns** | 15.201 ns | **1.021x** |
| `alloc_churn_aligned 64/64` | **15.372 ns** | 29.267 ns | **1.904x** | **14.987 ns** | 17.809 ns | **1.188x** |
| `alloc_churn_aligned 256/256` | **15.467 ns** | 29.060 ns | **1.879x** | **14.847 ns** | 18.322 ns | **1.234x** |
| `alloc_churn_aligned 1024/1024` | **15.121 ns** | 156.580 ns | **10.355x** | **14.980 ns** | 19.234 ns | **1.284x** |
| `micro 16 B` (`align=16`) | **14.106 ns** | 21.067 ns | **1.493x** | **14.064 ns** | 20.748 ns | **1.475x** |
| `micro 64 B` (`align=16`) | **14.017 ns** | 20.989 ns | **1.497x** | **14.013 ns** | 21.110 ns | **1.506x** |
| `micro 1024 B` (`align=16`) | **13.971 ns** | 21.033 ns | **1.505x** | **13.928 ns** | 16.483 ns | **1.183x** |
| `micro_aligned 64/64` | **14.020 ns** | 27.435 ns | **1.957x** | **14.158 ns** | 26.004 ns | **1.837x** |
| `micro_aligned 1024/1024` | **14.001 ns** | 27.226 ns | **1.945x** | **14.175 ns** | 20.887 ns | **1.474x** |

---

### B.2 Mixed, Large, and Realloc (`ns/op` — lower is better)

| Suite / Case | `yimalloc` (vs glibc run) | `glibc 2.39` | `ym / glibc` | `yimalloc` (vs mi run) | `libmimalloc 2.1.2` | `ym / mi` |
|---|---:|---:|---:|---:|---:|---:|
| `mixed short` (`0` live) | **37.270 ns** | 44.779 ns | **1.201x** | **40.240 ns** | 102.235 ns | **2.541x** |
| `mixed long` (`4096` live, `2.75 MiB` vs `6.15 MiB` RSS delta) | **39.521 ns** | 72.572 ns | **1.836x** | **43.417 ns** | 55.933 ns | **1.288x** |
| `mixed mixed` (`4096` live, `2.40 MiB` vs `12.63 MiB` RSS delta) | **62.150 ns** | 143.768 ns | **2.313x** | **77.687 ns** | 102.842 ns | **1.324x** |
| `large 64 KiB` | **73.084 ns** | 90.854 ns | **1.243x** | **73.039 ns** | 88.173 ns | **1.207x** |
| `large 256 KiB` | **212.675 ns** | 248.716 ns | **1.169x** | **225.065 ns** | 537.393 ns | **2.388x** |
| `large 1 MiB` | **1,142.208 ns** | 1,168.584 ns | **1.023x** | **1,208.989 ns** | 1,887.016 ns | **1.561x** |
| `large 8 MiB` | 28,645.920 ns | **25,805.585 ns** | 0.901x | 32,887.210 ns | **29,872.955 ns** | 0.908x |
| `large mixed_live_32` | 4,823.214 ns | **3,005.934 ns** | 0.623x | 5,084.829 ns | **3,910.240 ns** | 0.769x |
| `realloc grow_shrink` | 3,787.412 ns | **2,314.482 ns** | 0.611x | **4,154.630 ns** | 5,222.343 ns | **1.257x** |
| `realloc fragmented_rotate` | **1,053.429 ns** | 1,075.459 ns | **1.021x** | 1,071.112 ns | **1,003.349 ns** | 0.937x |

---

### B.3 Multithreaded Scaling & Cross-Thread Producer-Consumer (`2` vCPUs on Host B, higher is better)

*(Thread counts automatically match `available_parallelism() = 2` on Host B vs `8` on Host A.)*

| Suite / Scenario | `yimalloc` | `glibc 2.39` | `ym / glibc` | `yimalloc` (vs mi run) | `libmimalloc 2.1.2` | `ym / mi` |
|---|---:|---:|---:|---:|---:|---:|
| `multithread` `scratch` `1T` (`ops/s`) | **63.14M** | 21.54M | **2.932x** | **62.85M** | 61.30M | **1.025x** |
| `multithread` `scratch` `2T` (`ops/s`) | **126.57M** (`2.005x` scaling) | 43.02M | **2.942x** | **124.78M** (`1.985x` scaling) | 117.08M | **1.066x** |
| `multithread` `cross_thread_free` `1T` (`ops/s`) | **51.89M** | 29.93M | **1.734x** | **51.10M** | 34.80M | **1.468x** |
| `multithread` `cross_thread_free` `2T` (`ops/s`) | **12.64M** | 4.20M | **3.008x** | **12.96M** | 7.82M | **1.656x** |
| `procon` (`2T`, Mops/s) | **34.125** | 4.522 | **7.546x** | **36.296** | 17.098 | **2.123x** |
| `larson` (`2T`, Mops/s) | **64.242** | 27.122 | **2.369x** | **56.733** | 46.293 | **1.226x** |
| `vec_grow` (`2T`, Mops/s) | **45.741** | 15.771 | **2.900x** | **44.424** | 27.156 | **1.636x** |

---

### B.4 Latency (`latency`, ns) & Self-RSS Phases (`rss`, MiB)

| Size / Mode | Allocator | `p50` | `p99` | `p999` | `p9999` | `max` |
|---:|---|---:|---:|---:|---:|---:|
| `64 B` (`hot`) | `yimalloc v0.2.0` | **42 ns** | **44 ns** | **52 ns** | **186 ns** | 313,273 ns |
| `64 B` (`hot`) | `glibc 2.39` | 46 ns | 50 ns | 67 ns | 5,185 ns | **39,077 ns** |
| `64 B` (`slow`) | `yimalloc v0.2.0` | **40 ns** | **44 ns** | **53 ns** | **333 ns** | **36,104 ns** |
| `64 B` (`slow`) | `glibc 2.39` | 50 ns | 53 ns | 68 ns | 5,542 ns | 58,341 ns |
| `1024 B` (`hot`) | `yimalloc v0.2.0` | **42 ns** | **44 ns** | **51 ns** | 5,133 ns | 58,535 ns |
| `1024 B` (`hot`) | `glibc 2.39` | 46 ns | 65 ns | 90 ns | **4,586 ns** | **55,808 ns** |
| `1024 B` (`slow`) | `yimalloc v0.2.0` | **40 ns** | **42 ns** | **52 ns** | **207 ns** | **38,893 ns** |
| `1024 B` (`slow`) | `glibc 2.39` | 51 ns | 69 ns | 135 ns | 5,793 ns | 39,291 ns |

`benches/rss.rs` (`100k` LCG blocks, `mt_threads = 4`, MiB = `bytes / 1048576`):
`allocate`: live `196.09 MiB` / RSS `216.14 MiB` (`1.102x`) -> `free_all`: `10.44 MiB` -> `mt_allocate (4T)`: `98.04 MiB` live / `109.40 MiB` RSS (`1.116x`) -> `mt_free`: `15.03 MiB` -> `blowout_4k_16k`: `80.00 MiB` live / `90.67 MiB` RSS -> **`post_blowout_purge` (`live = 0`): `4.65 MiB`** (`4,874,240 B`, peak `VmHWM = 216.23 MiB`).

---

### B.5 3-Way 12-Thread Idle-RSS Comparison (`MiB`, median of 3 runs)

Reproduces the 12-thread mixed-churn idle-RSS protocol (`small = 20000`, `medium = 2000`, `large = 200 × 64 KiB`, park -> `purge()` -> join -> `purge()` -> final idle, `/proc/self/status` KiB / `1024`):

| Allocator | `pre_purge` | `purge()` returned | `post_purge` | `after_join` | `final_purge` | **`final` RSS** | **Peak `VmHWM`** |
|---|---:|---:|---:|---:|---:|---:|---:|
| **`yimalloc v0.2.0`** | **248.45 MiB** | **38.50 MiB** | **221.81 MiB** | 44.29 MiB | 27.28 MiB | **2.14 MiB** (`2,196 KiB`) | **248.45 MiB** |
| `libmimalloc 2.1.2` | 323.06 MiB | 0.00 MiB | 323.06 MiB | 321.94 MiB | 0.00 MiB | **1.45 MiB** (`1,484 KiB`) | 323.06 MiB |
| `glibc 2.39` | 295.52 MiB | 0.00 MiB | 295.53 MiB | **2.82 MiB** | 0.00 MiB | 2.82 MiB (`2,888 KiB`) | 296.09 MiB |

Compared against the historical Host A `0.1.0` (`41.30 MiB`) and `0.1.1` (`23.11 MiB`) runs, **`v0.2.0` drops final idle RSS to `2.14 MiB`** (**`19.3x`** lower than `0.1.0`, **`10.8x`** lower than `0.1.1`) while holding peak `VmHWM` **74.6 MiB below `libmimalloc 2.1.2`** and **47.6 MiB below `glibc 2.39`**. *(Note: `libmimalloc 2.1.2` on thread exit drops to `1.45 MiB` at the cost of holding `321.94 MiB` resident while parked and peaking at `323.06 MiB` `VmHWM`.)*

---

### B.6 7-App Pure-Rust Benchmark (`YVA_SCALE = 3`, ms — lower is better, median of 3 runs)

| App (`threads_reduce = 2T`) | `yimalloc v0.2.0` | `libmimalloc 2.1.2` | `glibc 2.39` | `ym` vs `mi` | `ym` vs `glibc` |
|---|---:|---:|---:|---:|---:|
| `hashmap_strings` | 42.79 ms | **39.41 ms** | 49.24 ms | 0.921x | **1.150x** |
| `vec_churn` | 21.50 ms | **15.15 ms** | 27.78 ms | 0.705x | **1.292x** |
| `json_build` | 13.65 ms | **13.17 ms** | 16.46 ms | 0.964x | **1.205x** |
| `btreemap_order` | 22.12 ms | **20.52 ms** | 24.43 ms | 0.928x | **1.104x** |
| `sort_strings` | 15.06 ms | **14.10 ms** | 19.36 ms | 0.937x | **1.285x** |
| `threads_reduce` (`2T`) | **3.70 ms** | 5.53 ms | 4.53 ms | **1.495x** | **1.224x** |
| `live_eviction` | 24.53 ms | **20.36 ms** | 30.88 ms | 0.830x | **1.259x** |
| **`TOTAL` / 7-App Geomean** | **142.67 ms** | **132.30 ms** | 175.04 ms | **`0.945x`** | **`1.215x`** |

---

### B.7 C-ABI `LD_PRELOAD` Benchmark (`cabi_bench`, median of 3 runs, ns/op) & Hardening/Stats Cost

Verified with `LD_DEBUG=bindings` confirming symbol binding (`malloc`, `calloc`, `realloc`, `free`) to both `libyimalloc_preload.so` and `libmimalloc.so.2`:

| C-ABI Churn Size | `yimalloc v0.2.0` (`LD_PRELOAD`) | `libmimalloc 2.1.2` (`LD_PRELOAD`) | `glibc 2.39` | `ym` vs `mi` | `ym` vs `glibc` |
|---|---:|---:|---:|---:|---:|
| `64 B` | **21.06 ns** | 25.52 ns | 21.25 ns | **1.212x** | **1.009x** |
| `1024 B` | **21.00 ns** | 25.66 ns | 21.18 ns | **1.222x** | **1.009x** |
| `64 KiB` | 45.86 ns | **30.80 ns** | 47.12 ns | 0.672x | **1.027x** |
| `256 KiB` | **48.89 ns** | 291.22 ns | 199.62 ns | **5.957x** | **4.083x** |

Opt-in feature costs on Host B (`alloc_churn`, median of 3 rounds, ns/op):

| Profile | `16 B` | `64 B` | `256 B` | `1024 B` | `1024 B` (`align=1024`) |
|---|---:|---:|---:|---:|---:|
| Default (`--no-default-features`) | **15.777 ns** | **14.992 ns** | **15.044 ns** | **15.069 ns** | **15.121 ns** |
| `--features hardening` (`alloc_bits` + XOR + `0xDF` UAF poison sweep) | 47.046 ns | 52.663 ns | 91.190 ns | 254.518 ns | 254.559 ns |
| `--features stats` (atomic counters) | 62.183 ns | 62.298 ns | 62.194 ns | 62.104 ns | 62.071 ns |

---

## Platform C: `v0.2.0` on 2-vCPU AMD EPYC 9684X Cloud VM (`2026-12-14`)

Full default-feature Rust suite run on the current `v0.2.0` tree against `std::alloc::System` (`glibc 2.41`), executed with `bash benches/run_all.sh --full` (`cargo bench`, release profile `opt-level = 3`, `lto = "thin"`, `codegen-units = 1`). This campaign covers the in-tree Rust suites only; `libmimalloc`/`jemalloc`, C-ABI `LD_PRELOAD`, the 7-app pure-Rust suite, 12-thread idle-RSS, and `hardening`/`stats` feature costs were **not** re-run here (see Platforms A/B above).

### C.1 Environment & Method

| Property | Value |
|---|---|
| CPU | `AMD EPYC 9684X 96-Core Processor`, **2 vCPUs** online (`0-1`), `1` thread/core, KVM, ~`2.55 GHz` reported |
| Caches | L1d `32 KiB`, L1i `32 KiB`, L2 `1 MiB`, L3 `96 MiB` |
| Memory / THP | `8.3 GiB` total (`~7.6 GiB` available), no swap, THP `[never]` |
| Kernel / OS | `Linux 6.18.66-cloudflare-microvm-2026.12.2 x86_64` / Debian GNU/Linux 13 (trixie) |
| libc | `ldd (Debian GLIBC 2.41-12+deb13u6) 2.41` |
| Toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1`, LLVM `23.1.5` |
| Method | In-process interleaved A/B rounds, warmup + 10% warmup pass, median of 3 measured rounds; **no CPU pinning**, single process, unloaded cloud VM; `YIMALLOC_BENCH_OPS` default full counts |

Raw logs from the run: `target/bench-results/20261214T233918Z_--full/` (all `.log` files and `summary.txt`; build artifacts are untracked).

### C.2 Overall Geomean Scorecard (32 metrics across 7 suites)

Speedups are `yimalloc / glibc 2.41` (`> 1.0x` = `yimalloc` faster). `29/32` metrics are faster; the three losses are `large 8 MiB`, `large mixed_live_32`, and `realloc grow_shrink`.

| Suite | Metrics (`n`) | Geomean vs `glibc 2.41` |
|---|---:|---:|
| `alloc_churn` (`16..1024 B` + aligned) | 10 | **`2.290x`** |
| `micro` (`16/64/1024 B` + aligned) | 5 | **`1.575x`** |
| `mixed` (`short` / `long` / `mixed`) | 3 | **`1.997x`** |
| `large` (`64 KiB..8 MiB` + `mixed_live_32`) | 5 | `1.006x` |
| `realloc` (`grow_shrink`, `fragmented_rotate`) | 2 | `0.901x` |
| `multithread` (`1T`/`2T` scratch + cross-thread free) | 4 | **`2.183x`** |
| `procon` (`procon`, `larson`, `vec_grow`, `2T`) | 3 | **`2.657x`** |
| **Overall Geomean** | **32** | **`1.783x`** |

### C.3 Single-Thread Churn, Micro, Mixed, Large & Realloc (`ns/op`, lower is better)

| Suite / Case | `yimalloc v0.2.0` | `glibc 2.41` | Speedup |
|---|---:|---:|---:|
| `alloc_churn 16 B` (`align=16`) | **6.352 ns** | 10.184 ns | **1.603x** |
| `alloc_churn 32 B` (`align=16`) | **6.681 ns** | 9.805 ns | **1.468x** |
| `alloc_churn 64 B` (`align=16`) | **6.283 ns** | 9.897 ns | **1.575x** |
| `alloc_churn 128 B` (`align=16`) | **6.297 ns** | 9.942 ns | **1.579x** |
| `alloc_churn 256 B` (`align=16`) | **6.338 ns** | 10.104 ns | **1.594x** |
| `alloc_churn 512 B` (`align=16`) | **6.415 ns** | 9.943 ns | **1.550x** |
| `alloc_churn 1024 B` (`align=16`) | **6.297 ns** | 9.849 ns | **1.564x** |
| `alloc_churn_aligned 64/64` | **6.285 ns** | 12.410 ns | **1.975x** |
| `alloc_churn_aligned 256/256` | **6.352 ns** | 56.007 ns | **8.817x** |
| `alloc_churn_aligned 1024/1024` | **6.282 ns** | 63.300 ns | **10.076x** |
| `micro 16 B` (`align=16`) | **6.268 ns** | 9.124 ns | **1.456x** |
| `micro 64 B` (`align=16`) | **6.241 ns** | 8.955 ns | **1.435x** |
| `micro 1024 B` (`align=16`) | **6.477 ns** | 9.090 ns | **1.403x** |
| `micro_aligned 64/64` | **6.495 ns** | 11.974 ns | **1.844x** |
| `micro_aligned 1024/1024` | **6.843 ns** | 12.262 ns | **1.792x** |
| `mixed short` (`0` live) | **18.873 ns** | 25.226 ns | **1.337x** |
| `mixed long` (`4096` live; RSS delta `2.63` vs `5.75 MiB`) | **15.696 ns** | 34.097 ns | **2.172x** |
| `mixed mixed` (`4096` live; RSS delta `2.36` vs `13.27 MiB`) | **31.202 ns** | 85.584 ns | **2.743x** |
| `large 64 KiB` | **45.806 ns** | 56.607 ns | **1.236x** |
| `large 256 KiB` | **261.608 ns** | 291.839 ns | **1.116x** |
| `large 1 MiB` | **1,125.039 ns** | 1,130.873 ns | **1.005x** |
| `large 8 MiB` | 11,326.493 ns | **10,639.965 ns** | 0.939x |
| `large mixed_live_32` | 1,792.870 ns | **1,420.652 ns** | 0.792x |
| `realloc grow_shrink` | 2,217.137 ns | **1,597.649 ns** | 0.721x |
| `realloc fragmented_rotate` | **335.596 ns** | 378.026 ns | **1.126x** |

### C.4 Multithreaded Scaling & Producer-Consumer (`2` vCPUs, higher is better)

Thread sweeps are clamped to `available_parallelism() = 2`.

| Suite / Scenario | `yimalloc v0.2.0` | `glibc 2.41` | Speedup |
|---|---:|---:|---:|
| `multithread scratch` `1T` | **148.14 Mops/s** | 57.18 Mops/s | **2.591x** |
| `multithread scratch` `2T` | **267.22 Mops/s** (`1.80x` scaling) | 97.49 Mops/s | **2.741x** |
| `multithread cross_thread_free` `1T` | **111.38 Mops/s** | 70.73 Mops/s | **1.575x** |
| `multithread cross_thread_free` `2T` | **26.99 Mops/s** | 13.30 Mops/s | **2.029x** |
| `procon` (`2T`, Mops/s) | **86.255** | 16.375 | **5.267x** |
| `larson` (`2T`, Mops/s) | **116.874** | 69.363 | **1.685x** |
| `vec_grow` (`2T`, Mops/s) | **76.246** | 36.090 | **2.113x** |

### C.5 Latency (`ns`, 100k samples after 10k warmup)

Timer quantization floors `p50` near `30 ns`; compare distribution shapes rather than floors.

| Size | Mode | Allocator | `p50` | `p99` | `p999` | `p9999` | `max` |
|---:|---|---|---:|---:|---:|---:|---:|
| `64 B` | `hot` | `yimalloc` | **30** | **40** | 2,240 | 3,820 | 620,071 |
| `64 B` | `hot` | `glibc 2.41` | **30** | 50 | 2,100 | 3,600 | **11,030** |
| `64 B` | `slow` | `yimalloc` | **30** | 60 | 2,100 | 4,560 | **30,980** |
| `64 B` | `slow` | `glibc 2.41` | **30** | 50 | 120 | 4,920 | 66,090 |
| `1024 B` | `hot` | `yimalloc` | **30** | **40** | 180 | 260 | **9,150** |
| `1024 B` | `hot` | `glibc 2.41` | **30** | 50 | 130 | 270 | 15,691 |
| `1024 B` | `slow` | `yimalloc` | **30** | **40** | 230 | 251 | 13,230 |
| `1024 B` | `slow` | `glibc 2.41` | **30** | 50 | 170 | 2,520 | **12,350** |

### C.6 RSS Phases (`100k` LCG random blocks `16..4096 B`, `mt_threads = 4`, MiB = `bytes / 1048576`)

| Phase | Threads | Live | RSS | `RSS/live` | Peak `VmHWM` |
|---|---:|---:|---:|---:|---:|
| `allocate` | 1 | 196.09 MiB | 217.23 MiB | `1.108x` | 217.23 MiB |
| `free_every_other` | 1 | 97.65 MiB | 217.23 MiB | `2.225x` | 217.23 MiB |
| `refill_holes` | 1 | 195.68 MiB | 217.32 MiB | `1.111x` | 217.32 MiB |
| `free_all` | 1 | 0 | **11.53 MiB** | — | 217.30 MiB |
| `small_live_churn` | 1 | 2.00 MiB | 11.84 MiB | `5.922x` | 217.30 MiB |
| `small_churn_done` | 1 | 0 | 11.84 MiB | — | 217.30 MiB |
| `mt_allocate` | 4 | 98.04 MiB | 110.57 MiB | `1.128x` | 217.30 MiB |
| `mt_free` | 4 | 0 | 14.27 MiB | — | 217.30 MiB |
| `blowout_4k_16k` | 1 | 80.00 MiB | 90.04 MiB | `1.126x` | 217.30 MiB |
| `post_blowout_purge` | 1 | 0 | **5.43 MiB** | — | 217.30 MiB |

`free_all` releases **94.7%** of peak RSS (`227,856,384 B -> 12,087,296 B`); `post_blowout_purge` settles at `5,689,344 B`. These are `yimalloc`-only harness phases (no `System` row is emitted by `rss`).

---

## Platform E — `v0.3.0` (frozen tree, 5-process interleaved)

Source: Release Gate D campaign of 2026-12-24. Raw logs were written under the gitignored
`reports/release-gate/` tree on the measurement host; the tables below are the published record.
This is the current headline campaign for the `v0.3.0` tree; Platforms C/B/A above are kept as history.

### Environment

| item | value |
|---|---|
| CPU | AMD Ryzen 9 9950X (Zen 5), 8 vCPU VMware guest, 1 thread/core |
| Kernel | Linux `7.0.0-48-generic` (x86_64), THP `enabled=[madvise]`, `defrag=[madvise]` |
| libc | glibc `2.43` (Ubuntu GLIBC 2.43-2ubuntu2.9) |
| Rust | nightly `1.102.0` (default toolchain) |
| `perf` | blocked (`perf_event_paranoid=4`) — wall-clock + RSS only |
| Protocol | builds/timed runs `taskset -c 0-3`; timed runs under exclusive `flock -x`, lock released between runs; campaign 1 bounded by `YIMALLOC_BENCH_OPS=100000`, `YIMALLOC_MT_BUDGET_S=2`, `YIMALLOC_REPLAY_SCALE=0.1` |
| Load caveat | Gates A/B/C ran concurrently on CPUs 4-7 (loadavg ≈ 5–18); verdicts are range-based (non-overlapping `[min,max]`), per-process CV% printed per row |

### 1. In-tree suite vs `System` (glibc), 5 processes, rotated order

| suite | verdict (yi vs System) | geomean speedup | matched | notes |
|---|---|---|---|---|
| `alloc_churn` | 7W / 3T / 0L | **1.9697x** | 10/10 | 16 B–1 KiB churn |
| `micro` | 2W / 3T / 0L | **1.7119x** | 5/5 | |
| `mixed` | 2W / 1T / 0L | **1.3729x** | 3/3 | |
| `large` | 0W / 5T / 0L | **1.1062x** | 5/5 | all rows TIE; 64 KiB row ≈0.79x of System ns |
| `realloc` | 0W / 2T / 0L | **0.8216x** | 2/2 | **only sub-1.0 geomean**; see below |
| `latency` | 0W / 20T / 0L | **1.0575x** | 20/20 | all 20 percentile rows TIE |
| `rss` | 0W / 26T / 0L | **1.0000x** | 26/26 | byte-for-byte identical medians |
| `replay` | 1W / 3T / 0L | **3.2997x** | 4/4 | scaled 0.1 |
| `multithread` | 5W / 1T / 0L | **4.6793x** | 6/6 | scratch + cross-thread, threads 1/2/4 |
| `procon` | 1W / 2T / 0L | **5.0860x** | 3/3 | producer/consumer MT |

Selected rows (median ns/op or Mops/s, `System` → `yimalloc`):

| metric | `System` | `yimalloc` | speedup |
|---|---:|---:|---:|
| `alloc_churn` 16 B / 64 B / 1024 B | 10.878 / 10.996 / 10.108 ns | 7.466 / 7.198 / 6.715 ns | 1.457x / 1.528x / 1.505x |
| `alloc_churn_aligned` 64/64 / 1024/1024 | 13.423 / 92.168 ns | 6.918 / 6.560 ns | 1.940x / **14.050x** |
| `micro` 16 B / 64 B / 1024 B | 8.922 / 12.577 / 8.532 ns | 5.700 / 6.875 / 6.108 ns | 1.565x / 1.829x / 1.397x |
| `mixed long` / `mixed mixed` | 39.002 / 166.46 ns | 25.510 / 68.361 ns | 1.529x / 2.435x |
| `large` 64 KiB / 256 KiB / 1 MiB / 8 MiB | 62.688 / 1763.53 / 2456.04 / 20231 ns | 59.743 / 730.32 / 2499.01 / 20561 ns | 1.049x / 2.415x / 0.983x / 0.984x (all TIE) |
| `replay medium_churn` | 2987.43 ns | **43.981 ns** | 67.93x |
| `multithread scratch` 1T / 2T / 4T | 12.36 / 19.41 / 21.48 Mops/s | 34.11 / 160.38 / 62.18 Mops/s | 2.760x / 8.264x / 2.895x |
| `multithread cross_thread_free` 2T / 4T | 0.725 / 0.615 Mops/s | 8.69 / 8.19 Mops/s | 11.99x / 13.32x |
| `procon vec_grow` 4T / `larson` 4T | 22.593 / 21.278 Mops/s | 105.36 / 52.884 Mops/s | 4.663x / 2.485x |

**`realloc` is the one measured LOSE** (`reports/release-gate/logs/gate-d/reports/s1-realloc.md`):
`grow_shrink` median 3253.20 ns vs System 1935.16 ns (**0.5948x**, TIE by ranges), `fragmented_rotate`
205.21 vs 232.85 ns (1.1347x, TIE); geomean **0.8216x**.

### 2. bench-apps 7-app vs `System` and `mimalloc`, 5 processes, rotated

| variant | geomean vs System | W/T/L |
|---|---|---|
| yimalloc | **0.9982x** | 2W / 5T / 0L |
| mimalloc | **0.9101x** | 2W / 5T / 0L |
| yimalloc vs mimalloc | **1.0968x** | 1W / 6T / 0L |

| workload | System | yimalloc | mimalloc | yi/System | yi verdict |
|---|---:|---:|---:|---:|---|
| `box_tree` | 4245.23 | **1859.80** | 2151.62 | 2.2826x | WIN |
| `snapshot_clone` | 15618 | **5775.67** | 19523 | 2.7040x | WIN |
| `json_build` | 3058.47 | 2258.90 | 2262.61 | 1.3540x | TIE |
| `hashmap_strings` | 233.85 | 319.28 | 213.38 | 0.7325x | TIE |
| `sort_strings` | 280.75 | 382.30 | 372.88 | 0.7344x | TIE |
| `live_eviction` | 346.76 | 698.61 | 1370.20 | 0.4964x | TIE |
| `vec_churn` | 151.06 | 341.39 | 130.19 | 0.4425x | TIE |

First-pass `vec_churn`/`live_eviction` medians were host-polluted (CV 55–111%). Quiet-host focused
re-run (7 processes per workload × variant, loadavg ≈ 7; `…/reports/s2b-focused.md`):

| workload | System | yimalloc | mimalloc | yi/System | verdict |
|---|---:|---:|---:|---:|---|
| `vec_churn` | 145.92 | **99.456** | 101.36 | **1.4672x** | TIE (ranges overlap) |
| `sort_strings` | 381.34 | **152.77** | 326.88 | **2.4961x** | TIE |
| `hashmap_strings` | 219.51 | 245.16 | 168.69 | 0.8954x | TIE |
| `live_eviction` | 380.94 | 494.62 | 522.43 | 0.7702x | TIE |

Focused geomean: yimalloc **1.2606x** vs System; mimalloc 1.1235x. The `vec_churn` median (99.5 ns/op)
matches the expected ≈98 ns/op after the `tools/bench-apps` harness fix (`reports/vec-churn-calibration.md`).

### 3. RSS 12T/18T (`tools/bench-rss`), 5 processes, `taskset -c 0-7`

Stage medians (KiB), 12T:

| impl | baseline | post_burst | after_half_free | after_thread_park | after_global_purge | after_join | after_final_purge | free_all % |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| yimalloc | 2632 | 916,244 | 650,376 | 649,988 | 650,060 | 3,680 | 3,680 | **99.89** |
| yimalloc+pct | 2628 | 916,124 | 650,060 | 650,212 | 650,060 | 3,684 | 3,680 | **99.89** |
| mimalloc | 6660 | 1,162,160 | 1,150,512 | 1,150,512 | 1,152,500 | 7,856 | 8,304 | 99.81 |

18T:

| impl | baseline | post_burst | after_half_free | after_thread_park | after_global_purge | after_join | after_final_purge | free_all % |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| yimalloc | 2632 | 1,377,308 | 973,540 | 972,432 | 973,540 | 3,796 | 3,796 | **99.92** |
| yimalloc+pct | 2636 | 1,377,048 | 974,548 | 972,432 | 973,540 | 3,796 | 3,792 | **99.92** |
| mimalloc | 6656 | 1,745,984 | 1,728,256 | 1,728,256 | 1,728,784 | 8,448 | 8,460 | 99.90 |

Live-subtracted overhead at global purge: 12T yimalloc **210,247 KiB** vs mimalloc **707,351 KiB**
(3.36x better); 18T **313,471 KiB** vs **1,061,011 KiB** (3.39x). After join: 12T yimalloc
76,600–83,032 KiB vs mimalloc 1,114,688 KiB (**14.1x**); 18T ≈78,000 vs ≈1,727,000 KiB (**~22x**).
`purge-current-thread` is neutral in this harness (global `purge()` dominates), not a demonstrated win.

### 4. C-ABI `LD_PRELOAD` ST churn (2M ops, 256 live slots, 16 B–1 KiB)

| impl | median ns/op | [min,max] | CV% | Mops/s |
|---|---:|---|---:|---:|
| glibc (no preload) | 33.300 | [15.907, 39.733] | 35.1% | 30.03 |
| **yimalloc** `libyimalloc_preload.so` | **18.129** | [17.438, 30.374] | 23.4% | **55.16** |
| mimalloc `libmimalloc.so.3` | 20.877 | [15.655, 77.915] | 64.8% | 47.90 |

Ratios: yimalloc/glibc **1.84x**, yimalloc/mimalloc **1.15x**. Preload export surface stays at **29**
`T` symbols; optional nightly `-Z tls-model=initial-exec` build drops `__tls_get_addr` sites
50 → 12 (58 → 12 in the E5 campaign) with all smoke binaries rc=0 (`reports/release-gate/preload-package.md`).

### 5. Feature costs (frozen tree)

`stats` on/off (Gate D campaign 4): `alloc_churn` geomean **0.7191x** (stats ON ≈ **+39% slower**
median; e.g. 6.90 → 13.62 ns/op at 1024 B; per-metric TIE due to CV, consistent direction),
`multithread scratch` **0.9685x** (≈ **+3%**). `stats` remains opt-in; the MT path is batched.

Hardening tiers vs default (`alloc_churn`, Gate D campaign 5):

| tier | geomean vs default | reading |
|---|---|---|
| `hardening-light` | **0.3315x** | ≈3.0x slower |
| `hardening` | **0.2202x** | ≈4.5x slower |
| `hardening-quarantine` | **0.1751x** | ≈5.7x slower |

`large` confirmation (bounded `YIMALLOC_BENCH_OPS=1000`, 3-round rotated; `…/reports/s5-hard-large.md`):
`light` 64 KiB 71.15 ns vs default 46.30 ns (**0.65x LOSE**), 256 KiB/1 MiB/8 MiB/mixed_live_32 all TIE
(geomean 0.9302x); `hardening`/`quarantine` are ~250–600x slower on large rows by design (GLC hit
≈56–65 ns vs fresh guarded `mmap` ≈40–70 µs; medians depend on churn working-set size). Consistent with
`reports/hardening-tiers-v2.md` §8.

### 6. Rejected / not landed (with reasons)

| candidate | verdict | reason (source) |
|---|---|---|
| E2 `MADV_FREE` two-stage reclaim | NO-GO | `mixed_live_32` −0.93% to −3.59% vs required ≥15%; pre-purge `LazyFree` +23.66 MB (`reports/e2-e3.md`) |
| E3-A HugeCache best-fit + side table | NO-GO | `mixed_live_32` +4.0% to +6.9% slower; 128-slot mutex scan on every huge alloc (`reports/e2-e3.md`) |
| E3-B HugeCache max 8 → 16 MiB | NO-GO | no measurable benefit; 8–16 MiB band not exercised by benches (`reports/e2-e3.md`) |
| E3-C THP `MADV_HUGEPAGE` ≥2 MiB | TIE / NO-GO | 8 MiB churn +0.6% median / pair-ratio 1.016 (`reports/e2-e3.md`) |
| E8b per-bin large byte counters | NO-GO | same-bin +4.7% median (+10.4% paired) slower (`reports/e2-e3.md`) |
| `x-transfer` route (E1) | NO-GO | real-speedup claim was a code-layout/VM artifact; now a deprecated no-op compat flag (`reports/e1-x-transfer.md`) |
| `batch`/`CAPS` variants V1–V3 | NO-GO | medians move ≤5% on the 21-rotation tight run; V3 exceeds the 256 KiB budget (`reports/vec-churn-calibration.md`) |
| V6 / V2-only transfer chain limit | NO-GO | counters −27% to −58%, but `free_all` **93.61% < 94%** RSS red line (+2.26 MB retained) (`reports/faz2-v6-l1.md` §9) |
| L1 single-TLS cross-class realloc | NO-GO | effect below this host's noise floor (identical binaries' ratios spanned 1.0–4.0) (`reports/faz2-v6-l1.md`) |
| E5b GD-TLS `small_seg_cache` | REJECTED | +13% slower on `tt` under plain GD TLS; kept out of the default preload (`reports/e5-cabi.md`) |
| E5c interior-check `stride_div` gating | REJECTED | breaks the interior-pointer test in release builds (`reports/e5-cabi.md`) |
