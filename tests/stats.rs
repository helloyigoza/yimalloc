//! Statistics contract: monotonic totals, live_bytes returns to baseline after
//! balanced churn, reset_stats works.
//!
//! All assertions are scoped to `yimalloc::with_allocator`, because integration
//! binaries may or may not install the crate as the process-wide allocator.

use std::sync::{Mutex, MutexGuard, PoisonError};
use yimalloc::{benchmark_alloc, benchmark_dealloc, heap_stats, reset_stats};

// All tests in this binary share global heap counters; serialise them so
// `reset_stats` in one test cannot invalidate another test's accounting.
static STATS_LOCK: Mutex<()> = Mutex::new(());
fn locked() -> MutexGuard<'static, ()> {
    STATS_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn balanced_churn(rounds: usize, size: usize, align: usize) {
    for _ in 0..rounds {
        // SAFETY: pointer is freed at the end of the iteration.
        let p = benchmark_alloc(size, align);
        assert!(!p.is_null());
        // SAFETY: block has >= size writable bytes.
        unsafe { std::ptr::write_bytes(p, 0x7f, size) };
        // SAFETY: pointer allocated above.
        unsafe { benchmark_dealloc(p, size, align) };
    }
}

#[test]
fn totals_are_monotonic_and_live_returns_to_baseline() {
    // Accounting assertions only run with `--features stats`: the default
    // build compiles the counters out for speed, so they read as zero there.
    if !yimalloc::stats_enabled() {
        eprintln!("skipped: stats feature disabled");
        return;
    }
    let _guard = locked();
    yimalloc::with_allocator(|| {
        let before = heap_stats();
        balanced_churn(2000, 64, 16);
        let mid = heap_stats();
        assert!(mid.total_allocated >= before.total_allocated + 2000);
        assert!(mid.total_deallocated >= before.total_deallocated + 2000);
        assert!(mid.total_allocated >= mid.total_deallocated);
        balanced_churn(2000, 1024, 64);
        let after = heap_stats();
        assert!(after.total_allocated >= mid.total_allocated + 2000);
        assert!(after.total_deallocated >= mid.total_deallocated + 2000);
        assert_eq!(
            after.live_bytes, before.live_bytes,
            "live_bytes did not return to baseline"
        );
        assert_eq!(after.live_allocations, before.live_allocations);
    });
}

#[test]
fn reset_stats_zeroes_counters() {
    // Accounting assertions only run with `--features stats`: the default
    // build compiles the counters out for speed, so they read as zero there.
    if !yimalloc::stats_enabled() {
        eprintln!("skipped: stats feature disabled");
        return;
    }
    let _guard = locked();
    yimalloc::with_allocator(|| {
        balanced_churn(100, 128, 16);
        let before = heap_stats();
        assert!(before.total_allocated > 0 || before.total_deallocated > 0);
        reset_stats();
        let zero = heap_stats();
        assert_eq!(zero.live_bytes, 0);
        assert_eq!(zero.live_allocations, 0);
        assert_eq!(zero.total_allocated, 0);
        assert_eq!(zero.total_deallocated, 0);
        balanced_churn(10, 128, 16);
        let after = heap_stats();
        assert_eq!(after.total_allocated, 10);
        assert_eq!(after.total_deallocated, 10);
        assert_eq!(after.live_bytes, 0);
    });
}

#[test]
fn rss_helpers_are_callable() {
    let current = yimalloc::current_rss_bytes();
    let peak = yimalloc::peak_rss_bytes();
    if cfg!(any(target_os = "linux", target_os = "windows")) {
        assert!(peak > 0, "peak RSS should be positive on Linux and Windows");
        let current = current.expect("current RSS must be available on Linux and Windows");
        assert!(
            current > 0,
            "current RSS should be positive on Linux and Windows"
        );
        assert!(peak >= current, "peak RSS must be >= current RSS");
    } else if let Some(current) = current {
        assert!(peak >= current, "peak RSS must be >= current RSS");
    }
}
