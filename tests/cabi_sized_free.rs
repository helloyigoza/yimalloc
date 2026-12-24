//! E5 sized-free class-mismatch safety + SmallSeg epoch stress tests.
#![cfg(feature = "c-abi")]

use yimalloc::cabi::{
    yi_c_free, yi_c_free_aligned_sized, yi_c_free_sized, yi_c_malloc, yi_c_realloc,
};

#[test]
fn free_sized_wrong_size_hint_never_corrupts_bin_class() {
    unsafe {
        let real_sizes = [24usize, 100, 300, 1000, 5000];
        let fake_sizes = [8usize, 16, 48, 128, 256, 1024, 16384, 100_000];
        for &rs in &real_sizes {
            for &fs in &fake_sizes {
                for _ in 0..64 {
                    let p = yi_c_malloc(rs);
                    assert!(!p.is_null());
                    core::ptr::write_bytes(p, 0xAB, rs);
                    // Deliberately mismatched size hint (C23 UB by caller, but
                    // must never corrupt yimalloc's size-class bins):
                    yi_c_free_sized(p, fs, 16);
                    let q = yi_c_malloc(fs.min(16384));
                    assert!(!q.is_null());
                    core::ptr::write_bytes(q, 0xCD, fs.min(16384));
                    yi_c_free(q);
                }
            }
        }
        for &rs in &real_sizes {
            let p = yi_c_malloc(rs);
            yi_c_free_aligned_sized(p, 64, 8);
            yi_c_free_sized(core::ptr::null_mut(), 16, 16);
        }
        // Interior pointer via sized free must be rejected without corrupting block
        let p = yi_c_malloc(64);
        yi_c_free_sized(p.add(8), 64, 16);
        yi_c_free_sized(p, 64, 16);
    }
}

#[test]
fn realloc_shrink_hysteresis_preserves_alignment_and_data() {
    unsafe {
        // One-octave shrink (512 -> 300, both >= 16) stays in place or moves safely
        // with >=16B alignment and intact prefix bytes; 4096 -> 64 and 16384 -> 16
        // still move to a small class.
        let p = yi_c_malloc(512);
        core::ptr::write_bytes(p, 0x5A, 512);
        let q = yi_c_realloc(p, 300);
        assert!(!q.is_null());
        assert_eq!((q as usize) % 16, 0);
        assert!(core::slice::from_raw_parts(q, 300)
            .iter()
            .all(|&b| b == 0x5A));
        yi_c_free(q);

        for &(first, then) in &[(4096usize, 64usize), (16384, 16), (16384, 64), (8192, 16)] {
            let p = yi_c_malloc(first);
            let q = yi_c_realloc(p, then);
            assert!(!q.is_null());
            assert_eq!((q as usize) % 16, 0);
            let usable = yimalloc::cabi::yi_c_malloc_usable_size(q);
            assert!(
                usable <= 256,
                "shrink {first}->{then} pinned usable={usable}"
            );
            yi_c_free(q);
        }
    }
}

#[test]
fn epoch_cache_stress_concurrent_segment_churn() {
    use std::sync::{Arc, Barrier};
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for t in 0..4 {
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            for round in 0..25 {
                let mut ptrs = Vec::new();
                for i in 0..2000 {
                    let sz = 1024 + ((i + t * 37 + round) % 12000);
                    let p = unsafe { yi_c_malloc(sz) };
                    unsafe { (p as *mut u64).write(0x5555_aaaa_1234_5678) };
                    ptrs.push(p);
                }
                for &p in &ptrs {
                    unsafe { yi_c_free(p) };
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}
