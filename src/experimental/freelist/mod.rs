//! `x-freelist` experiment: mimalloc-style sharded intrusive free lists.
//!
//! Every page is a 64 KiB, 64 KiB-aligned block obtained from `std::alloc::System`.
//! Its base is recovered on free with `ptr & !0xffff`; the immutable page header
//! at that base carries class/stride/offset metadata. Free blocks are intrusive
//! stacks owned by 64 statically allocated shards.
//!
//! Pages are never returned to System (fixed cap: 4096 pages / 256 MiB).
//! On exhaustion `alloc` returns null and the dispatcher falls back to classical.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread_local;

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
