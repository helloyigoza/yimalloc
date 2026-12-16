//! Safe buffer pool API tests (`yimalloc::buffer`).

use std::io::Write;
use std::sync::{Mutex, MutexGuard, PoisonError};
use yimalloc::buffer::{
    buffer_pool_stats, clear_buffer_pool, PoolStats, PooledBuf, MAX_POOLED_BUFFERS,
    MAX_RETAINED_BYTES,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn reset_thread() -> PoolStats {
    clear_buffer_pool();
    buffer_pool_stats()
}

#[test]
fn acquire_drop_reuses_capacity_and_tracks_stats() {
    let _g = locked();
    let base = reset_thread();

    let mut a = PooledBuf::with_capacity(4096);
    assert!(a.capacity() >= 4096);
    assert!(a.is_empty());
    a.extend_from_slice(b"payload");
    let cap = a.capacity();

    let s1 = buffer_pool_stats();
    assert_eq!(s1.acquires - base.acquires, 1);
    assert_eq!(s1.hits - base.hits, 0);
    assert_eq!(s1.retained, 0);

    drop(a);
    let s2 = buffer_pool_stats();
    assert_eq!(s2.returns - base.returns, 1);
    assert_eq!(s2.retained, 1);
    assert!(s2.retained_bytes >= cap);

    let b = PooledBuf::new();
    let s3 = buffer_pool_stats();
    assert_eq!(s3.acquires - base.acquires, 2);
    assert_eq!(s3.hits - base.hits, 1);
    assert_eq!(s3.retained, 0);
    assert_eq!(s3.retained_bytes, 0);
    assert_eq!(b.capacity(), cap, "reused buffer must keep its capacity");
    assert!(b.is_empty(), "reused buffer must be cleared");

    drop(b);
    assert_eq!(buffer_pool_stats().retained, 1);
    clear_buffer_pool();
    let s4 = buffer_pool_stats();
    assert_eq!(s4.retained, 0);
    assert_eq!(s4.retained_bytes, 0);
    // Counters are cumulative and survive clear_buffer_pool (both drops of
    // retained-capacity buffers were counted).
    assert_eq!(s4.returns - base.returns, 2);
}

#[test]
fn caps_drop_oversize_and_pool_full() {
    let _g = locked();
    let base = reset_thread();

    // Capacity strictly above MAX_RETAINED_BYTES is never pooled.
    let over = PooledBuf::with_capacity(MAX_RETAINED_BYTES + 1);
    assert!(over.capacity() > MAX_RETAINED_BYTES);
    drop(over);
    let s1 = buffer_pool_stats();
    assert_eq!(s1.dropped_oversize - base.dropped_oversize, 1);
    assert_eq!(s1.returns - base.returns, 0);
    assert_eq!(s1.retained, 0);

    // Create the overflow candidate while the pool is still empty, then fill
    // the pool with MAX_POOLED_BUFFERS buffers and drop the extra one when the
    // pool is full; it must be dropped without being counted as oversize.
    let extra = PooledBuf::with_capacity(1024);
    let mut bufs = Vec::new();
    for _ in 0..MAX_POOLED_BUFFERS {
        bufs.push(PooledBuf::with_capacity(1024));
    }
    for b in bufs {
        drop(b);
    }
    let s2 = buffer_pool_stats();
    assert_eq!(s2.retained, MAX_POOLED_BUFFERS);
    assert_eq!(s2.returns - base.returns, MAX_POOLED_BUFFERS as u64);
    assert!(s2.retained_bytes >= MAX_POOLED_BUFFERS * 1024);

    drop(extra);
    let s3 = buffer_pool_stats();
    assert_eq!(s3.retained, MAX_POOLED_BUFFERS);
    assert_eq!(s3.returns - base.returns, MAX_POOLED_BUFFERS as u64);
    assert_eq!(s3.dropped_oversize - base.dropped_oversize, 1);

    clear_buffer_pool();
    let s4 = buffer_pool_stats();
    assert_eq!(s4.retained, 0);
    assert_eq!(s4.retained_bytes, 0);
}

#[test]
fn write_deref_truncate_and_default() {
    let _g = locked();
    reset_thread();

    let mut b = PooledBuf::default();
    write!(&mut b, "hello {}", 42).unwrap();
    b.write_all(b"!").unwrap();
    assert_eq!(b.as_slice(), b"hello 42!");
    assert_eq!(&*b, b"hello 42!");
    assert_eq!(b.as_ref(), b"hello 42!".as_slice());
    assert_eq!(b.len(), 9);

    b.push(b'?');
    assert_eq!(b.len(), 10);
    b.truncate(8);
    assert_eq!(b.as_slice(), b"hello 42");
    b.truncate(100);
    assert_eq!(b.as_slice(), b"hello 42");

    // DerefMut and as_mut_slice observe the same bytes.
    b[0] = b'H';
    assert_eq!(&*b, b"Hello 42");
    b.as_mut_slice()[7] = b'!';
    assert_eq!(&*b, b"Hello 4!");

    let mut target = PooledBuf::new();
    target.extend_from_slice(b"abc");
    // AsMut<[u8]> is usable through a generic bound.
    let s: &mut [u8] = target.as_mut();
    s[1] = b'B';
    assert_eq!(target.as_slice(), b"aBc");

    let cap = target.capacity().max(1);
    target.reserve(128);
    assert!(target.capacity() >= 128);
    assert!(target.capacity() >= cap);
    target.clear();
    assert!(target.is_empty());
    assert!(target.capacity() >= 128);

    let rendered = format!("{target:?}");
    assert!(rendered.contains("PooledBuf"), "{rendered}");
    assert!(b.write(b"xyz").unwrap() == 3);
    assert_eq!(&*b, b"Hello 4!xyz");
    b.flush().unwrap();
}

#[test]
fn thread_isolation_and_send_drop_on_other_thread() {
    let _g = locked();
    let base = reset_thread();

    // Park one buffer in the main test thread's pool.
    let main_buf = PooledBuf::with_capacity(8192);
    let main_cap = main_buf.capacity();
    drop(main_buf);
    let main_before = buffer_pool_stats();
    assert_eq!(main_before.retained, 1);
    assert!(main_before.retained_bytes >= main_cap);

    // A fresh thread has its own empty pool and stats.
    let thread_stats = std::thread::spawn(|| {
        let b = buffer_pool_stats();
        assert_eq!(b.acquires, 0);
        assert_eq!(b.hits, 0);
        assert_eq!(b.returns, 0);
        assert_eq!(b.retained, 0);
        assert_eq!(b.retained_bytes, 0);
        let mut buf = PooledBuf::with_capacity(2048);
        assert!(buf.capacity() >= 2048);
        assert_eq!(buffer_pool_stats().acquires, 1);
        assert_eq!(buffer_pool_stats().hits, 0);
        buf.extend_from_slice(b"thread-local");
        drop(buf);
        let after = buffer_pool_stats();
        assert_eq!(after.returns, 1);
        assert_eq!(after.retained, 1);
        assert!(after.retained_bytes >= 2048);
        after
    })
    .join()
    .unwrap();
    assert_eq!(thread_stats.retained, 1);

    // Main thread's pool was not touched by the other thread.
    let main_after = buffer_pool_stats();
    assert_eq!(main_after.retained, 1);
    assert_eq!(main_after.retained_bytes, main_before.retained_bytes);
    assert_eq!(main_after.returns, main_before.returns);
    assert_eq!(main_after.hits, main_before.hits);

    let reused = PooledBuf::new();
    assert!(reused.capacity() >= main_cap);
    assert_eq!(buffer_pool_stats().hits - base.hits, 1);
    drop(reused);

    // Sending a live buffer to another thread and dropping it there returns it
    // to that thread's pool, not the origin's.
    let moved = PooledBuf::with_capacity(3000);
    let moved_cap = moved.capacity();
    let handle = std::thread::spawn(move || {
        let before = buffer_pool_stats();
        let mut moved = moved;
        moved.extend_from_slice(b"moved");
        drop(moved);
        let after = buffer_pool_stats();
        assert_eq!(after.returns - before.returns, 1);
        assert_eq!(after.retained, before.retained + 1);
        assert!(after.retained_bytes >= moved_cap);
        clear_buffer_pool();
    });
    handle.join().unwrap();
    // `moved` was acquired from the main pool and dropped on the other thread,
    // so it must not return to the main thread's pool.
    assert_eq!(buffer_pool_stats().retained, 0);
    clear_buffer_pool();
}

#[test]
fn panic_unwind_drop_returns_buffer() {
    let _g = locked();
    let base = reset_thread();

    let result = std::panic::catch_unwind(|| {
        let mut b = PooledBuf::with_capacity(2048);
        b.extend_from_slice(b"boom");
        panic!("intentional unwind");
    });
    assert!(result.is_err());
    let after = buffer_pool_stats();
    assert_eq!(after.returns - base.returns, 1);
    assert_eq!(after.retained, 1);
    assert!(after.retained_bytes >= 2048);

    let reused = PooledBuf::new();
    assert!(reused.capacity() >= 2048);
    assert!(reused.is_empty());
    drop(reused);
    clear_buffer_pool();
}
