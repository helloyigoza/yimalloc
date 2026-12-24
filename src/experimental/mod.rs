//! Feature-gated experimental allocators. Routing and precedence live in the crate root.
//!
//! Fork-safety contract: every module here (`x-freelist`'s `SHARDS`, `x-slab`'s
//! `REMOTE`/`CURRENT`, `x-arena`'s `ARENA`/`FREE`, and `x-bitmap`'s
//! `ABANDONED_LOCK`) uses `std::sync::Mutex` and is deliberately absent from
//! `atfork_prepare`: a forked child must not allocate through these routes
//! while another thread held one of those locks at `fork()` time. The classical
//! and OS layers are the fork-safe paths.

#![allow(dead_code)]

#[cfg(feature = "x-arena")]
pub(crate) mod arena;
#[cfg(feature = "x-bitmap")]
pub(crate) mod bitmap;
#[cfg(feature = "x-freelist")]
pub(crate) mod freelist;
// Non-dereferencing page-ownership table: avoids masking and dereferencing
// foreign pointers that may not belong to an experiment's 64 KiB pages.
#[cfg(any(feature = "x-bitmap", feature = "x-freelist", feature = "x-slab"))]
pub(crate) mod registry;
#[cfg(feature = "x-slab")]
pub(crate) mod slab;
// `x-transfer` is retained as a deprecated no-op compatibility feature in
// `Cargo.toml`; its old 22-line stub was removed from routing and is no longer
// compiled (see crate-root `route` / `has_experiment`).
