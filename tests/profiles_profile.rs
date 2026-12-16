#![cfg(feature = "profile")]

//! `profile` feature accounting through a non-default profile allocator used as
//! the process `#[global_allocator]`. Checks exact-once accounting for
//! alloc/dealloc/alloc_zeroed/realloc and fork-child reset.

use std::alloc::{GlobalAlloc, Layout};
use yimalloc::profiles::FudChartsApp;

#[global_allocator]
static ALLOC: FudChartsApp = FudChartsApp;

fn layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).unwrap()
}

#[test]
fn profile_global_allocator_accounts_operations_exactly_once() {
    unsafe {
        yimalloc::reset_profile();
        let base = yimalloc::heap_histogram();
        let b64 = yimalloc::size_bucket(64);
        let b128 = yimalloc::size_bucket(128);
        let b256 = yimalloc::size_bucket(256);

        // alloc (64, align 16)
        let l64 = layout(64, 16);
        let p = ALLOC.alloc(l64);
        assert!(!p.is_null());
        let h = yimalloc::heap_histogram();
        assert_eq!(h.alloc_counts[b64] - base.alloc_counts[b64], 1);
        assert_eq!(h.alloc_bytes[b64] - base.alloc_bytes[b64], 64);
        assert_eq!(h.align_counts[0] - base.align_counts[0], 1);
        assert_eq!(h.dealloc_counts[b64], base.dealloc_counts[b64]);

        // alloc_zeroed (128, align 64) zeroes memory and counts once.
        let lz = layout(128, 64);
        let z = ALLOC.alloc_zeroed(lz);
        assert!(!z.is_null());
        assert_eq!((z as usize) % 64, 0);
        assert!(std::slice::from_raw_parts(z, 128).iter().all(|&b| b == 0));
        let h = yimalloc::heap_histogram();
        assert_eq!(h.alloc_counts[b128] - base.alloc_counts[b128], 1);
        assert_eq!(h.alloc_bytes[b128] - base.alloc_bytes[b128], 128);
        assert_eq!(h.align_counts[1] - base.align_counts[1], 1);
        assert_eq!(h.alloc_zeroed_count, 1);

        // Same-class realloc (64 -> 60 stays class 3) with a changed requested
        // size: realloc_count +1 plus logical dealloc(64) + alloc(60).
        let p2 = ALLOC.realloc(p, l64, 60);
        assert_eq!(p2, p);
        let h = yimalloc::heap_histogram();
        assert_eq!(h.realloc_count, 1);
        assert_eq!(h.alloc_counts[b64] - base.alloc_counts[b64], 2);
        assert_eq!(h.alloc_bytes[b64] - base.alloc_bytes[b64], 64 + 60);
        assert_eq!(h.dealloc_counts[b64] - base.dealloc_counts[b64], 1);
        assert_eq!(h.dealloc_bytes[b64] - base.dealloc_bytes[b64], 64);

        // Cross-class realloc (60 -> 256): logical dealloc(old) + alloc(new).
        let p3 = ALLOC.realloc(p2, layout(60, 16), 256);
        assert!(!p3.is_null());
        let h = yimalloc::heap_histogram();
        assert_eq!(h.realloc_count, 2);
        assert_eq!(h.dealloc_counts[b64] - base.dealloc_counts[b64], 2);
        assert_eq!(h.dealloc_bytes[b64] - base.dealloc_bytes[b64], 64 + 60);
        assert_eq!(h.alloc_counts[b256] - base.alloc_counts[b256], 1);
        assert_eq!(h.alloc_bytes[b256] - base.alloc_bytes[b256], 256);

        // dealloc z and p3: exactly once each.
        ALLOC.dealloc(z, lz);
        ALLOC.dealloc(p3, layout(256, 16));
        let h = yimalloc::heap_histogram();
        assert_eq!(h.dealloc_counts[b128] - base.dealloc_counts[b128], 1);
        assert_eq!(h.dealloc_bytes[b128] - base.dealloc_bytes[b128], 128);
        assert_eq!(h.dealloc_counts[b256] - base.dealloc_counts[b256], 1);
        assert_eq!(h.dealloc_bytes[b256] - base.dealloc_bytes[b256], 256);

        // realloc(NULL, n) behaves as alloc + realloc_count.
        let pn = ALLOC.realloc(std::ptr::null_mut(), layout(64, 16), 48);
        assert!(!pn.is_null());
        let h = yimalloc::heap_histogram();
        assert_eq!(h.realloc_count, 3);
        let b48 = yimalloc::size_bucket(48);
        assert_eq!(h.alloc_counts[b48] - base.alloc_counts[b48], 1);
        assert_eq!(h.alloc_bytes[b48] - base.alloc_bytes[b48], 48);
        ALLOC.dealloc(pn, layout(48, 16));

        // Flush and confirm snapshot includes the same committed totals.
        yimalloc::flush_profile_thread();
        let snap = yimalloc::snapshot_profile();
        assert_eq!(snap.histogram.realloc_count, 3);
        assert_eq!(snap.histogram.alloc_zeroed_count, 1);
        assert_eq!(
            snap.histogram.slow.big_dealloc + snap.histogram.slow.big_alloc,
            0
        );
        yimalloc::reset_profile();
    }
}

#[test]
fn profile_global_allocator_accounts_large_and_thread_exit() {
    unsafe {
        yimalloc::reset_profile();
        let base = yimalloc::heap_histogram();
        let big = layout(200_000, 16);
        let p = ALLOC.alloc(big);
        assert!(!p.is_null());
        ALLOC.dealloc(p, big);
        let b = yimalloc::size_bucket(200_000);
        let h = yimalloc::heap_histogram();
        assert_eq!(h.alloc_counts[b] - base.alloc_counts[b], 1);
        assert_eq!(h.dealloc_counts[b] - base.dealloc_counts[b], 1);
    }

    yimalloc::reset_profile();
    let worker = std::thread::spawn(|| {
        let l = layout(128, 16);
        for _ in 0..200 {
            let p = unsafe { ALLOC.alloc(l) };
            assert!(!p.is_null());
            unsafe { ALLOC.dealloc(p, l) };
        }
    });
    worker.join().unwrap();
    let snap = yimalloc::snapshot_profile();
    let b128 = yimalloc::size_bucket(128);
    assert!(snap.histogram.alloc_counts[b128] >= 200);
    assert!(snap.histogram.slow.thread_exit_drains >= 1);
    assert!(snap.threads_committed >= 1);
    yimalloc::reset_profile();
}

#[cfg(all(target_os = "linux", not(miri)))]
extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(status: i32) -> !;
}

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn profile_global_allocator_fork_child_resets_profile() {
    assert!(yimalloc::install_fork_handlers());
    unsafe {
        yimalloc::reset_profile();
        let l = layout(64, 16);
        let p = ALLOC.alloc(l);
        assert!(!p.is_null());
        ALLOC.dealloc(p, l);
        yimalloc::flush_profile_thread();
        let parent_before = yimalloc::heap_histogram();
        assert_eq!(parent_before.alloc_counts[yimalloc::size_bucket(64)], 1);

        let pid = fork();
        if pid == 0 {
            let h = yimalloc::heap_histogram();
            if h != yimalloc::HeapHistogram::default() {
                _exit(41);
            }
            let l = layout(64, 16);
            let q = ALLOC.alloc(l);
            if q.is_null() {
                _exit(42);
            }
            let h = yimalloc::heap_histogram();
            if h.alloc_counts[yimalloc::size_bucket(64)] != 1
                || h.alloc_bytes[yimalloc::size_bucket(64)] != 64
            {
                _exit(43);
            }
            ALLOC.dealloc(q, l);
            let h = yimalloc::heap_histogram();
            if h.dealloc_counts[yimalloc::size_bucket(64)] != 1 {
                _exit(44);
            }
            _exit(0);
        }
        assert!(pid > 0, "fork failed");
        let mut status = 0i32;
        assert_eq!(waitpid(pid, &mut status, 0), pid);
        assert_eq!(status & 0x7F, 0, "child terminated by signal: {status}");
        assert_eq!((status >> 8) & 0xFF, 0, "child check failed");
        let parent_after = yimalloc::heap_histogram();
        assert_eq!(
            parent_after, parent_before,
            "fork child altered parent profile"
        );
        yimalloc::reset_profile();
    }
}
