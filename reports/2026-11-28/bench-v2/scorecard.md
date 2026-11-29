# Scorecard — rigorous benchmark campaign v2

Generated mechanically from `summary-v2.tsv` (which is parsed from `logs/*.log`).
**No number in this file was typed by hand.**

## Method

| item | value |
|---|---|
| date_utc | 2026-11-29T02:22:34Z |
| git_head | c961951 |
| git_dirty_paths | 40 |
| uname | Linux 153-56-168-85 7.0.0-44-generic #44-Ubuntu SMP PREEMPT_DYNAMIC Fri Nov  6 02:38:04 UTC 2026 x86_64 GNU/Linux |
| nproc | 8 |
| cpu_model | AMD Ryzen 9 9950X 16-Core Processor |
| cpu_max_quota | unreadable |
| governor | unreadable |
| governors_all | unreadable |
| turbo_no_turbo | n/a-amd |
| thp | always [madvise] never |
| libc | ldd (Ubuntu GLIBC 2.43-2ubuntu2.7) 2.43 |
| rustc | rustc 1.100.0 (0ef1bc386 2026-11-09) |
| taskset | /usr/bin/taskset |
| mimalloc | /usr/lib/x86_64-linux-gnu/libmimalloc.so.3.2 |
| jemalloc | /usr/lib/x86_64-linux-gnu/libjemalloc.so.2 |
| yimalloc_so | /root/yimalloc/preload/target/release/libyimalloc_preload.so |
| op counts | `YIMALLOC_BENCH_OPS=100000`, `YIMALLOC_MICRO_ITERS=100000` — **identical for every variant** |
| process reps | 5 per (bench, variant) |
| interleaving | variant order rotated deterministically per rep (5 rotations), one process per run |
| pinning | `taskset -c 0` single-thread; `taskset -c 0-7` for multithread/procon (verified via `/proc/self/status` `Cpus_allowed_list`) |
| harness rounds | 1 warmup + 3 measured, harness-internal median; we take the median of the 5 process medians |
| timeout | 120 s per run (`timeout 120`); **0 timeouts** |
| logs | 180 files, `logs/<bench>.<variant>.r<rep>.log`, each with exact `### cmd=`, UTC stamp, exit code |

### Interposition proof (all four variants)

`nm -D` on the bench binary shows **no** allocator definitions (only `U malloc@GLIBC_2.2.5`).
`LD_DEBUG=bindings` for each variant resolved `malloc`/`free`/`calloc`/`realloc` to:

| variant | provider of `malloc` | proofs |
|---|---|---|
| glibc | `/usr/lib/x86_64-linux-gnu/libc.so.6` | `proof/bindings-fixed.txt`, `proof/lddebug-glibc.*` |
| yimalloc | `libyimalloc_preload.so` | `proof/bindings-fixed.txt`, `proof/so-exports.txt` (`T malloc`) |
| mimalloc | `libmimalloc.so.3` (3.2) | same |
| jemalloc | `libjemalloc.so.2` | same |

An **earlier attempt at this proof printed `NONE` for every variant — that was a grep-pattern bug in
the proof script, not failed interposition**; the corrected parse shows all four resolving correctly.

### Noise floor (5 separate processes, glibc, alloc_churn 16 B, 100k ops)

```
# Noise floor: 5 separate processes, glibc, alloc_churn size=16, 100000 ops, taskset -c 0
# route	n	median	mean	sd	CV%	min	max	spread%
system_ns16	5	6.2810	6.7530	0.9799	14.51	5.9010	8.2100	36.76%
yimalloc_ns16	5	4.1850	4.1628	0.2262	5.43	3.8350	4.4280	14.17%
```

**glibc's own `system` row has CV 14.5 %** across 5 processes (min 5.90, max 8.21 ns) on this
shared 8-vCPU VM. That is the resolution limit of this host: differences smaller than ~15 %
should be treated as ties, which is why the verdict rule below uses min–max range overlap.


Noise control for the in-process `impl=yimalloc` route across the four preload runs:
summary rows 51 valid 51 excluded 13
('multithread', 'ops_per_s|scenario=cross_thread_free|threads=1', 'missing reps')
('multithread', 'ops_per_s|scenario=cross_thread_free|threads=2', 'missing reps')
('multithread', 'ops_per_s|scenario=cross_thread_free|threads=4', 'missing reps')
('multithread', 'ops_per_s|scenario=cross_thread_free|threads=8', 'missing reps')
('realloc', 'ns_per_op|pattern=grow_shrink', 'zero median -> division undefined')
('rss', 'rss_bytes|phase=allocate|threads=1', 'missing reps')
('rss', 'rss_bytes|phase=free_all|threads=1', 'missing reps')
('rss', 'rss_bytes|phase=free_every_other|threads=1', 'missing reps')
('rss', 'rss_bytes|phase=mt_allocate|threads=4', 'missing reps')
('rss', 'rss_bytes|phase=mt_free|threads=4', 'missing reps')
('rss', 'rss_bytes|phase=refill_holes|threads=1', 'missing reps')
('rss', 'rss_bytes|phase=small_churn_done|threads=1', 'missing reps')
('rss', 'rss_bytes|phase=small_live_churn|threads=1', 'missing reps')
noise_control_median_cv=3.02%
cv 47.7% multithread/ops_per_s|scenario=cross_thread_free|threads=8
cv 37.7% latency/lat_max|mode=hot|size=64
cv 35.2% procon/mops|scenario=procon|threads=8
cv 25.8% latency/lat_max|mode=hot|size=1024


## Per-bench verdicts (system route = the interposable, comparable path)

Ratio is `yimalloc advantage vs the best rival` (time: rival/yim, higher is better; rate: yim/ops-rival).
`cons` is the conservative bound using worst yim vs best rival. `TIE` = min–max ranges overlap.


### alloc_churn

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| ns_per_op|size=1024|align=1024 | 10.0600 | 55.3130 | 10.6700 | 11.3950 | mimalloc | 1.061 | 0.996 | TIE |
| ns_per_op|size=1024|align=16 | 9.0950 | 6.3710 | 7.7680 | 8.7700 | glibc | 0.700 | 0.579 | TIE |
| ns_per_op|size=128|align=16 | 9.3710 | 5.8980 | 6.5810 | 7.2580 | glibc | 0.629 | 0.441 | TIE |
| ns_per_op|size=16|align=16 | 8.4710 | 5.7740 | 4.9330 | 6.9360 | mimalloc | 0.582 | 0.425 | LOSE |
| ns_per_op|size=256|align=16 | 9.2960 | 6.2180 | 6.3660 | 7.1390 | glibc | 0.669 | 0.594 | LOSE |
| ns_per_op|size=256|align=256 | 9.8820 | 9.1430 | 7.7240 | 11.2360 | mimalloc | 0.782 | 0.485 | LOSE |
| ns_per_op|size=32|align=16 | 8.8640 | 6.3070 | 5.6040 | 7.0430 | mimalloc | 0.632 | 0.493 | LOSE |
| ns_per_op|size=512|align=16 | 8.6770 | 8.9040 | 7.0670 | 7.7310 | mimalloc | 0.814 | 0.473 | TIE |
| ns_per_op|size=64|align=16 | 9.6420 | 6.4670 | 5.9720 | 7.4870 | mimalloc | 0.619 | 0.464 | LOSE |
| ns_per_op|size=64|align=64 | 10.1200 | 9.2200 | 7.6860 | 10.8750 | mimalloc | 0.759 | 0.490 | LOSE |

### micro

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| ns_per_op|size=1024|align=1024 | 8.9970 | 7.9760 | 9.4120 | 10.7630 | glibc | 0.887 | 0.651 | LOSE |
| ns_per_op|size=1024|align=16 | 8.0540 | 5.6470 | 6.7550 | 9.0230 | glibc | 0.701 | 0.634 | TIE |
| ns_per_op|size=16|align=16 | 7.6470 | 5.6680 | 5.3450 | 8.5530 | mimalloc | 0.699 | 0.583 | LOSE |
| ns_per_op|size=64|align=16 | 7.9030 | 5.6850 | 5.7020 | 8.9000 | glibc | 0.719 | 0.604 | TIE |
| ns_per_op|size=64|align=64 | 9.3200 | 7.7510 | 7.7360 | 9.6020 | mimalloc | 0.830 | 0.687 | LOSE |

### mixed

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| ns_per_op|mode=long | 18.8480 | 25.5770 | 18.7010 | 16.2050 | jemalloc | 0.860 | 0.738 | TIE |
| ns_per_op|mode=mixed | 91.9600 | 69.8770 | 60.4190 | 84.1750 | mimalloc | 0.657 | 0.536 | LOSE |
| ns_per_op|mode=short | 5.5850 | 5.5660 | 5.4540 | 5.6240 | mimalloc | 0.977 | 0.915 | TIE |

### large

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| ns_per_op|pattern=mixed_live_32 | 3148.3060 | 80.5040 | 260.3180 | 458.0300 | glibc | 0.026 | 0.021 | LOSE |
| ns_per_op|size=1048576 | 31.8800 | 14.4640 | 229.6600 | 207.3090 | glibc | 0.454 | 0.306 | LOSE |
| ns_per_op|size=262144 | 32.6720 | 15.6160 | 13.4910 | 210.6900 | mimalloc | 0.413 | 0.380 | LOSE |
| ns_per_op|size=65536 | 30.7110 | 14.4700 | 13.0900 | 130.6740 | mimalloc | 0.426 | 0.364 | LOSE |
| ns_per_op|size=8388608 | 9804.3680 | 14.7220 | 297.8910 | 5895.9250 | glibc | 0.002 | 0.001 | LOSE |

### multithread

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| ops_per_s|scenario=scratch|threads=1 | 110305602.5340 | 43436633.7020 | 156657983.8980 | 142016342.7080 | mimalloc | 0.704 | 0.599 | LOSE |
| ops_per_s|scenario=scratch|threads=2 | 193777513.3790 | 83696556.7730 | 279420427.8950 | 252055423.3640 | mimalloc | 0.693 | 0.566 | LOSE |
| ops_per_s|scenario=scratch|threads=4 | 317442823.4630 | 146279458.5400 | 514681987.2480 | 417733709.7720 | mimalloc | 0.617 | 0.428 | LOSE |
| ops_per_s|scenario=scratch|threads=8 | 398700659.4700 | 212437160.0920 | 607926352.7620 | 559740441.3610 | mimalloc | 0.656 | 0.481 | TIE |

### procon

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| mops|scenario=larson|threads=8 | 97.4950 | 82.8080 | 57.9080 | 84.5210 | jemalloc | 1.154 | 0.954 | TIE |
| mops|scenario=procon|threads=8 | 120.6320 | 14.0660 | 70.4490 | 88.8320 | jemalloc | 1.358 | 0.138 | TIE |
| mops|scenario=vec_grow|threads=8 | 178.9400 | 98.3420 | 135.0230 | 109.2020 | mimalloc | 1.325 | 0.388 | TIE |

### realloc

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| ns_per_op|pattern=fragmented_rotate | 183.8730 | 185.7670 | 161.4730 | 247.6970 | mimalloc | 0.878 | 0.752 | TIE |

### latency

| metric | yim | glibc | mimalloc | jemalloc | best | ratio | cons | verdict |
|---|---|---|---|---|---|---|---|---|
| lat_max|mode=hot|size=1024 | 5840.0000 | 8390.0000 | 7340.0000 | 7550.0000 | mimalloc | 1.257 | 0.093 | TIE |
| lat_max|mode=hot|size=64 | 21050.0000 | 11820.0000 | 19340.0000 | 18050.0000 | glibc | 0.562 | 0.123 | TIE |
| lat_max|mode=slow|size=1024 | 4480.0000 | 12500.0000 | 6880.0000 | 7050.0000 | mimalloc | 1.536 | 0.343 | TIE |
| lat_max|mode=slow|size=64 | 11880.0000 | 6890.0000 | 15750.0000 | 7740.0000 | glibc | 0.580 | 0.012 | TIE |
| lat_p50|mode=hot|size=1024 | 30.0000 | 20.0000 | 20.0000 | 20.0000 | glibc | 0.667 | 0.667 | LOSE |
| lat_p50|mode=hot|size=64 | 30.0000 | 20.0000 | 20.0000 | 20.0000 | glibc | 0.667 | 0.667 | TIE |
| lat_p50|mode=slow|size=1024 | 30.0000 | 20.0000 | 30.0000 | 20.0000 | glibc | 0.667 | 0.667 | TIE |
| lat_p50|mode=slow|size=64 | 30.0000 | 20.0000 | 20.0000 | 20.0000 | glibc | 0.667 | 0.667 | TIE |
| lat_p9999|mode=hot|size=1024 | 220.0000 | 210.0000 | 280.0000 | 240.0000 | glibc | 0.955 | 0.240 | TIE |
| lat_p9999|mode=hot|size=64 | 210.0000 | 210.0000 | 220.0000 | 710.0000 | glibc | 1.000 | 0.323 | TIE |
| lat_p9999|mode=slow|size=1024 | 220.0000 | 210.0000 | 290.0000 | 220.0000 | glibc | 0.955 | 0.625 | TIE |
| lat_p9999|mode=slow|size=64 | 220.0000 | 210.0000 | 220.0000 | 260.0000 | glibc | 0.955 | 0.370 | TIE |
| lat_p999|mode=hot|size=1024 | 50.0000 | 40.0000 | 50.0000 | 70.0000 | glibc | 0.800 | 0.273 | TIE |
| lat_p999|mode=hot|size=64 | 50.0000 | 40.0000 | 60.0000 | 70.0000 | glibc | 0.800 | 0.517 | TIE |
| lat_p999|mode=slow|size=1024 | 60.0000 | 40.0000 | 130.0000 | 80.0000 | glibc | 0.667 | 0.667 | TIE |
| lat_p999|mode=slow|size=64 | 50.0000 | 40.0000 | 60.0000 | 70.0000 | glibc | 0.800 | 0.400 | TIE |
| lat_p99|mode=hot|size=1024 | 40.0000 | 30.0000 | 40.0000 | 50.0000 | glibc | 0.750 | 0.750 | TIE |
| lat_p99|mode=hot|size=64 | 40.0000 | 30.0000 | 40.0000 | 40.0000 | glibc | 0.750 | 0.750 | TIE |
| lat_p99|mode=slow|size=1024 | 40.0000 | 30.0000 | 100.0000 | 50.0000 | glibc | 0.750 | 0.600 | TIE |
| lat_p99|mode=slow|size=64 | 40.0000 | 30.0000 | 40.0000 | 40.0000 | glibc | 0.750 | 0.750 | TIE |

## Geomeans

```
# Impact of excluding confounded / architectural-gap rows

## ALL valid metrics  (n=51 metrics)
  vs glibc: 0.864x
  vs mimalloc: 0.800x
  vs jemalloc: 1.118x
    alloc_churn  glibc=0.925 mimalloc=0.738 jemalloc=0.902 (n=10)
    large        glibc=0.088 mimalloc=0.316 jemalloc=1.731 (n=5)
    latency      glibc=0.830 mimalloc=1.120 jemalloc=1.090 (n=20)
    micro        glibc=0.773 mimalloc=0.818 jemalloc=1.117 (n=5)
    mixed        glibc=1.009 mimalloc=0.860 jemalloc=0.925 (n=3)
    multithread  glibc=2.212 mimalloc=0.667 jemalloc=0.754 (n=4)
    procon       glibc=2.639 mimalloc=1.563 jemalloc=1.369 (n=3)
    realloc      glibc=1.010 mimalloc=0.878 jemalloc=1.347 (n=1)

## excluding large 8MiB (glibc dynamic mmap threshold)  (n=50 metrics)
  vs glibc: 0.973x
  vs mimalloc: 0.861x
  vs jemalloc: 1.156x
    alloc_churn  glibc=0.925 mimalloc=0.738 jemalloc=0.902 (n=10)
    large        glibc=0.227 mimalloc=0.570 jemalloc=2.255 (n=4)
    latency      glibc=0.830 mimalloc=1.120 jemalloc=1.090 (n=20)
    micro        glibc=0.773 mimalloc=0.818 jemalloc=1.117 (n=5)
    mixed        glibc=1.009 mimalloc=0.860 jemalloc=0.925 (n=3)
    multithread  glibc=2.212 mimalloc=0.667 jemalloc=0.754 (n=4)
    procon       glibc=2.639 mimalloc=1.563 jemalloc=1.369 (n=3)
    realloc      glibc=1.010 mimalloc=0.878 jemalloc=1.347 (n=1)

## excluding all of large  (n=46 metrics)
  vs glibc: 1.197x
  vs mimalloc: 0.914x
  vs jemalloc: 1.051x
    alloc_churn  glibc=0.925 mimalloc=0.738 jemalloc=0.902 (n=10)
    latency      glibc=0.830 mimalloc=1.120 jemalloc=1.090 (n=20)
    micro        glibc=0.773 mimalloc=0.818 jemalloc=1.117 (n=5)
    mixed        glibc=1.009 mimalloc=0.860 jemalloc=0.925 (n=3)
    multithread  glibc=2.212 mimalloc=0.667 jemalloc=0.754 (n=4)
    procon       glibc=2.639 mimalloc=1.563 jemalloc=1.369 (n=3)
    realloc      glibc=1.010 mimalloc=0.878 jemalloc=1.347 (n=1)
```

## Win / tie / loss (vs best rival, 51 valid metrics)

| verdict | count |
|---|---|
| WIN | 0 |
| TIE | 32 |
| LOSE | 19 |
| INVALID | 0 |

## Where yimalloc loses (real magnitudes)

| bench | metric | yim | best rival | ratio | conservative |
|---|---|---|---|---|---|
| large | ns_per_op|size=8388608 | 9804.3680 | glibc 14.7220 | 0.002 | 0.001 |
| large | ns_per_op|pattern=mixed_live_32 | 3148.3060 | glibc 80.5040 | 0.026 | 0.021 |
| large | ns_per_op|size=262144 | 32.6720 | mimalloc 13.4910 | 0.413 | 0.380 |
| large | ns_per_op|size=65536 | 30.7110 | mimalloc 13.0900 | 0.426 | 0.364 |
| large | ns_per_op|size=1048576 | 31.8800 | glibc 14.4640 | 0.454 | 0.306 |
| alloc_churn | ns_per_op|size=16|align=16 | 8.4710 | mimalloc 4.9330 | 0.582 | 0.425 |
| multithread | ops_per_s|scenario=scratch|threads=4 | 317442823.4630 | mimalloc 514681987.2480 | 0.617 | 0.428 |
| alloc_churn | ns_per_op|size=64|align=16 | 9.6420 | mimalloc 5.9720 | 0.619 | 0.464 |
| alloc_churn | ns_per_op|size=32|align=16 | 8.8640 | mimalloc 5.6040 | 0.632 | 0.493 |
| mixed | ns_per_op|mode=mixed | 91.9600 | mimalloc 60.4190 | 0.657 | 0.536 |
| latency | lat_p50|mode=hot|size=1024 | 30.0000 | glibc 20.0000 | 0.667 | 0.667 |
| alloc_churn | ns_per_op|size=256|align=16 | 9.2960 | glibc 6.2180 | 0.669 | 0.594 |
| multithread | ops_per_s|scenario=scratch|threads=2 | 193777513.3790 | mimalloc 279420427.8950 | 0.693 | 0.566 |
| micro | ns_per_op|size=16|align=16 | 7.6470 | mimalloc 5.3450 | 0.699 | 0.583 |
| multithread | ops_per_s|scenario=scratch|threads=1 | 110305602.5340 | mimalloc 156657983.8980 | 0.704 | 0.599 |
| alloc_churn | ns_per_op|size=64|align=64 | 10.1200 | mimalloc 7.6860 | 0.759 | 0.490 |
| alloc_churn | ns_per_op|size=256|align=256 | 9.8820 | mimalloc 7.7240 | 0.782 | 0.485 |
| micro | ns_per_op|size=64|align=64 | 9.3200 | mimalloc 7.7360 | 0.830 | 0.687 |
| micro | ns_per_op|size=1024|align=1024 | 8.9970 | glibc 7.9760 | 0.887 | 0.651 |

### Notes on the two largest losses

* **`large` 8 MiB (665× behind glibc).** `strace -c` shows glibc making ~198 398 `munmap` + 198 126
  `mmap` calls over the run while yimalloc makes ~396 760 + 396 314 — yimalloc issues **2×** the
  syscalls. glibc's dynamic `mmap` threshold lets it serve 8 MiB from a retained heap arena (14.7 ns),
  whereas yimalloc's `LARGE_POOL_MAX` is 1 MiB, so every larger block does a full `mmap`+`munmap`
  pair (~9.8 µs) and returns the memory to the OS. This is a **speed-vs-RSS architectural trade-off**,
  not a measurement artifact. Proof: `proof/syscall-counts.txt`.
* **`alloc_churn` 16–256 B (~1.5–1.7× behind mimalloc).** mimalloc's 4.9 ns vs yimalloc's 8.5 ns on the
  hottest path; this is the harness's steady-state alloc/free loop and the gap is consistent across all
  5 reps, so it is a genuine per-operation cost difference, not noise.

## What was NOT measured

* `x-freelist` / `x-transfer` / `x-slab` / `x-arena` / `x-bitmap` feature routes (default build only).
* `rss` has **no interposable row** (only `alloc=classical`), so RSS is not comparable across variants and is excluded.
* `multithread --scenario=cross_thread_free` emits **no system row** (in-process only) → excluded from comparison.
* `realloc pattern=grow_shrink` system row reports ~0.001 ns (harness artifact) → excluded, not reported.
* aarch64 / 16 KiB / 64 KiB-page kernels; no cross-compile, no qemu.
* THP was `madvise` but never explicitly forced/disabled per run; **cpufreq governor, turbo and
  `/sys/fs/cgroup/cpu.max` were unreadable in this VM**, so frequency scaling could not be pinned or verified.
* No hook-based killing of turbo (no permissions), no per-run temperature or frequency telemetry.
* `purge()` was not invoked during the `rss` bench.
