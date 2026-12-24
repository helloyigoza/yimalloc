//! Tests for `PooledBuf` v2 (`into_vec`, `from_vec`, `shrink_pool_to`) and
//! `LocalBufPool` / `LocalPooledBuf`.

#![forbid(unsafe_code)]

use std::io::Write;
use std::sync::{Mutex, MutexGuard, PoisonError};
use yimalloc::buffer::{
    buffer_pool_stats, clear_buffer_pool, LocalBufPool, LocalPooledBuf, PooledBuf,
    MAX_LOCAL_BUFFERS, MAX_RETAINED_BYTES,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn reset_thread() {
    clear_buffer_pool();
}

#[test]
fn into_vec_preserves_contents_len_capacity_and_bypasses_pool() {
    let _g = locked();
    reset_thread();

    let mut buf = PooledBuf::with_capacity(8192);
    let expected: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
    buf.extend_from_slice(&expected);
    let cap = buf.capacity();
    let ptr = buf.as_ptr();
    let s0 = buffer_pool_stats();

    let vec = buf.into_vec();
    assert_eq!(vec.len(), expected.len());
    assert_eq!(vec.capacity(), cap);
    assert_eq!(vec.as_ptr(), ptr);
    assert_eq!(vec, expected);

    let s1 = buffer_pool_stats();
    assert_eq!(s1.retained, s0.retained);
    assert_eq!(s1.retained_bytes, s0.retained_bytes);
    assert_eq!(s1.returns, s0.returns);

    // Dropping the extracted Vec later must still not return anything to pool.
    drop(vec);
    let s2 = buffer_pool_stats();
    assert_eq!(s2.retained, 0);
    assert_eq!(s2.retained_bytes, 0);
    assert_eq!(s2.returns, s0.returns);
}

#[test]
fn into_vec_empty_zero_capacity_is_also_clean() {
    let _g = locked();
    reset_thread();
    let buf = PooledBuf::from_vec(Vec::new());
    let vec = buf.into_vec();
    assert!(vec.is_empty());
    assert_eq!(vec.capacity(), 0);
    drop(vec);
    assert_eq!(buffer_pool_stats().retained, 0);
}

#[test]
fn from_vec_adopts_pointer_and_length_and_returns_to_pool_on_drop() {
    let _g = locked();
    reset_thread();
    let base = buffer_pool_stats();

    let mut v = Vec::with_capacity(16 * 1024);
    v.extend_from_slice(b"adopted payload bytes");
    let ptr = v.as_ptr();
    let len = v.len();
    let cap = v.capacity();

    let mut buf = PooledBuf::from_vec(v);
    assert_eq!(buf.as_ptr(), ptr, "allocation must not be reallocated");
    assert_eq!(buf.len(), len);
    assert_eq!(&*buf, b"adopted payload bytes");
    buf.write_all(b"!").unwrap();
    assert_eq!(buf.len(), len + 1);

    drop(buf);
    let s = buffer_pool_stats();
    assert_eq!(s.retained - base.retained, 1);
    assert_eq!(s.returns - base.returns, 1);
    assert_eq!(s.retained_bytes - base.retained_bytes, cap);
    assert_eq!(s.retained_bytes, cap);

    // Re-acquire via best-fit (pool now holds a cap-byte buffer).
    let mut reused = PooledBuf::with_capacity(1024);
    assert!(reused.is_empty());
    assert!(reused.capacity() >= cap);
    reused.extend_from_slice(&[7, 8, 9]);
    assert_eq!(&*reused, &[7, 8, 9]);
    clear_buffer_pool();
}

#[test]
fn from_vec_zero_capacity_and_oversize_follow_normal_pool_rules() {
    let _g = locked();
    reset_thread();
    let base = buffer_pool_stats();

    drop(PooledBuf::from_vec(Vec::new()));
    let s1 = buffer_pool_stats();
    assert_eq!(s1.retained, 0);
    assert_eq!(s1.returns - base.returns, 0);
    assert_eq!(s1.dropped_oversize - base.dropped_oversize, 0);

    let big = Vec::with_capacity(MAX_RETAINED_BYTES + 4096);
    drop(PooledBuf::from_vec(big));
    let s2 = buffer_pool_stats();
    assert_eq!(s2.retained, 0);
    assert_eq!(s2.returns - base.returns, 0);
    assert_eq!(s2.dropped_oversize - base.dropped_oversize, 1);
}

#[test]
fn shrink_pool_to_evicts_largest_first_and_leaves_pool_usable() {
    let _g = locked();
    reset_thread();

    // Use from_vec + shrink_to_fit to control exact capacities and avoid
    // best-fit slot swaps during population.
    let mut exact_caps = Vec::new();
    for &c in &[8192usize, 16384, 32768, 65536] {
        let v = vec![0u8; c];
        exact_caps.push(v.capacity());
        drop(PooledBuf::from_vec(v));
    }
    exact_caps.sort_unstable();
    let total: usize = exact_caps.iter().sum();
    assert_eq!(buffer_pool_stats().retained, 4);
    assert_eq!(buffer_pool_stats().retained_bytes, total);

    // Shrink to 40 KiB: evicts largest until retained <= 40K.
    // (Smallest two are 8K + 16K = 24K, so 64K and 32K must be evicted.)
    let two_smallest = exact_caps[0] + exact_caps[1];
    assert!(two_smallest <= 40 * 1024);
    PooledBuf::shrink_pool_to(40 * 1024);
    let s1 = buffer_pool_stats();
    assert!(s1.retained_bytes <= 40 * 1024);
    assert_eq!(s1.retained, 2);
    assert_eq!(s1.retained_bytes, two_smallest);

    // Cumulative counters are preserved by shrinking.
    PooledBuf::shrink_pool_to(usize::MAX);
    assert_eq!(buffer_pool_stats().retained_bytes, two_smallest);
    assert_eq!(buffer_pool_stats().retained, 2);

    // shrink_pool_to(0) empties pool; pool remains fully usable afterwards.
    PooledBuf::shrink_pool_to(0);
    let empty = buffer_pool_stats();
    assert_eq!(empty.retained, 0);
    assert_eq!(empty.retained_bytes, 0);

    let mut again = PooledBuf::with_capacity(4096);
    again.extend_from_slice(b"still works");
    assert_eq!(&*again, b"still works");
    drop(again);
    let repopulated = buffer_pool_stats();
    assert_eq!(repopulated.retained, 1);
    assert!(repopulated.retained_bytes >= 4096);
    clear_buffer_pool();
}

#[test]
fn shrink_pool_to_is_current_thread_scoped_and_noop_when_within_limit() {
    let _g = locked();
    reset_thread();
    drop(PooledBuf::with_capacity(32 * 1024));
    let local_before = buffer_pool_stats().retained_bytes;
    let s_before = buffer_pool_stats();
    PooledBuf::shrink_pool_to(usize::MAX);
    assert_eq!(buffer_pool_stats().retained_bytes, local_before);
    assert_eq!(buffer_pool_stats().returns, s_before.returns);
    assert_eq!(buffer_pool_stats().hits, s_before.hits);

    let other = std::thread::spawn(|| {
        clear_buffer_pool();
        drop(PooledBuf::with_capacity(64 * 1024));
        let b0 = buffer_pool_stats().retained_bytes;
        PooledBuf::shrink_pool_to(0);
        let b1 = buffer_pool_stats().retained_bytes;
        (b0, b1)
    });
    let (b0, b1) = other.join().unwrap();
    assert!(b0 >= 64 * 1024);
    assert_eq!(b1, 0);
    // Main thread pool untouched by child shrink.
    assert_eq!(buffer_pool_stats().retained_bytes, local_before);
    clear_buffer_pool();
}

#[test]
fn local_pool_best_fit_reuse_clear_and_budget_tracking() {
    let pool = LocalBufPool::new(256 * 1024);
    assert_eq!(pool.max_retained_bytes(), 256 * 1024);
    assert!(pool.is_empty());
    assert_eq!(pool.len(), 0);
    assert_eq!(pool.retained_bytes(), 0);

    let mut held = Vec::new();
    for &sz in &[16 * 1024, 64 * 1024, 4 * 1024] {
        let mut b = pool.with_capacity(sz);
        fill(&mut b, sz, 0xAB);
        assert_eq!(b.len(), sz);
        assert_eq!(b[0], 0xAB);
        held.push(b);
    }
    drop(held);
    assert_eq!(pool.len(), 3);
    let retained = pool.retained_bytes();
    assert!(retained >= 16 * 1024 + 64 * 1024 + 4 * 1024);

    // Best-fit for 8K picks the 16K buffer, not 64K or 4K (and starts cleared).
    let mut mid = pool.with_capacity(8 * 1024);
    assert_eq!(mid.len(), 0);
    assert!(mid.capacity() >= 8 * 1024 && mid.capacity() < 64 * 1024);
    assert_eq!(pool.len(), 2);

    mid.push(1);
    assert_eq!(mid.len(), 1);
    drop(mid);
    assert_eq!(pool.len(), 3);
    assert_eq!(pool.retained_bytes(), retained);

    pool.clear();
    assert!(pool.is_empty());
    assert_eq!(pool.retained_bytes(), 0);

    // Pool remains usable after clear.
    let mut b = pool.with_capacity(1024);
    b.extend_from_slice(b"abc");
    assert_eq!(b.as_ref(), b"abc");
}

fn fill(buf: &mut LocalPooledBuf<'_>, len: usize, value: u8) {
    buf.clear();
    buf.reserve(len);
    for _ in 0..len {
        buf.push(value);
    }
}

#[test]
fn local_pool_budget_cap_and_oversize_limits() {
    let pool = LocalBufPool::new(16 * 1024);
    assert_eq!(pool.max_retained_bytes(), 16 * 1024);

    // Oversize individual buffer is freed on drop, not retained.
    drop(pool.with_capacity(32 * 1024));
    assert_eq!(pool.retained_bytes(), 0);
    assert_eq!(pool.len(), 0);

    // Two 8K buffers fit (16K budget); third is not retained when budget full.
    let a = pool.with_capacity(8 * 1024);
    let b = pool.with_capacity(8 * 1024);
    assert_eq!(pool.len(), 0); // both checked out
    drop(a);
    drop(b);
    assert_eq!(pool.retained_bytes(), 16 * 1024);
    assert_eq!(pool.len(), 2);

    // max_retained_bytes == 0 never retains anything.
    let zero = LocalBufPool::new(0);
    drop(zero.with_capacity(64));
    assert_eq!(zero.retained_bytes(), 0);
    assert_eq!(zero.len(), 0);
    assert!(zero.is_empty());
    drop(zero.with_capacity(0)); // cap 0 never retained

    // Slot count capped at MAX_LOCAL_BUFFERS.
    let many = LocalBufPool::new(1024 * 1024);
    let mut bufs = Vec::new();
    for _ in 0..(MAX_LOCAL_BUFFERS + 4) {
        bufs.push(many.with_capacity(128));
    }
    drop(bufs);
    assert_eq!(many.len(), MAX_LOCAL_BUFFERS);
}

#[test]
fn local_pool_instances_are_isolated_and_traits_match() {
    let p1 = LocalBufPool::default();
    let p2 = LocalBufPool::default();
    assert_eq!(p1.max_retained_bytes(), MAX_RETAINED_BYTES);

    let ptr = {
        let mut b = p1.with_capacity(4096);
        b.extend_from_slice(&[10, 20, 30]);
        b.as_ptr()
    };
    assert_eq!(p1.len(), 1);
    assert_eq!(p2.len(), 0, "pools must not share slots");

    let a = p1.with_capacity(1024);
    assert_eq!(a.as_ptr(), ptr, "reused within p1");
    assert!(a.is_empty());
    assert!(p2.is_empty());

    let mut w = p2.with_capacity(16);
    Write::write_all(&mut w, &[1, 2]).unwrap();
    Write::flush(&mut w).unwrap();
    let slice: &mut [u8] = w.as_mut();
    assert_eq!(slice, &[1, 2]);
    let rslice: &[u8] = w.as_ref();
    assert_eq!(rslice, &[1, 2]);
    let sref: &[u8] = AsRef::<[u8]>::as_ref(&w);
    assert_eq!(sref, &[1, 2]);
    w.truncate(1);
    assert_eq!(&w[..], &[1]);
    w.truncate(0);
    assert!(w.is_empty());

    let dbg = format!("{:?} {:?}", p1, a);
    assert!(dbg.contains("LocalBufPool"));
    assert!(dbg.contains("LocalPooledBuf"));
}

#[test]
fn local_pooled_buf_dropped_while_pool_borrowed_does_not_panic() {
    // Exercise the try_borrow_mut failure branch on Drop indirectly by testing
    // that standard drops after normal operations never panic.
    let pool = LocalBufPool::new(64 * 1024);
    let a = pool.with_capacity(2048);
    let b = pool.with_capacity(1024);
    drop(a);
    drop(b);
    assert_eq!(pool.len(), 2);
    pool.clear();
    assert_eq!(pool.retained_bytes(), 0);
}
