# Test & Sanitizer Results

All lints, cross-target checks, Rust test profiles, package validation, and `global_smoke` below ran cleanly after all implementation and documentation updates. Miri, ASan, TSan, and C `fork()`/`errno` checks ran against the final `src/` and `preload/` code.

## 1. Lint, Cross-Target, Preload & Package Checks

- `cargo clippy --all-targets --all-features -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --no-default-features --all-targets -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --manifest-path preload/Cargo.toml -- -D warnings`: **pass** (0 warnings)
- `cargo check --target x86_64-pc-windows-gnu --all-features`: **pass** (0 errors)
- `cargo build --manifest-path preload/Cargo.toml --release` (`cdylib` + `staticlib`): **pass**
- `cargo package`: **pass** (packages 47 files cleanly; excludes local targets, lock/config files, and `research.md`)

## 2. Unit, Integration & Feature Matrix (`cargo test`)

Integration suites cover 8 binaries: `alignment` (3), `basic` (5), `concurrency_model` (3), `global_alloc` (4), `hardening_cabi` (0 without features; 5 under `c-abi`; 7 under `hardening`; 13 under `c-abi hardening stats`; 12 under `--all-features` where 1 non-experimental test is gated), `regressions` (4), `stats` (3), and `stress` (1).

| Command / Feature Set | Unit | Integration | Total Passed | Result |
|---|---:|---:|---:|---|
| `cargo test --no-default-features` | 24 | 23 | **47** | pass |
| `cargo test --features stats` | 24 | 23 | **47** | pass |
| `cargo test --features system-backing` | 22 | 23 | **45** | pass |
| `cargo test --features c-abi --test hardening_cabi` | — | 5 | **5** | pass |
| `cargo test --release --features hardening --test hardening_cabi` | — | 7 | **7** | pass |
| `cargo test --release --features "c-abi hardening stats" --test hardening_cabi` | — | 13 | **13** | pass |
| `cargo test --features x-bitmap --lib` | 34 | — | **34** | pass |
| `cargo test --all-features` | 44 | 35 | **79** | pass |
| `cargo test --doc` | 0 | 0 | **0** | pass |
| `cargo run --release --example global_smoke` | — | — | 1 example | pass (~30–32 MB RSS, ~49.6 MB peak RSS) |

| `cargo package` | — | — | 47 files (`456.3 KiB`) | pass |

*(Under `--features system-backing` and `--all-features`, the 2 direct-syscall `os::tests` are `#[cfg]`-skipped because `system-backing` routes VM calls through `std::alloc::System`.)*

## 3. Dynamic Verification & Concurrency Model Checking (Nightly Miri, ASan, TSan)

### Miri (`MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"`)
- `cargo +nightly miri test --lib --no-default-features`: **22 passed, 0 failed** (158.53s) *(two direct Linux inline-`asm!` `os::tests` excluded under `cfg(not(miri))`)*
- `cargo +nightly miri test --test concurrency_model --no-default-features`: **3 passed, 0 failed** (135.96s) *(includes Vyukov MPMC exhaustive interleavings and `fresh_thread_first_op_dealloc_32_does_not_overflow`)*
- `cargo +nightly miri test --test hardening_cabi --features "c-abi hardening stats"`: **13 passed, 0 failed** (14.80s)
- `cargo +nightly miri test --test regressions --features stats`: **4 passed, 0 failed** (325.05s)
- `cargo +nightly miri test --test global_alloc`: **4 passed, 0 failed** (11.58s)

### AddressSanitizer (`RUSTFLAGS="-Z sanitizer=address"`, `--target x86_64-unknown-linux-gnu`)
- `cargo +nightly test --target x86_64-unknown-linux-gnu --test regressions --features stats`: **4 passed, 0 failed** (0.32s)
- `cargo +nightly test --target x86_64-unknown-linux-gnu --test hardening_cabi --features "c-abi hardening stats"`: **13 passed, 0 failed** (0.01s)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench --target x86_64-unknown-linux-gnu --bench mixed`: **pass** (`short` `23.377 ns/op`, `long` `380.408 ns/op`, `mixed` `46.617 ns/op`)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench --target x86_64-unknown-linux-gnu --bench procon`: **pass** (`procon` `12.764 Mops/s`, `larson` `56.739 Mops/s`, `vec_grow` `61.662 Mops/s`)

### ThreadSanitizer (`RUSTFLAGS="-Z sanitizer=thread"`, `-Z build-std --target x86_64-unknown-linux-gnu`)
- `cargo +nightly test -Z build-std --target x86_64-unknown-linux-gnu --test regressions --features stats`: **4 passed, 0 failed** (1.93s)
- `cargo +nightly test -Z build-std --target x86_64-unknown-linux-gnu --test concurrency_model --no-default-features`: **3 passed, 0 failed** (0.17s)
- `cargo +nightly test -Z build-std --target x86_64-unknown-linux-gnu --test stress --no-default-features`: **1 passed, 0 failed** (21.79s)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench -Z build-std --target x86_64-unknown-linux-gnu --bench procon`: **pass** (`procon` `5.701 Mops/s`, `larson` `3.854 Mops/s`, `vec_grow` `15.698 Mops/s`)

## 4. C ABI, `errno` & `fork()` Safety Verification (`preload/`)

- Both `LD_PRELOAD=preload/target/release/libyimalloc_preload.so` and static linking against `preload/target/release/libyimalloc_preload.a` passed:
  - `aligned_alloc(24, 64)` -> `NULL`, `errno == EINVAL`
  - `posix_memalign(&p, 24, 64)` -> returns `EINVAL` without mutating `errno`
  - `malloc(1usize << 62)` -> `NULL`, `errno == ENOMEM`
  - `realloc(malloc(4096), 64)` -> shrinks usable size cleanly `< 4096`
  - 16 concurrent `fork()` cycles under 4 active churn threads (child executes `malloc`, `calloc`, `realloc`, `free`, and exits 0 cleanly without `ForkMutex` deadlock)
- 8-thread C benchmark suite (`c_threadtest`, `c_xmalloc`, `c_larson`, `c_mixed_cabi`) verified across both `.a` static linking and `.so` `LD_PRELOAD` against `mimalloc v3.7.1`, `mimalloc v3.2.8`, `jemalloc`, and `glibc`.
