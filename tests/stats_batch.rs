//! `stats` v2 batched-counter contract tests: exact visibility after thread
//! exit/join, bounded cross-thread drift while a worker is still alive, and
//! epoch-safe `reset_stats()`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use yimalloc::{benchmark_alloc, benchmark_dealloc, heap_stats, reset_stats};

static STATS_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> std::sync::MutexGuard<'static, ()> {
    STATS_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn worker_thread_exit_flushes_unflushed_batch_exactly() {
    if !yimalloc::stats_enabled() {
        return;
    }
    let _guard = locked();
    reset_stats();
    // Keep pre-reset blocks out of the window: no live blocks held across reset.
    let base = heap_stats();
    assert_eq!(base.live_bytes, 0);

    let handle = std::thread::spawn(|| {
        let mut ptrs = Vec::new();
        // 30 ops is below the 64-op flush batch, so nothing has flushed yet.
        for _ in 0..30 {
            let p = benchmark_alloc(128, 16);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        // Worker is still alive with unflushed deltas.
        let local = heap_stats();
        assert_eq!(local.total_allocated, 30);
        assert_eq!(local.live_allocations, 30);
        assert_eq!(local.live_bytes, 30 * 128);
        for p in ptrs {
            unsafe { benchmark_dealloc(p, 128, 16) };
        }
    });
    handle.join().expect("worker joins cleanly");

    let after = heap_stats();
    assert_eq!(after.total_allocated, 30);
    assert_eq!(after.total_deallocated, 30);
    assert_eq!(after.live_bytes, 0);
    assert_eq!(after.live_allocations, 0);
    reset_stats();
}

#[test]
fn concurrent_live_worker_visibility_is_bounded_and_join_is_exact() {
    if !yimalloc::stats_enabled() {
        return;
    }
    let _guard = locked();
    reset_stats();

    let done = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));

    let d = Arc::clone(&done);
    let r = Arc::clone(&release);
    let handle = std::thread::spawn(move || {
        // 100 < 64? No: 100 triggers one 64-op flush (or byte flush), leaving
        // <64 buffered ops; choose 50 ops of 64 B (3.2 KiB) so neither batch
        // threshold (64 ops or 64 KiB net bytes) is reached while live.
        let mut ptrs = Vec::new();
        for _ in 0..50 {
            let p = benchmark_alloc(64, 16);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        d.store(true, Ordering::SeqCst);
        while !r.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        for p in ptrs {
            unsafe { benchmark_dealloc(p, 64, 16) };
        }
    });

    while !done.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let while_live = heap_stats();
    // Main thread sees none (or at most a tiny in-flight sliver) of the worker's
    // unflushed deltas; drift is bounded by one batch of 64 ops / 64 KiB.
    assert!(
        while_live.total_allocated <= 64,
        "unflushed worker deltas leaked before batch threshold: {while_live:?}"
    );
    assert!(
        while_live.live_bytes <= 64 * 1024,
        "unflushed worker live_bytes exceed batch bound: {while_live:?}"
    );

    release.store(true, Ordering::SeqCst);
    handle.join().unwrap();
    let after = heap_stats();
    assert_eq!(after.total_allocated, 50);
    assert_eq!(after.total_deallocated, 50);
    assert_eq!(after.live_bytes, 0);
    assert_eq!(after.live_allocations, 0);
    reset_stats();
}

#[test]
fn reset_stats_discards_unflushed_pre_reset_deltas_on_other_threads() {
    if !yimalloc::stats_enabled() {
        return;
    }
    let _guard = locked();
    reset_stats();

    let (tx, rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        // Buffer 20 allocations (well below batch thresholds) and hold them.
        let mut ptrs = Vec::new();
        for _ in 0..20 {
            let p = benchmark_alloc(256, 16);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        tx.send(()).unwrap();
        go_rx.recv().unwrap();
        // Free them AFTER reset: the pre-reset local net live deltas must have
        // been dropped on epoch change so the worker's local net flow is clean.
        for p in ptrs {
            unsafe { benchmark_dealloc(p, 256, 16) };
        }
    });

    rx.recv().unwrap();
    reset_stats();
    go_tx.send(()).unwrap();
    handle.join().unwrap();

    let s = heap_stats();
    assert_eq!(s.total_allocated, 0, "pre-reset allocs leaked: {s:?}");
    assert_eq!(s.total_deallocated, 20);
    // Documented reset_stats contract: resetting while blocks are still live
    // makes their later deallocation subtract from the reset baseline.
    assert_eq!(s.live_bytes as i64, -20 * 256);
    // Once quiescent and balanced, reset restores exact zero gauges.
    reset_stats();
    assert_eq!(heap_stats().live_bytes, 0);
}

#[test]
fn concurrent_churn_with_periodic_resets_leaves_no_stale_totals() {
    if !yimalloc::stats_enabled() {
        return;
    }
    let _guard = locked();
    reset_stats();

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let stop = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            let mut live = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..64 {
                    let p = benchmark_alloc(128, 16);
                    assert!(!p.is_null());
                    live.push(p);
                }
                for p in live.drain(..) {
                    unsafe { benchmark_dealloc(p, 128, 16) };
                }
            }
        }));
    }
    for _ in 0..25 {
        reset_stats();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    stop.store(true, Ordering::SeqCst);
    for h in handles {
        h.join().unwrap();
    }

    // Once quiescent and reset, counters are clean and subsequent balanced
    // churn matches exact counts.
    reset_stats();
    for _ in 0..100 {
        let p = benchmark_alloc(64, 16);
        assert!(!p.is_null());
        unsafe { benchmark_dealloc(p, 64, 16) };
    }
    let s = heap_stats();
    assert_eq!(s.total_allocated, 100);
    assert_eq!(s.total_deallocated, 100);
    assert_eq!(s.live_bytes, 0);
    assert_eq!(s.live_allocations, 0);
}
