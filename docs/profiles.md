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

## Semantic preset aliases

`yimalloc::profiles` (and the crate root) exposes three semantic aliases for the
same policies — type aliases only, so the `GlobalAlloc` impls, TLS cells, and
knobs are byte-identical to the underlying profile:

| preset alias | policy | intent |
|---|---|---|
| `yimalloc::LowRss` | `EscapeAgent` | long-running many-thread server, tight caches, lowest parked RSS |
| `yimalloc::Balanced` | `FudChartsApp` | balanced web/bot process (default for mixed workloads) |
| `yimalloc::HighThroughput` | `FudChartsFootprint` | bursty ingest/footprint process, larger caches and pools |

```rust
#[global_allocator]
static ALLOC: yimalloc::LowRss = yimalloc::LowRss;
```

`<Type>::SPEC.name` still reports `"escape-agent"` / `"fudcharts-app"` /
`"fudcharts-footprint"` for the aliases.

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
cap input. The preset aliases select these exact knob sets: `LowRss` →
`EscapeAgent` row, `Balanced` → `FudChartsApp` row, `HighThroughput` →
`FudChartsFootprint` row.

### Measured 7-app numbers per profile (workload-dependent)

Measured on the live `0.2.3` tree (pre-`0.3.0` version string; same policies) with the
7 pure-Rust app suite, 5 interleaved processes per variant, `taskset -c 0` under an exclusive
`flock` (`reports/faz0-baseline/apps-summary.md`). Speedup columns are `reference / candidate`
(**> 1.0x = the profile is faster**); the per-workload mix makes these **workload-dependent** —
do not read them as universal rankings.

| profile | geomean vs mimalloc | geomean vs System | geomean ns/op |
|---|---:|---:|---:|
| `yimalloc` (default) | 0.9680x | **1.2342x** | 1017.7 |
| `EscapeAgent` (`LowRss`) | 0.5741x | 0.7320x | 1715.9 |
| `FudChartsApp` (`Balanced`) | 0.8503x | 1.0841x | 1158.5 |
| `FudChartsFootprint` (`HighThroughput`) | 0.7643x | 0.9745x | 1288.9 |

Per-workload ns/op medians (`vec_churn` / `json_build` / `hashmap_strings` / `sort_strings` /
`live_eviction` / `box_tree` / `snapshot_clone`): default `1656 / 2182 / 207 / 348 / 541 / 1406 / 5712`;
`EscapeAgent` `4112 / 1971 / 209 / 384 / 3563 / 1418 / 13316`; `FudChartsApp`
`5225 / 2062 / 210 / 347 / 573 / 1527 / 4078`; `FudChartsFootprint`
`2667 / 2072 / 246 / 378 / 820 / 1425 / 9843`. (`mimalloc` geomean 2326.3 ns, `System` 2743.2 ns.)
The `EscapeAgent` loss is dominated by `vec_churn`/`snapshot_clone` (tighter caches trade burst
throughput for lower retention), while `FudChartsApp` stays closest to mimalloc overall.

Current default-profile 7-app numbers on the `v0.3.1` Xeon host are in
[`docs/benchmarks.md`](benchmarks.md): geomean **1.008x** vs mimalloc `v3.7.3`.

## Per-thread reclaim: `purge_current_thread` / `trim_current_thread`

Both functions act **only on the calling thread's cache** and leave other threads untouched;
they are safe to call at any time and return the bytes released (`0` on an unarmed thread):

- `yimalloc::purge_current_thread() -> usize` — drains all small-class bins and spare batches and
  frees every cached large-block slot back to the OS pool using the active profile's policy. The
  thread stays `ARMED`, so subsequent allocations re-populate the cache normally. Combined with the
  global `purge()`, this gives async runtimes a cheap hook to release per-worker caches while
  workers are parked (it does **not** set the thread cache `DEAD`).
- `yimalloc::trim_current_thread(max_bytes) -> usize` — evicts cached large slots first
  (round-robin), then the coldest non-empty small classes (oldest epoch first), until the cached
  footprint is at most `max_bytes` (when achievable). `trim_current_thread(0)` releases all cached
  blocks just like `purge_current_thread()`.

Tokio integration via `on_thread_park`:

```rust
let rt = tokio::runtime::Builder::new_multi_thread()
    .on_thread_park(|| {
        let _ = yimalloc::purge_current_thread();
    })
    .build()?;
```

Parked-thread RSS effect (measured): on the 12T/18T burst→park harness, per-thread park purges save
≈**9.5 MiB** (12T) / ≈**13.6 MiB** (18T) of live-subtracted overhead while workers stay parked
(`reports/faz0-baseline/rss-park.md`); in the frozen-tree Gate D RSS harness the same hook is
neutral because that harness already calls the global `purge()` (`reports/release-gate/platform-e.md`
campaign 3).

### Workload hypotheses (pending longer real traces)

The app profile rows are initial hypotheses derived from observed allocation
mixtures; they are centralized in `src/profiles/` and exposed as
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

- `src/profiles/` defines `ProfileSpec`, public profile types, and the
  internal `AllocPolicy` trait of associated constants (`LARGE_SLOTS`, budgets,
  cap input, warm-pool caps, large-bin caps, `HugeCache` cap/decay, derived
  `CAPS` / `MAX_CHAINS`, and a `USE_EXPERIMENTS` flag).
- `src/classical/` defines the single **unified non-generic `Tcache` engine** (introduced in
  `0.3.0`; it replaces the per-profile `define_tcache_engine!` macro expansions). All profile
  variation is read at runtime from a `&'static PolicyParams` (caps/batches/budgets/warm-pool
  caps/`large_slots`), so there is exactly one machine-code copy of the slow paths; the four
  profiles keep only tiny per-profile TLS cells (`TC` per profile, one shared `Tcache` type) that
  are registered in the `PROFILE_HOOKS_SLOTS` cold hook table (`cached_bytes`, `purge_current_thread`,
  `trim_current_thread`, `fork_rekey`) on a thread's first arm. `CURRENT_TC` tracks the armed cache
  for the calling thread. Bin caps, batches, budgets, flush/eviction logic, per-profile exit guard,
  and `cached_bytes_current_thread` are all driven per profile.
- `src/os/` reads warm small/large caps, large-bin caps, `HugeCache` byte cap and decay window
  from the active policy params on every production path (`alloc_small_page_for`,
  `free_small_page_for`, `big_*_for`, `large_pool_free_for`, `large_pool_try_realloc_in_place_for`,
  `huge_extents::pop/push/maybe_decay`). The OOM reclaim path uses `active_purge_large_bins()` so
  `purge_cached_va_on_oom` drains the **active** profile's bins instead of the default profile's
  (the `purge()` policy-drift fix).
- `src/dispatch/` generic `GlobalAlloc` entry points (`global_alloc_for`,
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
  `yimalloc = "0.3.0"`. Existing safe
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
