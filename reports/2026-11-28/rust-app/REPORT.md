# Pure-Rust applications: how much do allocator choice, the remediation fixes, and TLS actually matter?

**2026-11-28/29 · single host · 8 vCPU · x86_64 · 4 KiB pages**

Every number in this file is parsed mechanically from a saved log by `python3`; none was typed by hand.
Sources: `logs/` (25 timing logs = 5 allocators × 5 interleaved reps), `logs-4v/` (earlier 4-variant set),
`logs-tls/` (25 PIE/non-PIE/initial-exec logs), `logs/counts-ym.log`, `synth/logs/` (20 synthetic logs),
`raw.tsv`, `summary.tsv`, `totals.tsv`, `paired.tsv`, `noise-floor.txt`, `mi-ffi.txt`, `tls/disasm.txt`.

## The short answer

> **In a pure Rust program, allocator choice moves total wall time by roughly 2–33 % depending on the
> rival; the remediation fixes move it by ~1 % (statistically zero); TLS access moves it by ~0 %.**

| Question | Answer | Evidence |
|---|---|---|
| (a) Allocator choice | **+32.7 % faster than glibc `System`**, **+30.8 %** faster than the `mimalloc` crate, but **2.3 % slower** than `rusty_alloc` | paired per-rep totals, `paired.tsv` |
| (b) Our remediation fixes | **+1.1 %**, 0 wins / 7 ties / 0 losses | `summary.tsv` `ym/ymhead` rows |
| (c) TLS / ABI levers | **≈ 0 %** — `__tls_get_addr` is *never called* from a PIE pure-Rust build | `tls/disasm.txt` |

Both (a) and (b) are far smaller than the synthetic allocation-loop benchmarks of the earlier campaign,
because in a real program **allocation is only 3–22 % of wall time** (see Allocation share).

Required quotable form:

> **“Pür Rust bir uygulamada allocator seçimi toplam süreyi ~%2–%33 değiştiriyor (glibc ve mimalloc’a
> karşı ~%31–33 kazanç, `rusty_alloc`’a karşı ~%2 kayıp); remediation farkı ~%1 (ölçülemeyecek kadar
> küçük); TLS erişimi ~%0.”**

## Definitions

- **Pure Rust**: one `#[global_allocator]`, no `LD_PRELOAD`, no `extern "C"` on the hot path, no C library
  other than the libc that `std` itself links. Every variant runs *identical* Rust source.
- **End-to-end** = wall-clock ns for a whole application function, allocation included, `Instant::now()`
  around it. Not ns/allocation.
- **ym** = `/root/yimalloc` current working tree (with all remediation fixes).
- **ymhead** = `git archive HEAD` → `/tmp/yimalloc-head`, i.e. the pre-remediation commit `c961951`.
- **sys** = `std::alloc::System` (glibc 2.43 `malloc`).
- **ra** = `rusty_alloc 2.6.0` (pure-Rust mimalloc 2.4.5 port) via a hand-written `GlobalAlloc` adapter.
- **mi** = `mimalloc 0.1.52` → `libmimalloc-sys 0.1.49` (the real mimalloc C core behind a `GlobalAlloc`).
- **TIE** = the two variants' min–max ranges overlap. **Paired ratio** = rival total ÷ yimalloc total within
  the *same* rep index (controls for the machine's slow drift); reported alongside because it is more
  sensitive than range overlap when there is common-mode drift.

## Method

- Harness `/tmp/yimalloc-app` (`yvapp`), **outside the repo**. `/root/yimalloc` gains no dependency:
- `[dependencies]` is still empty and `cargo package --list` is still 59 files.
- One `src/main.rs`, one workload; allocator chosen by feature `ym` / `ymhead` / `ra` / `mi` / `sys`.
- **Separate `CARGO_TARGET_DIR` per variant** (`t-ym`, `t-ymhead`, …) so no feature unification or
  incremental rebuild can leak one variant's codegen into another.
- 7 std-only workloads, run sequentially in one process; each prints `app=<n> ns=<n> ops=<n> checksum=<c>`.
- Deterministic `xorshift64` with fixed seeds; every checksum is fed to `black_box` *and* accumulated into
  a `static mut SINK` that is `black_box`ed at exit, so LLVM cannot elide a workload.
- `YVA_SCALE=7` (calibrated from `YVA_SCALE=10` so the 7-app total is ~1.3–2.4 s).
- Single-thread apps `taskset -c 0`; `threads_reduce` `taskset -c 0-7`; `timeout 120` per run.
- **5 interleaved process reps**, variant order rotated deterministically per rep (5 distinct rotations).
- Optimisation settings identical for all variants: `opt-level=3`, `lto="thin"`, `codegen-units=1`.

### Allocator-selection proof

Each binary prints its own compiled-in allocator on line 1, and all five strings appear in the logs:

```
allocator=yimalloc-current scale=7 mode=single nopie=false
allocator=yimalloc-HEAD scale=7 mode=single nopie=false
allocator=rusty_alloc-2.6.0 scale=7 mode=single nopie=false
allocator=mimalloc-0.1.52(libmimalloc-sys-0.1.49,C-core) scale=7 mode=single nopie=false
allocator=System(glibc) scale=7 mode=single nopie=false
```

### Checksum equality — the strongest correctness gate

Every one of the 7 apps produced **exactly one distinct checksum across all five allocators** (175 rows):

```
app=0 hashmap_strings    checksum unique across 5 variants
app=1 vec_churn          checksum unique across 5 variants
app=2 json_build         checksum unique across 5 variants
app=3 btreemap_order     checksum unique across 5 variants
app=4 sort_strings       checksum unique across 5 variants
app=5 threads_reduce     checksum unique across 5 variants
app=6 live_eviction      checksum unique across 5 variants
```

This proves the workloads did identical arithmetic. Per the earlier campaign's lesson, it does **not**
prove the allocator was called — that is what the counting build is for (see Allocation counts).

## The 7 applications

| # | app | what it does |
|---|---|---|
| 0 | `hashmap_strings` | 150k×7 `String` key inserts, 150k×7 lookups, 75k×7 removes on `HashMap` |
| 1 | `vec_churn` | 40k live `Vec<u8>` (8..=2048 B), 200k×7 random `swap_remove` evictions + refills |
| 2 | `json_build` | 30k×7 records → hand-built JSON `String` → naive parse back to `Vec<(String,String)>` |
| 3 | `btreemap_order` | 100k×7 `(u64,String)` inserts, 50k×7 range scans, 50k×7 removes |
| 4 | `sort_strings` | 80k×7 ~19 B `String`s, `sort_unstable`, `dedup` |
| 5 | `threads_reduce` | 8 threads: 40×(320 KB `Vec`) builds+drops, then 200k small `Vec<u64>` alloc/fill/drop each |
| 6 | `live_eviction` | 4096 live `Box<[u8]>` (16..=4096 B), 200k×7 eviction/refill steps |

## Results — per-app medians (ns, 5 reps)

| app | ym | ymhead | ra | mi | sys | ym/sys | ym/HEAD | ym/ra | ym/mi |
|---|---|---|---|---|---|---|---|---|---|
| `hashmap_strings` | 731.8 ms | 748.2 | 897.6 | 1241.2 | 987.9 | 1.350 | 1.022 | 1.227 | 1.696 |
| `vec_churn` | 179.5 ms | 190.0 | 206.2 | 280.2 | 283.0 | 1.576 | 1.058 | 1.149 | 1.561 |
| `json_build` | 52.5 ms | 53.2 | 41.8 | 37.0 | 47.5 | 0.905 | 1.013 | 0.796 | 0.705 |
| `btreemap_order` | 293.7 ms | 283.3 | 302.4 | 364.5 | 366.6 | 1.248 | 0.965 | 1.030 | 1.241 |
| `sort_strings` | 133.8 ms | 130.5 | 111.7 | 116.8 | 155.0 | 1.159 | 0.975 | 0.835 | 0.874 |
| `threads_reduce` | 9.2 ms | 9.0 | 10.9 | 12.1 | 10.5 | 1.148 | 0.987 | 1.191 | 1.320 |
| `live_eviction` | 65.7 ms | 67.0 | 64.5 | 86.0 | 143.8 | 2.190 | 1.021 | 0.982 | 1.310 |

Ratio **>1 means yimalloc is faster**. Full min/max/CV columns: `summary.tsv`.

### Geomean over the 7 apps

| comparison | geomean | yimalloc advantage | W/T/L |
|---|---|---|---|
| ym vs `System` (glibc) | **1.3206×** | **+32.06 %** | 3W / 3T / 1L |
| ym vs `mimalloc` crate | **1.1960×** | **+19.60 %** | 2W / 4T / 1L |
| ym vs `rusty_alloc` | 1.0173× | +1.73 % | 0W / 5T / 2L |
| ym vs yimalloc-HEAD | 1.0055× | +0.55 % | **0W / 7T / 0L** |

### End-to-end totals and the paired test

Sum of all 7 apps per process, median of 5 reps:

| variant | median | min | max | CV |
|---|---|---|---|---|
| ym | 1465.23 ms | 1405.75 | 2089.91 | 19.41 % |
| ymhead | 1481.13 ms | 1448.88 | 1804.81 | 11.42 % |
| ra | 1649.75 ms | 1372.89 | 1823.80 | 12.33 % |
| mi | 1995.63 ms | 1496.50 | 2733.71 | 25.05 % |
| sys | 1944.64 ms | 1886.97 | 2307.52 | 10.58 % |

**Paired per-rep ratios (rival ÷ ym, same rep index).** These are the headline numbers, because the
first ym rep was cold (2089.9 ms) and inflates the unpaired median:

| rival | per-rep ratios | median | verdict |
|---|---|---|---|
| `System` | 1.104, 1.332, 1.327, 1.322, 1.342 | **1.3274** | yimalloc faster in **5/5** reps |
| `mimalloc` crate | 1.308, 1.385, 1.362, 1.021, 1.214 | **1.3081** | yimalloc faster in **5/5** reps |
| yimalloc-HEAD | 0.824, 1.052, 1.011, 0.989, 1.031 | 1.0110 | 3/5, TIE |
| `rusty_alloc` | 0.825, 1.063, 1.126, 0.945, 0.977 | **0.9766** | 2/5 — yimalloc **2.3 % slower** |

So the unpaired total (+12.6 % vs `rusty_alloc`) is an artefact of one cold rep. **Paired, yimalloc is
2.3 % behind `rusty_alloc`** — reported as a tie at this noise level, but not as a win.

## Rust-league: vs `mimalloc` crate / `libmimalloc-sys`

`libmimalloc-sys` alone does **not** implement `GlobalAlloc`, so the correct Rust-league comparison is the
`mimalloc` crate, which is the mimalloc C core compiled by `cc` plus a 20-line `GlobalAlloc` shim.
Verified versions (`Cargo.lock`): `mimalloc 0.1.52`, `libmimalloc-sys 0.1.49`.

```rust
pub struct MiMalloc;
unsafe impl GlobalAlloc for MiMalloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        mi_malloc_aligned(layout.size(), layout.align()) as *mut u8
    }
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) { mi_free(ptr as *mut c_void); }
}
```

**What differs, and the evidence (`mi-ffi.txt`):**

- In the `mi` binary, `objdump -d` finds **23 call sites to `mi_malloc_aligned`, 88 to `mi_free`, 1 to
  `mi_realloc_aligned`** — emitted as `call *0x...(%rip)  # mi_malloc_aligned$got`, i.e. **indirect**
  calls through a GOT slot, even inside `hashbrown`'s `reserve_rehash`.
- **No cross-language inlining is possible**: `libmimalloc-sys` compiles C via the `cc` crate to ordinary
  object files, so there is no LLVM bitcode for `lto="thin"` to inline. yimalloc, being Rust, is inlinable.
- Therefore the `mi` numbers include a per-allocation FFI call. **I do not attribute that cost to the
  mimalloc core**; it is the cost of using mimalloc *from Rust through this crate*. A C program calling the
  same `libmimalloc.so` pays a PLT call, measured separately in `reports/2026-11-28/rust-vs/` as the
  **C-boundary route**, which is a different framing and is labelled as such there.
- Result: **yimalloc beats the `mimalloc` crate by 30.8 % end-to-end (paired, 5/5 reps)** and by 19.6 %
  on the 7-app geomean, losing only `json_build` (0.705) where mimalloc's small-block throughput wins.

### Synthetic Rust-API loop, no preload (`synth/`)

Same source and seeds as the earlier rust-vs harness, 4 variants (no `LD_PRELOAD`) × 5 reps, `YVB_OPS=200000`.
All 6 checksums identical across all 4 variants. Valid benches = 4 (`large_objects` and `mt_churn_8t` remain
excluded for the reasons in `rust-vs/REPORT.md`).

| bench | ym | ra | mi | sys | ym/ra | ym/mi | ym/sys |
|---|---|---|---|---|---|---|---|
| `churn_fixed` | 4.093 | 6.332 | 8.023 | 8.154 | 1.547 | **1.960** | 1.992 |
| `churn_mixed` | 13.529 | 14.607 | 16.790 | 16.164 | 1.080 | 1.241 | 1.195 |
| `realloc_ladder` | 515.291 | 682.850 | 1294.438 | 368.590 | 1.325 | 2.512 | **0.715** |
| `live_set` | 14.004 | 16.311 | 19.466 | 21.623 | 1.165 | 1.390 | 1.544 |
| **geomean** | | | | | **1.2671** | **1.7071** | **1.2733** |

ns/op. **In the synthetic pure-Rust loop yimalloc beats the `mimalloc` crate by 70.7 % geomean** — the gap
is much wider than app-level because allocation is 100 % of that workload, so the FFI call and mimalloc's
higher per-call constant both count fully. The single loss is `realloc_ladder` vs glibc (0.715), consistent
with the earlier campaign.

## Allocation counts and allocation-time share

Counting build (`features = ym,count`), Relaxed atomics, `YVA_SCALE=7`. **Count mode is never used for
timing** — it is a separate binary.

| app | allocs | reallocs | deallocs | bytes | est. alloc share |
|---|---|---|---|---|---|
| `hashmap_strings` | 2,625,011 | 2,625,000 | 2,625,011 | 201,344,624 | 4.1–5.4 |
| `vec_churn` | 1,440,001 | 0 | 1,440,001 | 1,481,498,752 | 6.1–8.1 |
| `json_build` | 1,050,002 | 0 | 1,050,002 | 31,906,004 | 15.2–20.2 |
| `btreemap_order` | 797,817 | 700,000 | 797,817 | 45,498,064 | 3.0–3.9 |
| `sort_strings` | 560,001 | 560,139 | 560,001 | 25,761,134 | 4.8–6.3 |
| `threads_reduce` | 1,600,345 | 0 | 1,600,345 | 524,644,576 | INVALID (see text) |
| `live_eviction` | 1,404,097 | 0 | 1,404,097 | 2,887,026,233 | 16.3–21.6 |

Totals: **9,477,288 allocations, 3,885,139 reallocs, 5.20 GB requested** across all 7 apps.
This proves the allocator was genuinely exercised (not elided) in every timed run.

**Share = ESTIMATE, explicitly labelled.** `pairs = min(allocs,deallocs) + reallocs/2`, multiplied by the
measured **7.6–10.1 ns/op** band from `bench-v2` (`micro` 16 B–1 KiB, `alloc_churn` 1 KiB align=1024),
divided by the app's median time. It is an upper-bound sanity check, not a measurement:

- this machine's allocator cost is 7.6–10.1 ns/op, so e.g. `hashmap_strings` spends **4.1–5.4 %** of its
  731.8 ms inside the allocator. Nothing above ~22 % appears in any single-threaded app.
- **`threads_reduce` is INVALID in this column**: the ns/op band is single-threaded while the app is 8-way
  parallel, so the estimate exceeds 100 % (132–177 %). The app also does almost no allocation work relative
  to its vector arithmetic, which is why it takes only 9.2 ms. Reported, not hidden.

## TLS / ABI lever: does the C-ABI work matter in pure Rust?

**No. `__tls_get_addr` is imported but never called.** Evidence in `tls/disasm.txt`:

| check | PIE build (default) | non-PIE build | nightly `-Z tls-model=initial-exec` |
|---|---|---|---|
| `nm -D` shows `U __tls_get_addr@GLIBC_2.3` | yes | **no import at all** | no |
| `objdump -d` call sites | **0** | 0 | **0** |
| `.plt` stub | **none** | n/a | none |
| dynamic relocation | **none** | n/a | none |
| yimalloc hot path (`alloc_slow`, `TC`, `try_arm`) | `%fs`-relative, 2 instructions | same | same |

yimalloc's thread cache is `__RUST_STD_INTERNAL_VAL` TLS reached with **local-exec-style `mov %fs:...`** —
14 `%fs` accesses total across all yimalloc functions, and only in `big_alloc`, `big_dealloc`,
`alloc_zeroed`, `realloc`, `try_arm`, `page_size` and the exit guard. There is no function call and therefore
no `__tls_get_addr` to eliminate. The `mov %fs:0x0` + `mov %fs:(%rax)` pairs recover the thread pointer
inline.

### Timing A/B (5 interleaved rotated reps each)

| build | median total | min | max | CV |
|---|---|---|---|---|
| `ym-pie` (default) | 1805.85 ms | 1664.48 | 1956.75 | 6.93 % |
| `ym-nopie` | 1738.09 ms | 1653.54 | 1835.24 | 3.80 % |
| `ym-ie` (nightly initial-exec) | 1765.30 ms | 1631.45 | 1990.88 | 7.43 % |
| `sys-pie` | 2357.58 ms | 2334.95 | 2445.47 | 1.97 % |
| `sys-nopie` | 2356.55 ms | 2163.28 | 2457.67 | 4.53 % |

Point deltas: non-PIE **−3.75 %** on yimalloc, **−0.04 %** on `System`; initial-exec **−2.25 %** on yimalloc.
**All three yimalloc builds' ranges overlap** (1631–1957 ms), so these are **TIE**s. The −3.75 % cannot be
attributed to TLS: the binary has zero TLS calls, and `System` — which does use `__tls_get_addr` through glibc
— moved by −0.04 %. The residual is code layout / ASLR, not a TLS lever.

**Conclusion:** the C-ABI TLS/`__tls_get_addr` optimisation cannot pay off on a pure-Rust path, because
that path has no dynamic TLS call to remove. Its value is confined to the C/preload framing, where the
glibc-compatible `errno`/TLS dance is required by the ABI.

**PGO: skipped.** `llvm-profdata` is not installed (`llvm-profdata=NONE`), so PGO was not attempted.

## Optional C-ABI fast path (Phase 5): DEFERRED, not claimed

The gated preload hot-path optimisation (direct `classical::alloc_small`, dropping the redundant
`ensure_atfork` from `malloc`/`calloc`/`realloc`) was **not implemented**. Reasons:

1. The user's question is explicitly the pure-Rust path (“no C ABI, no preload”).
2. The TLS evidence above shows the C boundary is not on that path, so the lever cannot move this mission's
   numbers.
3. It was gated on ≥12 min remaining *after* Phase 4; the `mimalloc`-crate addendum consumed that margin.

**Nothing was reverted because nothing was edited.** No optimisation is claimed. The preload numbers
already in `reports/2026-11-28/rust-vs/` stand as the **C-boundary route**, and are labelled as such —
they are *not* a Rust-league result.

## Where yimalloc loses

| framing | case | ym vs rival | magnitude |
|---|---|---|---|
| app-level | `json_build` vs `mimalloc` crate | 0.705 | **yimalloc 1.42× slower** |
| app-level | `json_build` vs `rusty_alloc` | 0.796 | yimalloc 1.26× slower |
| app-level | `json_build` vs `System` | 0.905 | yimalloc 1.11× slower |
| app-level | `sort_strings` vs `rusty_alloc` | 0.835 | yimalloc 1.20× slower |
| app-level | `sort_strings` vs `mimalloc` crate | 0.874 | yimalloc 1.14× slower |
| app-level | total vs `rusty_alloc` (paired) | 0.9766 | yimalloc 2.3 % slower |
| synthetic | `realloc_ladder` vs `System` | 0.715 | yimalloc 1.40× slower |
| synthetic | `realloc_ladder` vs `rusty_alloc` | 1.325 | *yimalloc wins* |

**`json_build` is yimalloc's consistent weak spot in this set** — it is dominated by many small
`String` allocations feeding a single growing buffer, which is mimalloc's strongest case. `realloc` is the
other weak spot, reproducing the earlier campaign's finding.

## Caveats

- **Noise floor: median CV 9.08 %** over 35 (app, variant) cells, max 36.1 %. App-level effects below
  ~10 % are individually invisible; only the geomean and the paired 5/5 consistency carry signal.
- **Single host**, AMD Ryzen 9 9950X, 8 vCPU, Linux 7.0.0-44, glibc 2.43, 4 KiB pages, THP `madvise`.
- **cpufreq governor, turbo and `/sys/fs/cgroup/cpu.max` were unreadable** — frequency scaling is unpinned.
- **These are synthetic-realistic workloads, not production traces.** No network, no file I/O, no arena
  churn from a real server. A program that allocates 10× more per unit of useful work would see a larger
  allocator effect; one that allocates less would see a smaller one.
- **No aarch64, no 16/64 KiB-page kernel.**
- `#[global_allocator]` also serves the harness's own bookkeeping `Vec`/`String`, identical across variants.
- The `mi` variant's figure includes its FFI call (see Rust-league); it is not the mimalloc core in isolation.
- `threads_reduce`'s allocation share is not meaningful (documented above).
- Earlier 4-variant logs are preserved in `logs-4v/`; `logs/` is the canonical 5-variant set.

## Reproduction

```bash
# repo copy at HEAD, for the remediation A/B
rm -rf /tmp/yimalloc-head && mkdir -p /tmp/yimalloc-head
git -C /root/yimalloc archive HEAD | tar -x -C /tmp/yimalloc-head

cd /tmp/yimalloc-app
for f in ym ymhead ra mi sys; do
  CARGO_TARGET_DIR=/tmp/yimalloc-app/t-$f cargo build --release --offline \
    --no-default-features --features $f
done
CARGO_TARGET_DIR=/tmp/yimalloc-app/t-cnt cargo build --release --offline \
  --no-default-features --features ym,count   # counts only, never timing

YVA_SCALE=7 taskset -c 0   ./t-ym/release/yvapp single
YVA_SCALE=7 taskset -c 0-7 ./t-ym/release/yvapp threads

# TLS A/B
RUSTFLAGS="-C relocation-model=static -C link-arg=-no-pie" CARGO_TARGET_DIR=t-ym-nopie \
  cargo build --release --offline --no-default-features --features ym,nopie
RUSTFLAGS="-Z tls-model=initial-exec" CARGO_TARGET_DIR=t-ym-ie \
  cargo +nightly build --release --offline --no-default-features --features ym

# synthetic Rust-API loop, no preload
cd /tmp/yimalloc-rust-vs
for f in ym ra mi sys; do CARGO_TARGET_DIR=t2-$f cargo build --release --offline \
  --no-default-features --features $f; done
YVB_OPS=200000 taskset -c 0-7 ./t2-ym/release/yvbench
```

## One-paragraph verdict

Allocator choice is the only lever in this study that moves a pure Rust program's wall clock by a
meaningful amount, and it tops out at about **a third of total runtime** in the best case — not the
“many times faster” that allocation-only microbenchmarks suggest, because **allocation is only 3–22 % of
a real program's time**. Against the allocators a Rust user would actually reach for, yimalloc is
**32.7 % faster than glibc `System`** and **30.8 % faster than the `mimalloc` crate** (both 5/5 reps),
essentially **tied with `rusty_alloc`** (2.3 % behind, paired), and it has one clear weak workload
(`json_build`, 1.42× behind mimalloc). The remediation fixes are performance-neutral by construction
(**0 wins / 7 ties / 0 losses, +1.1 %**) — they bought correctness and safety (freelist mask collapse,
aarch64 page size, MetaVec straddling copy), not speed. And the TLS/ABI lever is worth **exactly zero
here**, because a PIE pure-Rust build calls `__tls_get_addr` zero times.
