# Test & Sanitizer Results

All lints, cross-target checks, Rust test profiles, package validation, and `global_smoke` below ran cleanly as recorded. Miri, ASan, TSan, and the C `fork()`/`errno` checks are **pre-change** runs: they were recorded before the current uncommitted `src/`/`preload/` edits and are not claimed to cover the current tree.

## 1. Lint, Cross-Target, Preload & Package Checks

- `cargo clippy --all-targets --all-features -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --no-default-features --all-targets -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --manifest-path preload/Cargo.toml -- -D warnings`: **pass** (0 warnings)
- `cargo check --target x86_64-pc-windows-gnu --all-features`: **pass** (0 errors)
- `cargo build --manifest-path preload/Cargo.toml --release` (`cdylib` + `staticlib`): **pass**
- `cargo package`: **pass** (the authoritative packaged-file count comes from `cargo package --list`; the manifest excludes local `target/` trees, `preload/Cargo.lock`, and `.cargo/config.toml`)

## 2. Unit, Integration & Feature Matrix (`cargo test`)

12 integration binaries live in `tests/` and cover: `alignment` (3), `alloc_failure` (3, Linux non-Miri), `basic` (5), `concurrency_model` (3), `deep_stress` (5), `fork_safety` (3, Linux non-Miri), `global_alloc` (4), `hardening_cabi` (0 without features; 7 under `c-abi`; 7 under `hardening`; 14 under `c-abi hardening stats`; 14 under `--all-features`), `large_objects` (6), `regressions` (4), `stats` (3), and `stress` (1).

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

*(Each "suite" row is one `test result:` line: 12 integration binaries + the lib target + the doc-test target = 14. Under `--features system-backing` and `--all-features` the 2 direct-syscall `os::tests` are `#[cfg]`-skipped. Difference between rows comes from feature-gated tests: `hardening_cabi` contributes 0/7/7/14 and `x-bitmap` adds 10 lib tests.)*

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

These are **pre-change** runs: they were recorded before the current uncommitted `src/` edits and are not claimed to cover the current tree.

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

All of the following were executed on the working tree (uncommitted changes on top of
`c961951`). Raw logs: `reports/2026-11-28/tests/`.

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

