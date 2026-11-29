# yimalloc — Rust-vs-Rust, Rust-vs-C, and ABI-overhead report (2026-11-28)

Generated from `summary.tsv`, which is parsed from `logs/*.log` (30 logs = 6 variants x 5 interleaved reps).
**No number in this file was typed by hand.**

## Definitions (verbatim as specified)

* **rust-rust** = Rust-native allocator vs Rust-native allocator on an identical Rust workload.
  Primary: yimalloc (as `#[global_allocator]`) vs `rusty_alloc` 2.6.0 (as `#[global_allocator]`).
  Secondary/fallback if rusty_alloc cannot be built: yimalloc vs Rust `System` (= glibc) — clearly
  labelled FALLBACK, not true rust-rust.
* **rust-c** = Rust workload where yimalloc serves the C allocation path: yimalloc built as an
  LD_PRELOAD cdylib over a binary whose allocation route goes through libc `malloc`/`free`,
  vs glibc / mimalloc / jemalloc.
* **ABI overhead** = same allocator, yimalloc Rust API vs yimalloc reached through the C
  ABI/preload boundary. Isolates calling-convention + `__tls_get_addr` + wrapper cost.

**No FALLBACK was used:** `rusty_alloc 2.6.0` was fetched from crates.io and compiled (see Method).

## Method

* Harness: `/tmp/yimalloc-rust-vs` — a separate crate. **The repo stays zero-dependency;**
  `rusty_alloc` is never added to `/root/yimalloc`.
* One binary source with a compile-time allocator switch: features `ym` / `ra` / `sys`, each
  selecting its own `#[global_allocator]`. The workload source is identical in all builds.
* Workload: 16/32/64/256/1024 B churn (fixed and mixed), realloc grow/shrink ladder
  16K→32K→64K→32K, 8-thread churn with cross-thread free through a preallocated SPSC ring
  (no global mutex), large objects 64K/1M/8M, and a 4096-block live set with random eviction.
* Hand-rolled xorshift64 RNG with fixed seeds, so all builds run identical operation sequences.
* `YVB_OPS=200000` for every variant; 1 warmup + 3 internal rounds, median reported.
* `taskset -c 0-7`, `timeout 120`, one process per run, **5 interleaved process reps** with the
  variant order rotated deterministically per rep (5 distinct rotations).
* **30 logs, all `### exit=0`, 0 timeouts.**

## Proof that global-allocator selection worked

Each binary prints its compiled-in allocator on its first line (`logs/*.r1.log`):

```
allocator=yimalloc route=rust ops_env=200000
allocator=rusty_alloc-2.6.0 route=rust ops_env=200000
allocator=system route=rust ops_env=200000
```
`ra-rust` links `rusty_alloc = "2.6.0"` from crates.io: the index answered HTTP 200, the crate was
fetched into `~/.cargo/registry/src/index.crates.io-*/rusty_alloc-2.6.0`, and it compiles under
rustc 1.100.0 (its manifest declares rust-version 1.88, edition 2024).

Interposition for the `-c` variants was proven earlier in `reports/2026-11-28/bench-v2/proof/`
(`LD_DEBUG=bindings` showing `malloc` bound to `libyimalloc_preload.so` / `libmimalloc.so.3` /
`libjemalloc.so.2`, plus `nm -D` export tables and `ldd`). The same `.so` paths are used here.

## Checksum evidence — and what it does and does not prove

Every bench produced exactly one distinct checksum across all six variants:

```
churn_fixed      checksum=2630925   distinct=1
churn_mixed      checksum=18023040   distinct=1
realloc_ladder   checksum=3400000   distinct=1
large_objects    checksum=10130664   distinct=1
live_set         checksum=416384   distinct=1
mt_churn_8t      checksum=1800000   distinct=1
```
**Stated plainly:** a matching checksum proves the same *arithmetic* ran; it does **not** prove the
allocator was called. Here it did **not** catch that LLVM elided the `large_objects` loop in the
`sys` build (see Exclusions), which is exactly why that row is excluded on physical grounds
(sub-nanosecond 8 MiB allocations are impossible) rather than on checksum grounds.

## Table 1 — rust-rust: yimalloc vs rival pure-Rust / Rust-native allocators


### vs `ra-rust` — geomean **1.142x**, win/tie/loss **0/4/0** (n=4)

| bench | yimalloc ns/op | rival ns/op | ratio | verdict | CV yim/rival |
|---|---|---|---|---|---|
| churn_fixed | 5.141 | 6.129 | **1.192x** | TIE | 46% / 10% |
| churn_mixed | 14.599 | 14.660 | **1.004x** | TIE | 8% / 9% |
| realloc_ladder | 519.745 | 621.820 | **1.196x** | TIE | 9% / 3% |
| live_set | 14.523 | 17.244 | **1.187x** | TIE | 5% / 9% |

### vs `sys-glibc` — geomean **1.216x**, win/tie/loss **1/2/1** (n=4)

| bench | yimalloc ns/op | rival ns/op | ratio | verdict | CV yim/rival |
|---|---|---|---|---|---|
| churn_fixed | 5.141 | 8.454 | **1.644x** | TIE | 46% / 24% |
| churn_mixed | 14.599 | 17.140 | **1.174x** | TIE | 8% / 12% |
| realloc_ladder | 519.745 | 379.901 | **0.731x** | LOSE | 9% / 5% |
| live_set | 14.523 | 22.472 | **1.547x** | WIN | 5% / 9% |

## Table 2 — rust-c: yimalloc serving the C allocation path (LD_PRELOAD) vs C allocators


### vs `sys-glibc` — geomean **0.877x**, win/tie/loss **0/3/1** (n=4)

| bench | yimalloc ns/op | rival ns/op | ratio | verdict | CV yim/rival |
|---|---|---|---|---|---|
| churn_fixed | 11.044 | 8.454 | **0.765x** | TIE | 34% / 24% |
| churn_mixed | 18.166 | 17.140 | **0.944x** | TIE | 14% / 12% |
| realloc_ladder | 575.977 | 379.901 | **0.660x** | LOSE | 4% / 5% |
| live_set | 18.072 | 22.472 | **1.243x** | TIE | 25% / 9% |

### vs `mimalloc-c` — geomean **1.040x**, win/tie/loss **1/3/0** (n=4)

| bench | yimalloc ns/op | rival ns/op | ratio | verdict | CV yim/rival |
|---|---|---|---|---|---|
| churn_fixed | 11.044 | 8.252 | **0.747x** | TIE | 34% / 41% |
| churn_mixed | 18.166 | 16.287 | **0.897x** | TIE | 14% / 13% |
| realloc_ladder | 575.977 | 796.856 | **1.383x** | WIN | 4% / 10% |
| live_set | 18.072 | 22.805 | **1.262x** | TIE | 25% / 11% |

### vs `jemalloc-c` — geomean **1.051x**, win/tie/loss **1/2/1** (n=4)

| bench | yimalloc ns/op | rival ns/op | ratio | verdict | CV yim/rival |
|---|---|---|---|---|---|
| churn_fixed | 11.044 | 8.436 | **0.764x** | TIE | 34% / 37% |
| churn_mixed | 18.166 | 15.332 | **0.844x** | LOSE | 14% / 2% |
| realloc_ladder | 575.977 | 1045.721 | **1.816x** | WIN | 4% / 5% |
| live_set | 18.072 | 18.866 | **1.044x** | TIE | 25% / 2% |

## Table 3 — ABI overhead: yimalloc Rust API vs yimalloc through the C boundary

A ratio **>1 means the Rust API is faster**, i.e. the C boundary costs that factor.


### Rust API vs `ym-cabi` — geomean **1.386x** (C-boundary cost), win/tie/loss **2/2/0**

| bench | yimalloc ns/op | rival ns/op | ratio | verdict | CV yim/rival |
|---|---|---|---|---|---|
| churn_fixed | 5.141 | 11.044 | **2.148x** | TIE | 46% / 34% |
| churn_mixed | 14.599 | 18.166 | **1.244x** | WIN | 8% / 14% |
| realloc_ladder | 519.745 | 575.977 | **1.108x** | TIE | 9% / 4% |
| live_set | 14.523 | 18.072 | **1.244x** | WIN | 5% / 25% |

## Where yimalloc loses

| framing | bench | yimalloc | rival | ratio | magnitude |
|---|---|---|---|---|---|
| rust-c | realloc_ladder | 575.977 | sys-glibc 379.901 | 0.660x | yimalloc **1.52x slower** |
| rust-rust | realloc_ladder | 519.745 | sys-glibc 379.901 | 0.731x | yimalloc **1.37x slower** |
| rust-c | churn_mixed | 18.166 | jemalloc-c 15.332 | 0.844x | yimalloc **1.18x slower** |

## Excluded metrics (with reasons)

* **`large_objects` — INVALID / EXCLUDED.** LLVM elided the alloc/write/free loop in the `sys` build: medians 0.176-0.192 ns/op are identical across glibc / yim-cabi / mimalloc / jemalloc, implying 468 ns for 2600 allocations. Only yimalloc (525 ns/op) and rusty_alloc (43 ns/op) actually allocated, so the row is not comparable.
* **`mt_churn_8t` — INVALID / EXCLUDED.** Harness SPSC-ring livelock: per-rep values are bimodal (yimalloc 63 / 8805 / 40 / 3448 / 38 ns; rusty_alloc 52161 / 50476 / 50033 / 20 / 23 ns), CV > 6000%. It measures ring back-pressure, not the allocator.

Large-object behaviour is therefore **not** claimed from this harness. It is already measured
rigorously and `strace`-verified in `reports/2026-11-28/bench-v2/` (8 MiB: yimalloc 665x slower
than glibc; `LARGE_POOL_MAX` is 1 MiB so every larger block pays an `mmap`+`munmap` pair).
That finding stands; only this harness's `large_objects` bench is unusable.

## Caveats

* Noise floor: **median CV 9.58%** across 36 (bench, variant) cells on this shared
  8-vCPU VM; `churn_fixed` reaches 46% CV. Verdicts use min–max range overlap, so
  medians that look different are frequently reported as TIE. Only the 5/6 LOSE rows are
  unambiguous.
* cpufreq governor, turbo and the cgroup CPU quota were **unreadable** in this VM: frequency
  scaling is unpinned and unverified.
* Single host, x86_64, 4 KiB pages. No aarch64, no 16/64 KiB-page kernel.
* `#[global_allocator]` routes also satisfy the harness's own `Vec`/`String` bookkeeping, so each
  variant's figure includes allocating its own scaffolding (identical work across variants).
* The ABI number conflates PLT indirection, `__tls_get_addr`, and the preload shim's
  size→bucket map lookup. It is the *real* cost of reaching yimalloc through the C boundary,
  not a pure calling-convention delta.
* yimalloc's `cabi::yi_c_*` functions are Rust-ABI `pub unsafe fn`, **not** `extern "C"`, so a
  direct same-process `extern` call to them does not link (verified: linker error). The C route
  is therefore measured through real interposed libc `malloc`, which is also what a C program
  actually experiences.

## Reproduction

```bash
cd /tmp/yimalloc-rust-vs
cargo build --release --no-default-features --features ym    # yimalloc Rust API
cargo build --release --no-default-features --features ra    # rusty_alloc 2.6.0
cargo build --release --no-default-features --features sys   # System host (glibc)
YVB_OPS=200000 taskset -c 0-7 ./target/release/yvbench
LD_PRELOAD=/root/yimalloc/preload/target/release/libyimalloc_preload.so \
  YVB_OPS=200000 taskset -c 0-7 ./target/release/yvbench    # rust-c route
```
