# Test & Sanitizer Results

Sections §1–§5 preserve the historical `0.1.0` / `0.1.1` baseline and remediation checks recorded on the 8-vCPU Ryzen 9 9950X host (`2026-11-28` / `2026-11-29`). **Section §6** records the full, current **`0.2.0`** release-verification suite executed after all source edits on the 2-vCPU Intel Xeon VM (`2026-11-30`), including **Miri**, **ASan**, **TSan (`-Zbuild-std`)**, 21 Cargo feature/doc/release configurations, 29-symbol `preload` C/C++17 checks, `660k`-op differential fuzzing, and `cargo package`.

## 1. Lint, Cross-Target, Preload & Package Checks

- `cargo clippy --all-targets -- -D warnings`: **FAILED at HEAD `fec54ff`** with 3 errors (`src/classical.rs:2007` `clippy::while_let_loop`, `src/stats.rs:308` `clippy::type_complexity`, `benches/multithread.rs:227` `clippy::redundant_closure`); `--all-features` **alone passed** (0 errors) because without `--all-targets` cargo does not compile `#[cfg(test)]` modules; `--all-features --all-targets` had 4 errors (the three above plus `src/experimental/freelist.rs:459` `unused_unsafe`). Under the 0.1.1 fixes all of these are exit 0 (verified in this tree on 2026-11-29: `--all-targets`, `--all-features --all-targets`, `--no-default-features --all-targets`, and `--manifest-path preload/Cargo.toml` all report `Finished` with exit 0).
- `cargo clippy --no-default-features --all-targets -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --manifest-path preload/Cargo.toml -- -D warnings`: **pass** (0 warnings)
- `cargo check --target x86_64-pc-windows-gnu --all-features`: **pass** (0 errors)
- `cargo build --manifest-path preload/Cargo.toml --release` (`cdylib` + `staticlib`): **pass**
- `cargo package`: **pass** (the authoritative packaged-file count comes from `cargo package --list`; the manifest excludes local `target/` trees, `preload/Cargo.lock`, and `.cargo/config.toml`)

## 2. Unit, Integration & Feature Matrix (`cargo test`)

16 integration test files are tracked in `tests/` at HEAD `fec54ff`, covering: `alignment` (3), `alloc_failure` (3), `basic` (5), `canonical_sizes` (2), `concurrency_model` (3), `deep_stress` (5), `fork_safety` (5), `global_alloc` (4), `hardening_cabi` (17 test functions, feature-gated and observed as 0 / 7 / 9 / 16 / 17 / 16 under default / `c-abi` / `hardening` / `c-abi,hardening` / `c-abi hardening stats` / `--all-features`; `--all-features` is 16 because `small_16b_double_free_is_caught_by_hardening` is `#[cfg(not(any(x-freelist, x-slab, x-arena, x-bitmap)))]`), `large_objects` (6), `page_size` (2), `purge` (2), `realloc_alignment` (4), `regressions` (4), `stats` (3), `stress` (1). 0.1.1 adds `tests/bitmap_concurrency.rs` (1 concurrent abandon/pop race test), so `ls tests/*.rs | wc -l` is **17** as of this writing; if `tests/idle_rss.rs` also lands it becomes **18**. That gives 19 `test result:` suites now (17 integration binaries + lib + doctest), 20 with `idle_rss`.

`fork_safety` and `large_objects` were added during the production-readiness pass. The former covers registration idempotency and 8 fork cycles under 4 churning threads. The latter is the first coverage of the `> 1 MiB` standalone `mmap`/`mremap` path, the `LargeBins` bucket range, multi-segment page pressure, and large `alloc_zeroed`.

`deep_stress` and `alloc_failure` were added in the deep-experiment pass:

- **`deep_stress`** (5): 8192 live 16 KiB blocks (= 64 segments) freed in Fisher-Yates order with per-block tags (directly exercises the new sorted segment table, `insert_at`/`remove` and binary-search lookup); cross-thread `realloc` + free of blocks spanning small/pooled/standalone routes; full-content canaries for all 80 routed classes with 8 live neighbours each; a 4-thread mixed-churn soak asserting RSS growth < 64 MiB over >100k ops; and `alloc_zeroed` reuse checks from the TLS large cache and global bins.
- **`alloc_failure`** (3): forks a child, lowers `RLIMIT_AS` to current usage + 32 MiB, then asserts that 1 TiB `alloc`/`alloc_zeroed` return null, that a failing `realloc` leaves the original block byte-for-byte intact (ISO C), that the allocator still serves normal requests afterwards, and (under `--features c-abi`) the same for `yi_c_malloc`/`yi_c_realloc`. The child exiting by signal is reported as a hard failure, so an abort-on-OOM regression cannot be mistaken for a skip.

### Architectural invariant tests (`src/classical.rs`, `src/os.rs`)

Black-box tests can only observe that a program does not crash. These tests walk
the allocator's *own metadata* and assert the accounting identities the design
depends on, so corruption that stays inside mapped memory still fails:

- **`classical::invariants`** (4 tests): every chain on `CENTRAL[c].chains` must
  hold exactly `batch(c)` blocks and `num_chains` must match the walked count;
  the `avail_head` doubly-linked list must have consistent back-links; each page
  must satisfy `in_use + bump_blocks + free_blocks == capacity`; `bump` must be
  stride-aligned and within `end`; the retained `empty_page` must be empty and
  off the avail list. Checked on a clean allocator, across full alloc/free cycles
  for all 80 classes, through cache-overflow/reclaim, and after cross-thread
  transfer.
- **`os::check_pools`** (4 tests): both segment tables must stay strictly sorted
  by base (the invariant the new binary search relies on), 2 MiB-aligned,
  `dirty ⊆ free`, `free_count` must equal the popcount of `free_bits`,
  `warm_dirty` must equal the sum over dirty bitmaps, and `avail_hint` must be in
  range. Exercised on a clean pool, across 96 pages acquired/released in shuffled
  order (forcing mid-table `insert_at`/`remove`), through large-granule
  alloc/free, and when blocks round-trip through `LargeBins`.

These auditors caught two real mistakes while being written: mixing up word 0
(`next_of`, intra-chain) with word 1 (`chain_link`, chain-stack) links, and an
off-by-one that rejected the first block of a page at exactly `base + data_off`.
Both were bugs in the checker, not in the allocator, and are recorded here
because they show the checks are tight enough to catch link-accounting errors.

The auditors walk raw allocator memory (`next_of`, `chain_link`, `meta_ptr`), so
they were themselves run under Miri:

- `MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks" cargo +nightly miri test --lib invariants`:
  **5 passed, 0 failed** (94.43s) — no undefined behavior in the auditing code
  or in the state it reads.


| Command / Feature Set | Suites | Total Passed | Result |
|---|---:|---:|---|
| `cargo test` (default) | 14 | **72** | pass |
| `cargo test --features stats` | 14 | **72** | pass |
| `cargo test --features hardening` | 14 | **79** | pass |
| `cargo test --features c-abi` | 14 | **79** | pass |
| `cargo test --features system-backing` | 14 | **66** | pass |
| `cargo test --features x-freelist` / `x-slab` / `x-arena` | 14 | **72** each | pass |
| `cargo test --features x-bitmap` | 14 | **82** | pass |
| `cargo test --release --features "c-abi hardening stats"` | 14 | **87** | pass |
| `cargo test --all-features` | 14 | **102** | pass |
| `cargo test --doc` | 1 | **0** | pass |
| `cargo run --release --example global_smoke` | — | 1 example | pass (RSS 28.1 MB, peak 47.5 MB) |

*(Each "suite" row is one `test result:` line. The historical rows above were recorded on the baseline tree, which had 12 integration binaries + lib + doctest = 14 suites. The remediation tree has 16 integration binaries (18 suites; 19 once `tests/bitmap_concurrency.rs` is included) and the post-remediation totals are in "Post-remediation gates" below. Under `--features system-backing` and `--all-features` the 2 direct-syscall `os::tests` are `#[cfg]`-skipped. Difference between rows comes from feature-gated tests: `hardening_cabi` and `x-bitmap`'s 10 lib tests.)*

| `cargo package --allow-dirty` | — | — | see §1 (authoritative count: `cargo package --list`) | pass |

*(Under `--features system-backing` and `--all-features`, the 2 direct-syscall `os::tests` are `#[cfg]`-skipped because `system-backing` routes VM calls through `std::alloc::System`.)*

### C static-link / `LD_PRELOAD` smoke test

`preload/smoke.c` exercises the C-ABI surface (malloc/free churn, realloc across class and pool boundaries, calloc zeroing, `posix_memalign`/`valloc`/`pvalloc`/`memalign`, `malloc_usable_size`, 2–16 MiB standalone mappings, `EINVAL` for invalid `aligned_alloc` alignment):

```
cc -O2 preload/smoke.c preload/target/release/libyimalloc_preload.a -lpthread -o /tmp/ysmoke && /tmp/ysmoke
cc -O2 preload/smoke.c -o /tmp/ysmoke-dyn && LD_PRELOAD=$PWD/preload/target/release/libyimalloc_preload.so /tmp/ysmoke-dyn
```

Both print `c smoke OK` (exit 0).

### Real programs under `LD_PRELOAD` (deep-experiment pass)

Interposing a real allocator can break programs that assume glibc behavior (alignment of `realloc`, `malloc_usable_size`, `fork()` with live threads). These were run with `LD_PRELOAD=preload/target/release/libyimalloc_preload.so` and all exited 0:

| Program | Workload | Result |
|---|---|---|
| `git` | `log --oneline -50`, `status`, `diff --stat` | exit 0 |
| `python3` | build/dump/reload a 3000-key JSON structure (60k floats) | `python ok 3000 60000` |
| `cc` | compile `preload/smoke.c` to an object file | exit 0 |
| `tar` | archive `/usr/include` (72 MB output) | exit 0 |
| `bash` | 200-iteration subshell loop (fork + exec) | `bash_ok` |

The `find … | head` pipeline exits 141 with **and** without preload: that is `SIGPIPE` from `head` closing the pipe, not an allocator fault.

### Scaling measurements: treat with caution on this host

`cargo bench --bench multithread` was run three times at `YIMALLOC_BENCH_OPS=200000`. Per-run `scratch` throughput for `classical`:

```
run 1: T1 164.8   T2 258.5   T4 514.4   T8 638.6  Mops/s
run 2: T1 108.1   T2 356.7   T4 463.5   T8 358.6  Mops/s
run 3: T1  85.1   T2 373.0   T4 149.1   T8 511.1  Mops/s
```

The spread (T1 85–165, T4 149–514) is far larger than any expected allocator effect: this VM has 8 vCPUs with no `taskset` pinning, and thread migration/CPU-frequency behaviour dominates. A single run showing "8 threads slower than 4" is **measurement noise, not negative scaling**; the README's pinned `taskset -c 0-7` numbers come from the dedicated Ryzen host described in `docs/environment.md`. No scaling claim is made from these runs, and none of the numbers above were used to edit `BENCHMARKS.md`.

### Re-run in this pass vs. not re-run

- **Re-run and passing:** every row of the table above, `cargo fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo doc`, `cargo bench --no-run`, `cargo build --manifest-path preload/Cargo.toml --release`, both C smoke variants, and the (pre-change) Miri / ASan / TSan runs in §3.
- **Not re-run in this pass:** the C benchmark comparisons in `BENCHMARKS.md`. Those numbers predate the current tree and are kept for reference only; they are **not** claimed as covering it.

## 3. Dynamic Verification & Concurrency Model Checking (Nightly Miri, ASan, TSan)

These are **pre-change** runs: they were recorded before the 0.1.1 `src/` edits and are not claimed to cover the current tree.

### Miri (`MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"`, 48 passed / 0 failed)
- `cargo +nightly miri test --lib --no-default-features`: **22 passed, 0 failed** (168.84s) *(the two direct Linux inline-`asm!` `os::tests` are excluded under `cfg(not(miri))`)*
- `cargo +nightly miri test --test concurrency_model --no-default-features`: **3 passed, 0 failed** (124.73s)
- `cargo +nightly miri test --test global_alloc`: **4 passed, 0 failed** (12.32s)
- `cargo +nightly miri test --test hardening_cabi --features "c-abi hardening stats"`: **15 passed, 0 failed** (14.51s)
- `cargo +nightly miri test --test regressions --features stats`: **4 passed, 0 failed** (332.11s)

Miri emits `integer-to-pointer cast` warnings from `classical::large_cache_evict_and_push` and friends. These are expected: the allocator stores pointers in `usize` fields and never does provenance arithmetic with them across compilations, so this is the documented storage form, not a UB report.

### AddressSanitizer (`RUSTFLAGS="-Z sanitizer=address"`, `--target x86_64-unknown-linux-gnu`, 30 passed / 0 failed)
- `--test regressions --features stats`: **4 passed** (0.32s)
- `--test hardening_cabi --features "c-abi hardening stats"`: **15 passed** (0.01s)
- `--test large_objects`: **6 passed** (0.11s) *(new in this pass)*
- `--test basic`: **5 passed** (0.21s)

### ThreadSanitizer (`RUSTFLAGS="-Z sanitizer=thread"`, `-Z build-std --target x86_64-unknown-linux-gnu`, 8 passed / 0 failed)
- `--test concurrency_model --no-default-features`: **3 passed** (0.19s)
- `--test regressions --features stats`: **4 passed** (2.38s)
- `--test stress --no-default-features`: **1 passed** (26.38s)

### Not re-run in this pass

The sanitizer **benchmark** invocations (`mixed`, `procon` under ASan/TSan) and every C-ABI benchmark comparison in `BENCHMARKS.md`. Those figures predate the current tree; they are kept for reference and are not claimed as covering it.

## 4. C ABI, `errno` & `fork()` Safety Verification (`preload/`)

- Both `LD_PRELOAD=preload/target/release/libyimalloc_preload.so` and static linking against `preload/target/release/libyimalloc_preload.a` passed:
  - `aligned_alloc(24, 64)` -> `NULL`, `errno == EINVAL`
  - `posix_memalign(&p, 24, 64)` -> returns `EINVAL` without mutating `errno`
  - `malloc(1usize << 62)` -> `NULL`, `errno == ENOMEM`
  - `realloc(malloc(4096), 64)` -> shrinks usable size cleanly `< 4096`
  - 16 concurrent `fork()` cycles under 4 active churn threads (child executes `malloc`, `calloc`, `realloc`, `free`, and exits 0 cleanly without `ForkMutex` deadlock)
- 8-thread C benchmark suite (`c_threadtest`, `c_xmalloc`, `c_larson`, `c_mixed_cabi`) verified across both `.a` static linking and `.so` `LD_PRELOAD` against `mimalloc v3.7.1`, `mimalloc v3.2.8`, `jemalloc`, and `glibc`.

---

## Post-remediation gates (2026-11-28)

All of the following were executed on the working tree that became commit
`fec54ff` (changes on top of `c961951`). Raw logs: `reports/2026-11-28/tests/`.

| Gate | Result | Log |
|---|---|---|
| `cargo test --offline` (default) | 87 pass / 0 fail | `matrix-11configs.log` |
| `--features c-abi` | 98 / 0 | `matrix-11configs.log` |
| `--features hardening` | 98 / 0 | `matrix-11configs.log` |
| `--features stats` | 87 / 0 | `matrix-11configs.log` |
| `--features system-backing` | 80 / 0 | `matrix-11configs.log` |
| `--features x-slab` | 92 / 0 | `matrix-11configs.log` |
| `--features x-freelist` | 91 / 0 | `matrix-11configs.log` |
| `--features x-arena` | 92 / 0 | `matrix-11configs.log` |
| `--features x-bitmap` | 102 / 0 | `matrix-11configs.log` |
| `--features c-abi,hardening` | 109 / 0 | `matrix-11configs.log` |
| `--features c-abi,stats` | 99 / 0 | `matrix-11configs.log` |
| `cargo check --offline` | PASS, 0 errors / 0 warnings | `check-default.log` |
| `cargo check --offline --benches` | PASS (9 targets) | ticket output |
| `cargo build --release --manifest-path preload/Cargo.toml` | PASS (`cdylib`+`staticlib`) | ticket output |
| `rustfmt --check` on changed sources | clean | ticket output |
| `cargo package --list --allow-dirty` | **59 files** | ticket output |
| `tests/stress.rs` × 8 consecutive | 8/8 pass | `stress-8runs.log` |

Measured benchmark results and their caveats live in `BENCHMARKS.md` (section
"Measured 2026-11-28 (post-remediation)"), with logs under `reports/2026-11-28/bench/`.

**aarch64 / qemu was NOT executed.** No cross-compilation and no emulation was run in this
cycle, so 16 KiB/64 KiB-page kernel behaviour is reasoned from code and tested only on a
4 KiB-page x86_64 host. The Miri/ASan/TSan results recorded earlier in this file remain
**pre-change** and are not claimed to cover the current tree.


## 5. 0.1.1 release-candidate gates (2026-11-29)

All commands below were run serially on the working tree that becomes the 0.1.1
commit, on the same host as §1 (Linux 7.0.0-44, x86_64, 4 KiB pages). Raw log:
`reports/2026-11-29/gates/matrix.log`.

| Gate | Result |
|---|---|
| `cargo fmt --all --check` | pass (exit 0) |
| `cargo clippy --offline --all-targets -- -D warnings` | pass (exit 0, 0 warnings) |
| `cargo clippy --offline --all-features -- -D warnings` | pass (exit 0) |
| `cargo clippy --offline --all-features --all-targets -- -D warnings` | pass (exit 0) |
| `cargo clippy --offline --manifest-path preload/Cargo.toml --all-targets -- -D warnings` | pass (exit 0) |
| `cargo check --offline` / `--benches` | pass (exit 0) |
| `cargo test --offline` (default) | 19 suites, **90 passed, 0 failed** |
| `--no-default-features --features c-abi` | 19 suites, **101 / 0** |
| `… hardening` | 19 suites, **99 / 0** |
| `… stats` | 19 suites, **90 / 0** |
| `… system-backing` | 19 suites, **82 / 0** |
| `… x-slab` / `x-freelist` / `x-arena` | 19 suites, **95 / 94 / 95**, 0 failed |
| `… x-bitmap` | 19 suites, **109 / 0** |
| `… x-transfer` | 19 suites, **90 / 0** |
| `… c-abi,hardening` | 19 suites, **110 / 0** |
| `… c-abi,stats` | 19 suites, **102 / 0** |
| `… "c-abi hardening stats"` | 19 suites, **111 / 0** |
| `cargo test --offline --all-features` | 19 suites, **136 / 0** |
| `cargo build --offline --manifest-path preload/Cargo.toml --release` | pass |
| `cargo package --list --allow-dirty` | pass, **60 files** |

19 suites = 17 integration binaries (`tests/*.rs`, including the new
`bitmap_concurrency`) + the lib target + the doc-test target. Feature counts
differ by feature-gated tests: `hardening_cabi` contributes 0 / 7 / 9 / 16 /
17 / 16 under default / `c-abi` / `hardening` / `c-abi,hardening` /
`c-abi hardening stats` / `--all-features`, and `x-bitmap` adds its lib tests
plus `bitmap_concurrency`.

Two tests are gated `#[cfg(not(feature = "hardening"))]`:
`os::purge_bin_tests::purge_large_bins_drains_and_accounts` and
`classical::tests::purge_releases_global_large_bins`. Under `hardening`,
`os::uses_large_pool` returns `false` (`src/os.rs:1566`), so `> 16 KiB` blocks
take the `standalone_mmap`/`munmap` path and never populate
`LARGE_BINS_GLOBAL`; `purge_large_bins()` legitimately returns 0 there, so the
pool-cache assertion is invalid in that configuration — the same reason the
`classical` test already skipped on the `system-backing` path.

Compiled-test presence (`--lib -- --list`), verified per configuration:

| features | `purge_large_bins_drains_and_accounts` | `purge_releases_global_large_bins` |
|---|---|---|
| default, `c-abi`, `stats`, `x-slab`, `x-freelist`, `x-arena`, `x-bitmap`, `x-transfer`, `c-abi,stats` | present | present |
| `system-backing` | absent (whole direct-VM `mod imp` is `#[cfg]`-excluded) | present; returns early at runtime |
| `hardening`, `c-abi,hardening`, `--all-features` | absent (gated) | absent (gated) |

So both tests stay live in every configuration where large-object pooling exists.

---

## 6. `0.2.0` release verification gates (`2026-11-30`, 2-vCPU Xeon VM)

All gates below were executed on the **`0.2.0`** release tree on **Host B** (`Intel(R) Xeon(R) CPU @ 2.30GHz`, 2 vCPUs, `Linux 6.18.57 #1-NixOS`, Ubuntu 24.04 `glibc 2.39-0ubuntu8.12`, `rustc 1.100.0`, `nightly 1.102.0-nightly`, `miri 0.1.0`), covering all source/pre-release edits (`[dependencies]` and `[dev-dependencies]` remain empty).

### 6.1 Formatting, Clippy, Preload, Fuzzer & Packaging

| Gate | Command / Scope | Result |
|---|---|---|
| Rustfmt (workspace) | `cargo fmt --all --check` | **pass** (exit 0) |
| Rustfmt (`preload`) | `cargo fmt --manifest-path preload/Cargo.toml --all --check` | **pass** (exit 0) |
| Clippy (5 invocations) | `--all-targets`, `--all-features`, `--all-targets --all-features`, `--no-default-features --all-targets`, `preload --all-targets` (`--offline -- -D warnings`) | **pass** (`5/5` exit 0, 0 warnings) |
| `preload` (`cdylib` + `staticlib`) | `cargo build --manifest-path preload/Cargo.toml --release` + `nm -D` | **pass** (**`29`** `T` symbols including C23 sized frees & C++17 aligned new/delete) |
| C / C++17 & Real Tools (`preload`) | Static + `LD_PRELOAD` `smoke.c` & C++17 aligned test; `python3`, `git`, `cc` | **pass** (`c smoke OK` × 2, `cpp17 preload OK` × 2, `python3 OK: 280010`, `git version 2.56.1`, `cc 13.3.0`) |
| Differential Fuzzer (`fuzz_diff`) | `default`, `c-abi`, `hardening,c-abi` (`100k` ST + `120k` MT each = **`660,000` ops**) | **pass** (`3/3` clean, `0` divergences) |
| Crate Packaging | `cargo package --offline --allow-dirty` | **pass** (**62 files**, packed & compiled cleanly) |

### 6.2 Complete Cargo Feature, Doc & Release Test Matrix (`21` configurations)

All `21` configurations executed serially with `CARGO_BUILD_JOBS=1` (`21` suites = `19` integration binaries under `tests/` + `--lib` + doc-tests): **0 failed; 0 ignored**.

| Configuration | Suites | Passed | Failed / Ignored |
|---|---:|---:|---:|
| `cargo test --offline` (`default`) | 21 | **100** | 0 / 0 |
| `--no-default-features` | 21 | **100** | 0 / 0 |
| `--no-default-features --features c-abi` | 21 | **113** | 0 / 0 |
| `--no-default-features --features hardening` | 21 | **112** | 0 / 0 |
| `--no-default-features --features stats` | 21 | **100** | 0 / 0 |
| `--no-default-features --features system-backing` | 21 | **89** | 0 / 0 |
| `--no-default-features --features x-slab` | 21 | **105** | 0 / 0 |
| `--no-default-features --features x-freelist` | 21 | **104** | 0 / 0 |
| `--no-default-features --features x-arena` | 21 | **105** | 0 / 0 |
| `--no-default-features --features x-bitmap` | 21 | **120** | 0 / 0 |
| `--no-default-features --features x-transfer` | 21 | **100** | 0 / 0 |
| `--no-default-features --features c-abi,hardening` | 21 | **125** | 0 / 0 |
| `--no-default-features --features c-abi,stats` | 21 | **114** | 0 / 0 |
| `--no-default-features --features c-abi,hardening,stats` | 21 | **126** | 0 / 0 |
| `--no-default-features --features hardening,system-backing` | 21 | **101** | 0 / 0 |
| `--features hardening` (`default + hardening`) | 21 | **112** | 0 / 0 |
| `--all-features` | 21 | **148** | 0 / 0 |
| `--doc` (`default`) | 1 | **0** | 0 / 0 |
| `--doc --all-features` | 1 | **0** | 0 / 0 |
| `--release` (`default`) | 21 | **99** | 0 / 0 |
| `--release --no-default-features --features c-abi,hardening,stats` | 21 | **126** | 0 / 0 |

### 6.3 Post-Final-Edit Sanitizers (ASan & TSan)

Executed **after** all `0.2.0` Rust source edits on `nightly 1.102.0-nightly`:

- **AddressSanitizer (`RUSTFLAGS="-Zsanitizer=address" ASAN_OPTIONS="detect_leaks=0"`, `--target x86_64-unknown-linux-gnu`):** **15 targets / 159 test executions passed; 0 failed; 0 ignored**:
  `--lib` (`47`), `basic` (`5`), `global_alloc` (`4`), `large_objects` (`6`), `regressions` (`4`), `stress` (`1`, `16.59s`), `canonical_sizes` (`2`), `concurrency_model` (`3`), `deep_stress` (`5`), `page_size` (`2`), `--features c-abi,hardening --lib` (`51`), `--features c-abi,hardening fork_safety` (`7`), `--features c-abi,hardening hardening_cabi` (`17`), `--features c-abi,hardening realloc_alignment` (`4`), `--features x-bitmap bitmap_concurrency` (`1`).
- **ThreadSanitizer (`RUSTFLAGS="-Zsanitizer=thread" -Zbuild-std=std,panic_unwind`, `--target x86_64-unknown-linux-gnu`):** **9 binaries / 90 test executions passed; 0 failed; 0 ignored**:
  `--lib` (`47`), `deep_stress` (`5`, `9.77s`), `fork_safety` (`7`), `global_alloc` (`4`), `regressions` (`4`, `4.56s`), `stress` (`1`, `119.26s`), `--features c-abi,hardening hardening_cabi` (`17`), `--features c-abi,hardening regressions` (`4`, `5.03s`), `--features x-bitmap bitmap_concurrency` (`1`, `8.14s`).

### 6.4 Miri Verification (`nightly 1.102.0-nightly` / `miri 0.1.0`, `MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"`)

| Target / Scope | Result | Notes |
|---|---|---|
| `--lib --no-default-features` | **36 passed; 0 failed** (`546.29s`) | Full unit + invariant suite (`churn_with_overlap_detection` included; `stride_recip` uses `step = 131` under `cfg!(miri)`) |
| `--lib --features hardening` (part 2a: `invariants_hold_through_alloc_free_cycles`) | **1 passed; 0 failed** (`187.63s`) | Full hardening alloc/free/reclaim invariant loop |
| `--lib --features hardening` (part 2b: remaining lib tests) | **36 passed; 0 failed** (`275.16s`) | Skipped `invariants_hold_through_alloc_free_cycles` (passed in 2a) and `churn_with_overlap_detection` (hit 600s Miri timeout under `0xDF` payload poison sweeps; passes Miri without hardening and passes natively/ASan/TSan under hardening) |
| `--test concurrency_model` | **2 passed; 0 failed** (`5.81s`) | Skipped `exhaustive_vyukov_mpmc_interleavings_preserve_uniqueness_and_bounds` (>320s under Miri; passes natively/ASan/TSan in `0.29s`) |
| `--test global_alloc` | **4 passed; 0 failed** (`22.69s`) | Full TLS teardown + `GlobalAlloc` realloc suite |
| `--features hardening,c-abi --test hardening_cabi` | **16 passed; 0 failed** (`37.79s`) | Full `hardening` + `c-abi` behavior suite |
| `--test regressions` | **3 passed; 0 failed** (`10.40s`) | Skipped `boundary_and_chaos_alloc_realloc_dealloc_preserves_contents_and_stats` (>500s under Miri; passes natively/ASan/TSan) |
| `--test alignment` | **3 passed; 0 failed** (`13.70s`) | Complete alignment grid |
| `--test basic` | **4 passed; 0 failed** (`313.44s`) | Skipped `size_align_grid_writable_and_aligned` (>300s under Miri; passes natively/ASan/TSan) |
| `--test stats` | **3 passed; 0 failed** (`1.55s`) | Complete stats counter + `/proc` parser suite |
| `--features c-abi,hardening --test realloc_alignment` | **4 passed; 0 failed** (`1.37s`) | Complete C-ABI realloc alignment semantics |
| `--test tcache_budget` | **1 passed; 0 failed** (`10.87s`) | `all_classes_batch_bypass_cannot_exceed_budget`; `per_thread_cached_bytes_respects_budget` >350s under Miri (passes natively/ASan/TSan) |
| `--test page_size` | `0 passed; 0 failed` | `#[cfg(not(miri))]` excluded under Miri; passes natively/ASan |
