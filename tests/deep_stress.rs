//! Deep stress experiments that try to *break* the allocator rather than just
//! exercise it.
//!
//! Focus areas:
//! * the sorted segment tables and their `insert_at` / `remove` invariant under
//!   many segments created and destroyed in random order (this code replaced a
//!   linear scan in the production-readiness pass and had no dedicated test);
//! * cross-thread `realloc` (legal in the C ABI: a block may be reallocated or
//!   freed from any thread);
//! * full-content canaries for every size class;
//! * a bounded-memory soak that fails if repeated churn leaks pages/segments.

use std::alloc::Layout;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Deterministic pattern: every byte is a function of its offset.
fn pat(i: usize) -> u8 {
    (i as u8).wrapping_mul(37).wrapping_add(11)
}

fn fill(p: *mut u8, len: usize) {
    // SAFETY: caller guarantees `len` writable bytes.
    unsafe {
        for i in 0..len {
            p.add(i).write(pat(i));
        }
    }
}

fn verify(p: *const u8, len: usize, tag: &str) {
    // SAFETY: caller guarantees `len` readable bytes.
    unsafe {
        for i in 0..len {
            assert_eq!(
                p.add(i).read(),
                pat(i),
                "{tag}: byte {i} of {len} corrupted"
            );
        }
    }
}

/// Many small pages span many 2 MiB segments. Creating and destroying them in a
/// random order forces `MetaVec::insert_at` / `remove` to shift the tail in both
/// directions and `find_small_seg` to binary-search a table whose entries were
/// removed from the middle.
#[test]
fn segment_table_handles_many_segments_and_random_release() {
    // 8192 blocks of 16 KiB = 128 MiB live = 2048 pages = 64 segments.
    const BLOCKS: usize = 8192;
    const SIZE: usize = 16 * 1024;

    let mut ptrs: Vec<*mut u8> = Vec::with_capacity(BLOCKS);
    for i in 0..BLOCKS {
        let p = yimalloc::benchmark_alloc(SIZE, 16);
        assert!(!p.is_null(), "alloc {i} failed (OOM?)");
        // Tag near the start so overlap is detectable cheaply.
        // SAFETY: each block has SIZE writable bytes.
        unsafe { p.add(SIZE - 8).cast::<u64>().write(i as u64) };
        ptrs.push(p);
    }

    // Every tag must survive while all blocks are live.
    for (i, &p) in ptrs.iter().enumerate() {
        // SAFETY: tag written above.
        let got = unsafe { p.add(SIZE - 8).cast::<u64>().read() };
        assert_eq!(got, i as u64, "block {i} aliased another block");
    }

    // Deterministic Fisher-Yates over the free order.
    let mut seed = 0xC0FF_EE12_3456_789Au64;
    let mut order: Vec<usize> = (0..BLOCKS).collect();
    for i in (1..BLOCKS).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = ((seed >> 33) as usize) % (i + 1);
        order.swap(i, j);
    }

    for (n, &i) in order.iter().enumerate() {
        // Verify the tag right before freeing: a freed-and-reused block would
        // have been overwritten by the allocator's free-list link.
        // SAFETY: block `i` is still live at this point.
        let got = unsafe { ptrs[i].add(SIZE - 8).cast::<u64>().read() };
        assert_eq!(got, i as u64, "block {i} corrupted before free #{n}");
        // SAFETY: freed exactly once with the layout it was allocated with.
        unsafe { yimalloc::benchmark_dealloc(ptrs[i], SIZE, 16) };
    }

    // The allocator must still work after the table emptied out again.
    let p = yimalloc::benchmark_alloc(SIZE, 16);
    assert!(!p.is_null(), "alloc after full release failed");
    fill(p, SIZE);
    verify(p, SIZE, "post-release");
    // SAFETY: matching dealloc.
    unsafe { yimalloc::benchmark_dealloc(p, SIZE, 16) };
}

/// Blocks allocated on one thread must be reallocatable and freeable on another
/// thread (C ABI contract), including growth into the pooled/standalone routes.
#[test]
fn cross_thread_realloc_and_free_keep_contents() {
    const PER_THREAD: usize = 512;

    // Producer: allocate and tag blocks of mixed sizes, pass the address out.
    let mut handoff: Vec<(usize, usize)> = Vec::with_capacity(PER_THREAD);
    for i in 0..PER_THREAD {
        let size = match i % 4 {
            0 => 48usize,
            1 => 4096,
            2 => 200_000,
            _ => 1 << 20,
        };
        let p = yimalloc::benchmark_alloc(size, 16);
        assert!(!p.is_null(), "producer alloc {i} failed");
        fill(p, size.min(64 * 1024));
        handoff.push((p as usize, size));
    }

    // Consumer thread: realloc to a new size, verify the copied prefix, free.
    std::thread::scope(|s| {
        s.spawn(move || {
            for (n, (addr, size)) in handoff.into_iter().enumerate() {
                let p = addr as *mut u8;
                let new_size = match n % 3 {
                    0 => size / 2,
                    1 => size + 4096,
                    _ => size,
                };
                // SAFETY: `p` is live with `size` and owned by this thread now.
                let q = unsafe { yimalloc::benchmark_realloc(p, size, 16, new_size) };
                assert!(!q.is_null(), "consumer realloc {size}->{new_size} failed");
                let keep = size.min(new_size).min(64 * 1024);
                verify(q, keep, "cross-thread realloc");
                // SAFETY: `q` is live with `new_size` from the realloc above.
                unsafe { yimalloc::benchmark_dealloc(q, new_size, 16) };
            }
        });
    });
}

/// Full-content round trip for every routed class with the exact class size, so
/// a stride that is smaller than the class would cause adjacent blocks to
/// clobber each other's patterns.
#[test]
fn every_class_full_content_canary() {
    for c in 0..yimalloc::class::SMALL_CLASSES {
        let size = yimalloc::class::class_size(c);
        assert!(size > 0);
        // Keep several neighbours live so an undersized stride overlaps.
        let mut ptrs = Vec::new();
        for _ in 0..8 {
            let p = yimalloc::benchmark_alloc(size, 16);
            assert!(!p.is_null(), "class {c} alloc failed");
            fill(p, size);
            ptrs.push(p);
        }
        for &p in &ptrs {
            verify(p, size, "class canary");
        }
        for p in ptrs {
            // SAFETY: matching dealloc.
            unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
        }
    }
}

/// Repeated churn across threads must not grow RSS without bound. The threshold
/// is deliberately generous (allocator caches are bounded by design) but tight
/// enough to catch a per-operation leak of even one 64 KiB page every few
/// hundred operations.
///
/// The churn amount is a fixed *operation count*, never a wall-clock deadline:
/// a time-boxed loop only measures how loaded the machine is (the old 1.2 s
/// window produced spurious `done > 100_000` failures at load average 30, e.g.
/// 86_099 ops), while a fixed quota makes the work deterministic and lets a
/// slow runner take as long as it needs. The elapsed-time assertion at the end
/// is a pathological-hang guard, not a performance gate.
#[test]
fn soak_rss_stays_bounded_under_churn() {
    if !cfg!(target_os = "linux") {
        return;
    }
    /// Total churn operations across all threads (the old time-boxed loop
    /// reached ~86_000-500_000 in 1.2 s depending on machine load).
    const OPS_TARGET: usize = 100_000;
    /// Pathological-hang guard only: a healthy run is a few seconds even at
    /// load average 30; 60 s means the allocator (or the runner) is stuck.
    const HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

    let ops = Arc::new(AtomicUsize::new(0));

    // Warm up and record a baseline after caches have filled.
    let baseline = {
        for _ in 0..20_000 {
            let p = yimalloc::benchmark_alloc(256, 16);
            // SAFETY: balanced.
            unsafe { yimalloc::benchmark_dealloc(p, 256, 16) };
        }
        yimalloc::current_rss_bytes().unwrap_or(0)
    };

    let started = std::time::Instant::now();
    std::thread::scope(|s| {
        for t in 0..4usize {
            let ops = ops.clone();
            s.spawn(move || {
                let mut seed = 0x1234_5678u64 ^ ((t as u64) << 32);
                let mut next = || {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    seed >> 33
                };
                // Fixed per-thread quota: `fetch_add` also counts the check
                // itself, so the shared counter overshoots `OPS_TARGET` by at
                // most one op per thread.
                while ops.fetch_add(1, Ordering::Relaxed) < OPS_TARGET {
                    // Mix small, pooled-large and standalone-large churn.
                    let size = match next() % 8 {
                        0..=5 => 16 + (next() as usize % 1024),
                        6 => 4096 + (next() as usize % 60_000),
                        _ => 200_000,
                    };
                    let p = yimalloc::benchmark_alloc(size, 16);
                    if !p.is_null() {
                        // SAFETY: `p` has `size` bytes.
                        unsafe { p.write(0xA5) };
                        // SAFETY: balanced free with the same layout.
                        unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
                    }
                }
            });
        }
    });
    let elapsed = started.elapsed();

    let done = ops.load(Ordering::Relaxed);
    assert!(done >= OPS_TARGET, "soak did not run enough ops: {done}");
    assert!(
        elapsed < HANG_GUARD,
        "soak ran {done} ops in {elapsed:?}, past the {HANG_GUARD:?} hang guard"
    );
    // Let the exit guards drain the per-thread caches.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let after = yimalloc::current_rss_bytes().unwrap_or(0);
    let growth = after.saturating_sub(baseline);
    assert!(
        growth < 64 * 1024 * 1024,
        "RSS grew by {growth} bytes after {done} ops (baseline {baseline}, now {after})"
    );
}

/// `alloc_zeroed` must return zeroed memory even when the block is recycled from
/// the thread-local large cache or the global bins.
#[test]
fn zeroed_reuse_never_leaks_stale_bytes() {
    use std::alloc::GlobalAlloc;
    let a = yimalloc::Yimalloc::new();
    for &size in &[64usize, 20_000, 200_000, 1 << 20] {
        let layout = Layout::from_size_align(size, 16).unwrap();
        // Dirty and free several blocks so a cache/pool definitely holds them.
        let mut dirty = Vec::new();
        for _ in 0..4 {
            // SAFETY: valid non-empty layout.
            let p = unsafe { a.alloc(layout) };
            assert!(!p.is_null());
            // SAFETY: `p` has `size` bytes.
            unsafe { std::ptr::write_bytes(p, 0xFF, size) };
            dirty.push(p);
        }
        for p in dirty {
            // SAFETY: matches the allocation.
            unsafe { a.dealloc(p, layout) };
        }
        for round in 0..8 {
            // SAFETY: valid non-empty layout.
            let p = unsafe { a.alloc_zeroed(layout) };
            assert!(!p.is_null());
            // SAFETY: `size` readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(p, size) };
            assert!(
                bytes.iter().all(|&b| b == 0),
                "alloc_zeroed({size}) round {round} returned stale bytes"
            );
            // SAFETY: matches the allocation.
            unsafe { a.dealloc(p, layout) };
        }
    }
}
