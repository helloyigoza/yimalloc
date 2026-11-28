# Test & Sanitizer Results

All checks below ran after the latest edits to `src/lib.rs`, `src/classical.rs`, and `benches/mixed.rs`.

## 1. Lint & Cross-Target Checks

- `cargo clippy --all-targets --all-features -- -D warnings`: **pass** (0 warnings)
- `cargo clippy --no-default-features --all-targets -- -D warnings`: **pass** (0 warnings)
- `cargo check --target x86_64-pc-windows-gnu`: **pass** (0 errors)

## 2. Unit, Integration & Feature Matrix (`cargo test`)

Each standard profile exercises 7 test binaries: unit (`src/lib.rs`), `alignment` (3), `basic` (5), `global_alloc` (4), `regressions` (4), `stats` (3), and `stress` (1).

| Command / Feature Set | Unit | Integration | Total Passed | Result |
|---|---:|---:|---:|---|
| `cargo test --no-default-features` | 22 | 20 | **42** | pass |
| `cargo test --features stats` | 22 | 20 | **42** | pass |
| `cargo test --release --test global_alloc` | — | 4 | **4** | pass |
| `cargo test --all-features` | 44 | 20 | **64** | pass |
| `cargo test --no-default-features --features x-freelist` | 25 | 20 | **45** | pass |
| `cargo test --no-default-features --features x-slab` | 26 | 20 | **46** | pass |
| `cargo test --no-default-features --features x-arena` | 27 | 20 | **47** | pass |
| `cargo test --no-default-features --features x-bitmap` | 32 | 20 | **52** | pass |
| `cargo test --no-default-features --features x-transfer` | 22 | 20 | **42** | pass |
| `cargo run --release --example global_smoke` | — | — | 1 example | pass (`RSS=31,510,528 B`, `peak_RSS=49,926,144 B`) |
| `cargo test --doc` | 0 | 0 | 0 | pass |

## 3. Dynamic Verification (Nightly Miri, ASan, TSan)

### Miri (`MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-ignore-leaks"`)
- `cargo +nightly miri test --lib --no-default-features`: **22 passed, 0 failed** (144.86s)
- `cargo +nightly miri test --test regressions --features stats`: **4 passed, 0 failed** (318.62s)
- `cargo +nightly miri test --test global_alloc`: **4 passed, 0 failed** (9.45s)

### AddressSanitizer (`RUSTFLAGS="-Z sanitizer=address"`, `--target x86_64-unknown-linux-gnu`)
- `cargo +nightly test --features stats --test regressions`: **4 passed, 0 failed** (0.34s)
- `cargo +nightly bench --no-default-features --bench mixed`: **pass** (`short` 30.751 ns/op, `long` 3347.104 ns/op, `mixed` 70.986 ns/op)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench --no-default-features --bench procon`: **pass** (`procon` 12.267 Mops/s, `larson` 32.707 Mops/s, `vec_grow` 52.616 Mops/s)

### ThreadSanitizer (`RUSTFLAGS="-Z sanitizer=thread"`, `-Z build-std --target x86_64-unknown-linux-gnu`)
- `cargo +nightly test --features stats --test regressions`: **4 passed, 0 failed** (1.97s)
- `cargo +nightly test --no-default-features --test stress`: **1 passed, 0 failed** (19.91s)
- `YIMALLOC_BENCH_OPS=20000 cargo +nightly bench --no-default-features --bench procon`: **pass** (`procon` 9.923 Mops/s, `larson` 5.170 Mops/s, `vec_grow` 17.728 Mops/s)
