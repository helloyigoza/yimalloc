//! `x-slab` experiment: snmalloc-style 64 KiB slabs with message-passing frees.
//!
//! Each slab is a 64 KiB / 64 KiB-aligned block from System. Its header stores
//! a free bitmap (`AtomicU64` words); allocation claims bits with CAS. On
//! dealloc the freeing thread pushes the block onto a per-class `REMOTE`
//! queue. Allocation drains `REMOTE` first, then falls back to the bitmap or
//! a fresh slab.
//!
//! Slabs are never returned to System; MAX_SLABS caps the design at 4096 slabs
//! (256 MiB). On exhaustion `alloc` returns null (dispatcher falls back to
//! classical).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::{Mutex, MutexGuard, PoisonError};

mod engine;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
use engine::*;
#[allow(unused_imports)]
#[cfg(test)]
use tests::*;

// Original public surface.
#[allow(unused_imports)]
pub(crate) use engine::alloc;
#[allow(unused_imports)]
pub(crate) use engine::dealloc;
