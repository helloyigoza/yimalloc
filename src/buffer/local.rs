//! `local` submodule.
#![forbid(unsafe_code)]
#[allow(unused_imports)]
use super::*;

/// Maximum number of buffers retained by a [`LocalBufPool`].
pub const MAX_LOCAL_BUFFERS: usize = 8;

pub(super) struct LocalPoolInner {
    pub(super) buffers: Vec<Vec<u8>>,
    pub(super) retained_bytes: usize,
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
    pub(super) max_retained_bytes: usize,
    pub(super) inner: RefCell<LocalPoolInner>,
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
    pub(super) buf: Vec<u8>,
    pub(super) pool: &'a LocalBufPool,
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
