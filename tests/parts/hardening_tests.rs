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
