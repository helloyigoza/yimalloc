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

        // Zero-sized realloc growth (small class + big path) must match normalized alloc(1).
        let l0 = Layout::from_size_align(0, 8).unwrap();
        let z = A.alloc(l0);
        let z = A.realloc(z, l0, 16);
        A.dealloc(z, Layout::from_size_align(16, 8).unwrap());
        assert_eq!(yimalloc::heap_stats().live_bytes, before, "zero->16 drift");

        let l0_big = Layout::from_size_align(0, 32768).unwrap();
        let zb = A.alloc(l0_big);
        let zb = A.realloc(zb, l0_big, 32768);
        A.dealloc(zb, Layout::from_size_align(32768, 32768).unwrap());
        assert_eq!(
            yimalloc::heap_stats().live_bytes,
            before,
            "zero->32K big drift"
        );

        let l0_big2 = Layout::from_size_align(0, 32768).unwrap();
        let zb2 = A.alloc(l0_big2);
        let zb2 = A.realloc(zb2, l0_big2, 65536);
        A.dealloc(zb2, Layout::from_size_align(65536, 32768).unwrap());
        assert_eq!(
            yimalloc::heap_stats().live_bytes,
            before,
            "zero->64K big drift"
        );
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
            // SAFETY: `p` came from `benchmark_alloc(s, 16)`.
            unsafe { yimalloc::benchmark_dealloc(p, s, 16) };
        }
    }
}

/// Boundary sizes/alignments (`15, 17, 16384, 16385` x `1, 8, 16, 64, 4096`)
/// with `alloc -> write -> realloc -> dealloc` and 10,000-op chaos sequence.
#[test]
fn boundary_and_chaos_alloc_realloc_dealloc_preserves_contents_and_stats() {
    let before = yimalloc::heap_stats();
    let boundary_sizes = [0usize, 1, 15, 16, 17, 1024, 1025, 16384, 16385, 65536];
    let aligns = [1usize, 8, 16, 64, 4096];

    for &align in &aligns {
        for &old_size in &boundary_sizes {
            for &new_size in &[1usize, 15, 17, 16384, 16385] {
                let l = Layout::from_size_align(old_size, align).unwrap();
                unsafe {
                    let p = A.alloc(l);
                    assert!(!p.is_null());
                    assert_eq!((p as usize) % align, 0);
                    let tag = ((old_size ^ new_size ^ align) & 0xFF) as u8 | 1;
                    std::ptr::write_bytes(p, tag, old_size);
                    let q = A.realloc(p, l, new_size);
                    assert!(!q.is_null());
                    assert_eq!((q as usize) % align, 0);
                    let check = old_size.min(new_size);
                    assert!(std::slice::from_raw_parts(q, check)
                        .iter()
                        .all(|&b| b == tag));
                    std::ptr::write_bytes(q, tag ^ 0x55, new_size);
                    assert!(std::slice::from_raw_parts(q, new_size)
                        .iter()
                        .all(|&b| b == (tag ^ 0x55)));
                    A.dealloc(q, Layout::from_size_align(new_size, align).unwrap());
                }
            }
        }
    }

    // Randomized chaos sequence of alloc, half-free, realloc grow/shrink, drain.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    let ops = if cfg!(miri) { 300 } else { 10_000 };
    let mut rng = Lcg(0xC4A0_5EED_1234_5678);
    let mut live: Vec<(*mut u8, usize, usize, u8)> = Vec::new();

    for _ in 0..ops {
        let act = rng.below(100);
        if act < 45 || live.is_empty() {
            let size = match rng.below(10) {
                0 => 0,
                1..=6 => 1 + rng.below(2048),
                7..=8 => 16000 + rng.below(1024),
                _ => 65536 + rng.below(4096),
            };
            let align = aligns[rng.below(aligns.len())];
            let l = Layout::from_size_align(size, align).unwrap();
            let p = unsafe { A.alloc(l) };
            assert!(!p.is_null());
            assert_eq!((p as usize) % align, 0);
            let tag = (rng.next() as u8) | 1;
            unsafe { std::ptr::write_bytes(p, tag, size) };
            live.push((p, size, align, tag));
        } else if act < 75 {
            let i = rng.below(live.len());
            let (p, size, align, tag) = live.swap_remove(i);
            unsafe {
                assert!(std::slice::from_raw_parts(p, size)
                    .iter()
                    .all(|&b| b == tag));
                A.dealloc(p, Layout::from_size_align(size, align).unwrap());
            }
        } else {
            let i = rng.below(live.len());
            let (p, old_size, align, tag) = live[i];
            let new_size = match rng.below(4) {
                0 => 1 + rng.below(64),
                1 => 16380 + rng.below(64),
                2 => old_size.saturating_mul(2).clamp(1, 131072),
                _ => (old_size / 2).max(1),
            };
            let l = Layout::from_size_align(old_size, align).unwrap();
            let q = unsafe { A.realloc(p, l, new_size) };
            assert!(!q.is_null());
            assert_eq!((q as usize) % align, 0);
            let check = old_size.min(new_size);
            unsafe {
                assert!(std::slice::from_raw_parts(q, check)
                    .iter()
                    .all(|&b| b == tag));
                let new_tag = tag.wrapping_add(1) | 1;
                std::ptr::write_bytes(q, new_tag, new_size);
                live[i] = (q, new_size, align, new_tag);
            }
        }
    }
    for (p, size, align, tag) in live {
        unsafe {
            assert!(std::slice::from_raw_parts(p, size)
                .iter()
                .all(|&b| b == tag));
            A.dealloc(p, Layout::from_size_align(size, align).unwrap());
        }
    }

    if yimalloc::stats_enabled() {
        let after = yimalloc::heap_stats();
        assert_eq!(after.live_bytes, before.live_bytes, "chaos live_bytes leak");
        assert_eq!(
            after.live_allocations, before.live_allocations,
            "chaos live_allocations leak"
        );
    }
}
