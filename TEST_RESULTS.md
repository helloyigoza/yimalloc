# Test & Sanitizer Results

All lints, cross-target checks, Rust test profiles, and `global_smoke` below ran cleanly after the latest implementation and documentation changes. Miri, ASan, and TSan ran on the final `src/` implementation (`b3f71ea` + `os.rs` / lock-free `TRANSFER` / `hardening` / `cabi.rs`).

## 1. Lint, Cross-Target & Preload Crate Checks

- `cargo clippy --all-targets --all-features -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --no-default-features --all-targets -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --manifest-path preload/Cargo.toml -- -D warnings`: **pass** (0 warnings)
- `cargo check --target x86_64-pc-windows-gnu --all-features`: **pass** (0 errors)
- `cargo build --manifest-path preload/Cargo.toml --release` (`cdylib` + `staticlib`): **pass**

## 2. Unit, Integration & Feature Matrix (`cargo test`)

Integration suites cover 8 binaries: `alignment` (3), `basic` (5), `concurrency_model` (2), `global_alloc` (4), `hardening_cabi` (0 without features; 5 under `c-abi`; 4 under `hardening`; 9 under both), `regressions` (4), `stats` (3), and `stress` (1).

| Command / Feature Set | Unit | Integration | Total Passed | Result |
|---|---:|---:|---:|---|
| `cargo test --no-default-features` | 24 | 22 | **46** | pass |
| `cargo test --features stats` | 24 | 22 | **46** | pass |
| `cargo test --features system-backing` | 22 | 22 | **44** | pass |
| `cargo test --features c-abi --test hardening_cabi` | — | 5 | **5** | pass |
| `cargo test --release --features hardening --test hardening_cabi` | — | 4 | **4** | pass |
| `cargo test --all-features` | 44 | 31 | **75** | pass |
| `cargo test --doc` | 0 | 0 | **0** | pass |
| `cargo run --release --example global_smoke` | — | — | 1 example | pass (`RSS=37,048,320 B`, `peak_RSS=49,238,016 B`) |

*(Under `--features system-backing` and `--all-features`, the 2 direct-syscall `os::tests` are `#[cfg]`-skipped because `system-backing` routes VM calls through `std::alloc::System`.)*

## 3. Dynamic Verification & Concurrency Model Checking (Nightly Miri, ASan, TSan)

### Miri (`MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"`)
- `cargo +nightly miri test --lib --no-default-features`: **22 passed, 0 failed** (143.34s) *(two direct Linux inline-`asm!` `os::tests` excluded under `cfg(not(miri))`)*
- `cargo +nightly miri test --test concurrency_model --no-default-features`: **2 passed, 0 failed** (129.15s)
- `cargo +nightly miri test --test hardening_cabi --features "hardening c-abi"`: **9 passed, 0 failed** (13.95s)
- `cargo +nightly miri test --test regressions --features stats`: **4 passed, 0 failed** (323.43s)
- `cargo +nightly miri test --test global_alloc`: **4 passed, 0 failed** (10.76s)

### AddressSanitizer (`RUSTFLAGS="-Z sanitizer=address"`, `--target x86_64-unknown-linux-gnu`)
- `cargo +nightly test --features stats --test regressions`: **4 passed, 0 failed** (0.29s)
- `cargo +nightly test --features "hardening c-abi" --test hardening_cabi`: **9 passed, 0 failed** (0.01s)
- `cargo +nightly bench --no-default-features --bench mixed`: **pass** (`short` 14.563 ns/op, `long` 91.091 ns/op, `mixed` 20.113 ns/op)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench --no-default-features --bench procon`: **pass** (`procon` 39.067 Mops/s, `larson` 48.732 Mops/s, `vec_grow` 46.580 Mops/s)

### ThreadSanitizer (`RUSTFLAGS="-Z sanitizer=thread"`, `-Z build-std --target x86_64-unknown-linux-gnu`)
- `cargo +nightly test --features stats --test regressions`: **4 passed, 0 failed** (1.84s)
- `cargo +nightly test --no-default-features --test concurrency_model`: **2 passed, 0 failed** (0.18s)
- `cargo +nightly test --no-default-features --test stress`: **1 passed, 0 failed** (22.07s)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench --no-default-features --bench procon`: **pass** (`procon` 4.649 Mops/s, `larson` 3.465 Mops/s, `vec_grow` 13.188 Mops/s)

### C ABI & `LD_PRELOAD` / `staticlib` Verification
- `LD_PRELOAD=preload/target/release/libyimalloc_preload.so` tested cleanly on standard dynamic Linux binaries (`/bin/ls`, `python3`, `git --version`) and the multi-threaded C benchmark suite (`c_threadtest`, `c_xmalloc`, `c_larson`, `c_mixed_cabi`).
- Static linking against `preload/target/release/libyimalloc_preload.a` (`staticlib`) verified on stable Rust across all 4 C benchmark scenarios (`c_threadtest` `949.54 Mops/s`, `c_xmalloc` `281.63 Mops/s`, `c_larson` `185.97 Mops/s`, `c_mixed_cabi` `89.31 Mops/s`).
