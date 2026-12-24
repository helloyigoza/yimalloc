#[cfg(feature = "hardening-quarantine")]
mod quarantine_tests {
    use core::alloc::{GlobalAlloc, Layout};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn freed_block_is_not_immediately_reused() {
        unsafe {
            let layout = Layout::from_size_align(64, 64).unwrap();
            let p = yimalloc::Yimalloc.alloc(layout);
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0x5A, 64);
            yimalloc::Yimalloc.dealloc(p, layout);
            // `p` sits in the FIFO quarantine ring; an immediate allocation of
            // the same class must come from tcache/other free blocks, never `p`.
            let q = yimalloc::Yimalloc.alloc(layout);
            assert!(!q.is_null());
            assert_ne!(p, q, "quarantined pointer must not be returned immediately");
            yimalloc::Yimalloc.dealloc(q, layout);
        }
    }

    #[test]
    fn uaf_write_during_quarantine_panics_on_eviction() {
        let h = std::thread::spawn(|| {
            let layout = Layout::from_size_align(64, 64).unwrap();
            let res = catch_unwind(AssertUnwindSafe(|| unsafe {
                let a = yimalloc::Yimalloc.alloc(layout);
                assert!(!a.is_null());
                yimalloc::Yimalloc.dealloc(a, layout);
                // Corrupt A's poison while A sits in the quarantine ring.
                *a.add(24) = 0x41;
                // Force eviction by exceeding the 128 KiB byte budget with
                // 2048-byte blocks (at most 64 fit in the byte budget).
                let big_layout = Layout::from_size_align(2048, 64).unwrap();
                let mut ptrs = Vec::new();
                for _ in 0..1200 {
                    let p = yimalloc::Yimalloc.alloc(big_layout);
                    assert!(!p.is_null());
                    ptrs.push(p);
                }
                for p in ptrs {
                    yimalloc::Yimalloc.dealloc(p, big_layout);
                }
            }));
            match res {
                Ok(()) => panic!("UAF write during quarantine was not caught on eviction"),
                Err(err) => {
                    let msg = err
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| err.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    assert!(
                        msg.contains("write-after-free"),
                        "unexpected panic message: {msg:?}"
                    );
                }
            }
        });
        h.join().expect("test thread join");
    }
}
