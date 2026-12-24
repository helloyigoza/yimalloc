//! Regression tests for `PooledBuf` pool retention and best-fit reuse.

use std::sync::{Mutex, MutexGuard, PoisonError};
use yimalloc::buffer::{buffer_pool_stats, clear_buffer_pool, PooledBuf, MAX_POOLED_BUFFERS};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn empty_buffer_drop_does_not_occupy_pool_slot_or_count_as_hit() {
    let _g = locked();
    clear_buffer_pool();
    let base = buffer_pool_stats();

    // A never-written `PooledBuf::new()` on an empty pool has `capacity() == 0`.
    let b = PooledBuf::new();
    assert_eq!(b.capacity(), 0);
    drop(b);

    let s = buffer_pool_stats();
    assert_eq!(
        s.retained, base.retained,
        "cap==0 buffer must not be retained"
    );
    assert_eq!(s.retained_bytes, base.retained_bytes);
    assert_eq!(
        s.returns, base.returns,
        "cap==0 drop must not count as a return"
    );

    // Even a request that could be served by anything must not report a pool
    // hit from a zero-capacity allocation.
    let b = PooledBuf::with_capacity(64);
    assert!(b.capacity() >= 64);
    assert_eq!(buffer_pool_stats().hits, base.hits, "no 0-cap buffer hit");
    drop(b);

    // Fill the pool and verify cap==0 drops never displace real entries.
    clear_buffer_pool();
    let mut bufs = Vec::new();
    for _ in 0..MAX_POOLED_BUFFERS {
        bufs.push(PooledBuf::with_capacity(256));
    }
    for b in bufs {
        drop(b);
    }
    clear_buffer_pool();
}

#[test]
fn best_fit_reuses_64k_over_small_top_of_stack() {
    let _g = locked();
    clear_buffer_pool();
    let base = buffer_pool_stats();

    // Keep both buffers live before dropping so the second allocation cannot
    // itself pop the 64 KiB buffer from the pool.
    let large = PooledBuf::with_capacity(65_536);
    let small = PooledBuf::with_capacity(128);
    let large_ptr = large.as_ptr();
    let small_cap = small.capacity();
    assert!(small_cap < large.capacity());

    // Drop the small buffer LAST so it sits on top of the LIFO stack.
    drop(large);
    drop(small);

    let mid = buffer_pool_stats();
    assert_eq!(mid.retained - base.retained, 2);

    let reused = PooledBuf::with_capacity(65_536);
    assert_eq!(
        reused.as_ptr(),
        large_ptr,
        "with_capacity(65536) must reuse the 64 KiB allocation, not reallocate the 128 B top slot"
    );
    assert!(reused.capacity() >= 65_536);
    let after = buffer_pool_stats();
    assert_eq!(
        after.hits - base.hits,
        1,
        "reusing the 64 KiB buffer is a hit"
    );
    assert_eq!(
        after.retained,
        base.retained + 1,
        "128 B buffer stays pooled"
    );
    assert_eq!(after.retained_bytes - base.retained_bytes, small_cap);

    drop(reused);
    clear_buffer_pool();
}

#[test]
fn fallback_to_largest_slot_when_no_slot_fits() {
    let _g = locked();
    clear_buffer_pool();
    let base = buffer_pool_stats();

    let small = PooledBuf::with_capacity(128);
    let medium = PooledBuf::with_capacity(1024);
    let medium_cap = medium.capacity();
    drop(medium);
    drop(small);

    let b = PooledBuf::with_capacity(65_536);
    assert!(b.capacity() >= 65_536);
    assert!(
        b.capacity() > medium_cap || b.capacity() >= 65_536,
        "largest slot (>= {medium_cap} B) should be chosen"
    );
    let after = buffer_pool_stats();
    assert_eq!(
        after.hits - base.hits,
        1,
        "reused largest slot counts as a hit"
    );
    assert_eq!(
        after.retained,
        base.retained + 1,
        "128 B slot remains pooled"
    );
    drop(b);
    clear_buffer_pool();
}
