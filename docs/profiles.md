# Compile-time application profiles (`yimalloc::profiles`)

`yimalloc::profiles` provides unit-struct allocator types whose `GlobalAlloc`
implementations are specialized at compile time for an application workload.
Consumers never write `unsafe`: select a profile with `#[global_allocator]` in a
`#![forbid(unsafe_code)]` crate.

```rust
#![forbid(unsafe_code)]

#[global_allocator]
static ALLOC: yimalloc::profiles::EscapeAgent = yimalloc::profiles::EscapeAgent;
// Or:
// static ALLOC: yimalloc::profiles::FudChartsApp = yimalloc::profiles::FudChartsApp::new();
// static ALLOC: yimalloc::profiles::FudChartsFootprint = yimalloc::profiles::FudChartsFootprint;
```

The types are also re-exported at the crate root (`yimalloc::EscapeAgent`,
`yimalloc::FudChartsApp`, `yimalloc::FudChartsFootprint`). Each type supports
unit construction, `new()`, `Default`, and `ProfileSpec` metadata via
`<Type>::SPEC` / `<Type>::profile_spec()`. The default `Yimalloc` unit struct,
its API, and its 0.2.1 constants/behavior are unchanged.

## Knob table

| knob | `Yimalloc` (default, exact 0.2.1) | `EscapeAgent` | `FudChartsApp` | `FudChartsFootprint` |
|---|---:|---:|---:|---:|
| `LARGE_SLOTS` (per-thread `Tcache::large` array length) | 8 | 4 | 12 | 16 |
| `TCACHE_BIN_BUDGET` (small-block cache bytes/thread) | 256 KiB | 128 KiB | 384 KiB | 512 KiB |
| `TCACHE_LARGE_BUDGET` (large-block cache bytes/thread) | 1 MiB | 256 KiB | 1 MiB | 2 MiB |
| `CAP_BYTES_PER_CLASS` (input to `CAPS` / `batch(c)` / `MAX_CHAINS`) | 10 KiB | 8 KiB | 12 KiB | 12 KiB |
| `MAX_WARM_SMALL_SLICES` (small-pool dirty 64 KiB slices) | 64 | 32 | 64 | 96 |
| `MAX_WARM_LARGE_GRANULES` (large-pool dirty 4 KiB granules) | 6144 | 2048 | 6144 | 8192 |
| `LARGE_BIN_MAX_BYTES` (`LARGE_BINS_ARR` total cap) | 48 MiB | 24 MiB | 48 MiB | 64 MiB |
| `LARGE_BIN_PER_BIN_BYTES` (per-bin cap) | 8 MiB | 4 MiB | 8 MiB | 12 MiB |
| `HUGE_CACHE_MAX_BYTES` (`HugeCache` cap) | 56 MiB | 32 MiB | 48 MiB | 64 MiB |
| `HUGE_DECAY_NS` (lazy `HugeCache` decay window) | 200 ms | 100 ms | 200 ms | 150 ms |

Fixed across profiles: `HUGE_CACHE_SLOTS = 48`, `HUGE_CACHE_MAX_SIZE = 8 MiB`,
`MAX_EMPTY_LARGE_SEGS = 8`, `TRANSFER_SHARDS = 4`, the 44 size classes, and
64 KiB small-page geometry. `CAPS[c] = clamp(CAP_BYTES_PER_CLASS / class_size(c),
4..=128)`, `batch(c) = CAPS[c] / 2`, and `MAX_CHAINS` is derived from the same
cap input.

### Workload hypotheses (pending longer real traces)

The app profile rows are initial hypotheses derived from observed allocation
mixtures; they are centralized in `src/profiles.rs` and exposed as
`ProfileSpec`, and should be tuned after longer escape-agent / fudcharts-rs
allocation traces and A/B measurements:

- **`EscapeAgent`**: long-running, many-thread, low-RSS server (`<= 60 MiB`
  idle budget hypothesis), small JSON/SSE churn plus rare 5 MiB snapshots.
  Tight per-thread caches and warm pools reduce parked-thread retention.
- **`FudChartsApp`**: balanced web/bot process (`tokio` + blocking pool,
  JSON/HTTP payloads); slightly larger per-class batches and warm pools.
- **`FudChartsFootprint`**: market-data ingest / `footprint-rust` process
  (cross-thread flush/WAL/Parquet bursts inside a 3–4 GiB `MemoryMax`);
  larger per-thread/pool/OS caches reduce refill and mmap churn during bursts.

## Mechanism: genuine compile-time specialization

- `src/profiles.rs` defines `ProfileSpec`, public profile types, and the
  internal `AllocPolicy` trait of associated constants (`LARGE_SLOTS`, budgets,
  cap input, warm-pool caps, large-bin caps, `HugeCache` cap/decay, derived
  `CAPS` / `MAX_CHAINS`, and a `USE_EXPERIMENTS` flag).
- `src/classical.rs` defines `TcacheEngine` and a `define_tcache_engine!` macro
  that generates one concrete `Tcache` struct + const-initialised
  `thread_local!` + monomorphized slow-path functions per profile. The
  `Tcache::large` array length is literally `4` / `12` / `16` for the app
  profiles and `8` for `Yimalloc` (with a const assertion that it matches the
  policy trait). Bin caps, batches, budgets, flush/eviction logic, per-profile
  exit guard, and `cached_bytes_current_thread` are all compiled per profile.
- `src/os.rs` is generic over `AllocPolicy`: warm small/large caps, large-bin
  caps, `HugeCache` byte cap and decay window are read from `P` at
  monomorphization time on every production path (`alloc_small_page_for`,
  `free_small_page_for`, `big_*_for`, `large_pool_free_for`,
  `large_pool_try_realloc_in_place_for`, `huge_extents::pop/push/maybe_decay`).
- `src/lib.rs` generic `GlobalAlloc` entry points (`global_alloc_for`,
  `global_dealloc_for`, `global_alloc_zeroed_for`, `global_realloc_for`) and
  the big-object path are monomorphized over the profile; default wrappers
  preserve `Yimalloc` and internal/experimental/C-ABI callers.

## Invariants and semantics

- **One profile per process.** All profile allocator types share the
  process-global `CENTRAL`/`TRANSFER` rings and OS pools (`SMALL_POOL`,
  `LARGE_POOL`, `LARGE_BINS_ARR`, `HugeCache`) to keep memory overhead and
  fork/purge handling simple. Shared `CENTRAL` chains and `TRANSFER` rings
  assume the active `batch(c)`/`MAX_CHAINS` of one profile for the process
  lifetime; mixing two different profile allocators in the same process is not
  supported. Each profile has its own thread-local `Tcache` layout.
- **`purge()`** drains the shared `CENTRAL`/`TRANSFER` state, `LARGE_BINS_ARR`,
  warm pools, `HugeCache`, and C-ABI shards, so it fully drains whichever
  profile is active. It intentionally leaves per-thread `Tcache` caches parked
  (same design as `Yimalloc`). Global maintenance helpers (e.g. fork transfer
  recovery) use default-profile warm-cap policy, but `purge_warm_pools()` and
  OOM recovery still drain all shared warm state.
- **Fork safety.** Linux `pthread_atfork` prepare/parent/child handlers cover
  the shared pools/CENTRAL/TRANSFER locks; `atfork_child` rekeys the default
  and all profile `Tcache` instances under `hardening` (all reachable via the
  profile `TcacheEngine` modules) and resets the shared `profile` feature
  counters in the child.
- **`profile` feature.** Histogram/slow-counter hooks remain at shared choke
  points; `raw_alloc_for`/`raw_dealloc_for` and the generic `GlobalAlloc`
  entry points account each operation through any profile exactly once.
  Thread exit flushes via each profile engine's exit guard; the `profile`
  snapshot's `cached_bytes_current_thread` sums the default + profile engines
  (untouched engines are `FRESH` and report 0).
- **Experimental `x-*` routes.** Profile allocators set
  `USE_EXPERIMENTS = false` and stay on the parameterized classical engine so
  profile knobs always apply. `Yimalloc` keeps upstream feature precedence.
  C-ABI `yi_c_*` entry points and `x-*` modules remain bound to the default
  profile; do not mix them with a non-default profile allocator in one process.
- **Features/MSRV.** No new cargo features, zero dependencies, no `build.rs`,
  edition 2021, MSRV 1.80; all profiles compile with default, `profile`, and
  `--all-features`.

## Consumer integration notes

- **escape-agent**: replace the global allocator type with
  `yimalloc::profiles::EscapeAgent` (unit value) or `EscapeAgent::new()`; keep
  `yimalloc = "0.2.1"` (branch uses local path until published). Existing safe
  `oc-alloc` wrappers and the `yimalloc::buffer::{PooledBuf, ...}` API are
  unaffected; profile selection is a one-line type change. Validate in an
  isolated temp target/data dir before any deferred live switchover.
- **fudcharts-rs**: use `yimalloc::profiles::FudChartsFootprint` for
  `footprint-rust`, and `yimalloc::profiles::FudChartsApp` for the web/bot
  binary if desired; each binary is a separate process so the one-profile
  invariant holds. Do not rebuild/overwrite live release binaries as part of
  this change; deployment remains a deferred manual step.
- **Buffer pool**: `PooledBuf` is allocation-profile agnostic (its retained
  `Vec<u8>` allocations go through whatever `#[global_allocator]` is selected);
  `MAX_RETAINED_BYTES = 256 KiB` and `MAX_POOLED_BUFFERS = 8` are unchanged.
