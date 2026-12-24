#![cfg(all(feature = "c-abi", feature = "profile"))]

//! Exact-once profile accounting tests for the `yimalloc::cabi` entry points.

use core::ptr::null_mut;
use std::sync::{Mutex, MutexGuard, PoisonError};
use yimalloc::cabi::{yi_c_calloc, yi_c_free, yi_c_malloc, yi_c_realloc};
use yimalloc::profile::{
    heap_histogram, reset_profile, size_bucket, HeapHistogram, PROFILE_SIZE_BUCKETS,
};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sum(a: &[u64; PROFILE_SIZE_BUCKETS]) -> u64 {
    a.iter().sum()
}

/// `sum(alloc_counts) - sum(dealloc_counts)` over all buckets (saturating per
/// test scope where all recorded blocks are freed on this thread).
fn outstanding_allocs(h: &HeapHistogram) -> u64 {
    sum(&h.alloc_counts) - sum(&h.dealloc_counts)
}

fn outstanding_bytes(h: &HeapHistogram) -> u64 {
    let a: u64 = h.alloc_bytes.iter().sum();
    let d: u64 = h.dealloc_bytes.iter().sum();
    a - d
}

#[test]
fn c_abi_small_malloc_calloc_free_count_exactly_once() {
    let _g = locked();
    reset_profile();

    // Choose exact class stride sizes so alloc bytes and free stride bytes
    // match bucket-for-bucket with no internal-fragmentation slack.
    let sizes = [16usize, 32, 64, 128, 1024, 16384];
    let n = 8usize;
    let mut ptrs = Vec::new();

    unsafe {
        for &s in &sizes {
            for _ in 0..n {
                let p = yi_c_malloc(s);
                assert!(!p.is_null());
                ptrs.push(p);
            }
            let q = yi_c_calloc(4, s / 4);
            assert!(!q.is_null());
            assert!(core::slice::from_raw_parts(q, s).iter().all(|&b| b == 0));
            ptrs.push(q);
        }

        let h = heap_histogram();
        for &s in &sizes {
            let b = size_bucket(s);
            assert_eq!(
                h.alloc_counts[b],
                (n + 1) as u64,
                "malloc({s}) + calloc({s}) must bump alloc_counts[{b}] exactly n+1 times"
            );
            assert_eq!(
                h.alloc_bytes[b],
                ((n + 1) * s) as u64,
                "malloc({s}) + calloc({s}) must bump alloc_bytes[{b}] by exactly {} bytes",
                (n + 1) * s
            );
        }
        assert_eq!(h.alloc_zeroed_count, sizes.len() as u64);
        assert_eq!(h.realloc_count, 0);
        assert_eq!(outstanding_allocs(&h), ((sizes.len() * (n + 1)) as u64));
        assert_eq!(
            outstanding_bytes(&h),
            (sizes.iter().sum::<usize>() * (n + 1)) as u64
        );

        // Free half, then free the rest: frees must also record exactly once.
        let half = ptrs.len() / 2;
        for &p in &ptrs[..half] {
            yi_c_free(p);
        }
        let mid = heap_histogram();
        assert_eq!(sum(&mid.dealloc_counts), half as u64);
        assert_eq!(
            outstanding_allocs(&mid),
            (ptrs.len() - half) as u64,
            "live (outstanding) allocation delta must equal unfreed pointers"
        );

        for &p in &ptrs[half..] {
            yi_c_free(p);
        }
        let after = heap_histogram();
        assert_eq!(
            outstanding_allocs(&after),
            0,
            "all mallocs/callocs freed once"
        );
        assert_eq!(outstanding_bytes(&after), 0);
        for &s in &sizes {
            let b = size_bucket(s);
            assert_eq!(after.alloc_counts[b], after.dealloc_counts[b]);
            assert_eq!(after.alloc_bytes[b], after.dealloc_bytes[b]);
        }
        // Null free is a no-op.
        yi_c_free(null_mut());
        assert_eq!(heap_histogram(), after);
    }
    reset_profile();
}

#[test]
fn c_abi_large_malloc_and_calloc_count_exactly_once() {
    let _g = locked();
    reset_profile();

    let large = 256 * 1024usize;
    let b = size_bucket(large);
    unsafe {
        let p1 = yi_c_malloc(large);
        let p2 = yi_c_calloc(2, large / 2);
        assert!(!p1.is_null() && !p2.is_null());
        let h = heap_histogram();
        assert_eq!(h.alloc_counts[b], 2);
        assert_eq!(h.alloc_bytes[b], 2 * large as u64);
        assert_eq!(h.alloc_zeroed_count, 1);
        assert_eq!(outstanding_allocs(&h), 2);
        yi_c_free(p1);
        yi_c_free(p2);
        let after = heap_histogram();
        assert_eq!(after.dealloc_counts[b], 2);
        assert_eq!(after.dealloc_bytes[b], 2 * large as u64);
        assert_eq!(outstanding_allocs(&after), 0);
        assert_eq!(outstanding_bytes(&after), 0);
    }
    reset_profile();
}

#[test]
fn c_abi_small_realloc_transitions_are_not_double_counted() {
    let _g = locked();
    reset_profile();

    unsafe {
        // realloc(NULL, 64): one allocation of 64 + realloc_count += 1.
        let p = yi_c_realloc(null_mut(), 64);
        assert!(!p.is_null());
        let b64 = size_bucket(64);
        let h = heap_histogram();
        assert_eq!(h.alloc_counts[b64], 1);
        assert_eq!(h.alloc_bytes[b64], 64);
        assert_eq!(h.dealloc_counts[b64], 0);
        assert_eq!(h.realloc_count, 1);
        assert_eq!(outstanding_allocs(&h), 1);

        // Same-class shrink 32 -> 24 (both class 1, stride 32).
        let s = yi_c_malloc(32);
        assert!(!s.is_null());
        s.write(0x5A);
        let s2 = yi_c_realloc(s, 24);
        assert!(!s2.is_null());

        // Cross-class grow 24 -> 4096 (relocating or in-place must count once).
        let g = yi_c_realloc(s2, 4096);
        assert!(!g.is_null());
        assert_eq!(g.read(), 0x5A); // first byte preserved
        yi_c_free(g);
        let _ = p;

        let h = heap_histogram();
        assert_eq!(
            outstanding_allocs(&h),
            1,
            "only p from realloc(NULL,64) remains live"
        );
        assert_eq!(sum(&h.alloc_counts) - sum(&h.dealloc_counts), 1);
        // `realloc_count`: NULL->64 (1), 32->24 same class (1), 24->4096 (1) = 3.
        assert_eq!(
            h.realloc_count, 3,
            "realloc_count must bump once per realloc"
        );
    }
    reset_profile();
}

#[test]
fn c_abi_realloc_shrink_grow_live_counts_and_failures() {
    let _g = locked();
    reset_profile();

    unsafe {
        // Grow across classes 64 -> 8192 -> 64, plus small shrink within class.
        let p = yi_c_malloc(64);
        assert!(!p.is_null());
        core::ptr::write_bytes(p, 0x3C, 64);

        let q = yi_c_realloc(p, 8192);
        assert!(!q.is_null());
        assert_eq!(*q, 0x3C);
        let h = heap_histogram();
        let b8192 = size_bucket(8192);
        assert_eq!(h.alloc_counts[b8192], 1);
        assert_eq!(outstanding_allocs(&h), 1);

        // Shrink back to 64.
        let r = yi_c_realloc(q, 64);
        assert!(!r.is_null());
        assert_eq!(*r, 0x3C);

        // Same-class tweak 64 -> 60 (class 3 stride 64): realloc_count only.
        let s = yi_c_realloc(r, 60);
        assert_eq!(s, r);
        let h = heap_histogram();
        assert_eq!(h.realloc_count, 3, "three successful realloc calls");
        assert_eq!(outstanding_allocs(&h), 1, "one block still live");

        // realloc(ptr, 0) frees and returns null (free accounting only).
        assert!(yi_c_realloc(s, 0).is_null());
        let h = heap_histogram();
        assert_eq!(outstanding_allocs(&h), 0, "realloc(_,0) freed the block");
        assert_eq!(h.realloc_count, 3);

        // Failed realloc must leave alloc_fail_count bumped once and keep old live.
        let f = yi_c_malloc(128);
        assert!(!f.is_null());
        reset_profile();
        let failed = yi_c_realloc(f, usize::MAX);
        assert!(failed.is_null());
        let h = heap_histogram();
        assert_eq!(
            h.alloc_fail_count, 1,
            "failed realloc counts one alloc_fail"
        );
        assert_eq!(h.realloc_count, 0);
        assert_eq!(outstanding_allocs(&h), 0, "no new live block allocated");
        yi_c_free(f);
    }
    reset_profile();
}
