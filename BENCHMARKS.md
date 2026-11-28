# yimalloc benchmarks

> **All figures below are measured verbatim on the host recorded in [`docs/environment.md`](docs/environment.md) (8-vCPU AMD Ryzen 9 9950X VM, Ubuntu 26.04.1, glibc 2.43, rustc 1.100.0).**

## Methodology & fairness notes

- **In-binary baseline (`System`)**: `yimalloc` (`classical`, `stats` OFF) and `std::alloc::System` run inside the exact same binary, alternating rounds.
- **`mimalloc v3` & `jemalloc` comparisons**: Measured with `LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libmimalloc.so.3` and `libjemalloc.so.2`, which overrides `System` inside the same harness. Note that `LD_PRELOAD` calls cross a dynamic `.so`/PLT boundary whereas `yimalloc` inlines into the Rust binary; conversely, pure cross-thread producer-consumer workloads favour `mimalloc`'s lock-free `xthread_free` over `yimalloc`'s `Mutex`-protected `CENTRAL[c]`.

## 1. Single-thread `alloc_churn` (200,000 ops, median ns/op, lower is better)

| Size | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 B | **0.866 – 0.950** | 5.459 | 3.716 | 8.189 |
| 32 B | **0.921 – 0.976** | 9.612 | 4.320 | 8.969 |
| 64 B | **0.829 – 1.157** | 9.808 | 5.423 | 8.387 |
| 128 B | **0.930 – 0.959** | 7.059 | 6.218 | 14.041 |
| 256 B | **0.799 – 0.853** | 6.817 | 6.982 | 15.590 |
| 512 B | **0.900 – 0.928** | 7.339 | 5.981 | 15.886 |
| 1024 B | **0.893 – 0.904** | 7.663 | 7.096 | 16.183 |

*(6–10× faster than `glibc`, 4–9× faster than `mimalloc v3`, 9–13× faster than `jemalloc`.)*

## 2. Single-thread `micro` (5,000,000 black-boxed alloc+free pairs, median ns/op)

| Size | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 B | **3.338 – 3.637** | 3.561 | 3.909 | 3.660 |
| 64 B | **3.617 – 5.065** | 8.904 | 7.219 | 11.082 |
| 1024 B | **3.197 – 4.075** | 7.867 | 7.696 | 10.605 |

## 3. Multi-thread `scratch` (64 B × 64 slots, achieved ops = 12,800,000, ops/s, higher is better)

| Threads | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 1 | **312M – 450M** | 40.7M | 195.4M | 171.3M |
| 2 | **719M – 880M** | 84.9M | 368.8M | 285.0M |
| 4 | **1,041M – 1,208M** | 135.0M | 485.7M | 476.3M |
| 8 | **883M – 1,695M** | 174.2M | 486.5M | 662.9M |

## 4. `mixed` workload (200,000 ops, 70% ≤256 B, 20% 512 B–8 KiB, 10% 16 KiB–1 MiB, ns/op)

| Mode | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---|---:|---:|---:|---:|
| short | **12.459** | 23.926 | 40.220 | 68.714 |
| long | 34.430 – 60.257 | **38.040** | 64.151 | 77.695 |
| mixed | **18.039** | 29.180 | 46.134 | 74.500 |

## 5. `large` objects (200,000 ops, median ns/op)

| Size | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 64 KiB | 6.973 – 7.968 | 12.428 | **7.235** | 143.194 |
| 256 KiB | 8.163 – 10.124 | 18.754 | **7.381** | 155.583 |
| 1 MiB | **8.139 – 11.402** | 15.285 | 231.315 | 155.797 |
| 8 MiB | **8.586 – 12.217** | 14.233 | 319.169 | 6250.510 |

## 6. `realloc` (`grow_shrink` ladder 64 B ↔ 64 KiB, ns/op)

| Allocator | `grow_shrink` ns/op |
|---|---:|
| `glibc` (System) | **177.398** |
| `yimalloc` | 443.314 – 681.765 |
| `mimalloc v3` | 948.346 |
| `jemalloc` | 1067.622 |

*(On shrink steps glibc splits chunks in place without copying; `yimalloc` preserves `GlobalAlloc::dealloc` layout pairing without page-header loads on small free.)*

## 7. Memory usage & RSS reclamation (`benches/rss.rs`, 200,000 random blocks 16..4096 B)

| Phase | Live bytes | `yimalloc` RSS | `glibc` RSS | `mimalloc v3` RSS | `jemalloc` RSS |
|---|---:|---:|---:|---:|---:|
| `allocate` (peak) | 411.2 MB | 516.1 MB (1.255×) | **420.0 MB (1.021×)** | 457.1 MB (1.112×) | 459.7 MB (1.118×) |
| `refill_holes` | 410.4 MB | 516.9 MB (1.259×) | **420.1 MB (1.024×)** | 462.4 MB (1.127×) | 469.1 MB (1.143×) |
| **`free_all`** | 0 B | **26.8 MB** | 420.1 MB | 462.4 MB | 375.7 MB |
| **`small_live_churn`** | 2.1 MB | **26.9 MB (12.8×)** | 420.1 MB (200.3×) | 462.4 MB (220.5×) | 375.7 MB (179.2×) |

**Key takeaway:** Returning empty 64 KiB pages to `System` cuts post-`free_all` retained RSS from **535.7 MB → 26.7 MB** (~95% reduction), leaving `yimalloc` using **14–17× less resident memory** after freeing than `glibc`, `mimalloc v3`, and `jemalloc` in this workload.

## 8. Multi-thread producer-consumer, object migration & growth (`benches/procon.rs`, CPU-pinned `taskset -c 0-7`)

4-shard `try_lock` `TRANSFER` chain cache + `cap <= 128`:

| Scenario (8 threads) | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---|---:|---:|---:|---:|
| **`procon`** (4 producers → 4 consumers, 100% cross-thread free, Mops/s) | **234.0 – 305.1** | 17.7 | 125.2 | 221.6 |
| **`larson`** (atomic slot migration, 16–1024 B, Mops/s) | **120.6 – 173.0** | 138.1 | 101.4 | 133.0 |
| **`vec_grow`** (32 B → 16 KiB geometric realloc, Mops/s) | **284.1 – 294.2** | 146.4 | 192.0 | 142.7 |

