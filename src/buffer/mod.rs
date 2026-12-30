//! Safe reusable byte-buffer pool for `unsafe_code = "forbid"` consumers.
//!
//! [`PooledBuf`] is an RAII `Vec<u8>` wrapper backed by a small per-thread
//! pool of reusable buffers. It exposes only safe operations, contains no
//! `unsafe` code (enforced by `#![forbid(unsafe_code)]`), uses no locks, and
//! isolates each thread's pool.
//!
//! On drop, the backing `Vec<u8>` is returned to the **current** thread's pool
//! when its capacity is non-zero and at most [`MAX_RETAINED_BYTES`] and the pool
//! already holds fewer than [`MAX_POOLED_BUFFERS`] buffers; otherwise it is dropped.
//! Returning a buffer never allocates (pool bookkeeping is a fixed-size inline
//! array), and `Drop` is panic-safe (TLS teardown and re-entrant borrows simply
//! drop the buffer).
//!
//! Typical use is a short-lived scratch buffer that is cleared and reused:
//! `let mut buf = PooledBuf::with_capacity(64 * 1024);` serialize one response,
//! write it out, drop the buffer, and the next request reuses its capacity.
//! Buffers should not escape into long-lived / returned `Bytes` without a copy:
//! the pool's value is bounded per-thread retention of transient scratch space,
//! not shared ownership.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::fmt;
use std::io;
use std::ops::{Deref, DerefMut};

mod local;
mod pool;

#[allow(unused_imports)]
use local::*;
#[allow(unused_imports)]
use pool::*;

// Original public surface.
pub use local::LocalBufPool;
pub use local::LocalPooledBuf;
pub use local::MAX_LOCAL_BUFFERS;
pub use pool::buffer_pool_stats;
pub use pool::clear_buffer_pool;
pub use pool::clear_buffer_pool_bytes;
pub use pool::PoolStats;
pub use pool::PooledBuf;
pub use pool::MAX_POOLED_BUFFERS;
pub use pool::MAX_RETAINED_BYTES;
