//! Safe reusable byte-buffer pool for `unsafe_code = "forbid"` consumers.
//!
//! [`PooledBuf`] is an RAII `Vec<u8>` wrapper backed by a small per-thread
//! pool of reusable buffers. It exposes only safe operations, contains no
//! `unsafe` code (enforced by `#![forbid(unsafe_code)]`), uses no locks, and
//! isolates each thread's pool.
//!
//! On drop, the backing `Vec<u8>` is returned to the **current** thread's pool
//! when its capacity is at most [`MAX_RETAINED_BYTES`] and the pool already
//! holds fewer than [`MAX_POOLED_BUFFERS`] buffers; otherwise it is dropped.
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

/// Largest buffer capacity retained by the per-thread pool (256 KiB).
pub const MAX_RETAINED_BYTES: usize = 256 * 1024;

/// Maximum number of buffers retained per thread.
pub const MAX_POOLED_BUFFERS: usize = 8;

/// Snapshot of the calling thread's buffer-pool counters and occupancy.
///
/// Counters are cumulative for the thread since process start; `retained` and
/// `retained_bytes` describe the buffers currently parked in the thread's pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Buffers requested (`PooledBuf::new` / `with_capacity`).
    pub acquires: u64,
    /// Requests served by a buffer popped from the thread pool.
    pub hits: u64,
    /// Buffers successfully returned to the thread pool on drop.
    pub returns: u64,
    /// Buffers currently retained in the thread pool.
    pub retained: usize,
    /// Sum of `capacity()` of buffers currently retained.
    pub retained_bytes: usize,
    /// Buffers dropped because their capacity exceeded [`MAX_RETAINED_BYTES`].
    pub dropped_oversize: u64,
}

struct PoolState {
    slots: [Option<Vec<u8>>; MAX_POOLED_BUFFERS],
    len: usize,
    retained_bytes: usize,
    acquires: u64,
    hits: u64,
    returns: u64,
    dropped_oversize: u64,
}

impl PoolState {
    const fn new() -> Self {
        Self {
            slots: [const { None }; MAX_POOLED_BUFFERS],
            len: 0,
            retained_bytes: 0,
            acquires: 0,
            hits: 0,
            returns: 0,
            dropped_oversize: 0,
        }
    }
}

thread_local! {
    static POOL: RefCell<PoolState> = const { RefCell::new(PoolState::new()) };
}

/// Acquire a buffer with capacity at least `min_cap` from the thread pool.
fn acquire(min_cap: usize) -> Vec<u8> {
    let mut buf = POOL
        .try_with(|cell| {
            let mut st = match cell.try_borrow_mut() {
                Ok(st) => st,
                Err(_) => return Vec::new(),
            };
            st.acquires = st.acquires.wrapping_add(1);
            if st.len > 0 {
                st.len -= 1;
                let slot = st.len;
                if let Some(mut v) = st.slots[slot].take() {
                    st.retained_bytes = st.retained_bytes.saturating_sub(v.capacity());
                    st.hits = st.hits.wrapping_add(1);
                    v.clear();
                    return v;
                }
            }
            Vec::new()
        })
        .unwrap_or_default();
    // `Vec::reserve` is a no-op when the retained capacity is already large
    // enough, so a reused buffer keeps its allocation.
    buf.reserve(min_cap);
    buf
}

/// A reusable byte buffer backed by the calling thread's buffer pool.
///
/// Implements `Deref<Target = [u8]>`, `DerefMut`, `AsRef<[u8]>`, `AsMut<[u8]>`,
/// `std::io::Write`, `Debug`, and `Default`. All operations are safe.
pub struct PooledBuf {
    buf: Vec<u8>,
}

impl PooledBuf {
    /// Create an empty buffer, reusing a pooled allocation when available.
    pub fn new() -> Self {
        Self { buf: acquire(0) }
    }

    /// Create an empty buffer with capacity for at least `capacity` bytes,
    /// reusing a pooled allocation whose capacity already suffices.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: acquire(capacity),
        }
    }

    /// Current length in bytes.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// True when the buffer has no bytes.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Current allocated capacity in bytes.
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Clear the contents while retaining the allocation.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Reserve capacity for at least `additional` more bytes beyond `len()`.
    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    /// Append bytes.
    pub fn extend_from_slice(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Append one byte.
    pub fn push(&mut self, byte: u8) {
        self.buf.push(byte);
    }

    /// Shorten the buffer to `len` bytes (no-op if already shorter).
    pub fn truncate(&mut self, len: usize) {
        self.buf.truncate(len);
    }

    /// View the current contents.
    pub fn as_slice(&self) -> &[u8] {
        self.buf.as_slice()
    }

    /// Mutable view of the current contents.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.buf.as_mut_slice()
    }
}

impl Default for PooledBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for PooledBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.buf.as_slice()
    }
}

impl DerefMut for PooledBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut_slice()
    }
}

impl AsRef<[u8]> for PooledBuf {
    fn as_ref(&self) -> &[u8] {
        self.buf.as_slice()
    }
}

impl AsMut<[u8]> for PooledBuf {
    fn as_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut_slice()
    }
}

impl fmt::Debug for PooledBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledBuf")
            .field("len", &self.buf.len())
            .field("capacity", &self.buf.capacity())
            .finish()
    }
}

impl io::Write for PooledBuf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        let cap = self.buf.capacity();
        let _ = POOL.try_with(|cell| {
            let mut st = match cell.try_borrow_mut() {
                Ok(st) => st,
                Err(_) => return,
            };
            if cap <= MAX_RETAINED_BYTES && st.len < MAX_POOLED_BUFFERS {
                self.buf.clear();
                let returned = std::mem::take(&mut self.buf);
                let slot = st.len;
                st.slots[slot] = Some(returned);
                st.len += 1;
                st.retained_bytes = st.retained_bytes.saturating_add(cap);
                st.returns = st.returns.wrapping_add(1);
            } else if cap > MAX_RETAINED_BYTES {
                st.dropped_oversize = st.dropped_oversize.wrapping_add(1);
            }
        });
        // If the buffer was not returned, `self.buf` is dropped normally here.
    }
}

/// Snapshot of the calling thread's pool stats. Panic-free; returns default
/// zeros during TLS teardown or if the pool is already borrowed.
pub fn buffer_pool_stats() -> PoolStats {
    POOL.try_with(|cell| match cell.try_borrow() {
        Ok(st) => PoolStats {
            acquires: st.acquires,
            hits: st.hits,
            returns: st.returns,
            retained: st.len,
            retained_bytes: st.retained_bytes,
            dropped_oversize: st.dropped_oversize,
        },
        Err(_) => PoolStats::default(),
    })
    .unwrap_or_default()
}

/// Drop every buffer retained by the calling thread's pool. Counters are
/// preserved; other threads' pools are unaffected. No-op during TLS teardown.
pub fn clear_buffer_pool() {
    let _ = POOL.try_with(|cell| {
        if let Ok(mut st) = cell.try_borrow_mut() {
            for i in 0..st.len {
                st.slots[i] = None;
            }
            st.len = 0;
            st.retained_bytes = 0;
        }
    });
}
