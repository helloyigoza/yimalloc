//! Tests for `--features hardening` and `--features c-abi`.

#[cfg(feature = "c-abi")]
mod cabi_tests {
    use core::ptr::null_mut;
    use yimalloc::cabi::*;

    #[test]
    fn c_abi_round_trip_small_big_and_usable_size() {
        unsafe {
            assert_eq!(yi_c_malloc_usable_size(null_mut()), 0);
            yi_c_free(null_mut());

            for &sz in &[0usize, 1, 16, 63, 256, 4096, 16384, 20000, 65536, 1048576] {
                let p = yi_c_malloc(sz);
                assert!(!p.is_null(), "malloc({sz}) returned null");
                assert_eq!((p as usize) % 16, 0);
                let usable = yi_c_malloc_usable_size(p);
                assert!(usable >= sz.max(1), "usable={usable} < sz={sz}");
                core::ptr::write_bytes(p, 0x5A, sz);
                yi_c_free(p);
            }
        }
    }

    #[test]
    fn c_abi_calloc_and_overflow() {
        unsafe {
            assert!(yi_c_calloc(usize::MAX, 2).is_null());
            assert!(yi_c_reallocarray(null_mut(), usize::MAX, 4).is_null());

            for &(n, elem) in &[(0usize, 16usize), (16, 32), (64, 512), (4, 8192)] {
                let p = yi_c_calloc(n, elem);
                assert!(!p.is_null());
                let total = n * elem;
                let bytes = core::slice::from_raw_parts(p, total);
                assert!(bytes.iter().all(|&b| b == 0));
                yi_c_free(p);
            }
        }
    }

    #[test]
    fn c_abi_realloc_transitions() {
        unsafe {
            // realloc(NULL, sz) -> malloc(sz)
            let p0 = yi_c_realloc(null_mut(), 32);
            assert!(!p0.is_null());
            core::ptr::write_bytes(p0, 0x11, 32);

            // Same class in-place fast path (32 -> 24 when class is 32 B)
            let p1 = yi_c_realloc(p0, 24);
            assert_eq!(p1, p0);

            // Small -> big -> larger big -> small -> size 0 free
            let p2 = yi_c_realloc(p1, 24_000);
            assert!(!p2.is_null());
            assert!(core::slice::from_raw_parts(p2, 24).iter().all(|&b| b == 0x11));
            core::ptr::write_bytes(p2.add(24), 0x22, 24_000 - 24);

            let p3 = yi_c_realloc(p2, 80_000);
            assert!(!p3.is_null());
            assert!(core::slice::from_raw_parts(p3, 24).iter().all(|&b| b == 0x11));
            assert!(core::slice::from_raw_parts(p3.add(24), 24_000 - 24).iter().all(|&b| b == 0x22));

            let p4 = yi_c_realloc(p3, 64);
            assert!(!p4.is_null());
            assert!(core::slice::from_raw_parts(p4, 24).iter().all(|&b| b == 0x11));
            assert!(core::slice::from_raw_parts(p4.add(24), 40).iter().all(|&b| b == 0x22));

            assert!(yi_c_realloc(p4, 0).is_null());
        }
    }

    #[test]
    fn c_abi_aligned_alloc_and_posix_memalign() {
        unsafe {
            let mut out: *mut u8 = 0x1234 as *mut u8;
            // Invalid alignment (< sizeof(usize) or non-power-of-two) leaves *out untouched.
            assert_eq!(yi_c_posix_memalign(&mut out, 3, 64), 22);
            assert_eq!(out as usize, 0x1234);
            assert_eq!(yi_c_posix_memalign(&mut out, 4, 64), 22);
            assert_eq!(out as usize, 0x1234);

            for &align in &[8usize, 16, 64, 4096, 65536] {
                assert_eq!(yi_c_posix_memalign(&mut out, align, 200), 0);
                assert!(!out.is_null());
                assert_eq!((out as usize) % align, 0);
                core::ptr::write_bytes(out, 0x7E, 200);
                yi_c_free(out);
            }

            assert!(yi_c_aligned_alloc(24, 128).is_null());
            let va = yi_c_valloc(128);
            assert!(!va.is_null());
            assert_eq!((va as usize) % 4096, 0);
            yi_c_free(va);

            let pv = yi_c_pvalloc(1);
            assert!(!pv.is_null());
            assert_eq!((pv as usize) % 4096, 0);
            assert!(yi_c_malloc_usable_size(pv) >= 4096);
            yi_c_free(pv);
        }
    }

    #[test]
    fn c_abi_cross_thread_free_and_realloc() {
        #[derive(Clone, Copy)]
        struct SendPtr(*mut u8);
        unsafe impl Send for SendPtr {}

        let ptrs: Vec<SendPtr> = (0..512)
            .map(|i| unsafe {
                let sz = if i % 16 == 0 { 24_576 } else { 16 + (i % 64) * 16 };
                let p = yi_c_malloc(sz);
                assert!(!p.is_null());
                core::ptr::write_bytes(p, (i & 0xFF) as u8, sz.min(64));
                SendPtr(p)
            })
            .collect();

        std::thread::spawn(move || {
            for (i, sp) in ptrs.into_iter().enumerate() {
                unsafe {
                    let expected = (i & 0xFF) as u8;
                    assert_eq!(*sp.0, expected);
                    let r = yi_c_realloc(sp.0, 256);
                    assert!(!r.is_null());
                    assert_eq!(*r, expected);
                    yi_c_free(r);
                }
            }
        })
        .join()
        .unwrap();
    }
}

#[cfg(feature = "hardening")]
mod hardening_tests {
    use yimalloc::{benchmark_alloc, benchmark_dealloc};

    #[test]
    #[should_panic(expected = "double-free")]
    fn immediate_double_free_is_caught_in_release_mode() {
        // Use align > 16 so classical is exercised even under `--all-features`.
        let p = benchmark_alloc(64, 64);
        assert!(!p.is_null());
        unsafe {
            benchmark_dealloc(p, 64, 64);
            benchmark_dealloc(p, 64, 64);
        }
    }

    #[test]
    #[should_panic(expected = "wrong class")]
    fn class_mismatch_dealloc_is_caught_by_hardening() {
        let p = benchmark_alloc(32, 32);
        assert!(!p.is_null());
        unsafe { benchmark_dealloc(p, 128, 32) };
    }

    #[test]
    #[should_panic(expected = "misaligned pointer")]
    fn interior_misaligned_dealloc_is_caught_by_hardening() {
        let p = benchmark_alloc(64, 64);
        assert!(!p.is_null());
        unsafe { benchmark_dealloc(p.add(8), 64, 64) };
    }

    #[test]
    fn guarded_large_alloc_and_realloc_work() {
        let p = benchmark_alloc(32 * 1024, 16);
        assert!(!p.is_null());
        unsafe {
            core::ptr::write_bytes(p, 0x3C, 32 * 1024);
            let q = yimalloc::benchmark_realloc(p, 32 * 1024, 16, 128 * 1024);
            assert!(!q.is_null());
            assert!(core::slice::from_raw_parts(q, 32 * 1024)
                .iter()
                .all(|&b| b == 0x3C));
            benchmark_dealloc(q, 128 * 1024, 16);
        }
    }
}
