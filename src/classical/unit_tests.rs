//! `unit_tests` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
use std::collections::HashSet;
use std::sync::{Mutex as TestMutex, MutexGuard, PoisonError};

pub(crate) static TEST_LOCK: TestMutex<()> = TestMutex::new(());
fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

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

#[test]
fn caps_and_batches_are_consistent() {
    for (c, &cap) in CAPS.iter().enumerate() {
        assert!((4..=128).contains(&cap));
        assert!(batch(c) >= 2 && batch(c) < cap as usize);
    }
}

#[test]
fn profile_large_slot_params_and_shared_tcache_layout() {
    assert_eq!(LARGE_SLOTS, 8);
    assert_eq!(yimalloc_tc::PARAMS.large_slots, 8);
    assert_eq!(escape_agent_tc::PARAMS.large_slots, 4);
    assert_eq!(fud_charts_app_tc::PARAMS.large_slots, 12);
    assert_eq!(fud_charts_footprint_tc::PARAMS.large_slots, 16);
    // All profiles share one `Tcache` type and one set of PolicyParams fields.
    assert_eq!(yimalloc_tc::PARAMS.caps, CAPS);
    assert_ne!(
        escape_agent_tc::PARAMS.bin_budget,
        yimalloc_tc::PARAMS.bin_budget
    );
}

#[test]
fn tcache_cached_bytes_matches_bins_and_spares() {
    let _guard = locked();
    let sizes = [16usize, 48, 128, 1024, 8192];
    let mut live = Vec::new();
    for &size in &sizes {
        let c = crate::class::class_index(size);
        for _ in 0..64 {
            // SAFETY: internal instance; freed below.
            let p = unsafe { alloc_small(size, c) };
            assert!(!p.is_null());
            live.push((p, size, c));
        }
    }
    for (p, size, c) in live {
        // SAFETY: pointer was allocated above with class `c`.
        unsafe { dealloc_small(p, size, c) };
    }
    check_tcache_accounting();
    assert!(
        cached_bytes_current_thread() > 0,
        "expected cached bytes after freeing a size mix"
    );
}

/// Value used to derive test block addresses: 16-byte-aligned locals with
/// a stable relative layout (every classical block is 16-byte aligned).
#[cfg(feature = "hardening-light")]
fn test_blocks() -> Vec<usize> {
    let local = [0u8; 512];
    let base = local.as_ptr() as usize & !0xF;
    (0..16).map(|i| base + i * 16).collect()
}

/// `next_mask` and `chain_mask` must be domain separated on every block.
#[cfg(feature = "hardening-light")]
#[test]
fn link_masks_separate_next_and_chain_domains() {
    for block in test_blocks() {
        assert_ne!(
            next_mask(block),
            chain_mask(block),
            "collapsed link masks at block {block:#x}"
        );
        // Distinct addresses (16 bytes apart) must also differ: the old
        // mask cleared the only bit that `^ 0x10` could affect.
        assert_ne!(
            next_mask(block),
            next_mask(block + 16),
            "next_mask not address sensitive at {block:#x}"
        );
        assert_ne!(
            chain_mask(block),
            chain_mask(block + 16),
            "chain_mask not address sensitive at {block:#x}"
        );
    }
}

/// Encode/decode must round-trip in both link domains and keep `0`
/// reserved for list termination.
#[cfg(feature = "hardening-light")]
#[test]
fn link_mask_round_trip_and_null_sentinel() {
    let blocks = test_blocks();
    for &block in &blocks {
        for &next in &blocks {
            // Low nibble of a valid block pointer is zero (16-alignment).
            assert_eq!(next & 0xF, 0);
            let stored_next = next ^ next_mask(block);
            let stored_chain = next ^ chain_mask(block);
            // The mask is invertible via XOR, so decoding recovers `next`
            // and the decoded low nibble is 16-alignment-clean.
            assert_eq!(stored_next ^ next_mask(block), next);
            assert_eq!(stored_chain ^ chain_mask(block), next);
            assert_eq!((stored_next ^ next_mask(block)) & 0xF, 0);
            assert_eq!((stored_chain ^ chain_mask(block)) & 0xF, 0);
            // A non-null 16-aligned value must never encode to `0`.
            assert_ne!(stored_next, 0, "next link encoded to the null sentinel");
            assert_ne!(stored_chain, 0, "chain link encoded to the null sentinel");
        }
    }
    // Non-zero masks are what makes the sentinel unique: an encoded word
    // of 0 is then exactly the "end of list" marker.
    for block in test_blocks() {
        assert_ne!(next_mask(block), 0);
        assert_ne!(chain_mask(block), 0);
    }
}

/// The auditor must pass on a freshly initialised allocator.
#[test]
fn invariants_hold_on_clean_state() {
    let _g = locked();
    crate::classical::invariants::check_all();
}

/// Every per-page accounting identity must survive a full alloc/free cycle
/// across every class, including the transitions through CENTRAL, the
/// retained empty page and the unmap path.
#[test]
fn invariants_hold_through_alloc_free_cycles() {
    let _g = locked();
    for idx in 0..SMALL_CLASSES {
        let size = class_size(idx);
        let layout = Layout::from_size_align(size, 16).unwrap();
        let mut live = Vec::new();
        // More than one page per class so `avail_head` has several entries.
        let capacity = (PAGE_SIZE - page_data_off(idx)) / size;
        for _ in 0..(capacity * 2 + 3) {
            // SAFETY: `idx` serves this layout.
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null(), "alloc failed class {idx}");
            live.push(p);
        }
        // Live blocks must be reflected as in_use, not free.
        crate::classical::invariants::check_class(idx);
        for p in live {
            // SAFETY: allocated above with this layout.
            unsafe { super::dealloc(p, layout) };
        }
        // Everything returned: accounting must still be exact.
        crate::classical::invariants::check_class(idx);
    }
    crate::classical::invariants::check_all();
}

/// Returns that overflow the thread cache (forcing `flush_slow`, chain
/// pushes into CENTRAL, and page reclamation) must keep every invariant.
#[test]
fn invariants_hold_through_overflow_and_reclaim() {
    let _g = locked();
    let idx = 3usize; // 64 B
    let size = class_size(idx);
    let layout = Layout::from_size_align(size, 16).unwrap();
    // Far more than `CAPS[c]` so the bin overflows repeatedly.
    let cap = CAPS[idx] as usize;
    for _ in 0..8 {
        let mut live = Vec::new();
        for _ in 0..(cap * 3) {
            // SAFETY: matching dealloc below.
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null());
            live.push(p);
        }
        for p in live.drain(..) {
            // SAFETY: allocated above.
            unsafe { super::dealloc(p, layout) };
        }
    }
    crate::classical::invariants::check_class(idx);
    crate::classical::invariants::check_all();
}

/// Transfer-ring handoff between threads must leave pages fully accounted.
#[test]
fn invariants_hold_after_cross_thread_transfer() {
    let _g = locked();
    let idx = 5usize; // 96 B
    let size = class_size(idx);
    let layout = Layout::from_size_align(size, 16).unwrap();
    let mut addrs = Vec::new();
    for _ in 0..400 {
        // SAFETY: matching dealloc on the other thread.
        let p = unsafe { super::alloc(layout, idx as u8) };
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
    });
    // The freeing thread's cache is drained on exit; whatever is left must
    // still satisfy the identities.
    crate::classical::invariants::check_class(idx);
    crate::classical::invariants::check_all();
}

/// Cross-thread frees that overflow the freeing thread's cache push whole
/// chains into the lock-free TRANSFER rings. Once both threads are joined
/// the rings are quiescent, so the auditor's ring checks must pass with
/// non-empty shards (i.e. the ring path is really exercised).
#[test]
fn transfer_rings_pass_auditor_when_populated() {
    let _g = locked();
    let idx = 5usize; // 96 B: several chains fit in the 4 shards
    let size = class_size(idx);
    let layout = Layout::from_size_align(size, 16).unwrap();
    // Drain chains parked by earlier tests so this test's ring accounting
    // is deterministic (the unit-test binary never installs yimalloc as
    // the global allocator, so no other thread touches these rings while
    // `TEST_LOCK` is held).
    // SAFETY: `transfer_pop` returns a 0-terminated `batch(c)` chain.
    while let Some(chain) = transfer_pop(idx, 0) {
        let mut unmap = 0usize;
        {
            let mut central = lock(&CENTRAL[idx].0);
            // SAFETY: chain blocks are free blocks of class `idx`.
            unsafe { return_blocks_to_pages(&mut central, chain, idx, &mut unmap) };
        }
        // SAFETY: pages queued by `return_blocks_to_pages` are empty.
        unsafe { unmap_pages(unmap) };
    }
    let parked = || -> isize {
        let mut n = 0isize;
        for shard in &TRANSFER[idx] {
            let h = shard.head.0.load(core::sync::atomic::Ordering::Acquire);
            let t = shard.tail.0.load(core::sync::atomic::Ordering::Acquire);
            n += t.wrapping_sub(h) as isize;
        }
        n
    };
    assert_eq!(parked(), 0, "test setup: transfer rings not drained");

    let count = batch(idx) * 5;
    let mut addrs = Vec::new();
    for _ in 0..count {
        // SAFETY: matching dealloc on the other thread.
        let p = unsafe { super::alloc(layout, idx as u8) };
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
    });
    assert!(
        parked() > 0,
        "test setup: freeing thread never parked a chain in TRANSFER"
    );
    crate::classical::invariants::check_class(idx);
    crate::classical::invariants::check_all();
}

/// The auditor must reject a 2-node cycle spliced into `central.loose`,
/// and the splice must be exactly reversible afterwards.
#[test]
fn loose_list_cycle_is_detected_and_reversible() {
    let _g = locked();
    let idx = 0usize; // 16 B: smallest walk cap (4 * batch + 64)
    let size = class_size(idx);
    let layout = Layout::from_size_align(size, 16).unwrap();
    // SAFETY: matching dealloc at the end of the test.
    let a = unsafe { super::alloc(layout, idx as u8) } as usize;
    // SAFETY: as above.
    let b = unsafe { super::alloc(layout, idx as u8) } as usize;
    assert!(a != 0 && b != 0 && a != b);
    let saved_loose = unsafe {
        let mut central = lock(&CENTRAL[idx].0);
        let saved = central.loose;
        // SAFETY: `a`/`b` are free-block-shaped (16-aligned) and owned by
        // this test; `central.loose` is protected by the lock.
        set_next(a, b);
        set_next(b, a);
        central.loose = a;
        saved
    };
    let caught = std::panic::catch_unwind(|| {
        crate::classical::invariants::check_class(idx);
    });
    assert!(caught.is_err(), "auditor missed a loose-list cycle");
    // Restore exactly: the auditor does not mutate, so `loose` is still `a`.
    unsafe {
        let mut central = lock(&CENTRAL[idx].0);
        if central.loose == a {
            central.loose = saved_loose;
        }
        set_next(a, 0);
        set_next(b, 0);
    }
    // The restored state must be clean again.
    crate::classical::invariants::check_class(idx);
    // SAFETY: both blocks were allocated above and are off any list now.
    unsafe {
        super::dealloc(a as *mut u8, layout);
        super::dealloc(b as *mut u8, layout);
    }
    crate::classical::invariants::check_class(idx);
}

/// `purge_central` must return the retained `empty_page` of every class to
/// the OS, report exactly `PAGE_SIZE` per page, and be idempotent.
#[test]
fn purge_central_releases_only_retained_empty_pages() {
    let _g = locked();
    // Clear any pages retained by earlier tests so the byte accounting of
    // the next call is exactly one page.
    let _ = super::purge_central();
    for (c, slot) in CENTRAL.iter().enumerate() {
        let central = lock(&slot.0);
        assert_eq!(
            central.empty_page, 0,
            "purge left an empty page in class {c}"
        );
    }
    // Install a retained empty page exactly as `return_blocks_to_pages`
    // does for the last block of a page: reset, then store in `empty_page`.
    let idx = 3usize; // 64 B
    let layout = Layout::from_size_align(class_size(idx), 16).unwrap();
    // A live allocation of the same class must survive the purge. Take it
    // first: `empty_page` is clear for every class at this point, so this
    // cannot consume the page installed below.
    // SAFETY: `idx` serves this layout; matching dealloc below.
    let live = unsafe { super::alloc(layout, idx as u8) };
    assert!(!live.is_null());
    // That allocation can arm the thread cache and push a re-entrant
    // scratch block through `flush_slow`, which may retain a page on some
    // other class. Count those pages so the byte assertion stays exact.
    let others_retained: usize = (0..SMALL_CLASSES)
        .filter(|&c| c != idx)
        .filter(|&c| lock(&CENTRAL[c].0).empty_page != 0)
        .count();
    let base = new_page(idx).expect("OS page allocation failed");
    {
        let mut central = lock(&CENTRAL[idx].0);
        // SAFETY: `base` is a fresh, exclusively owned page of this class.
        unsafe { reset_page_empty(base) };
        central.empty_page = base;
    }

    assert_eq!(
        super::purge_central(),
        (others_retained + 1) * PAGE_SIZE,
        "purge must report one 64 KiB page per retained empty page"
    );
    assert_eq!(
        lock(&CENTRAL[idx].0).empty_page,
        0,
        "emptied page not cleared"
    );
    for (c, slot) in CENTRAL.iter().enumerate() {
        assert_eq!(lock(&slot.0).empty_page, 0, "class {c} not purged");
    }
    // Idempotent: nothing left to release.
    assert_eq!(super::purge_central(), 0);
    // Accounting and the allocator still work after the unmap.
    crate::classical::invariants::check_class(idx);
    // SAFETY: `live` was allocated above with this layout.
    unsafe { super::dealloc(live, layout) };
    crate::classical::invariants::check_all();
}

/// Regression for the purge-ordering defect: `purge()` must drain the
/// central caches BEFORE advising the OS warm pools, so a page released by
/// `purge_central` is advised by the `purge_warm_pools` stage of the SAME
/// call instead of staying resident until the next `purge()`.
///
/// Setup makes the retained-dirty path deterministic: a planted empty page
/// (exactly what `return_blocks_to_pages` leaves behind) shares its 2 MiB
/// segment with a second, still-allocated slice, so `os::free_small_page`
/// cannot take its full-segment-unmap branch and must mark the slice warm
/// dirty. The contract is then observable without reaching into `os`:
///
/// * correct order: stage 3 advises that slice in the same call, so an
///   immediately following `purge()` releases nothing (`second == 0`);
/// * old order: the slice is deposited after the advice, so the second
///   call releases at least one 64 KiB slice.
///
/// The test is direct-VM only: the `System` backend has no warm pools.
#[test]
fn purge_settles_in_one_call_ordering_regression() {
    let _g = locked();
    if !crate::os::uses_direct_vm() {
        eprintln!("skipping: no warm pools on the System-backed path");
        return;
    }
    const SEG_MASK: usize = 2 * 1024 * 1024 - 1;
    // Settle every pool and central cache first.
    let _ = crate::purge();
    let c = 7usize; // 128 B class

    // 1) Take two slices from the pool. The second allocation is served
    //    from the pool's `avail_hint` (the just-activated segment), so the
    //    pair shares a segment deterministically: the segment cannot be
    //    emptied by freeing either one alone.
    let page = new_page(c).expect("OS page allocation failed");
    let seg = page & !SEG_MASK;
    let live = crate::os::alloc_small_page();
    assert!(!live.is_null(), "second slice allocation failed");
    assert_eq!(
        (live as usize) & !SEG_MASK,
        seg,
        "test setup: second slice did not land in the planted page's segment"
    );
    assert_ne!(
        live as usize & !(PAGE_SIZE - 1),
        page,
        "test setup: same slice twice"
    );
    // 2) Plant an empty page exactly as `return_blocks_to_pages` does.
    {
        let mut central = lock(&CENTRAL[c].0);
        assert_eq!(
            central.empty_page, 0,
            "test setup: empty_page already retained"
        );
        // SAFETY: fresh, exclusively owned page of this class.
        unsafe { reset_page_empty(page) };
        central.empty_page = page;
    }
    // 3) One purge must reclaim both the unmapped page and the warm slice
    //    it becomes; a second purge has nothing left to do.
    let first = crate::purge();
    assert!(
        first >= PAGE_SIZE,
        "purge() reported {first} bytes, expected at least the planted page"
    );
    let second = crate::purge();
    assert_eq!(
        second, 0,
        "purge() did not settle in one call: {second} bytes were only released by the \
         next call, i.e. a page freed by purge_central landed in the warm pool after \
         the advice stage ran (purge_central must run before purge_warm_pools)"
    );
    // Cleanup: release the extra slice; whatever retention policy the pool
    // applies afterwards is not under test.
    // SAFETY: `live` is an unused slice obtained from `alloc_small_page`.
    unsafe { crate::os::free_small_page(live) };
    let _ = crate::purge();
}
include!("unit_tests_b.rs");
