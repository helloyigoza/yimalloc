//! Per-thread tcache retention budget regression test.
//!
//! 12 threads each churn a deterministic xorshift size mix (16..=8192 B) plus
//! 64 KiB large objects, sampling `yimalloc::cached_bytes_current_thread()`
//! while blocks are cached. The per-thread value must stay within
//! `TCACHE_BIN_BUDGET + TCACHE_LARGE_BUDGET + one batch slack`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

const BIN_BUDGET: usize = 256 * 1024;
const LARGE_BUDGET: usize = 1024 * 1024;
/// One class's worth of bin + spare hysteresis (largest small class 16 KiB
/// batch is 2 * 16 KiB = 32 KiB per list -> 64 KiB max).
const SLACK: usize = 64 * 1024;

fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

#[test]
fn per_thread_cached_bytes_respects_budget() {
    // These budgets are classical-Tcache counters. When an experimental backend
    // owns the allocator it allocates instead, so the counters are legitimately 0
    // and this assertion cannot be evaluated (see src/lib.rs purge docs).
    if cfg!(any(
        feature = "x-slab",
        feature = "x-freelist",
        feature = "x-arena",
        feature = "x-bitmap"
    )) {
        println!("SKIP: experimental backend owns the allocator; cached_bytes_current_thread() tracks the classical Tcache only");
        return;
    }
    let threads = if cfg!(miri) { 2 } else { 12 };
    let iterations = if cfg!(miri) { 300 } else { 50_000 };
    let high_water: Arc<Vec<AtomicUsize>> =
        Arc::new((0..threads).map(|_| AtomicUsize::new(0)).collect());
    let mut handles = Vec::new();

    for (tid, hw) in (0..threads).zip(high_water.iter()) {
        let hw_ptr: *const AtomicUsize = hw;
        // SAFETY: the Arc<Vec<AtomicUsize>> outlives the join below, and each
        // thread touches only its own slot.
        let hw_ref: &'static AtomicUsize = unsafe { &*hw_ptr };
        handles.push(thread::spawn(move || {
            let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (tid as u64 + 1);
            let mut live: Vec<(*mut u8, usize)> = Vec::with_capacity(256);
            let sample = |v: usize| {
                hw_ref.fetch_max(v, Ordering::Relaxed);
            };

            for i in 0..iterations {
                let size = 16 + (xorshift64(&mut rng) as usize % (8192 - 16 + 1));
                // SAFETY: internal instance; freed below.
                let p = yimalloc::benchmark_alloc(size, 16);
                assert!(!p.is_null(), "alloc({size}) failed");
                live.push((p, size));
                if live.len() == 256 {
                    for (p, size) in live.drain(..) {
                        // SAFETY: pointer allocated above with this size.
                        unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
                    }
                    sample(yimalloc::cached_bytes_current_thread());
                }
                if i % 64 == 0 {
                    sample(yimalloc::cached_bytes_current_thread());
                }
            }
            for (p, size) in live.drain(..) {
                // SAFETY: pointer allocated above.
                unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
            }
            sample(yimalloc::cached_bytes_current_thread());

            // 200 large-object churn rounds: exercises large-slot eviction.
            let large_rounds = if cfg!(miri) { 12 } else { 200 };
            for _ in 0..large_rounds {
                // SAFETY: internal instance; freed immediately.
                let p = yimalloc::benchmark_alloc(64 * 1024, 16);
                assert!(!p.is_null(), "64 KiB alloc failed");
                // SAFETY: matching free.
                unsafe { yimalloc::benchmark_dealloc(p, 64 * 1024, 16) };
                sample(yimalloc::cached_bytes_current_thread());
            }
        }));
    }
    for h in handles {
        h.join().expect("worker thread panicked");
    }

    let mut all = Vec::new();
    let bound = BIN_BUDGET + LARGE_BUDGET + SLACK;
    for (tid, hw) in high_water.iter().enumerate() {
        let v = hw.load(Ordering::Relaxed);
        println!("thread {tid:02}: cached_bytes high-water = {v} bytes");
        all.push(v);
        assert!(
            v <= bound,
            "thread {tid}: cached_bytes {v} exceeds budget bound {bound}"
        );
    }
    assert!(all.iter().any(|&v| v > 0), "no thread cached any bytes");
}

/// Regression for the all-class batch bypass: allocating `batch(c)` blocks of
/// every small class (`0..SMALL_CLASSES`) and then freeing `batch(c)` of each previously
/// held block. Lazy bin arming + disarming must hold every sample within `BIN_BUDGET + SLACK`.
#[test]
fn all_classes_batch_bypass_cannot_exceed_budget() {
    if cfg!(any(
        feature = "x-slab",
        feature = "x-freelist",
        feature = "x-arena",
        feature = "x-bitmap"
    )) {
        println!("SKIP: experimental backend owns the allocator");
        return;
    }

    let classes: Vec<usize> = (0..yimalloc::class::SMALL_CLASSES)
        .map(yimalloc::class::class_size)
        .collect();
    let num_classes = classes.len();

    let peak = thread::spawn(move || {
        let mut live = Vec::new();
        let mut high = 0usize;
        for &sz in &classes {
            let batch = ((16384 / sz).clamp(4, 128)) / 2;
            for _ in 0..batch {
                let p = yimalloc::benchmark_alloc(sz, 16);
                assert!(!p.is_null());
                live.push((p, sz));
            }
            high = high.max(yimalloc::cached_bytes_current_thread());
        }
        for (p, sz) in live {
            unsafe { yimalloc::benchmark_dealloc(p, sz, 16) };
            high = high.max(yimalloc::cached_bytes_current_thread());
        }
        high
    })
    .join()
    .expect("bypass worker panicked");

    let bound = BIN_BUDGET + SLACK;
    println!("all-class ({num_classes}) bypass test high-water = {peak} bytes (bound = {bound})");
    assert!(
        peak <= bound,
        "all-class ({num_classes}) alloc/free burst bypassed budget: {peak} > {bound}"
    );
}
