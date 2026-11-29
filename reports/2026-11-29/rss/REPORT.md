# RSS baseline measurement — 2026-11-29

Harness lives **outside** the repo: `/tmp/yimalloc-rss` (source also archived here
as `harness-main.rs.txt`, `harness-Cargo.toml.txt`). The repo was **not** built in
place and no files under `/root/yimalloc/target` were touched.

## Provenance

| tag in logs | source | version | `purge()` present |
|---|---|---|---|
| `010` | `git archive c961951` → `/tmp/yl-010` | 0.1.0 | **NO** (`nm`: 0 `yimalloc::purge` symbols) |
| `fec` | `git archive fec54ff` → `/tmp/yl-fec54ff` | 0.1.0 | yes, **pre-fix** ordering |
| `sys` | glibc `malloc` (no yimalloc linked; `ldd`/`strings` confirm) | — | n/a |
| `wip` | rsync snapshot of working tree (pre-`purge_large_bins`) | 0.1.0 | yes, pre-fix |
| `wiproot` | live `/root/yimalloc` after concurrent edits landed | 0.1.0 | yes, **fixed ordering** |

Important: the commit named in the task, `c961951`, is 0.1.0 but has **no `purge()` at
all** — the function was introduced later in `46d9164` while the crate version stayed
`0.1.0`. `fec54ff` is the last commit still at version 0.1.0 and does contain the
pre-fix `purge()`, so both are reported.

Live-tree provenance: `git rev-parse HEAD` = `fec54ff`, working-tree diff sha256 =
`5ae415ed79a4f3c6d0f0e7a104b960889b1c275b9f4723e690e9c8b1648aa57f` (identical before
and after the `wiproot` runs).

Direct `path=/root/yimalloc` build **failed** at first attempt (expected,
mid-edit):
```
error[E0425]: cannot find function `purge_large_bins` in module `crate::os`
  --> /root/yimalloc/src/lib.rs:79:25
```
A later retry **compiled** once the other agent landed `os::purge_large_bins`, and
`0.1.1-wip` was then measured from that live tree.

## Host

- 8 physical CPUs; `/proc/self/status` reports `Cpus_allowed_list: 0-7`
  (`taskset -c 0-11` is accepted by the kernel but clamps to 0-7).
- PAGE_SIZE 4096; THP `enabled = [madvise]`, `defrag = [madvise]`, `shmem = [never]`.
- 12 threads on 8 CPUs: intentional, the harness measures RSS not throughput.

## Workload (per thread × 12)

- 20_000 small blocks, 16..=256 B mixed, align 8/16
- 2_000 medium blocks, 1/2/3/4/5/6/7/8 KiB
- 200 × 64 KiB blocks
- frees every other block in each group, then **parks** on a barrier → all 12
  worker `Tcache`s stay alive and idle (production shape).
- Exact request bytes (deterministic xorshift64 replication):
  small 31.14 MiB (15.56 live), medium 105.58 MiB (52.88 live),
  large 150.00 MiB (75.00 live). **Total 286.64 MiB requested, 143.21 MiB live;
  143.42 MiB returned to the allocator by the half-free.**

## Commands

```bash
git -C /root/yimalloc archive c961951 | tar -x -C /tmp/yl-010
git -C /root/yimalloc archive fec54ff | tar -x -C /tmp/yl-fec54ff
# /tmp/yv-{010,fec,sys,wip,wiproot} each hold the same src/main.rs
# (sha256 9736663c…) differing only in the manifest's dependency path/features.
cd /tmp/yv-010  && CARGO_TARGET_DIR=/tmp/yimalloc-rss/t-010  cargo build --release --offline --features ym_nopurge
cd /tmp/yv-fec  && CARGO_TARGET_DIR=/tmp/yimalloc-rss/t-fec  cargo build --release --offline --features ym
cd /tmp/yv-sys  && CARGO_TARGET_DIR=/tmp/yimalloc-rss/t-sys  cargo build --release --offline --features sys
cd /tmp/yv-wip  && CARGO_TARGET_DIR=/tmp/yimalloc-rss/t-wip  cargo build --release --offline --features ym
cd /tmp/yv-wiproot && CARGO_TARGET_DIR=/tmp/yimalloc-rss/t-wiproot cargo build --release --offline --features ym
for r in 1 2 3 4 5; do taskset -c 0-11 /tmp/yimalloc-rss/t-<cfg>/release/yv-rss <tag> > <cfg>.r$r.log 2>&1; done
# per-category attribution (3 reps each):
taskset -c 0-11 /tmp/yimalloc-rss/t-wiproot/release/yv-rss 0.1.1-wip {small|medium|large}
```

Harness stages: `start` → `all_parked` → `pre_purge` → `purge{1,2,3}` →
`post_purge` (+1 s settle) → `delta` → `workers_done` → `after_join` →
`final_purge{1,2,3}` → `final`. One `key=value` line per stage.

## Median VmRSS (MB), n=5

| config | start | pre_purge | post_purge | after_join | final |
|---|---|---|---|---|---|
| 0.1.0-c961951 (no purge) | 2.64 | 250.71 | 250.78 | 41.30 | 41.30 |
| 0.1.0-fec54ff (pre-fix purge) | 2.63 | 250.64 | 234.71 | 44.91 | 30.23 |
| glibc-System | 2.38 | 296.82 | 296.88 | 4.29 | 4.29 |
| 0.1.1-wip-snapshot | 2.65 | 250.91 | 234.97 | 47.18 | 30.05 |
| **0.1.1-wip-live (fixed)** | **2.65** | **254.16** | **230.47** | **48.86** | **23.11** |

### pre → post purge (idle-RSS regression view)

| config | pre MB | post MB | delta MB | purge bytes returned (median) |
|---|---|---|---|---|
| 0.1.0-c961951 | 250.71 | 250.78 | **+0.06** | 0 B (no `purge()` symbol) |
| 0.1.0-fec54ff | 250.64 | 234.71 | −15.93 | 16.12 MiB |
| glibc-System | 296.82 | 296.88 | +0.07 | n/a |
| 0.1.1-wip-snapshot | 250.91 | 234.97 | −15.93 | 16.19 MiB |
| **0.1.1-wip-live** | **254.16** | **230.47** | **−23.69** | **24.11 MiB** |

Per-rep deltas (kB) — 0.1.1-wip-live: −24256, −24160, −24016, −24096, −24256;
0.1.0-fec54ff: −16388…−16256; 0.1.0-c961951 and glibc: +64…+68 (no reclaim).

`purge1` returns everything; `purge2`/`purge3` return 0 B in the fixed build
(pre-fix build still returned 64 KiB on `purge2`, i.e. leftover work).

### Purge does return pages to the OS

After the workers exit and free everything, a second purge series
(`final_purge1..3`) is issued from a process with no live worker caches:

| config | final_purge median | VmRSS: after_join → final |
|---|---|---|
| 0.1.0-c961951 | 0 B (function absent) | 41.30 → 41.30 MB |
| 0.1.0-fec54ff | 16.17 MiB | 44.91 → 30.23 MB |
| 0.1.1-wip-live | 13.48 MiB | 48.86 → **23.11 MB** |

So the residual ~230 MB while parked is **retained per-thread Tcache /
large-cache / `LARGE_BINS_GLOBAL`**, not unadvised pool pages: the same pages are
released once the owning threads are gone. The fixed ordering recovers ~7.8 MB
more than the pre-fix ordering (23.7 MB vs 15.9 MB) in the parked state.

## Per-category attribution (median of 3, MB)

| config | category | pre | post | after_join | final | purge1 |
|---|---|---|---|---|---|---|
| fec54ff | small (15.56 live) | 39.33 | 39.39 | 32.65 | 27.12 | 0.00 MiB |
| fec54ff | medium (52.88 live) | 98.92 | 98.87 | 15.35 | 10.93 | 0.12 MiB |
| fec54ff | large (75.00 live) | 108.18 | 92.25 | 26.74 | 11.16 | 16.00 MiB |
| wip-live | small | 36.71 | 36.77 | 31.10 | 18.26 | 0.00 MiB |
| wip-live | medium | 91.41 | 91.48 | 14.52 | 9.29 | 0.00 MiB |
| wip-live | large | 108.18 | **84.24** | 25.88 | **3.15** | **24.00 MiB** |

The entire purge improvement comes from the **large** category:
84.24 vs 92.25 MB after purge (−8.0 MB) and 3.15 vs 11.16 MB at `final`
(−8.0 MB), matching the extra 8 MiB returned (`24.00` vs `16.00` MiB ≈ the
8 MiB `LARGE_BINS_GLOBAL` cap). Small and medium show no purge effect in either
build — their retention is the per-thread `Tcache`, which is design.

Residual live-set explanation: RSS ≫ live bytes because 12 threads × ~2 MiB
segment granularity and per-class page rounding inflate the footprint; glibc
reaches a higher parked peak (296.8 MB) but returns almost everything at
teardown (4.29 MB) because its per-thread arenas are unmapped with the threads.

## Verdict for the goal

1. `purge()` ordering fix is **measurable**: 24.11 MiB returned vs 16.12 MiB
   pre-fix, −23.69 MB idle VmRSS vs −15.93 MB, and `purge2/purge3` now return 0.
2. The multi-thread idle-RSS regression is **not** fixed by purge alone: parked
   threads still hold ~230 MB, of which ~143 MB is the mandatory live set.
   Category evidence localises the *purgeable* remainder to `large`; the rest is
   `Tcache` (by design, released on thread exit).
3. Baseline (0.1.0/c961951) cannot purge at all (no symbol): +0.06 MB.

## Artifacts in this directory

- `<config>.r{1..5}.log` — verbatim Mixed-Mode runs (25 files)
- `cat-<config>-<cat>.r{1..3}.log` — per-category runs (18 files)
- `summary.tsv` — config/stage/rep/vmrss_kb/vmhwm_kb (125 rows)
- `harness-main.rs.txt`, `harness-Cargo.toml.txt` — exact harness source
- `run-rss.sh`, `summarize.py`, `liveset.py` — runner, summariser, live-byte model
