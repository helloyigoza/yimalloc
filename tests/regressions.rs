//! Regression tests for audit findings (realloc accounting, same-page concurrency).

use std::alloc::{GlobalAlloc, Layout};
use yimalloc::Yimalloc;

static A: Yimalloc = Yimalloc::new();

#[test]
fn realloc_same_class_keeps_live_bytes_exact() {
    if !yimalloc::stats_enabled() {
        return;
    }
    let before = yimalloc::heap_stats().live_bytes;
    unsafe {
        let l1 = Layout::from_size_align(1, 8).unwrap();
        let p = A.alloc(l1);
        let p = A.realloc(p, l1, 16); // same class 0
        A.dealloc(p, Layout::from_size_align(16, 8).unwrap());
        assert_eq!(yimalloc::heap_stats().live_bytes, before, "grow drift");
        let l16 = Layout::from_size_align(16, 8).unwrap();
        let q = A.alloc(l16);
        let q = A.realloc(q, l16, 1);
        A.dealloc(q, l1);
    }
    assert_eq!(yimalloc::heap_stats().live_bytes, before);
}

/// One thread keeps refilling from a page while another frees blocks of the
/// same page: exercises the header aliasing path (run under Miri too).
#[test]
fn concurrent_alloc_and_free_same_class() {
    let layout = Layout::from_size_align(48, 16).unwrap();
    let mut ptrs = Vec::new();
    for _ in 0..200 {
        ptrs.push(unsafe { A.alloc(layout) } as usize);
    }
    std::thread::scope(|s| {
        s.spawn(move || {
            for p in ptrs {
                unsafe { A.dealloc(p as *mut u8, layout) };
            }
        });
        s.spawn(move || {
            let mut v = Vec::new();
            for i in 0..2000u32 {
                let p = unsafe { A.alloc(layout) };
                assert!(!p.is_null());
                unsafe { (p as *mut u32).add(2).write(i) };
                v.push(p as usize);
            }
            for p in v {
                unsafe { A.dealloc(p as *mut u8, layout) };
            }
        });
    });
}

/// Every class reachable through the dispatcher (1..=16384) round-trips.
#[test]
fn all_routed_classes_round_trip() {
    for idx in 0..yimalloc::class::NUM_CLASSES {
        let size = yimalloc::class::class_size(idx);
        if size > 16384 {
            break;
        }
        for &s in &[size, size.saturating_sub(7).max(1)] {
            let p = yimalloc::benchmark_alloc(s, 16);
            assert!(!p.is_null());
            unsafe { std::ptr::write_bytes(p, 0xA5, s) };
            yimalloc::benchmark_dealloc(p, s, 16);
        }
    }
}
