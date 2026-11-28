# yimalloc benchmarks

> **All figures below were measured verbatim after the soundness, optimization, and harness fixes on the host recorded in [`docs/environment.md`](docs/environment.md) (8-vCPU AMD Ryzen 9 9950X VM, Ubuntu 26.04.1, glibc 2.43, rustc 1.100.0, CPU-pinned with `taskset -c 0-7`).**

## Methodology & fairness notes

- **In-binary baseline (`System`)**: `yimalloc` (`classical`, `stats` OFF) and `std::alloc::System` run inside the exact same binary, alternating rounds.
- **`mimalloc v3` & `jemalloc` comparisons**: Measured with `LD_PRELOAD=/usr/lib/x86_64-linux-gnu/libmimalloc.so.3` and `libjemalloc.so.2` directly on the compiled release bench binaries, which overrides `System` inside the same harness. Note that `LD_PRELOAD` calls cross a dynamic `.so`/PLT boundary; `alloc_churn` wraps both allocators in `#[inline(never)]` functions with `black_box` to avoid hoisting/inlining artifacts, and pure cross-thread producer-consumer workloads traverse `yimalloc`'s 4-shard `try_lock` `TRANSFER[c]` cache and `Mutex`-protected `CENTRAL[c]` vs `mimalloc`'s lock-free `xthread_free`.
- **RSS purge timing**: `System` / `mimalloc` / `jemalloc` use delayed purging by default (`MIMALLOC_PURGE_DELAY=1000 ms`, `dirty_decay_ms=10000 ms`) and glibc `brk` trimming can be pinned by any live heap buffer; `benches/rss.rs` drops its tracking `Vec` before measuring `free_all` and reports both default-delay (`t = 0 ms`) and immediate-purge (`MIMALLOC_PURGE_DELAY=0`, `MALLOC_CONF=dirty_decay_ms:0`) baselines.

## 1. Single-thread `alloc_churn` (200,000 ops, 256 live slots cycled, median ns/op, lower is better)

| Size | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 B | **4.627** | 9.210 | 6.031 | 7.324 |
| 32 B | **5.203** | 10.452 | 8.706 | 11.060 |
| 64 B | **5.218** | 11.856 | 7.683 | 10.828 |
| 128 B | **5.007** | 10.412 | 9.669 | 10.499 |
| 256 B | **4.022** | 8.845 | 11.133 | 12.692 |
| 512 B | **4.458** | 9.827 | 11.607 | 11.031 |
| 1024 B | **5.206** | 11.091 | 11.509 | 11.510 |

*(~2× faster than `glibc`, ~1.3–2.8× faster than `mimalloc v3`, and ~1.6–3.2× faster than `jemalloc` with real 256-slot cycling and `#[inline(never)]` + `black_box`.)*

## 2. Single-thread `micro` (5,000,000 black-boxed alloc+free pairs, median ns/op)

| Size | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 16 B | 3.459 | **3.183** | 3.562 | 3.528 |
| 64 B | **3.269** | 7.367 | 7.672 | 9.630 |
| 1024 B | **3.185** | 7.184 | 10.135 | 12.916 |

## 3. Multi-thread `scratch` (64 B × 64 slots, constant `achieved_ops = 12,800,000`, ops/s, higher is better)

| Threads | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---:|---:|---:|---:|---:|
| 1 | **564.2M** | 40.5M | 186.8M | 150.8M |
| 2 | **992.4M** | 85.0M | 356.8M | 257.4M |
| 4 | **1,330.3M** | 142.3M | 499.6M | 704.4M |
| 8 | **1,627.2M** | 207.7M | 856.5M | 841.3M |

## 4. `mixed` workload (100,000 ops, 70% ≤256 B, 20% 272 B–7712 B, 10% 16 KiB–1 MiB, ns/op)

| Mode | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---|---:|---:|---:|---:|
| short | **14.640** | 22.995 | 38.015 | 67.626 |
| long | 97.983 | **63.309** | 83.292 | 91.508 |
| mixed | **27.541** | 32.854 | 55.866 | 79.137 |

## 5. `large` objects (20,000 ops single-size warm cache + 4,000 ops `mixed_live_32`, median ns/op)

| Pattern / Size | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---|---:|---:|---:|---:|
| 64 KiB (1 live) | 8.120 | 10.346 | **7.951** | 117.867 |
| 256 KiB (1 live) | 7.814 | 11.585 | **7.280** | 127.567 |
| 1 MiB (1 live) | **8.952** | 12.039 | 232.036 | 119.240 |
| 8 MiB (1 live) | **8.510** | 10.252 | 330.540 | 6720.856 |
| `mixed_live_32` (32 live, 64 KiB–8 MiB) | **11.023** | 33.468 | 148.639 | 975.129 |

## 6. `realloc` (`grow_shrink` ladder 64 B ↔ 64 KiB, 50,000 ops, 3 interleaved rounds, median ns/op)

| Allocator | `grow_shrink` ns/op |
|---|---:|
| `glibc` (System) | **167.662** |
| `yimalloc` | 452.911 |
| `mimalloc v3` | 927.155 |
| `jemalloc` | 1075.254 |

*(On shrink steps glibc splits chunks in place without copying; `yimalloc` preserves `GlobalAlloc::dealloc` layout pairing without page-header loads on small free.)*

## 7. Memory usage & RSS reclamation (`benches/rss.rs`, 200,000 random blocks 16..4096 B, `drop(kept)` before `free_all`)

| Phase | Live bytes | `yimalloc` RSS | `glibc` RSS | `mimalloc v3` (default / `PURGE_DELAY=0`) | `jemalloc` (default / `dirty_decay_ms:0`) |
|---|---:|---:|---:|---:|---:|
| `allocate` (peak) | 411.2 MB | 516.1 MB (1.255×) | **420.1 MB (1.022×)** | 457.1 MB (1.112×) | 459.7 MB (1.118×) |
| `refill_holes` | 410.4 MB | 517.6 MB (1.261×) | **420.1 MB (1.024×)** | 462.4 / 457.5 MB | 469.1 / 459.8 MB |
| **`free_all`** | 0 B | 28.0 MB | 416.9 MB | 462.4 MB / **4.6 MB** | 367.9 MB / **14.1 MB** |
| **`small_live_churn`** | 2.1 MB | 28.1 MB (13.4×) | 416.9 MB (198.8×) | 462.4 MB / **5.7 MB** | 367.9 MB / **14.0 MB** |

**Key takeaway:** Returning empty 64 KiB pages to `System` cuts `yimalloc`'s post-`free_all` RSS from **516.1 MB → 28.0 MB** (~94.6% reduction) synchronously at `t = 0 ms` (without waiting on delayed background decay timers), while `glibc` remains at 416.9 MB even after `drop(kept)`. Under explicit immediate purge (`MIMALLOC_PURGE_DELAY=0`, `MALLOC_CONF=dirty_decay_ms:0`), `mimalloc v3` (4.6 MB) and `jemalloc` (14.1 MB) reclaim even lower because `yimalloc` retains one `empty_page` per class plus bounded `TRANSFER`/`CENTRAL` chains.

## 8. Multi-thread producer-consumer, object migration & growth (`benches/procon.rs`, 8 threads)

4-shard `try_lock` `TRANSFER` chain cache (capped at `(MAX_CHAINS[c] / 4).clamp(1, 8)` chains/shard) + two-list O(1) `Tcache`:

| Scenario (8 threads) | `yimalloc` | `glibc` (System) | `mimalloc v3` | `jemalloc` |
|---|---:|---:|---:|---:|
| **`procon`** (4 producers → 4 consumers, 100% cross-thread free, Mops/s) | **277.6** | 18.5 | 91.3 | 186.7 |
| **`larson`** (atomic slot migration, 16–1024 B, Mops/s) | **144.1** | 134.5 | 102.7 | 124.9 |
| **`vec_grow`** (32 B → 16 KiB geometric realloc, Mops/s) | **248.5** | 168.2 | 219.6 | 149.7 |

## 9. Single-thread `latency` (100,000 samples, ns, lower is better)

| Size | Allocator | p50 | p99 | p99.9 | p99.99 |
|---:|---|---:|---:|---:|---:|
| 64 B | `yimalloc` | 20 | **20** | **30** | 200 |
| 64 B | `glibc` (System) | 20 | 30 | 40 | **120** |
| 1024 B | `yimalloc` | 20 | 30 | **30** | **200** |
| 1024 B | `glibc` (System) | 20 | 30 | 40 | 210 |
