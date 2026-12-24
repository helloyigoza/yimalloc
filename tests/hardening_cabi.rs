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
            assert!(core::slice::from_raw_parts(p2, 24)
                .iter()
                .all(|&b| b == 0x11));
            core::ptr::write_bytes(p2.add(24), 0x22, 24_000 - 24);

            let p3 = yi_c_realloc(p2, 80_000);
            assert!(!p3.is_null());
            assert!(core::slice::from_raw_parts(p3, 24)
                .iter()
                .all(|&b| b == 0x11));
            assert!(core::slice::from_raw_parts(p3.add(24), 24_000 - 24)
                .iter()
                .all(|&b| b == 0x22));

            let p4 = yi_c_realloc(p3, 64);
            assert!(!p4.is_null());
            assert!(core::slice::from_raw_parts(p4, 24)
                .iter()
                .all(|&b| b == 0x11));
            assert!(core::slice::from_raw_parts(p4.add(24), 40)
                .iter()
                .all(|&b| b == 0x22));

            assert!(yi_c_realloc(p4, 0).is_null());

            // Power-of-two malloc must shrink cleanly and not pin over-alignment.
            let p5 = yi_c_malloc(16384);
            assert!(!p5.is_null());
            core::ptr::write_bytes(p5, 0x33, 16384);
            let p6 = yi_c_realloc(p5, 16);
            assert!(!p6.is_null());
            assert!(yi_c_malloc_usable_size(p6) <= 64);
            assert!(core::slice::from_raw_parts(p6, 16)
                .iter()
                .all(|&b| b == 0x33));
            // Overflow / usize::MAX realloc must fail gracefully without panicking.
            assert!(yi_c_realloc(p6, usize::MAX).is_null());
            assert!(core::slice::from_raw_parts(p6, 16)
                .iter()
                .all(|&b| b == 0x33));
            yi_c_free(p6);
        }
    }

    #[cfg(feature = "stats")]
    #[test]
    fn c_abi_stats_never_underflow() {
        use core::sync::atomic::Ordering;
        static STATS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = STATS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let before = yimalloc::heap_stats().live_bytes;
        unsafe {
            let p1 = yi_c_malloc(10);
            let p2 = yi_c_calloc(1, 33);
            let p3 = yi_c_malloc(20_000);
            let mut p4 = null_mut();
            assert_eq!(yi_c_posix_memalign(&mut p4, 64, 17), 0);
            assert!(!p1.is_null() && !p2.is_null() && !p3.is_null() && !p4.is_null());
            let p1 = yi_c_realloc(p1, 40);
            assert!(!p1.is_null());
            let p3 = yi_c_realloc(p3, 12);
            assert!(!p3.is_null());
            let p4 = yi_c_realloc(p4, 300);
            assert!(!p4.is_null());
            core::sync::atomic::fence(Ordering::SeqCst);
            yi_c_free(p1);
            yi_c_free(p2);
            yi_c_free(p3);
            yi_c_free(p4);
        }
        let after = yimalloc::heap_stats().live_bytes;
        assert_eq!(
            after, before,
            "C-ABI stats must remain balanced (no underflow)"
        );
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
    fn c_abi_realloc_shrink_does_not_pin_class_alignment() {
        // Regression: a block in a naturally-over-aligned class (16384 B block
        // has class_align 16384) must not force the replacement into the same
        // huge class. `cabi_small_info` reports the *class* alignment, which is
        // an upper bound, not the alignment the caller asked for; using it as
        // the new allocation's alignment would pin 16 KiB for a 16-byte request.
        // C/POSIX `realloc` only guarantees fundamental alignment, so shrinking
        // must keep the block small.
        unsafe {
            for &(first, then) in &[(16384usize, 16usize), (16384, 64), (8192, 16)] {
                let p = yi_c_malloc(first);
                assert!(!p.is_null());
                core::ptr::write_bytes(p, 0x3C, first);
                let q = yi_c_realloc(p, then);
                assert!(!q.is_null(), "realloc({first}->{then}) returned null");
                assert_eq!(
                    (q as usize) % 16,
                    0,
                    "realloc must keep at least fundamental alignment"
                );
                let usable = yi_c_malloc_usable_size(q);
                assert!(
                    usable <= 256,
                    "shrink pinned a large class: usable={usable} for then={then}"
                );
                assert!(core::slice::from_raw_parts(q, then)
                    .iter()
                    .all(|&b| b == 0x3C));
                yi_c_free(q);
            }
        }
    }

    #[test]
    fn c_abi_pvalloc_near_usize_max_fails_instead_of_shrinking() {
        unsafe {
            // `pvalloc` rounds up to a page multiple. A `saturating_add` here
            // would wrap down to a *smaller* size and hand out a block tinier
            // than requested; oversized requests must simply fail.
            assert!(yi_c_pvalloc(usize::MAX).is_null());
            assert!(yi_c_pvalloc(usize::MAX - 1).is_null());
            assert!(yi_c_pvalloc(usize::MAX - 4095).is_null());
            // The largest size that still rounds up cleanly must not shrink:
            // it fails on allocation size (not on a wrapped rounding).
            assert!(yi_c_pvalloc(usize::MAX - 4096).is_null());

            // Normal page rounding still works.
            let p = yi_c_pvalloc(1);
            assert!(!p.is_null());
            assert!((yi_c_malloc_usable_size(p)) >= 4096);
            yi_c_free(p);
        }
    }

    #[test]
    fn c_abi_interior_pointer_is_rejected_and_usable_size_reports_bucket() {
        unsafe {
            let p = yi_c_malloc(64);
            assert!(!p.is_null());
            assert_eq!(yi_c_malloc_usable_size(p), 64);
            // Interior pointers must not report a stride or corrupt the block.
            assert_eq!(yi_c_malloc_usable_size(p.add(8)), 0);
            assert_eq!(yi_c_malloc_usable_size(p.add(16)), 0);
            yi_c_free(p.add(8));
            assert_eq!(yi_c_malloc_usable_size(p), 64);
            core::ptr::write_bytes(p, 0x3C, 64);
            assert!(core::slice::from_raw_parts(p, 64)
                .iter()
                .all(|&b| b == 0x3C));
            yi_c_free(p);

            // 1..8 MiB allocations use the big sub-buckets; usable size must
            // report the rounded capacity, not just the requested byte count.
            // Keep the Miri run to one moderate foreign allocation.
            let bucket_sizes: &[usize] = if cfg!(miri) {
                &[1_200_000]
            } else {
                &[1_200_000, 3_000_000, 6_000_000]
            };
            for &req in bucket_sizes {
                let q = yi_c_malloc(req);
                assert!(!q.is_null(), "malloc({req}) failed");
                let usable = yi_c_malloc_usable_size(q);
                assert!(usable >= req, "usable={usable} < req={req}");
                assert!(
                    usable > req,
                    "usable size under-reports rounded bucket for req={req}"
                );
                assert_eq!(usable % 4096, 0);
                yi_c_free(q);
            }
        }
    }

    #[cfg(all(feature = "hardening", feature = "x-freelist"))]
    #[test]
    fn c_abi_realloc_respects_hardening_over_experimental_route() {
        unsafe {
            let p = yi_c_malloc(20_000);
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0x11, 20_000);
            let q = yi_c_realloc(p, 64);
            assert!(!q.is_null());
            assert_eq!(core::slice::from_raw_parts(q, 64), &[0x11; 64]);
            yi_c_free(q);
        }
    }

    #[test]
    fn c_abi_cross_thread_free_and_realloc() {
        #[derive(Clone, Copy)]
        struct SendPtr(*mut u8);
        unsafe impl Send for SendPtr {}

        let ptrs: Vec<SendPtr> = (0..512)
            .map(|i| unsafe {
                let sz = if i % 16 == 0 {
                    24_576
                } else {
                    16 + (i % 64) * 16
                };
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
    #[should_panic(expected = "double-free")]
    fn non_consecutive_double_free_is_caught_by_hardening() {
        let a = benchmark_alloc(64, 64);
        let b = benchmark_alloc(64, 64);
        assert!(!a.is_null() && !b.is_null());
        unsafe {
            benchmark_dealloc(a, 64, 64);
            benchmark_dealloc(b, 64, 64);
            benchmark_dealloc(a, 64, 64);
        }
    }

    #[cfg(not(any(
        feature = "x-freelist",
        feature = "x-slab",
        feature = "x-arena",
        feature = "x-bitmap"
    )))]
    #[test]
    #[should_panic(expected = "double-free")]
    fn small_16b_double_free_is_caught_by_hardening() {
        let a = benchmark_alloc(16, 16);
        let b = benchmark_alloc(16, 16);
        assert!(!a.is_null() && !b.is_null());
        unsafe {
            benchmark_dealloc(a, 16, 16);
            benchmark_dealloc(b, 16, 16);
            benchmark_dealloc(a, 16, 16);
        }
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
            // Tcache.large must be disabled under hardening, so a fresh large alloc
            // does not reuse `q` directly out of an unpoisoned TLS slot.
            let fresh = benchmark_alloc(128 * 1024, 16);
            assert!(!fresh.is_null());
            core::ptr::write_bytes(fresh, 0x71, 128 * 1024);
            benchmark_dealloc(fresh, 128 * 1024, 16);
        }
    }

    #[test]
    fn realloc_usize_max_returns_null_without_panicking() {
        use core::alloc::{GlobalAlloc, Layout};
        let layout = Layout::from_size_align(64, 64).unwrap();
        unsafe {
            let p = yimalloc::Yimalloc.alloc(layout);
            assert!(!p.is_null());
            assert!(yimalloc::Yimalloc.realloc(p, layout, usize::MAX).is_null());
            yimalloc::Yimalloc.dealloc(p, layout);
        }
    }

    /// `--features hardening` poisons bytes `16..bsize` on free (the first 16
    /// bytes hold the freelist/chain link words and cannot be poisoned).
    ///
    /// WHITE-BOX: this reads memory the allocator considers free. It is valid
    /// only because the block is still cached in this thread's tcache bin and
    /// remains mapped; it is not general-use code. Gated off Miri, which models
    /// freeing as invalidating the allocation, and gated to `align > 16` so the
    /// classical route (the only one with poisoning) is exercised even under
    /// `--all-features`, where the small `x-*` experiments take precedence.
    #[cfg(not(miri))]
    #[test]
    fn poisoning_covers_16_to_bsize() {
        use core::alloc::{GlobalAlloc, Layout};

        // `size` is a multiple of the alignment, so the class capacity equals
        // the requested size (`bsize == size`) and the poison range is exactly
        // `16..size`.
        for &size in &[64usize, 256] {
            let layout = Layout::from_size_align(size, size).unwrap();
            // SAFETY: valid layout; `p` is freed exactly once below.
            let p = unsafe { yimalloc::Yimalloc.alloc(layout) };
            assert!(!p.is_null(), "alloc({size}) failed");
            // Distinguish unpoisoned tail from poison: pre-fill with 0x00.
            // SAFETY: `p` has `size` writable bytes.
            unsafe { core::ptr::write_bytes(p, 0x00, size) };
            // SAFETY: `p` came from the matching alloc call.
            unsafe { yimalloc::Yimalloc.dealloc(p, layout) };

            // SAFETY (white-box): `p` was just freed on this thread and the
            // block stays cached, so its bytes are still mapped and readable.
            for i in 16..size {
                let b = unsafe { core::ptr::read_volatile(p.add(i)) };
                assert_eq!(
                    b, 0xDF,
                    "size={size}: byte {i} of the freed block was not poisoned"
                );
            }
        }
    }

    /// A second free under `--features hardening` must panic.
    ///
    /// Run in a spawned thread so the panic cannot poison the rest of the
    /// suite; the thread performs no further allocations after the observed
    /// panic (its TLS tcache is drained during unwinding, which is the normal
    /// thread-exit path). The block was pushed to the bin once; the panicking
    /// second free aborts before touching the free list, so allocator state is
    /// consistent afterwards.
    #[test]
    fn double_free_panics_under_hardening() {
        use core::alloc::{GlobalAlloc, Layout};

        // `align > 16` keeps the block on the classical route (the hardening
        // bitmap lives there) even under `--all-features`.
        let layout = Layout::from_size_align(64, 64).unwrap();
        let h = std::thread::spawn(move || {
            // SAFETY: valid layout; first free is legitimate.
            let p = unsafe { yimalloc::Yimalloc.alloc(layout) };
            assert!(!p.is_null(), "alloc(64) failed");
            // SAFETY: `p` came from the matching alloc call.
            unsafe { yimalloc::Yimalloc.dealloc(p, layout) };
            // SAFETY: this SECOND free is the deliberate double-free under
            // test; the hardening bitmap must turn it into a panic.
            unsafe { yimalloc::Yimalloc.dealloc(p, layout) };
        });

        let err = match h.join() {
            Ok(()) => panic!("second free did not panic under --features hardening"),
            Err(payload) => payload,
        };
        let msg = err
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| err.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(
            msg.contains("double-free"),
            "double-free panic carried unexpected message: {msg:?}"
        );
    }

    #[cfg(not(feature = "hardening-quarantine"))]
    #[test]
    fn write_after_free_panics_under_hardening() {
        use core::alloc::{GlobalAlloc, Layout};

        let layout = Layout::from_size_align(64, 16).unwrap();
        let h = std::thread::spawn(move || {
            let p = unsafe { yimalloc::Yimalloc.alloc(layout) };
            assert!(!p.is_null(), "alloc(64) failed");
            unsafe { yimalloc::Yimalloc.dealloc(p, layout) };
            // Simulate a UAF write into the poisoned region [16..64).
            unsafe { *p.add(24) = 0x41 };
            let _reused = unsafe { yimalloc::Yimalloc.alloc(layout) };
        });

        let err = match h.join() {
            Ok(()) => panic!("write-after-free did not panic under --features hardening"),
            Err(payload) => payload,
        };
        let msg = err
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| err.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(
            msg.contains("write-after-free"),
            "write-after-free panic carried unexpected message: {msg:?}"
        );
    }

    /// Under `hardening-quarantine`, sampled small blocks sit in a FIFO ring and
    /// UAF poison is verified on quarantine eviction rather than immediate reuse.
    #[cfg(feature = "hardening-quarantine")]
    #[test]
    fn write_after_free_panics_on_quarantine_eviction() {
        use core::alloc::{GlobalAlloc, Layout};
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let layout = Layout::from_size_align(64, 16).unwrap();
        let big_layout = Layout::from_size_align(2048, 16).unwrap();
        let h = std::thread::spawn(move || {
            let res = catch_unwind(AssertUnwindSafe(|| unsafe {
                let p = yimalloc::Yimalloc.alloc(layout);
                assert!(!p.is_null(), "alloc(64) failed");
                yimalloc::Yimalloc.dealloc(p, layout);
                // Simulate a UAF write into the poisoned region [16..64).
                *p.add(24) = 0x41;
                // Force eviction by exceeding the 128 KiB quarantine budget
                // with 2048-byte blocks (at most 64 fit in 128 KiB).
                let mut ptrs = Vec::new();
                for _ in 0..1200 {
                    let q = yimalloc::Yimalloc.alloc(big_layout);
                    assert!(!q.is_null());
                    ptrs.push(q);
                }
                for q in ptrs {
                    yimalloc::Yimalloc.dealloc(q, big_layout);
                }
            }));
            match res {
                Ok(()) => panic!("write-after-free did not panic on quarantine eviction"),
                Err(err) => {
                    let msg = err
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| err.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    assert!(
                        msg.contains("write-after-free"),
                        "write-after-free panic carried unexpected message: {msg:?}"
                    );
                }
            }
        });
        h.join().expect("test thread join");
    }
}
