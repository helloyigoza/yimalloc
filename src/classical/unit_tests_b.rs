
/// A2 regression: `purge()` must release the global large-bin cache
/// (`LARGE_BINS_ARR`), not just the segment pools. Freed 64 KiB blocks
/// overflow this thread's 8-slot large cache (8 blocks retained there by
/// design) and land in the global bins; without the `purge_large_bins`
/// stage they would stay resident forever. Direct-VM only.
// Hardening routes large blocks to standalone mmap/munmap, so the global
// large-bin cache is never populated (same reason this test skips on the
// System-backed path).
#[cfg(not(feature = "hardening"))]
#[test]

fn purge_releases_global_large_bins() {
    let _g = locked();
    if !crate::os::uses_direct_vm() {
        eprintln!("skipping: no large bins on the System-backed path");
        return;
    }
    // Settle first so the measurement below is attributable.
    let _ = crate::purge();
    const BLOCK: usize = 64 * 1024;
    const N: usize = 16; // 8 fill the TLS slots, the rest must reach the bins
    let mut ptrs = Vec::with_capacity(N);
    for _ in 0..N {
        let p = crate::benchmark_alloc(BLOCK, 16);
        assert!(!p.is_null(), "large allocation failed");
        ptrs.push(p);
    }
    for p in ptrs {
        // SAFETY: paired with `benchmark_alloc(BLOCK, 16)` above.
        unsafe { crate::benchmark_dealloc(p, BLOCK, 16) };
    }
    // The evicted blocks sit in `LARGE_BINS_ARR`; one purge must get
    // them back to the OS (bin release + same-call warm-pool advice).
    let first = crate::purge();
    assert!(
        first >= (N - 8) * BLOCK,
        "purge() returned {first} bytes: the {N} freed 64 KiB blocks were not \
         released (expected at least {} from the large-bin stage)",
        (N - 8) * BLOCK
    );
    // The allocator keeps working afterwards and the bins stay drained of
    // this test's blocks.
    let p = crate::benchmark_alloc(BLOCK, 16);
    assert!(!p.is_null());
    // SAFETY: paired with the allocation just above.
    unsafe { crate::benchmark_dealloc(p, BLOCK, 16) };
    let _ = crate::purge();
    crate::classical::invariants::check_all();
}

#[test]
fn round_trip_every_small_class_and_natural_alignment() {
    let _g = locked();
    for idx in 0..SMALL_CLASSES {
        let size = class_size(idx);
        let nat = class_align(idx);
        let mut align = 1;
        while align <= nat {
            let layout = Layout::from_size_align(size, align).unwrap();
            // SAFETY: idx serves this layout; matching dealloc below.
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null(), "alloc idx={idx} align={align}");
            assert_eq!((p as usize) % nat, 0, "idx={idx} not naturally aligned");
            // SAFETY: block has >= size writable bytes.
            unsafe { std::ptr::write_bytes(p, 0x5a, size) };
            // SAFETY: pointer allocated above with this layout.
            unsafe { super::dealloc(p, layout) };
            align *= 2;
        }
    }
}

#[test]
fn cross_thread_free_while_owner_keeps_allocating() {
    let _g = locked();
    let layout = Layout::from_size_align(48, 16).unwrap();
    let c = crate::class::size_class(48).unwrap();
    let mut addrs = Vec::new();
    for _ in 0..300 {
        // SAFETY: matching dealloc in the spawned thread.
        let p = unsafe { super::alloc(layout, c) };
        assert!(!p.is_null());
        addrs.push(p as usize);
    }
    std::thread::scope(|s| {
        s.spawn(move || {
            for a in addrs {
                // SAFETY: allocated above with this layout.
                unsafe { super::dealloc(a as *mut u8, layout) };
            }
        });
        s.spawn(move || {
            let mut mine = Vec::new();
            for i in 0..3000u64 {
                // SAFETY: matching dealloc below.
                let p = unsafe { super::alloc(layout, c) };
                assert!(!p.is_null());
                // SAFETY: 48 writable bytes; tag beyond the link words.
                unsafe { (p.add(16) as *mut u64).write(i) };
                mine.push((p as usize, i));
            }
            for (a, i) in mine {
                // SAFETY: tag written above.
                assert_eq!(unsafe { ((a + 16) as *const u64).read() }, i);
                // SAFETY: allocated above.
                unsafe { super::dealloc(a as *mut u8, layout) };
            }
        });
    });
}

#[test]
fn churn_with_overlap_detection() {
    let _g = locked();
    let mut rng = Lcg(0x636c_6173_73ad_1234);
    let mut live: Vec<(*mut u8, Layout, u64)> = Vec::new();
    let mut addresses: HashSet<usize> = HashSet::new();
    let mut tag = 1u64;
    let ops = if cfg!(miri) { 2_000 } else { 20_000 };
    for _ in 0..ops {
        if rng.below(100) < 55 || live.is_empty() {
            let idx = rng.below(SMALL_CLASSES);
            let size = class_size(idx);
            let layout = Layout::from_size_align(size, 16).unwrap();
            // SAFETY: matching dealloc during this test.
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null());
            assert!(addresses.insert(p as usize), "overlapping block");
            let t = tag;
            tag += 1;
            // SAFETY: block >= 16 bytes; tag at offset 8.
            unsafe { core::ptr::write(p.add(8) as *mut u64, t) };
            live.push((p, layout, t));
        } else {
            let pos = rng.below(live.len());
            let (p, layout, t) = live.swap_remove(pos);
            // SAFETY: block allocated above.
            let read = unsafe { core::ptr::read(p.add(8) as *const u64) };
            assert_eq!(read, t, "tag corruption");
            assert!(addresses.remove(&(p as usize)));
            // SAFETY: matching dealloc.
            unsafe { super::dealloc(p, layout) };
        }
    }
    for (p, layout, _) in live.drain(..) {
        // SAFETY: matching dealloc.
        unsafe { super::dealloc(p, layout) };
    }
}

// Under `hardening-quarantine`, 1-in-4 sampled frees are deliberately held
// out of tcache/pages, so page-reuse timing differs by design (covered by
// `tests/quarantine.rs` and the RSS tests).
#[cfg(not(feature = "hardening-quarantine"))]
#[test]
fn warm_churn_reuses_pages() {
    let _g = locked();
    let layout = Layout::from_size_align(128, 16).unwrap();
    let warm = unsafe { super::alloc(layout, 7) };
    unsafe { super::dealloc(warm, layout) };
    let pages = test_page_count();
    for _ in 0..10_000 {
        // SAFETY: balanced alloc/dealloc.
        let p = unsafe { super::alloc(layout, 7) };
        assert!(!p.is_null());
        unsafe { super::dealloc(p, layout) };
    }
    assert_eq!(test_page_count(), pages, "new page after warm churn");
}

/// Thread churn must not leak thread caches (exit guard across platforms).
#[test]
fn exited_threads_return_their_caches() {
    let _g = locked();
    let layout = Layout::from_size_align(256, 16).unwrap();
    let c = crate::class::size_class(256).unwrap();
    let run = || {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            for _ in 0..100 {
                // SAFETY: matching dealloc below.
                v.push(unsafe { super::alloc(layout, c) } as usize);
            }
            for p in v {
                // SAFETY: allocated above.
                unsafe { super::dealloc(p as *mut u8, layout) };
            }
        })
        .join()
        .unwrap();
    };
    run();
    let pages = test_page_count();
    let rounds = if cfg!(miri) { 16 } else { 300 };
    for _ in 0..rounds {
        run();
    }
    assert!(test_page_count() <= pages + 2, "thread caches leaked");
}

/// Touch user TLS dropper *before* arming classical so LIFO TLS teardown
/// drops GUARD first (setting `DEAD`) and then DROPPER allocates/frees uncached.
#[test]
#[cfg(not(target_os = "windows"))]
fn tls_teardown_after_guard_drop_runs_uncached_without_leak() {
    let _g = locked();
    struct LateDropper;
    impl Drop for LateDropper {
        fn drop(&mut self) {
            let layout = Layout::from_size_align(128, 16).unwrap();
            let c = crate::class::size_class(128).unwrap();
            let tc = yimalloc_tc::with_tc(|t| unsafe { &*t });
            assert_eq!(tc.state, DEAD, "GUARD must drop before LateDropper");
            let p = unsafe { super::alloc(layout, c) };
            assert!(!p.is_null());
            unsafe { std::ptr::write_bytes(p, 0x5c, 128) };
            unsafe { super::dealloc(p, layout) };
            assert_eq!(tc.bins[usize::from(c)].head, 0);
        }
    }
    thread_local! {
        pub(in super::super) static LATE_DROPPER: LateDropper = const { LateDropper };
    }
    let run = || {
        std::thread::spawn(|| {
            LATE_DROPPER.with(|_| {});
            let layout = Layout::from_size_align(128, 16).unwrap();
            let c = crate::class::size_class(128).unwrap();
            let p = unsafe { super::alloc(layout, c) };
            assert!(!p.is_null());
            unsafe { super::dealloc(p, layout) };
        })
        .join()
        .unwrap();
    };
    run();
    let pages = test_page_count();
    let rounds = if cfg!(miri) { 12 } else { 100 };
    for _ in 0..rounds {
        run();
    }
    assert!(test_page_count() <= pages + 1, "DEAD-path teardown leaked");
}

/// Very first classical allocation occurs inside a user TLS destructor.
///
/// On Windows FLS teardown, populating an FLS slot for the very first time
/// inside a user `thread_local!` destructor is not guaranteed to invoke that
/// slot's exit callback during the same `RtlProcessFlsData` pass (documented
/// limitation in `src/classical/win_tls.rs`). Normal thread-exit cleanup and
/// `global_alloc::allocation_during_tls_teardown_*` are verified on Windows.
#[test]
#[cfg(not(target_os = "windows"))]
fn first_alloc_inside_tls_teardown_is_safe_and_does_not_leak() {
    let _g = locked();
    struct FirstAllocInDrop;
    impl Drop for FirstAllocInDrop {
        fn drop(&mut self) {
            let layout = Layout::from_size_align(256, 16).unwrap();
            let c = crate::class::size_class(256).unwrap();
            let p = unsafe { super::alloc(layout, c) };
            assert!(!p.is_null());
            unsafe { std::ptr::write_bytes(p, 0x33, 256) };
            unsafe { super::dealloc(p, layout) };
            // Also exercise large cache push during TLS teardown.
            let big_layout = Layout::from_size_align(64 * 1024, 16).unwrap();
            let big = unsafe { os::big_alloc(big_layout) };
            assert!(!big.is_null());
            if !large_cache_push(big, big_layout.size(), big_layout.align()) {
                unsafe { os::big_dealloc(big, big_layout) };
            }
        }
    }
    thread_local! {
        pub(in super::super) static FIRST_DROPPER: FirstAllocInDrop = const { FirstAllocInDrop };
    }
    let run = || {
        std::thread::spawn(|| {
            FIRST_DROPPER.with(|_| {});
        })
        .join()
        .unwrap();
    };
    run();
    let pages = test_page_count();
    let rounds = if cfg!(miri) { 12 } else { 100 };
    for _ in 0..rounds {
        run();
    }
    assert!(
        test_page_count() <= pages + 1,
        "TLS-dtor first alloc leaked"
    );
}

#[cfg(any(debug_assertions, feature = "hardening-light"))]
#[test]
fn masks_match_arrays_through_churn_purge_trim_and_flush_coldest() {
    let _g = locked();
    // Default Yimalloc on this thread's `TC`.
    let yi = yimalloc_tc::with_tc(|t| t);
    let _ = unsafe { tcache_purge(yi) };
    for round in 0..200 {
        let mut live: Vec<(*mut u8, usize, usize)> = Vec::new();
        for i in 0..600usize {
            let c = (i * 7 + round * 13) % SMALL_CLASSES;
            let sz = class_size(c);
            // SAFETY: `c` is a valid class.
            let p = unsafe { alloc_small(sz, c) };
            assert!(!p.is_null());
            live.push((p, sz, c));
            if i % 11 == 0 {
                // SAFETY: block allocated above with matching class.
                unsafe { dealloc_small(p, sz, c) };
                let _ = live.pop();
            }
            assert_mask_invariants(unsafe { &*yi });
        }
        for (p, sz, c) in live {
            // SAFETY: paired with alloc_small above.
            unsafe { dealloc_small(p, sz, c) };
        }
        assert_mask_invariants(unsafe { &*yi });
        let before = cached_bytes_of(unsafe { &*yi });
        if round % 3 == 0 {
            let released = unsafe { tcache_purge(yi) };
            assert_eq!(released, before);
            assert_eq!(cached_bytes_of(unsafe { &*yi }), 0);
            assert_eq!(unsafe { (*yi).state }, ARMED);
            assert_mask_invariants(unsafe { &*yi });
        } else if round % 3 == 1 {
            let target = before / 3;
            let freed = unsafe { tcache_trim(yi, target) };
            assert_eq!(freed, before - cached_bytes_of(unsafe { &*yi }));
            assert!(cached_bytes_of(unsafe { &*yi }) <= target);
            assert_eq!(unsafe { (*yi).state }, ARMED);
            assert_mask_invariants(unsafe { &*yi });
        } else {
            // Force budget enforcement via coldest flush directly.
            unsafe { flush_coldest(yi, usize::MAX) };
            assert_mask_invariants(unsafe { &*yi });
        }
    }
    // Large slot churn + purge (TLS large cache is disabled under hardening-light).
    if !cfg!(feature = "hardening-light") {
        for _ in 0..40 {
            let l = Layout::from_size_align(32 * 1024, 16).unwrap();
            // SAFETY: direct os big allocation pushed/freed in large cache.
            let p = unsafe { os::big_alloc_for::<crate::Yimalloc>(l) };
            assert!(!p.is_null());
            assert!(yimalloc_tc::with_tc(|t| large_cache_push_for(
                t,
                32 * 1024,
                16,
                p
            )));
            assert_mask_invariants(unsafe { &*yi });
        }
        assert!(cached_bytes_of(unsafe { &*yi }) > 0);
        assert_mask_invariants(unsafe { &*yi });
        let released = unsafe { tcache_purge(yi) };
        assert!(released > 0);
        assert_eq!(unsafe { (*yi).large_mask }, 0);
        assert_eq!(unsafe { (*yi).large_bytes }, 0);
    }
    assert_mask_invariants(unsafe { &*yi });
}

#[test]
fn current_tc_tracks_last_armed_profile_and_never_panics() {
    std::thread::spawn(|| {
        // Startup residue could arm Yimalloc; drain and check fresh spawn
        // that only touches FudChartsFootprint.
        let fp_tc = escape_agent_tc::with_tc(|t| t);
        let _ = unsafe { tcache_purge(fp_tc) };
        // Touch EscapeAgent TC on this thread so `CURRENT_TC` becomes its TC.
        let p = unsafe {
            <crate::profiles::EscapeAgent as TcacheEngine>::tcache_alloc_small(
                512,
                crate::class::class_index(512),
            )
        };
        assert!(!p.is_null());
        unsafe {
            <crate::profiles::EscapeAgent as TcacheEngine>::tcache_dealloc_small(
                p,
                512,
                crate::class::class_index(512),
            )
        };
        let cur = get_current_tc();
        assert_eq!(cur, fp_tc);
        assert!(!cur.is_null());
        let c = crate::class::class_index(512);
        assert_eq!(
            cached_bytes_of(unsafe { &*cur }),
            <crate::profiles::EscapeAgent as TcacheEngine>::tcache_cached_bytes_current_thread()
        );
        let released = unsafe { purge_current_thread_impl() };
        assert!(released > 0);
        assert_eq!(
            <crate::profiles::EscapeAgent as TcacheEngine>::tcache_cached_bytes_current_thread(),
            0
        );
        // EscapeAgent's TC stays ARMED; its bins are disarmed cleanly.
        assert_eq!(unsafe { (*cur).state }, ARMED);
        assert_mask_invariants(unsafe { &*cur });
        let _ = c;
    })
    .join()
    .unwrap();
}

// `stride_div`/`STRIDE_RECIP`/`build_stride_recips` only exist under this
// predicate (see their definitions), so the exhaustive cross-check must be
// gated identically — otherwise release/bench builds (debug_assertions OFF,
// no features) fail to compile this test target with E0425.
#[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
#[test]
fn stride_recip_matches_division_exhaustively() {
    let step = if cfg!(miri) { 131 } else { 1 };
    for c in 0..SMALL_CLASSES {
        let stride = class_size(c);
        let max_off = PAGE_SIZE - page_data_off(c);
        for off in (0..max_off).step_by(step) {
            let got = stride_div(c, off);
            assert_eq!(
                got,
                off / stride,
                "stride_div mismatch for class {c} (stride {stride}) at off {off}"
            );
        }
    }
}

#[cfg(feature = "hardening-light")]
#[test]
fn rekey_hardening_cookie_preserves_freelist_decoding() {
    #[repr(align(16))]
    struct AlignedBuf([u8; 512]);
    let mut nodes = [0usize; 8];
    let mut buf = AlignedBuf([0u8; 512]);
    let base = buf.0.as_mut_ptr() as usize;
    let old_cookie = 0x1234_5678_9ABC_DEF1usize;
    let new_cookie = 0xFEDC_BA98_7654_3211usize;
    for (i, slot) in nodes.iter_mut().enumerate() {
        *slot = base + i * 32;
    }
    unsafe {
        for (i, &node) in nodes.iter().enumerate() {
            let next = if i + 1 < nodes.len() { nodes[i + 1] } else { 0 };
            let stored = if next == 0 {
                0
            } else {
                next ^ mix_mask_with(node, 0, old_cookie)
            };
            *(node as *mut usize) = stored;
        }
        rekey_next_list(nodes[0], old_cookie, new_cookie);
        let mut cur = nodes[0];
        for &node in &nodes {
            assert_eq!(cur, node);
            let raw = *(cur as *const usize);
            cur = if raw == 0 {
                0
            } else {
                raw ^ mix_mask_with(cur, 0, new_cookie)
            };
        }
        assert_eq!(cur, 0);
    }
}
