//! Compile-time application-specific allocator profiles.
//!
//! Each profile is a distinct unit allocator type with its own `GlobalAlloc`
//! implementation, its own per-thread cache instance, and its own compile-time
//! slow-path/OS-pool parameters. Consumers select one profile at compile time
//! without writing any `unsafe` code (safe under `#![forbid(unsafe_code)]`):
//!
//! ```
//! # use std::alloc::GlobalAlloc;
//! # #[global_allocator]
//! # static ALLOC: yimalloc::profiles::EscapeAgent = yimalloc::profiles::EscapeAgent;
//! let v = vec![0u8; 64];
//! assert_eq!(v.len(), 64);
//! ```
//!
//! Profiles are **not** runtime-switchable. All profile allocator types share
//! one `Tcache` layout, the process-global central/transfer rings, and OS pools,
//! while each profile keeps its own tiny per-thread `Tcache` cell and compile-time
//! `PolicyParams`. Multiple profiles may safely be used in one process: cold
//! cache arming registers a profile's hooks in a bounded slot table, and
//! `yimalloc::purge()`, `yimalloc::purge_current_thread()`,
//! `yimalloc::trim_current_thread(...)`, the Linux `pthread_atfork` handlers,
//! and `profile` feature accounting route through those registered hooks (or
//! default to `Yimalloc` before any profile cache is armed).
//!
//! # Knob table
//!
//! | knob | `Yimalloc` (0.2.1) | `EscapeAgent` | `FudChartsApp` | `FudChartsFootprint` |
//! |---|---|---|---|---|
//! | `LARGE_SLOTS` (active Tcache large slots) | 8 | 4 | 12 | 16 |
//! | `TCACHE_BIN_BUDGET` | 256 KiB | 128 KiB | 384 KiB | 512 KiB |
//! | `TCACHE_LARGE_BUDGET` | 1 MiB | 256 KiB | 1 MiB | 2 MiB |
//! | `CAP_BYTES_PER_CLASS` | 10 KiB | 8 KiB | 12 KiB | 12 KiB |
//! | `MAX_WARM_SMALL_SLICES` | 64 | 32 | 64 | 96 |
//! | `MAX_WARM_LARGE_GRANULES` | 6144 | 2048 | 6144 | 8192 |
//! | `LARGE_BIN_MAX_BYTES` | 48 MiB | 24 MiB | 48 MiB | 64 MiB |
//! | `LARGE_BIN_PER_BIN_BYTES` | 8 MiB | 4 MiB | 8 MiB | 12 MiB |
//! | `HUGE_CACHE_MAX_BYTES` | 56 MiB | 32 MiB | 48 MiB | 64 MiB |
//! | `HUGE_DECAY_NS` | 200 ms | 100 ms | 200 ms | 150 ms |
//!
//! Fixed across all profiles: `HUGE_CACHE_SLOTS = 48`, `HUGE_CACHE_MAX_SIZE =
//! 8 MiB`, `MAX_EMPTY_LARGE_SEGS = 8`, `TRANSFER_SHARDS = 4`, the 44 size
//! classes, and the 64 KiB small-page geometry.
//!
//! These app values are workload-derived **hypotheses** (based on the observed
//! escape-agent and fudcharts-rs allocation mixtures) pending longer real
//! traces and A/B measurements; they are intentionally centralized here and in
//! `ProfileSpec` so they are easy to tune. The default `Yimalloc` row is exact
//! 0.2.1 parity and must not drift.

use crate::class::SMALL_CLASSES;
use core::alloc::{GlobalAlloc, Layout};

mod spec;
#[macro_use]
mod macros;
mod default;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
use default::*;
#[allow(unused_imports)]
use macros::*;
#[allow(unused_imports)]
use spec::*;
#[allow(unused_imports)]
#[cfg(test)]
use tests::*;

// Original public surface.
pub use macros::Balanced;
pub use macros::EscapeAgent;
pub use macros::FudChartsApp;
pub use macros::FudChartsFootprint;
pub use macros::HighThroughput;
pub use macros::LowRss;
pub use macros::ESCAPE_AGENT_SPEC;
pub use macros::FUD_CHARTS_APP_SPEC;
pub use macros::FUD_CHARTS_FOOTPRINT_SPEC;
#[allow(dead_code)] // some knobs are only consumed by the direct-VM os backend
pub(crate) use spec::AllocPolicy;
pub use spec::ProfileSpec;
pub use spec::YIMALLOC_SPEC;
