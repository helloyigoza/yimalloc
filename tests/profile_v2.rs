#![cfg(feature = "profile")]

//! `profile` v2 tests: global epoch `reset_profile()` across live threads and
//! dependency-free `Display` / `write_tsv` report formatters.

use std::sync::{Mutex, PoisonError};
use yimalloc::profile::{
    flush_profile_thread, heap_histogram, reset_profile, size_bucket, snapshot_profile,
};
use yimalloc::{benchmark_alloc, benchmark_dealloc};

static TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn epoch_reset_invalidates_other_live_threads_unflushed_locals() {
    let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    reset_profile();

    let b64 = size_bucket(64);
    let b512 = size_bucket(512);
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let ready = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));

    let r = Arc::clone(&ready);
    let g = Arc::clone(&go);
    let worker = std::thread::spawn(move || {
        // Pre-reset: 50 allocations of 64 B (unflushed in worker TLS).
        let mut pre = Vec::new();
        for _ in 0..50 {
            let p = benchmark_alloc(64, 16);
            assert!(!p.is_null());
            pre.push(p);
        }
        // Flush once to put some pre-reset counts in globals too, then buffer
        // another 30 unflushed pre-reset allocations.
        flush_profile_thread();
        for _ in 0..30 {
            let p = benchmark_alloc(64, 16);
            assert!(!p.is_null());
            pre.push(p);
        }
        r.store(true, Ordering::SeqCst);
        while !g.load(Ordering::SeqCst) {
            std::hint::spin_loop();
        }

        // Post-reset: allocate and immediately free 7 blocks of 512 B.
        // These touch local profile and must run under the new epoch.
        for _ in 0..7 {
            let p = benchmark_alloc(512, 16);
            assert!(!p.is_null());
            unsafe { benchmark_dealloc(p, 512, 16) };
        }
        flush_profile_thread();

        // Clean up pre-reset blocks (their frees WILL be counted post-reset
        // because frees after reset are post-reset events — so measure the
        // 512 B bucket which has no pre-reset traffic).
        for p in pre {
            unsafe { benchmark_dealloc(p, 64, 16) };
        }
    });

    while !ready.load(Ordering::SeqCst) {
        std::hint::spin_loop();
    }
    // Main thread resets while worker is still alive with unflushed locals.
    reset_profile();
    go.store(true, Ordering::SeqCst);
    worker.join().unwrap();

    let snap = snapshot_profile();
    let h = snap.histogram;
    // Pre-reset 80 allocs of 64 B (50 flushed + 30 unflushed) must NOT appear.
    assert_eq!(
        h.alloc_counts[b64], 0,
        "pre-reset worker allocs leaked into post-reset counts: {}",
        h.alloc_counts[b64]
    );
    // 7 post-reset allocs of 512 B (committed explicitly by worker).
    assert_eq!(h.alloc_counts[b512], 7);
    assert_eq!(h.alloc_bytes[b512], 7 * 512);
    reset_profile();
}

#[test]
fn eight_thread_churn_and_concurrent_resets_converge() {
    let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    reset_profile();

    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = std::sync::Arc::new(std::sync::Mutex::new(go_rx));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let rx = std::sync::Arc::clone(&go_rx);
        handles.push(std::thread::spawn(move || {
            rx.lock().unwrap().recv().ok();
            let mut ptrs = Vec::new();
            for i in 0..500 {
                let size = 32 + (i % 8) * 16;
                let p = benchmark_alloc(size, 16);
                assert!(!p.is_null());
                ptrs.push((p, size));
                if ptrs.len() > 32 {
                    let (q, s) = ptrs.swap_remove(0);
                    unsafe { benchmark_dealloc(q, s, 16) };
                }
            }
            for (p, s) in ptrs {
                unsafe { benchmark_dealloc(p, s, 16) };
            }
            flush_profile_thread();
        }));
    }
    for _ in 0..8 {
        go_tx.send(()).unwrap();
    }

    for _ in 0..20 {
        reset_profile();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    for h in handles {
        h.join().unwrap();
    }

    // After quiescent reset + single-thread known workload, counts are exact.
    reset_profile();
    for _ in 0..12 {
        let p = benchmark_alloc(96, 16);
        assert!(!p.is_null());
        unsafe { benchmark_dealloc(p, 96, 16) };
    }
    let h = heap_histogram();
    let b96 = size_bucket(96);
    assert_eq!(h.alloc_counts[b96], 12);
    assert_eq!(h.dealloc_counts[b96], 12);
    reset_profile();
}

#[test]
fn format_summary_display_and_write_tsv_render_nonzero_metrics() {
    let _g = TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    reset_profile();

    // Generate mixed traffic across several size classes, including big
    // sizes that hit large cache / large bin / huge cache slow counters.
    let mut live = Vec::new();
    for _ in 0..300 {
        for &sz in &[17usize, 24, 32, 33, 64, 96, 128, 256, 1024] {
            let p = benchmark_alloc(sz, 16);
            assert!(!p.is_null());
            live.push((p, sz));
        }
    }
    // Large objects (>16 KiB) exercise large/huge cache and bin counters.
    for _ in 0..64 {
        let p = benchmark_alloc(128 * 1024, 16);
        assert!(!p.is_null());
        unsafe { benchmark_dealloc(p, 128 * 1024, 16) };
    }
    for (p, sz) in live.drain(..) {
        unsafe { benchmark_dealloc(p, sz, 16) };
    }
    flush_profile_thread();

    let snap = snapshot_profile();
    let summary = snap.format_summary();
    assert_eq!(
        summary,
        format!("{snap}"),
        "Display must match format_summary"
    );
    let hist_summary = snap.histogram.format_summary();
    assert!(snap.format_summary().contains(&hist_summary));
    for needle in [
        "totals",
        "alloc_count",
        "realloc_count",
        "internal_frag",
        "rates",
        "large_cache_hit_rate",
        "large_bin_hit_rate",
        "huge_cache_hit_rate",
        "refills_per_1k_allocs",
        "central_locks_per_1k_allocs",
        "alloc_slow_rate",
        "top size classes",
        "slow counters",
        "diagnostics",
        "threads_committed",
    ] {
        assert!(
            summary.contains(needle),
            "summary missing '{needle}':\n{summary}"
        );
    }
    // Byte-range labels (e.g. "17..=32 B" and "16 B") must appear in top classes.
    assert!(summary.contains("..="), "range label missing:\n{summary}");

    let mut tsv = Vec::new();
    snap.write_tsv(&mut tsv).expect("write_tsv succeeds");
    let tsv_str = String::from_utf8(tsv).unwrap();
    let mut lines = tsv_str.lines();
    assert_eq!(lines.next(), Some("section\tmetric\tvalue"));
    let mut total_rows = 0;
    let mut rate_rows = 0;
    let mut bucket_rows = 0;
    let mut slow_rows = 0;
    for line in lines {
        let parts: Vec<&str> = line.split('\t').collect();
        assert_eq!(parts.len(), 3, "malformed TSV row: {line}");
        assert!(!parts[1].contains(' '));
        assert!(
            parts[2].parse::<u64>().is_ok() || parts[2].parse::<f64>().is_ok(),
            "non-numeric TSV value: {line}"
        );
        match parts[0] {
            "total" => total_rows += 1,
            "rate" => rate_rows += 1,
            "bucket" => bucket_rows += 1,
            "slow" => slow_rows += 1,
            _ => {}
        }
    }
    assert_eq!(total_rows, 11);
    assert_eq!(rate_rows, 7);
    assert_eq!(bucket_rows, 4 * yimalloc::profile::PROFILE_SIZE_BUCKETS);
    assert_eq!(slow_rows, snap.histogram.slow.as_pairs().len());
    assert!(total_rows + rate_rows + bucket_rows > 0);

    // Default (zero) histogram must not divide by zero or panic.
    let zero = snapshot_profile();
    let _ = zero.format_summary();
    let mut zero_tsv = Vec::new();
    zero.write_tsv(&mut zero_tsv).unwrap();

    reset_profile();
}
