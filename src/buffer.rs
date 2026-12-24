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
                // Best-fit: smallest non-empty capacity >= `min_cap`; if none
                // suffices, the largest non-empty capacity so `reserve` (and
                // any reallocation) costs the least. Zero-capacity slots are
                // never selected over a non-empty one (and never count as hits).
                let mut best_fit: Option<(usize, usize)> = None; // (index, cap)
                let mut largest: Option<(usize, usize)> = None; // (index, cap)
                for (i, slot) in st.slots[..st.len].iter().enumerate() {
                    let Some(v) = slot.as_ref() else {
                        continue;
                    };
                    let cap = v.capacity();
                    if cap == 0 {
                        continue;
                    }
                    if cap >= min_cap && best_fit.map_or(true, |(_, bc)| cap < bc) {
                        best_fit = Some((i, cap));
                    }
                    if largest.map_or(true, |(_, lc)| cap > lc) {
                        largest = Some((i, cap));
                    }
                }
                if let Some((idx, _)) = best_fit.or(largest) {
                    st.len -= 1;
                    let last = st.len;
                    st.slots.swap(idx, last);
                    if let Some(mut v) = st.slots[last].take() {
                        st.retained_bytes = st.retained_bytes.saturating_sub(v.capacity());
                        st.hits = st.hits.wrapping_add(1);
                        v.clear();
                        return v;
                    }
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

    /// Consume the `PooledBuf` and return the underlying `Vec<u8>` directly,
    /// bypassing the thread-local pool on drop.
    ///
    /// Both the contents (length and bytes) and the allocated capacity are
    /// preserved. Once the returned `Vec<u8>` is later dropped, its allocation
    /// is freed normally rather than returned to the pool.
    ///
    /// # Examples
    ///
    /// ```
    /// use yimalloc::buffer::PooledBuf;
    ///
    /// let mut buf = PooledBuf::with_capacity(128);
    /// buf.extend_from_slice(b"hello");
    /// let cap = buf.capacity();
    /// let vec = buf.into_vec();
    /// assert_eq!(vec, b"hello");
    /// assert_eq!(vec.capacity(), cap);
    /// ```
    pub fn into_vec(mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    /// Wrap an existing `Vec<u8>` as a pooled buffer without reallocating.
    ///
    /// Ownership of the allocation moves into the `PooledBuf`. Its existing
    /// length and bytes are kept unchanged (unlike `with_capacity`, which
    /// starts empty); `Deref` and `len()` therefore expose `vec.len()` bytes.
    /// On drop the vector is offered back to the calling thread's pool under
    /// the usual retention rules (`0 < capacity() <= MAX_RETAINED_BYTES` and
    /// pool not already full); otherwise its allocation is freed.
    ///
    /// # Examples
    ///
    /// ```
    /// use yimalloc::buffer::PooledBuf;
    ///
    /// let vec = vec![1u8, 2, 3];
    /// let mut buf = PooledBuf::from_vec(vec);
    /// assert_eq!(&*buf, &[1, 2, 3]);
    /// buf.push(4);
    /// assert_eq!(&*buf, &[1, 2, 3, 4]);
    /// ```
    pub fn from_vec(vec: Vec<u8>) -> Self {
        Self { buf: vec }
    }

    /// Shrink the **calling thread's** pool so its retained capacity is at most
    /// `max_retained_bytes`, evicting the largest retained buffers first.
    ///
    /// Only the current thread's pool is inspected (other threads' pools are
    /// unaffected). Counters such as `hits`, `returns`, and `acquires` are left
    /// unchanged, while `retained` and `retained_bytes` reflect the remaining
    /// buffers. Passing `0` empties the pool completely. The pool remains fully
    /// usable afterwards, and this is a no-op during TLS teardown or re-entrant
    /// borrows.
    pub fn shrink_pool_to(max_retained_bytes: usize) {
        let _ = POOL.try_with(|cell| {
            let mut st = match cell.try_borrow_mut() {
                Ok(st) => st,
                Err(_) => return,
            };
            while st.retained_bytes > max_retained_bytes && st.len > 0 {
                let mut max_idx = 0;
                let mut max_cap = 0;
                for (i, slot) in st.slots[..st.len].iter().enumerate() {
                    let cap = slot.as_ref().map_or(0, Vec::capacity);
                    if cap >= max_cap {
                        max_cap = cap;
                        max_idx = i;
                    }
                }
                st.len -= 1;
                let last = st.len;
                st.slots.swap(max_idx, last);
                if let Some(v) = st.slots[last].take() {
                    st.retained_bytes = st.retained_bytes.saturating_sub(v.capacity());
                }
            }
        });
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
            if cap > 0 && cap <= MAX_RETAINED_BYTES && st.len < MAX_POOLED_BUFFERS {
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

/// Maximum number of buffers retained by a [`LocalBufPool`].
pub const MAX_LOCAL_BUFFERS: usize = 8;

struct LocalPoolInner {
    buffers: Vec<Vec<u8>>,
    retained_bytes: usize,
}

/// An explicit, single-owner buffer pool with bounded retention.
///
/// Unlike [`PooledBuf`] (whose pool is bound to the current thread's TLS),
/// `LocalBufPool` owns its own small set of buffers, so a pool can be tied to a
/// task, worker struct, or arena scope. Buffers checked out with
/// [`LocalBufPool::with_capacity`] borrow `&self` and always return to **this**
/// pool on drop, regardless of which thread drops them (as long as the borrow
/// is valid). A `LocalBufPool` is `!Sync` because of interior `RefCell`
/// mutability: create one per thread or wrap in a `Mutex` if shared across
/// threads (the latter defeats lock-free operation).
///
/// `max_retained_bytes` bounds both the capacity of an individual retained
/// buffer and the sum of retained capacities in the pool. All methods are
/// panic-safe (`try_borrow_mut` is used so re-entrant drops simply free the
/// buffer instead of panicking).
pub struct LocalBufPool {
    max_retained_bytes: usize,
    inner: RefCell<LocalPoolInner>,
}

impl LocalBufPool {
    /// Create an empty pool retaining at most `max_retained_bytes` bytes of
    /// capacity (and at most [`MAX_LOCAL_BUFFERS`] buffers).
    pub fn new(max_retained_bytes: usize) -> Self {
        Self {
            max_retained_bytes,
            inner: RefCell::new(LocalPoolInner {
                buffers: Vec::new(),
                retained_bytes: 0,
            }),
        }
    }

    /// Acquire a buffer with capacity for at least `capacity` bytes from this
    /// pool, or allocate a fresh `Vec<u8>` if none fits best.
    ///
    /// Best-fit selection matches [`PooledBuf`]: smallest non-zero capacity
    /// `>= capacity`, otherwise the largest available capacity (if `> 0`).
    /// Returned buffers start empty (`len() == 0`) with their capacity kept.
    pub fn with_capacity(&self, capacity: usize) -> LocalPooledBuf<'_> {
        let mut buf = match self.inner.try_borrow_mut() {
            Ok(mut inner) => {
                let mut best_fit: Option<(usize, usize)> = None;
                let mut largest: Option<(usize, usize)> = None;
                for (i, v) in inner.buffers.iter().enumerate() {
                    let cap = v.capacity();
                    if cap == 0 {
                        continue;
                    }
                    if cap >= capacity && best_fit.map_or(true, |(_, bc)| cap < bc) {
                        best_fit = Some((i, cap));
                    }
                    if largest.map_or(true, |(_, lc)| cap > lc) {
                        largest = Some((i, cap));
                    }
                }
                match best_fit.or(largest) {
                    Some((idx, _)) => {
                        let mut v = inner.buffers.swap_remove(idx);
                        inner.retained_bytes = inner.retained_bytes.saturating_sub(v.capacity());
                        v.clear();
                        v
                    }
                    None => Vec::new(),
                }
            }
            Err(_) => Vec::new(),
        };
        buf.reserve(capacity);
        LocalPooledBuf { buf, pool: self }
    }

    /// Drop all buffers currently retained by this pool. Live checked-out
    /// buffers are unaffected and may re-enter the pool on drop.
    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.try_borrow_mut() {
            inner.buffers.clear();
            inner.retained_bytes = 0;
        }
    }

    /// Total capacity in bytes currently retained by idle buffers in this pool.
    pub fn retained_bytes(&self) -> usize {
        self.inner
            .try_borrow()
            .map_or(0, |inner| inner.retained_bytes)
    }

    /// Number of idle buffers currently retained by this pool.
    pub fn len(&self) -> usize {
        self.inner
            .try_borrow()
            .map_or(0, |inner| inner.buffers.len())
    }

    /// True when no idle buffers are retained by this pool.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Maximum retained capacity budget in bytes configured for this pool.
    pub fn max_retained_bytes(&self) -> usize {
        self.max_retained_bytes
    }
}

impl Default for LocalBufPool {
    fn default() -> Self {
        Self::new(MAX_RETAINED_BYTES)
    }
}

impl fmt::Debug for LocalBufPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalBufPool")
            .field("max_retained_bytes", &self.max_retained_bytes)
            .field("len", &self.len())
            .field("retained_bytes", &self.retained_bytes())
            .finish()
    }
}

/// A byte buffer borrowed from an explicit [`LocalBufPool`].
///
/// Mirrors [`PooledBuf`] (`Deref<Target = [u8]>`, `DerefMut`, `AsRef<[u8]>`,
/// `AsMut<[u8]>`, `std::io::Write`, `Debug`, and the same inherent helpers).
/// Dropping it returns its allocation to the originating `LocalBufPool` when
/// capacity and retention budgets permit and the pool `RefCell` is not already
/// borrowed; otherwise the allocation is freed immediately without panicking.
pub struct LocalPooledBuf<'a> {
    buf: Vec<u8>,
    pool: &'a LocalBufPool,
}

impl LocalPooledBuf<'_> {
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

impl Deref for LocalPooledBuf<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.buf.as_slice()
    }
}

impl DerefMut for LocalPooledBuf<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut_slice()
    }
}

impl AsRef<[u8]> for LocalPooledBuf<'_> {
    fn as_ref(&self) -> &[u8] {
        self.buf.as_slice()
    }
}

impl AsMut<[u8]> for LocalPooledBuf<'_> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.buf.as_mut_slice()
    }
}

impl fmt::Debug for LocalPooledBuf<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalPooledBuf")
            .field("len", &self.buf.len())
            .field("capacity", &self.buf.capacity())
            .finish()
    }
}

impl io::Write for LocalPooledBuf<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LocalPooledBuf<'_> {
    fn drop(&mut self) {
        let cap = self.buf.capacity();
        if cap == 0 || cap > self.pool.max_retained_bytes {
            return;
        }
        if let Ok(mut inner) = self.pool.inner.try_borrow_mut() {
            if inner.buffers.len() < MAX_LOCAL_BUFFERS
                && inner.retained_bytes.saturating_add(cap) <= self.pool.max_retained_bytes
            {
                self.buf.clear();
                let returned = std::mem::take(&mut self.buf);
                inner.buffers.push(returned);
                inner.retained_bytes += cap;
            }
        }
    }
}
