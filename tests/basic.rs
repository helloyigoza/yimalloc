//! Basic correctness grid: sizes x alignments, zeroed allocation, realloc-style
//! pattern preservation (via alloc/copy/dealloc), stats deltas, cross-thread free.
//!
//! NOTE: integration test binaries may or may not have `yimalloc`'s
//! `#[global_allocator]` installed (it is gated on not(debug_assertions), linux,
//! 64-bit, not(miri) and feature no-global). Therefore `heap_stats()` is NEVER
//! used to infer global allocator traffic; all accounting assertions use the
//! deterministic internal-instance API (`with_allocator`, `benchmark_alloc`,
//! `benchmark_dealloc`, `heap_stats` deltas measured inside a balanced `with_allocator` scope).

use std::alloc::Layout;
use std::sync::{Mutex, MutexGuard, PoisonError};

// Serialise accounting-sensitive tests inside this binary: the crate's stats
// counters are process-global even when using the internal-instance API.
static STATS_LOCK: Mutex<()> = Mutex::new(());
fn locked() -> MutexGuard<'static, ()> {
    STATS_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

const SIZES: [usize; 25] = [
    1, 2, 3, 4, 7, 8, 15, 16, 17, 31, 32, 33, 63, 64, 100, 128, 255, 256, 500, 1024, 4095, 4096,
    65536, 65537, 1048576,
];
const ALIGNS: [usize; 12] = [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 4096];

#[test]
fn size_align_grid_writable_and_aligned() {
    let _guard = locked();
    yimalloc::with_allocator(|| {
        for &size in &SIZES {
            // Miri interprets every byte of the pattern loop; keep the grid
            // broad over small/medium sizes and skip multi-hundred-KiB writes.
            if cfg!(miri) && size > 4096 {
                continue;
            }
            for &align in &ALIGNS {
                // SAFETY: internal instance; matching dealloc at end of iteration.
                let p = yimalloc::benchmark_alloc(size, align);
                assert!(!p.is_null(), "alloc failed size={size} align={align}");
                assert_eq!(
                    (p as usize) % align,
                    0,
                    "misaligned size={size} align={align} ptr={p:?}"
                );
                assert_eq!(
                    (p as usize) % 16,
                    0,
                    "minimum 16-byte alignment violated size={size} align={align}"
                );
                // SAFETY: block has at least `size` writable bytes.
                unsafe {
                    let bytes = std::slice::from_raw_parts_mut(p, size);
                    for (i, byte) in bytes.iter_mut().enumerate() {
                        *byte = (i as u8).wrapping_mul(31).wrapping_add(7);
                    }
                    for (i, byte) in bytes.iter().enumerate() {
                        assert_eq!(
                            *byte,
                            (i as u8).wrapping_mul(31).wrapping_add(7),
                            "pattern corrupted size={size} align={align} at {i}"
                        );
                    }
                }
                // SAFETY: pointer allocated above with these exact parameters.
                unsafe { yimalloc::benchmark_dealloc(p, size, align) };
            }
        }
    });
}

#[test]
fn zeroed_allocation_is_zero() {
    let _guard = locked();
    yimalloc::with_allocator(|| {
        for &size in &[1usize, 16, 64, 4096, 65536, 128 * 1024] {
            for &align in &[1usize, 8, 64, 4096] {
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: use the crate's public Yimalloc instance for alloc_zeroed.
                let instance = yimalloc::Yimalloc::new();
                // Pre-dirty large cache on a second pass to verify cached zeroing too.
                for dirty_pass in [false, true] {
                    if dirty_pass {
                        let dirty = unsafe {
                            <yimalloc::Yimalloc as std::alloc::GlobalAlloc>::alloc(
                                &instance, layout,
                            )
                        };
                        assert!(!dirty.is_null());
                        unsafe { std::ptr::write_bytes(dirty, 0xFE, size) };
                        unsafe {
                            <yimalloc::Yimalloc as std::alloc::GlobalAlloc>::dealloc(
                                &instance, dirty, layout,
                            )
                        };
                    }
                    let p = unsafe {
                        <yimalloc::Yimalloc as std::alloc::GlobalAlloc>::alloc_zeroed(
                            &instance, layout,
                        )
                    };
                    assert!(
                        !p.is_null(),
                        "alloc_zeroed failed size={size} align={align}"
                    );
                    assert_eq!((p as usize) % align, 0);
                    // SAFETY: block has `size` bytes, all initialized to zero.
                    let bytes = unsafe { std::slice::from_raw_parts(p, size) };
                    assert!(
                        bytes.iter().all(|&b| b == 0),
                        "non-zero byte size={size} align={align}"
                    );
                    // SAFETY: pointer allocated above with matching layout.
                    unsafe {
                        <yimalloc::Yimalloc as std::alloc::GlobalAlloc>::dealloc(
                            &instance, p, layout,
                        )
                    };
                }
            }
        }
    });
}

#[test]
fn pattern_preserved_across_grow_and_shrink() {
    let _guard = locked();
    yimalloc::with_allocator(|| {
        let ladder = [16usize, 32, 64, 128, 256, 512, 1024, 8192, 65536];
        let align = 16;
        // SAFETY: matching dealloc after the loop; size <= 65536.
        let mut p = yimalloc::benchmark_alloc(ladder[0], align);
        assert!(!p.is_null());
        let mut size = ladder[0];
        // SAFETY: exactly `size` bytes writable.
        unsafe { std::ptr::write_bytes(p, 0xab, size) };
        let checked = size;
        for &next in &ladder[1..] {
            // SAFETY: allocate new block, copy the overlapping prefix, free old.
            let q = yimalloc::benchmark_alloc(next, align);
            assert!(!q.is_null());
            unsafe { std::ptr::copy_nonoverlapping(p, q, size.min(next)) };
            unsafe { yimalloc::benchmark_dealloc(p, size, align) };
            p = q;
            size = next;
            // Only the copied prefix was initialized; the tail is uninitialized.
            let prefix = checked.min(size);
            unsafe {
                let bytes = std::slice::from_raw_parts(p, prefix);
                assert!(
                    bytes.iter().all(|&b| b == 0xab),
                    "grow lost pattern at {size}"
                );
            }
        }
        for &prev in ladder[..ladder.len() - 1].iter().rev() {
            // SAFETY: allocate smaller block, copy prefix, free old.
            let q = yimalloc::benchmark_alloc(prev, align);
            assert!(!q.is_null());
            let copy = prev.min(checked);
            unsafe { std::ptr::copy_nonoverlapping(p, q, copy) };
            unsafe { yimalloc::benchmark_dealloc(p, size, align) };
            p = q;
            size = prev;
            unsafe {
                let bytes = std::slice::from_raw_parts(p, copy);
                assert!(
                    bytes.iter().all(|&b| b == 0xab),
                    "shrink lost pattern at {size}"
                );
            }
        }
        // SAFETY: pointer allocated above.
        unsafe { yimalloc::benchmark_dealloc(p, size, align) };
    });
}

#[test]
fn stats_deltas_match_balanced_churn() {
    let _guard = locked();
    // Accounting assertions only run with `--features stats`: the default
    // build compiles the counters out for speed, so they read as zero there.
    if !yimalloc::stats_enabled() {
        eprintln!("skipped: stats feature disabled");
        return;
    }
    yimalloc::with_allocator(|| {
        let before = yimalloc::heap_stats();
        let size = 128usize;
        let align = 16;
        let mut ptrs = Vec::new();
        for _ in 0..1000 {
            // SAFETY: matching dealloc below.
            let p = yimalloc::benchmark_alloc(size, align);
            assert!(!p.is_null());
            ptrs.push(p);
        }
        let mid = yimalloc::heap_stats();
        assert!(
            mid.total_allocated >= before.total_allocated + 1000,
            "total_allocated did not advance"
        );
        assert!(
            mid.live_bytes >= before.live_bytes + 1000 * size,
            "live_bytes did not advance"
        );
        assert!(mid.live_allocations >= before.live_allocations + 1000);
        for p in ptrs {
            // SAFETY: pointers allocated above.
            unsafe { yimalloc::benchmark_dealloc(p, size, align) };
        }
        let after = yimalloc::heap_stats();
        assert!(
            after.total_deallocated >= mid.total_deallocated + 1000,
            "total_deallocated did not advance"
        );
        assert_eq!(
            after.live_bytes, before.live_bytes,
            "live_bytes leaked after balanced churn"
        );
        assert_eq!(after.live_allocations, before.live_allocations);
    });
}

#[test]
fn dealloc_from_another_thread_works() {
    let _guard = locked();
    yimalloc::with_allocator(|| {
        let size = 256usize;
        let align = 64;
        // SAFETY: returned pointer is freed by a spawned thread below.
        let p = yimalloc::benchmark_alloc(size, align);
        assert!(!p.is_null());
        // SAFETY: `size` bytes writable before handing off.
        unsafe { std::ptr::write_bytes(p, 0xcd, size) };
        // Transfer the address as `usize`: raw pointers are !Send, but the
        // address integer is, and exactly one thread reconstructs/frees it.
        let addr = p as usize;
        std::thread::spawn(move || {
            // SAFETY: address came from an allocation in the parent thread with
            // (size, align); it is reconstructed and freed exactly once here.
            let p = addr as *mut u8;
            unsafe { yimalloc::benchmark_dealloc(p, size, align) };
        })
        .join()
        .expect("dealloc thread panicked");
    });
}
