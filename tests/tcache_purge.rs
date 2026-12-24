//! Safe-API (`#![forbid(unsafe_code)]`) tests for `yimalloc::purge_current_thread()`
//! and `yimalloc::trim_current_thread(max_bytes)`.
//!
//! Uses `Yimalloc` as the process `#[global_allocator]` and only safe std types
//! (`Vec`, `Box`, threads, channels/barriers) — no `unsafe` blocks anywhere.

#![forbid(unsafe_code)]

use std::sync::{Barrier, Mutex};
use std::thread;

#[global_allocator]
static ALLOC: yimalloc::Yimalloc = yimalloc::Yimalloc;

static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Allocate and free a varied mix of small blocks plus 64 KiB blocks so that
/// small bins, spare chains, and large cache slots all hold entries.
fn fill_thread_cache(rounds: usize) {
    let sizes = [32usize, 64, 96, 256, 512, 1024, 2048, 4096, 8192];
    for r in 0..rounds {
        let mut small: Vec<Vec<u8>> = Vec::new();
        for &s in &sizes {
            for i in 0..32 {
                let mut v = vec![(i as u8) ^ (r as u8); s];
                v[0] = i as u8;
                small.push(v);
            }
        }
        drop(small);
        // Enough 64 KiB blocks to exceed the 8-slot default large cache and
        // exercise large-slot eviction too.
        let mut large: Vec<Vec<u8>> = Vec::new();
        for i in 0..16usize {
            let mut v = Vec::with_capacity(64 * 1024);
            v.resize(64 * 1024, (i & 0xFF) as u8);
            v[0] = i as u8;
            large.push(v);
        }
        drop(large);
    }
}

#[test]
fn purge_current_thread_releases_cache_and_keeps_thread_armed() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // A fresh worker thread gives a clean FRESH -> ARMED lifecycle.
    thread::spawn(|| {
        // Thread startup may cache a tiny block (e.g. 32 B); drain once first.
        let _ = yimalloc::purge_current_thread();
        assert_eq!(yimalloc::purge_current_thread(), 0);
        assert_eq!(yimalloc::cached_bytes_current_thread(), 0);

        fill_thread_cache(2);
        let cached_before = yimalloc::cached_bytes_current_thread();
        assert!(
            cached_before > 0,
            "expected non-zero cached bytes after churn"
        );

        let released = yimalloc::purge_current_thread();
        assert_eq!(
            released, cached_before,
            "purge_current_thread must return exact cached bytes released"
        );
        assert_eq!(
            yimalloc::cached_bytes_current_thread(),
            0,
            "cache must be empty after purge_current_thread"
        );

        // Second purge on an already-drained thread is a no-op returning 0.
        assert_eq!(yimalloc::purge_current_thread(), 0);

        // Thread must remain ARMED: subsequent allocations work (and, when the
        // classical engine serves small allocations, re-cache).
        let mut v: Vec<Vec<u8>> = (0..64).map(|i| vec![(i % 64) as u8; 512]).collect();
        for b in &v {
            assert_eq!(b.len(), 512);
            assert!(b.iter().all(|&x| x < 64));
        }
        drop(v.drain(..));

        // Routing dependency: the classical per-thread cache only re-populates
        // when small allocations are served by the classical engine. This
        // mirrors `src/lib.rs::has_experiment()`: experiments are active iff an
        // `x-*` route feature (x-freelist / x-slab / x-arena / x-bitmap) is
        // enabled and `hardening-light` is not. `x-transfer` is a deprecated
        // no-op and never selects a route. Hardening tiers enable
        // `hardening-light` (`hardening = ["hardening-light"]`,
        // `hardening-quarantine = ["hardening"]`), which disables experiments,
        // so the classical route is active there too.
        #[cfg(any(
            feature = "hardening-light",
            all(
                not(feature = "x-freelist"),
                not(feature = "x-slab"),
                not(feature = "x-arena"),
                not(feature = "x-bitmap")
            )
        ))]
        {
            let after_recache = yimalloc::cached_bytes_current_thread();
            assert!(
                after_recache > 0,
                "thread must re-populate its cache after purge_current_thread"
            );
        }

        // Experimental-only routes: the classical cache legitimately stays
        // empty here (small allocations never reach it), so assert only the
        // route-independent guarantees: purge/trim stay safe, bounded, and
        // idempotent, and the allocations above were content-verified.
        #[cfg(not(any(
            feature = "hardening-light",
            all(
                not(feature = "x-freelist"),
                not(feature = "x-slab"),
                not(feature = "x-arena"),
                not(feature = "x-bitmap")
            )
        )))]
        {
            let freed = yimalloc::purge_current_thread();
            assert!(
                freed <= 4 * 1024 * 1024,
                "purge_current_thread returned implausible {freed} bytes"
            );
            let trimmed = yimalloc::trim_current_thread(0);
            assert!(
                trimmed <= 4 * 1024 * 1024,
                "trim_current_thread returned implausible {trimmed} bytes"
            );
        }

        // Leaving blocks allocated across purge must be safe (live blocks are
        // untouched by cache draining).
        let live: Vec<Vec<u8>> = (0..16).map(|i| vec![0xA5; 256 + i]).collect();
        fill_thread_cache(1);
        let _ = yimalloc::purge_current_thread();
        for (i, b) in live.iter().enumerate() {
            assert_eq!(b.len(), 256 + i);
            assert!(b.iter().all(|&x| x == 0xA5));
        }
        drop(live);
        let _ = yimalloc::purge_current_thread();
    })
    .join()
    .expect("worker thread panicked");
}

#[test]
fn trim_current_thread_bounds_cache_and_preserves_live_blocks() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    thread::spawn(|| {
        // Drain startup residue first, then verify idempotent no-op behavior.
        let _ = yimalloc::purge_current_thread();
        assert_eq!(yimalloc::trim_current_thread(0), 0);
        assert_eq!(yimalloc::trim_current_thread(usize::MAX), 0);

        fill_thread_cache(2);
        let full = yimalloc::cached_bytes_current_thread();
        assert!(full > 64 * 1024, "expected substantial cache, got {full}");

        // Trimming above current cached bytes releases nothing.
        assert_eq!(yimalloc::trim_current_thread(full + 1024 * 1024), 0);
        assert_eq!(yimalloc::cached_bytes_current_thread(), full);

        // Trim to a quarter of current cached bytes.
        let target = full / 4;
        let freed = yimalloc::trim_current_thread(target);
        let after = yimalloc::cached_bytes_current_thread();
        assert_eq!(freed, full - after, "trim returned exact delta");
        assert!(after <= target, "cached {after} exceeds target {target}");

        // trim(0) empties the thread cache completely and stays ARMED.
        fill_thread_cache(1);
        let before_zero = yimalloc::cached_bytes_current_thread();
        let freed_zero = yimalloc::trim_current_thread(0);
        assert!(freed_zero >= before_zero || freed_zero > 0);
        assert_eq!(yimalloc::cached_bytes_current_thread(), 0);

        // Still fully functional for mixed small + large allocations.
        let mut blocks: Vec<Vec<u8>> = Vec::new();
        for size in [16usize, 48, 128, 1024, 4096, 65536, 262144] {
            let mut v = vec![0x3C; size];
            v[size - 1] = 0x7B;
            blocks.push(v);
        }
        for (b, size) in blocks
            .iter()
            .zip([16usize, 48, 128, 1024, 4096, 65536, 262144])
        {
            assert_eq!(b[size - 1], 0x7B);
        }
        drop(blocks);
        let _ = yimalloc::purge_current_thread();
    })
    .join()
    .expect("worker thread panicked");
}

#[test]
fn purge_current_thread_only_drains_calling_thread() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let n = 4usize;
    let ready = std::sync::Arc::new(Barrier::new(n + 1));
    let release = std::sync::Arc::new(Barrier::new(n + 1));
    let handles: Vec<_> = (0..n)
        .map(|_| {
            let ready = ready.clone();
            let release = release.clone();
            thread::spawn(move || {
                fill_thread_cache(2);
                let worker_cached = yimalloc::cached_bytes_current_thread();
                assert!(worker_cached > 0);
                ready.wait();
                // Wait while main thread purges only itself.
                release.wait();
                // Worker cache must still be non-empty: nobody else can drain
                // another thread's live tcache.
                let still = yimalloc::cached_bytes_current_thread();
                assert!(
                    still >= worker_cached / 2 && still > 0,
                    "other thread's purge_current_thread disturbed worker cache ({worker_cached} -> {still})"
                );
                // Worker purges itself safely.
                let freed = yimalloc::purge_current_thread();
                assert!(freed > 0);
                assert_eq!(yimalloc::cached_bytes_current_thread(), 0);
            })
        })
        .collect();

    // Main thread warms its own cache too, then waits for workers.
    fill_thread_cache(1);
    assert!(yimalloc::cached_bytes_current_thread() > 0);
    ready.wait();
    let freed = yimalloc::purge_current_thread();
    assert!(freed > 0);
    assert_eq!(yimalloc::cached_bytes_current_thread(), 0);
    release.wait();
    for h in handles {
        h.join().expect("worker panicked");
    }
}
