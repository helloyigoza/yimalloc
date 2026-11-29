# escape-agent × allocator three-way — real oc-bench run (2026-11-29)

Host: linux x86_64, 8 vCPU, 15 GiB, cargo 1.100.0 / rustc 1.100.0.
Subject: `/root/escape-agent` @ HEAD `e106079855f053b1e9bda4d90c70a45704b42921`
(worktree has 24 modified + 3 untracked owner files; restored byte-identically).

Command per run: `taskset -c 0-7 ./oc-bench all --iterations 20 --idle-seconds 60 --messages 5000`
run from a directory holding a matching `opencode` + `oc-bench` pair (oc-bench resolves the
server binary as a sibling). 3 reps per variant, interleaved with rotating order.

## Variants

| id | opencode bytes | allocator symbols | wiring |
|---|---|---|---|
| mimalloc | 64,883,496 | 363 `mi_` syms, 0 yimalloc | 4 files restored from `HEAD` (`mimalloc = { version="0.1", features=["override","no_thp","extended"] }`, `oc_alloc::MiMalloc`) |
| yim010 | 66,014,200 | 63 yimalloc syms, 0 `mi_` | committed worktree: `yimalloc = "0.1.0"` (crates.io) |
| yim011 | 66,015,768 | 65 yimalloc syms, 0 `mi_` | `yimalloc = { path = "/root/yimalloc" }` (0.1.1) |

## Raw runs

| variant | rep | cold spawn→info ms | warm listen p95 ms | warm spawn→info p95 ms | history walk p95 ms | history page p95 ms | idle VmRSS MB | VmHWM MB | exit |
|---|---|---|---|---|---|---|---|---|---|
| mimalloc | 1 | 90.75 | 1.83 | 113.53 | 1.49 | 0.69 | 56.76 | 88.7 | 0 |
| mimalloc | 2 | 106.99 | 1.57 | 108.63 | 1.44 | 0.63 | 56.73 | 88.5 | 0 |
| mimalloc | 3 | 99.49 | 2.72 | 126.13 | 1.02 | 1.56 | 57.30 | 89.4 | 0 |
| yim010 | 1 | 85.00 | 3.02 | 81.30 | 0.77 | 0.67 | 71.38 | 92.3 | 1 |
| yim010 | 2 | 77.69 | 2.31 | 96.41 | 0.84 | 0.70 | 75.67 | 93.2 | 1 |
| yim010 | 3 | 90.81 | 2.57 | 85.83 | 1.04 | 0.51 | 75.13 | 92.7 | 1 |
| yim011 | 1 | 73.47 | 1.48 | 81.43 | 0.95 | 0.80 | 67.56 | 92.4 | 1 |
| yim011 | 2 | 73.50 | 2.58 | 87.65 | 0.79 | 0.60 | 67.48 | 92.1 | 1 |
| yim011 | 3 | 74.71 | 2.79 | 84.01 | 0.71 | 1.89 | 67.88 | 92.3 | 1 |

exit 1 for yimalloc variants = oc-bench gate failure (`idle_rss.vmrss` UNMET > 60 MB), **not** a crash.

## Medians of 3 reps

| metric | mimalloc | yim010 | yim011 | Δ yim010 vs mimalloc | Δ yim011 vs mimalloc |
|---|---|---|---|---|---|
| startup.cold.spawn_to_info | 99.49 ms | 85.00 ms | 73.50 ms | −14.49 ms | −25.99 ms |
| startup.warm.listen_p95 | 1.83 ms | 2.57 ms | 2.58 ms | +0.74 ms | +0.75 ms |
| warm spawn→info p95 | 113.53 ms | 85.83 ms | 84.01 ms | −27.70 ms | −29.52 ms |
| history.walk.p95 | 1.44 ms | 0.84 ms | 0.79 ms | −0.60 ms | −0.65 ms |
| history.page.p95 | 0.69 ms | 0.67 ms | 0.80 ms | −0.02 ms | +0.11 ms |
| **idle_rss.vmrss** | **56.76 MB** | **75.13 MB** | **67.56 MB** | **+18.37 MB (+32.4%)** | **+10.80 MB (+19.0%)** |
| VmHWM (peak) | 88.7 MB | 92.7 MB | 92.3 MB | +4.0 MB | +3.6 MB |

The 0.1.1 path build recovers ~7.6 MB of the 18.4 MB idle-RSS regression vs 0.1.0,
but remains ~10.8 MB (19%) above the mimalloc baseline and still misses the 60 MB gate.

## Allocator-selection mechanism

`crates/oc-cli/src/main.rs`:
```rust
use oc_alloc::Yimalloc;                  // HEAD: use oc_alloc::MiMalloc;
#[global_allocator]
static GLOBAL: Yimalloc = Yimalloc;      // HEAD: static GLOBAL: MiMalloc = MiMalloc;
```
`oc-alloc` only re-exports the type plus `configure_low_footprint()` / `purge_idle_memory()`:
- yimalloc: `install_fork_handlers()` + `yimalloc::purge()`
- mimalloc (HEAD): 5 `mi_option_set` calls (arena eager-commit off, purge delay 0, arena reserve 64 MiB, page-full-retain 0, THP off) + `mi_collect(true)`

## SEG_BITMAP

**Not in play.** `c-abi` is enabled nowhere: no `c-abi`/`c_abi` in any `*.toml` or `crates/**/*.rs`,
and both yimalloc dependency lines carry no `features` key, so `default = []`.
`cargo tree -p oc-cli -i yimalloc -e features` shows only `yimalloc feature "default"`.
`SEG_BITMAP_PTR` / `ensure_seg_bitmap` are `#[cfg(feature = "c-abi")]` (src/os.rs:537-555);
the 16 MiB mapping (2^27 bits / 64 × 8 B) exists in neither binary (0 `seg_bitmap` symbols in both).
Any idle-RSS difference is therefore in the default allocator path, not the segment bitmap.

## Restore proof

```
diff status-before.txt status-after.txt && echo STATUS_IDENTICAL   -> STATUS_IDENTICAL
sha256sum -c sha-before.txt:
  Cargo.toml: OK
  Cargo.lock: OK
sha256sum -c sha-before-all.txt (5 files): all OK
HEAD: e106079855f053b1e9bda4d90c70a45704b42921 (identical)
git status --short: 27 lines before / 27 after, identical content
untracked: backups/, .../subagent-live-status.spec.ts, yigoza.md (unchanged)
```
