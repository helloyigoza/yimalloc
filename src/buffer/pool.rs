//! `pool` submodule.
#![forbid(unsafe_code)]
#[allow(unused_imports)]
use super::*;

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

pub(super) struct PoolState {
    pub(super) slots: [Option<Vec<u8>>; MAX_POOLED_BUFFERS],
    pub(super) len: usize,
    pub(super) retained_bytes: usize,
    pub(super) acquires: u64,
    pub(super) hits: u64,
    pub(super) returns: u64,
    pub(super) dropped_oversize: u64,
}

impl PoolState {
    pub(super) const fn new() -> Self {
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
    pub(super) static POOL: RefCell<PoolState> = const { RefCell::new(PoolState::new()) };
}

/// Acquire a buffer with capacity at least `min_cap` from the thread pool.
pub(super) fn acquire(min_cap: usize) -> Vec<u8> {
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
    pub(super) buf: Vec<u8>,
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

/// Drop every buffer retained by the calling thread's pool and return the
/// total capacity in bytes that was released. Counters are preserved; other
/// threads' pools are unaffected. No-op (returns `0`) during TLS teardown.
pub fn clear_buffer_pool_bytes() -> usize {
    POOL.try_with(|cell| {
        if let Ok(mut st) = cell.try_borrow_mut() {
            let released = st.retained_bytes;
            for i in 0..st.len {
                st.slots[i] = None;
            }
            st.len = 0;
            st.retained_bytes = 0;
            released
        } else {
            0
        }
    })
    .unwrap_or(0)
}

/// Drop every buffer retained by the calling thread's pool. Counters are
/// preserved; other threads' pools are unaffected. No-op during TLS teardown.
pub fn clear_buffer_pool() {
    let _ = clear_buffer_pool_bytes();
}
