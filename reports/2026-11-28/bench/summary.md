# Measured benchmark summary — 2026-11-28 (post-remediation)

Machine: AMD Ryzen 9 9950X, 8 vCPU, Linux 7.0.0-44-generic, glibc 2.43, rustc 1.100.0, THP `always [madvise] never`.

Command shape (one per bench × variant, `taskset -c 0-7`, `--offline`):

```
YIMALLOC_BENCH_OPS=20000 YIMALLOC_MICRO_ITERS=20000 taskset -c 0-7 \
  cargo bench --offline --bench <bench>
# with LD_PRELOAD=<allocator.so> for the preload variants
```

Every bench binary reports **two** routes per run:

* `yimalloc-classical` — yimalloc's in-process route (identical code in all four runs; spread across columns is measurement noise).

* `system` — the bench's `std::alloc` path, which LD_PRELOAD interposes, so this column *is* the allocator comparison.


Raw logs: `reports/2026-11-28/bench/<bench>.<variant>.log`; machine-readable rows: `summary.tsv`. Each log records its exact command line, UTC timestamp and exit code. Harness internal policy: 1 warmup round + 3 measured rounds, median reported (`stat=median`), except latency/rss which emit one distribution/phase snapshot.


## alloc_churn

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op size=16 | 6.044 | 5.578 | 3.649 | 3.689 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |
| ns_per_op size=64 | 6.260 | 3.875 | 3.584 | 6.442 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |
| ns_per_op size=256 | 6.857 | 6.617 | 3.859 | 5.533 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |
| ns_per_op size=1024 | 6.201 | 4.294 | 4.041 | 3.901 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op size=16 | 10.005 | 13.904 | 5.189 | 6.976 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |
| ns_per_op size=64 | 10.835 | 11.408 | 5.431 | 11.562 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |
| ns_per_op size=256 | 11.662 | 13.149 | 6.521 | 12.001 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |
| ns_per_op size=1024 | 10.961 | 9.843 | 7.807 | 8.258 | alloc_churn.glibc.log, alloc_churn.jemalloc.log, alloc_churn.mimalloc.log, alloc_churn.yimalloc-preload.log |

## micro

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op size=16 | 4.852 | 3.637 | 5.242 | 4.897 | micro.glibc.log, micro.jemalloc.log, micro.mimalloc.log, micro.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op size=16 | 5.056 | 8.511 | 7.303 | 8.782 | micro.glibc.log, micro.jemalloc.log, micro.mimalloc.log, micro.yimalloc-preload.log |

## large

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op size=65536 | 8.621 | 12.851 | 15.312 | 12.719 | large.glibc.log, large.jemalloc.log, large.mimalloc.log, large.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op size=65536 | 12.779 | 34.513 | 20.539 | 140.643 | large.glibc.log, large.jemalloc.log, large.mimalloc.log, large.yimalloc-preload.log |

## mixed

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op mode=short | 12.680 | 12.265 | 16.106 | 16.337 | mixed.glibc.log, mixed.jemalloc.log, mixed.mimalloc.log, mixed.yimalloc-preload.log |
| ns_per_op mode=long | 44.826 | 36.997 | 47.949 | 33.969 | mixed.glibc.log, mixed.jemalloc.log, mixed.mimalloc.log, mixed.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op mode=short | 5.636 | 6.526 | 6.122 | 5.420 | mixed.glibc.log, mixed.jemalloc.log, mixed.mimalloc.log, mixed.yimalloc-preload.log |
| ns_per_op mode=long | 57.581 | 45.810 | 45.039 | 35.263 | mixed.glibc.log, mixed.jemalloc.log, mixed.mimalloc.log, mixed.yimalloc-preload.log |

## multithread

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ops_per_s threads=1 scratch | 208975531.741 | 132991323.979 | 208099323.206 | 224826699.014 | multithread.glibc.log, multithread.jemalloc.log, multithread.mimalloc.log, multithread.yimalloc-preload.log |
| ops_per_s threads=4 scratch | 412177925.618 | 563334411.591 | 430446995.665 | 796243720.250 | multithread.glibc.log, multithread.jemalloc.log, multithread.mimalloc.log, multithread.yimalloc-preload.log |
| ops_per_s threads=8 scratch | 395634910.577 | 437411983.653 | 625325792.295 | 537339648.194 | multithread.glibc.log, multithread.jemalloc.log, multithread.mimalloc.log, multithread.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ops_per_s threads=1 scratch | 40150443.713 | 93092913.127 | 154233535.841 | 143089343.645 | multithread.glibc.log, multithread.jemalloc.log, multithread.mimalloc.log, multithread.yimalloc-preload.log |
| ops_per_s threads=4 scratch | 117973317.938 | 251049947.760 | 294157593.552 | 366282651.738 | multithread.glibc.log, multithread.jemalloc.log, multithread.mimalloc.log, multithread.yimalloc-preload.log |
| ops_per_s threads=8 scratch | 153229130.342 | 327217351.314 | 426054142.827 | 423729655.183 | multithread.glibc.log, multithread.jemalloc.log, multithread.mimalloc.log, multithread.yimalloc-preload.log |

## procon

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| mops scenario=procon threads=8 | 87.074 | 17.527 | 124.876 | 99.858 | procon.glibc.log, procon.jemalloc.log, procon.mimalloc.log, procon.yimalloc-preload.log |
| mops scenario=larson threads=8 | 63.162 | 65.359 | 72.769 | 68.140 | procon.glibc.log, procon.jemalloc.log, procon.mimalloc.log, procon.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| mops scenario=procon threads=8 | 13.233 | 108.426 | 64.524 | 63.452 | procon.glibc.log, procon.jemalloc.log, procon.mimalloc.log, procon.yimalloc-preload.log |
| mops scenario=larson threads=8 | 58.009 | 70.871 | 41.685 | 45.852 | procon.glibc.log, procon.jemalloc.log, procon.mimalloc.log, procon.yimalloc-preload.log |

## realloc

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op pattern=grow_shrink | 1116.868 | 1097.197 | 1151.010 | 1045.169 | realloc.glibc.log, realloc.jemalloc.log, realloc.mimalloc.log, realloc.yimalloc-preload.log |
| ns_per_op pattern=fragmented_rotate | 212.898 | 220.414 | 227.587 | 219.624 | realloc.glibc.log, realloc.jemalloc.log, realloc.mimalloc.log, realloc.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| ns_per_op pattern=grow_shrink | **0.001** ⚠ | **0.001** ⚠ | **0.002** ⚠ | **0.001** ⚠ | realloc.glibc.log, realloc.jemalloc.log, realloc.mimalloc.log, realloc.yimalloc-preload.log |
| ns_per_op pattern=fragmented_rotate | 233.991 | 176.690 | 175.362 | 245.651 | realloc.glibc.log, realloc.jemalloc.log, realloc.mimalloc.log, realloc.yimalloc-preload.log |

## latency

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| p50 hot size=64 | 20 | 20 | 20 | 20 | latency.glibc.log, latency.jemalloc.log, latency.mimalloc.log, latency.yimalloc-preload.log |
| p99 hot size=64 | 30 | 30 | 30 | 30 | latency.glibc.log, latency.jemalloc.log, latency.mimalloc.log, latency.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| p50 hot size=64 | 30 | 30 | 30 | 30 | latency.glibc.log, latency.jemalloc.log, latency.mimalloc.log, latency.yimalloc-preload.log |
| p99 hot size=64 | 40 | 40 | 50 | 40 | latency.glibc.log, latency.jemalloc.log, latency.mimalloc.log, latency.yimalloc-preload.log |

## rss

### yimalloc in-process route (ns/op or ops/s; lower is better for ns/op)

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|
| rss_bytes after free_all (1 thread) | 49803264 | 50356224 | 50286592 | 52613120 | rss.glibc.log, rss.jemalloc.log, rss.mimalloc.log, rss.yimalloc-preload.log |

### system route — this is the LD_PRELOAD allocator comparison

| metric | glibc | yimalloc-preload | mimalloc | jemalloc | source_log |
|---|---|---|---|---|---|

## Invalid rows (reported, not silently dropped)

`realloc` / `grow_shrink` / `system` reports **0.001–0.002 ns** for all four preload allocators. A `realloc`
that actually grows and copies cannot run in a picosecond, so this is a **harness artifact** (the System
step ladder is not timing the same work as the yimalloc ladder), not a real result. Those four rows are
marked `INVALID_SUB_NS` in `summary.tsv` and shown as ⚠ above. The `fragmented_rotate` pattern, which does
full-byte writes and out-of-loop verification, is valid for both routes.

## What was NOT measured

* **aarch64 / 16 KiB / 64 KiB-page kernels** — no cross-compilation, no qemu. All numbers are x86_64/4 KiB pages.
* **`large` sizes other than 64 KiB, `micro`/`alloc_churn` sizes other than the ones listed** — only rows present in `summary.tsv` exist.
* **Full-size operation counts** — `YIMALLOC_BENCH_OPS=20000` (and `MICRO_ITERS=20000`) was used to stay inside the 25-minute cap; the harness default is 200 000. Absolute ns/op at 20 k ops is noisier than at 200 k.
* **`larson`/`vec_grow` as standalone binaries** — they are scenarios inside the `procon` binary and are reported there (`scenario=larson`); `vec_grow` rows were captured in the raw logs but not promoted into `summary.tsv`.
* **`x-transfer`/`x-slab`/`x-freelist`/`x-arena`/`x-bitmap` feature variants** — this run measures the default (classical) build plus preloaded allocators, not each experimental route.
* **Allocation-failure / OOM paths, RSS with `purge()`**, and any multi-run median-of-3 *external* repeats — the harness already medians internally; one invocation per bench/variant was used.
* **No historical numbers from `BENCHMARKS.md` were copied**; every value here comes from the logs cited.

