//! Feature-gated bitmap-shard experiment (`x-bitmap`).
//!
//! Each thread owns up to 32 64 KiB pages per size class (matching the
//! dispatcher's 16384 B cap so even the largest routed class fits 3 blocks per
//! page). Free blocks are tracked by an inline atomic bitmap in the page
//! header; allocation is a `trailing_zeros` scan plus a CAS, deallocation is
//! a single `fetch_and`. Pages come directly from `std::alloc::System`.
//!
//! Simplifications / limitations:
//! - Maximum 32 pages per class per thread; if every page is full the module
//!   returns null and the dispatcher falls back to the classical route.
//! - Pages are never returned to `System`. A page with free space is linked
//!   into the class's global abandoned list and shared across thread exits. A
//!   page whose owner exits while every block is live is `PARKED` (reachable
//!   from no shard and no list) until `dealloc` returns its first block, which
//!   promotes it to the list. Because the non-dereferencing `registry` has no
//!   unregister operation, the base of a page stays in the ownership table;
//!   `dealloc` re-checks the header magic before touching a page, so a stale
//!   entry is benign.
//! - Page lifecycle is a three-state CAS machine (`OWNED`/`LINKED`/`PARKED`)
//!   mutated only under `ABANDONED_LOCK`, so a page is either in a shard, on
//!   the list, or parked - never two of those.
//! - The bitmap holds 4096 bits (64 words of 64 bits). Out-of-range trailing
//!   bits are preset to 1 so they can never be handed out.
//! - Double-free detection is limited to pointer/block range checks; a second
//!   free of an already-free block silently clears an already-zero bit.

use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::alloc::{GlobalAlloc, System};
use std::sync::Mutex;
use std::thread_local;

// 64 KiB pages match classical pages and fit every routed class (<= 16384 B).

mod page;
mod state;
#[cfg(test)]
mod unit_tests;

#[allow(unused_imports)]
use page::*;
#[allow(unused_imports)]
use state::*;
#[allow(unused_imports)]
#[cfg(test)]
use unit_tests::*;

// Original public surface.
#[allow(unused_imports)]
pub(crate) use page::alloc;
#[allow(unused_imports)]
pub(crate) use page::dealloc;
