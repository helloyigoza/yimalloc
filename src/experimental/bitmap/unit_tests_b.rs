
/// `page_has_free` must mirror `take_from_page`'s in-range scan: a page
/// with a preset tail word is not "full", and a truly full page is
/// detected without ever treating out-of-range bits as free.
#[test]

fn page_has_free_matches_take_scan() {
    let _g = lock();
    // SAFETY: private constructor for a page of the 16 B class.
    let page = unsafe { new_page(0, 16) };
    assert!(!page.is_null());
    // SAFETY: live page returned by `new_page`.
    assert!(unsafe { page_has_free(page) });
    let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
    for _ in 0..nblocks {
        // SAFETY: live page.
        assert!(!unsafe { take_from_page(page) }.is_null());
    }
    // SAFETY: every in-range bit is now set; the preset tail must not
    // pretend otherwise.
    assert!(!unsafe { page_has_free(page) });
    // SAFETY: page is full; park it so no later code adopts it.
    unsafe { park_page(page) };
}

/// A full page must never enter the abandoned list: `push_abandoned_once`
/// parks it, and only a later free promotes it.
#[test]
fn full_page_is_never_abandoned() {
    let _g = lock();
    // Class 0 slot: use a private page so the test is deterministic.
    let page = unsafe { new_page(0, 16) };
    assert!(!page.is_null());
    let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
    let mut taken = Vec::new();
    for _ in 0..nblocks {
        // SAFETY: live page.
        let p = unsafe { take_from_page(page) };
        assert!(!p.is_null());
        // Balance `stats` for the `dealloc` calls below: these blocks were
        // claimed directly from the page, bypassing `alloc`'s accounting.
        crate::stats::note_alloc(16);
        taken.push(p);
    }
    // SAFETY: full page (all blocks handed out); caller owns it.
    let linked = unsafe { push_abandoned_once(0, page) };
    assert!(!linked, "full page was linked into the abandoned list");
    // SAFETY: state inspection only, page is live.
    assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
    // The abandoned head for class 0 must not be this page. Other tests
    // may have linked pages of class 0, so check identity along the list.
    {
        let heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cur = heads[0];
        while cur != 0 {
            assert_ne!(cur, page as usize, "full page present in abandoned list");
            // SAFETY: list entries are live pages.
            cur = unsafe { (*(cur as *const PageHdr)).next_abandoned };
        }
    }
    // Return one block: the page now has free space and `dealloc` must
    // promote it from PARKED to LINKED.
    let layout = Layout::from_size_align(16, 16).unwrap();
    // SAFETY: page is live and contains this block.
    unsafe { dealloc(taken[0], layout) };
    // SAFETY: state inspection only.
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // SAFETY: `pop_abandoned` only returns pages with free blocks.
    let adopted = pop_abandoned(0);
    assert_eq!(
        adopted as usize, page as usize,
        "promoted page not adoptable"
    );
    // SAFETY: live page, unlinked by `pop_abandoned`.
    unsafe { park_page(adopted) };
    // Free the remaining blocks; the first free re-links the page, later
    // ones must not link it twice (state guard).
    for p in &taken[1..] {
        // SAFETY: live block of this page, with matching layout.
        unsafe { dealloc(*p, layout) };
    }
    // SAFETY: state inspection only.
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // All blocks are free again: the page stays a single list entry and is
    // reusable by later allocations.
    // SAFETY: live page, unreachable from any shard.
    assert!(
        !unsafe { push_abandoned_once(0, page) },
        "page linked twice (cycle risk)"
    );
    // SAFETY: our page is at the head (single-threaded test).
    let again = pop_abandoned(0);
    assert_eq!(again as usize, page as usize);
    // SAFETY: park the test-owned page so no other test adopts it with
    // blocks that only this test knows about; it contains no user data.
    unsafe { park_page(again) };
    // Leave it linked (all blocks free) so it is reusable, not stranded.
    // SAFETY: live page, unreachable from any shard.
    assert!(unsafe { push_abandoned_once(0, page) });
}

/// `alloc_with_shards(None, ..)` models an `alloc` after TLS destruction:
/// the helper must return NULL so the dispatcher falls back to classical.
#[test]
fn alloc_after_tls_teardown_returns_null() {
    let _g = lock();
    let layout = Layout::from_size_align(64, 16).unwrap();
    // SAFETY: `None` models a destroyed `SHARDS`; no memory is touched.
    let p = unsafe { alloc_with_shards(None, layout, 3) };
    assert!(p.is_null(), "alloc without shards must return null");
}

/// A destroyed `SHARDS` must not panic in `alloc`: prove the `try_with`
/// hand-off is NULL-only by calling through the same helper used there.
/// (Rust gives no safe way to force TLS destruction mid-test.)
#[test]
fn alloc_try_with_path_is_non_consuming_on_none() {
    let _g = lock();
    // Warm the shard so a real page exists in this thread's table.
    let layout = Layout::from_size_align(32, 16).unwrap();
    // SAFETY: valid layout/class.
    let p = unsafe { alloc(layout, 1) };
    assert!(!p.is_null());
    // SAFETY: live block.
    unsafe { dealloc(p, layout) };
    // The helper must not mutate any global state when shards are absent.
    let before = ALLOCATED_PAGES.load(Ordering::Relaxed);
    // SAFETY: `None` means "no shard set".
    let q = unsafe { alloc_with_shards(None, layout, 1) };
    assert!(q.is_null());
    assert_eq!(ALLOCATED_PAGES.load(Ordering::Relaxed), before);
}

/// `count` must never exceed the per-class page cap and must not underflow
/// when the installation rollback path restores the pre-install value.
#[test]
fn shard_count_bounds_and_rollback() {
    let _g = lock();
    let idx = 5usize;
    let layout = Layout::from_size_align(class_size(idx), 16).unwrap();
    let mut shards = ShardSet::new();
    // SAFETY: `shards` is an exclusively borrowed local set; layouts match.
    unsafe { alloc_with_shards(Some(&mut shards), layout, idx as u8) };
    assert_eq!(shards.count[idx], 1);
    // Force the rollback branch with a page that cannot serve a block: a
    // page of exactly the same class, fully allocated via `take_from_page`.
    // `pop_abandoned` never returns such a page, so drive
    // `install_and_take` directly (the branch is defensive).
    let full = unsafe { new_page(idx as u8, class_size(idx)) };
    assert!(!full.is_null());
    let nblocks = unsafe { (*(full as *const PageHdr)).nblocks as usize };
    for _ in 0..nblocks {
        // SAFETY: live page.
        assert!(!unsafe { take_from_page(full) }.is_null());
    }
    let chosen = shards.pages[idx * MAX_PAGES_PER_CLASS..(idx + 1) * MAX_PAGES_PER_CLASS]
        .iter()
        .position(|&p| p == 0)
        .unwrap();
    // SAFETY: `full` is a live page of this class; the local set is ours.
    let p = unsafe { install_and_take(&mut shards, idx as u8, chosen, full) };
    assert!(p.is_null(), "full page handed out a block");
    assert_eq!(shards.count[idx], 1, "rollback did not restore `count`");
    assert_eq!(shards.pages[idx * MAX_PAGES_PER_CLASS + chosen], 0);
    assert!(shards.count[idx] as usize <= MAX_PAGES_PER_CLASS);
    // The full page is parked (all blocks live), never linked or freed; it
    // is intentionally unreachable afterwards (test-only state).
    // Fill the class to the cap and verify the cap is enforced exactly.
    while (shards.count[idx] as usize) < MAX_PAGES_PER_CLASS {
        // SAFETY: local shard set, matching class layout.
        let q = unsafe { alloc_with_shards(Some(&mut shards), layout, idx as u8) };
        assert!(!q.is_null());
    }
    assert_eq!(shards.count[idx] as usize, MAX_PAGES_PER_CLASS);
    // Once the cap is reached no new page may be installed. A further
    // alloc can still legitimately succeed from a page that has free
    // blocks (that is desired reuse), so assert the page count here, not a
    // null result.
    for _ in 0..4 {
        // SAFETY: local shard set, matching class layout.
        let _ = unsafe { alloc_with_shards(Some(&mut shards), layout, idx as u8) };
        assert_eq!(
            shards.count[idx] as usize, MAX_PAGES_PER_CLASS,
            "count must never exceed the per-class page cap"
        );
        assert!(shards.count[idx] as usize <= MAX_PAGES_PER_CLASS);
    }
}

/// Regression for the `dealloc` ABA: a thread that observed `PARKED` must
/// not park or re-link a page that another thread adopted in the meantime.
///
/// Interleaving (deterministic, single-threaded harness):
/// 1. page is parked (owner gone, one block outstanding);
/// 2. `dealloc`'s unlocked `page_state` load observes `PARKED`;
/// 3. another thread frees a different block -> page is linked;
/// 4. a third thread pops it -> `OWNED`, installed in a shard;
/// 5. the stale `dealloc` from (2) now takes the lock.
///
/// The old code ran `push_abandoned_once` unconditionally and parked the
/// adopted page (`OWNED -> PARKED`), handing the same page to a second
/// shard. The fix runs `promote_parked`, whose `PARKED -> LINKED` CAS fails
/// and leaves the adopted page untouched.
#[test]
fn stale_parked_observation_never_parks_an_adopted_page() {
    let _g = lock();
    let page = unsafe { new_page(0, 16) };
    assert!(!page.is_null());
    let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
    // Make the page full so it is parked rather than linked.
    let mut taken = Vec::new();
    for _ in 0..nblocks {
        // SAFETY: live page.
        let p = unsafe { take_from_page(page) };
        assert!(!p.is_null());
        crate::stats::note_alloc(16);
        taken.push(p);
    }
    let layout = Layout::from_size_align(16, 16).unwrap();
    // Step 1: the owner goes away while every block is live.
    assert!(!unsafe { push_abandoned_once(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
    // Step 2: a `dealloc` frees one block and observes PARKED ...
    // (simulated by the state we assert above; the real load happens
    // before taking the lock).
    // ... but first another free happens, which promotes + links the page.
    unsafe { dealloc(taken[0], layout) };
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // Step 3: it is adopted by a shard.
    let adopted = pop_abandoned(0);
    assert_eq!(adopted as usize, page as usize);
    assert_eq!(unsafe { page_state(page) }, STATE_OWNED);
    // Step 4: the stale actor from step 2 finally runs its promotion. It
    // must not park (or link) a page that a shard owns now.
    assert!(!unsafe { promote_parked(0, adopted) });
    assert_eq!(
        unsafe { page_state(page) },
        STATE_OWNED,
        "stale promote stole an adopted page"
    );
    // Step 5: the adopted page still serves a block (bitmap is consistent).
    let live = unsafe { take_from_page(adopted) };
    assert!(!live.is_null(), "adopted page unusable");
    // Pair this direct claim with its `dealloc` below so `stats` balances.
    crate::stats::note_alloc(16);
    // SAFETY: `live` is a block of this page, matching layout.
    unsafe { dealloc(live, layout) };
    // Free everything else. The page is `OWNED` (adopted), so `dealloc`
    // only clears bits and leaves ownership alone.
    for p in &taken[1..] {
        // SAFETY: live block of this page, matching layout.
        unsafe { dealloc(*p, layout) };
    }
    // SAFETY: state inspection only.
    assert_eq!(unsafe { page_state(page) }, STATE_OWNED);
    // SAFETY: leave the page reusable, never stranded.
    assert!(unsafe { push_abandoned_once(0, page) });
    let again = pop_abandoned(0);
    assert_eq!(again as usize, page as usize);
    // SAFETY: park the test-owned page so no later test adopts it.
    unsafe { park_page(again) };
    assert!(unsafe { push_abandoned_once(0, page) });
}

/// A page with free slots must never be parked: `push_abandoned_once`
/// always links it, and `park_page` refuses to clobber the result.
#[test]
fn page_with_free_slots_is_never_parked() {
    let _g = lock();
    let page = unsafe { new_page(0, 16) };
    assert!(!page.is_null());
    // All blocks free: `push` must link, not park.
    assert!(unsafe { push_abandoned_once(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // `park_page` on a LINKED page must be refused (it would strand the
    // page off-list while still claimed to be abandoned).
    unsafe { park_page(page) };
    assert_eq!(
        unsafe { page_state(page) },
        STATE_LINKED,
        "park_page clobbered LINKED"
    );
    // `dealloc`'s promote path on the linked page is a no-op.
    assert!(!unsafe { promote_parked(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // The page is still the list head and adoptable.
    let adopted = pop_abandoned(0);
    assert_eq!(adopted as usize, page as usize);
    // SAFETY: test-owned page; leave it reusable.
    unsafe { park_page(adopted) };
    assert!(unsafe { push_abandoned_once(0, page) });
}

/// A parked page with an outstanding block is promoted exactly once: the
/// first free links it, concurrent-looking repeats do not duplicate the
/// list entry (no cycle), and a second pop cannot hand it out twice.
#[test]
fn repeated_promotion_keeps_single_list_entry() {
    let _g = lock();
    let page = unsafe { new_page(0, 16) };
    assert!(!page.is_null());
    let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
    let mut taken = Vec::new();
    for _ in 0..nblocks {
        // SAFETY: live page.
        let p = unsafe { take_from_page(page) };
        assert!(!p.is_null());
        // Balance the `dealloc` calls below (direct claims bypass `alloc`).
        crate::stats::note_alloc(16);
        taken.push(p);
    }
    let layout = Layout::from_size_align(16, 16).unwrap();
    // Full page parks itself and stays off the list.
    assert!(!unsafe { push_abandoned_once(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
    // No free block yet: promotion must leave it parked.
    assert!(!unsafe { promote_parked(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
    // The first returned block promotes (links) it.
    // SAFETY: live block of this page, matching layout.
    unsafe { dealloc(taken[0], layout) };
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // A stale second promote must not add a duplicate entry.
    assert!(!unsafe { promote_parked(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    // Walk the list for class 0: the page must occur exactly once.
    let occurrences = {
        let heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut n = 0usize;
        let mut cur = heads[0];
        let mut guard = 0usize;
        while cur != 0 {
            if cur == page as usize {
                n += 1;
            }
            // SAFETY: list entries are live pages.
            cur = unsafe { (*(cur as *const PageHdr)).next_abandoned };
            guard += 1;
            assert!(
                guard <= NUM_CLASSES * MAX_PAGES_PER_CLASS,
                "list cycle detected"
            );
        }
        n
    };
    assert_eq!(occurrences, 1, "page listed more than once");
    let adopted = pop_abandoned(0);
    assert_eq!(adopted as usize, page as usize);
    // `taken[0]` was freed above, the rest are still live.
    for p in &taken[1..] {
        // SAFETY: live block of this page, matching layout.
        unsafe { dealloc(*p, layout) };
    }
    // All blocks free again: still owned, and adoptable.
    assert!(unsafe { push_abandoned_once(0, page) });
    assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
    let again = pop_abandoned(0);
    assert_eq!(again as usize, page as usize);
    // SAFETY: test-owned page; park it so no other test adopts it.
    assert!(unsafe { park_page(again) });
    assert!(unsafe { park_page(again) }, "park_page not idempotent");
}

#[test]
fn alloc_after_exit_guard_teardown_returns_null_without_leaking() {
    let _g = lock();
    struct LateAllocInDtor;
    impl Drop for LateAllocInDtor {
        fn drop(&mut self) {
            let layout = Layout::from_size_align(64, 16).unwrap();
            let idx = crate::class::size_class(64).unwrap();
            // EXIT_GUARD has already dropped in LIFO order before LateAllocInDtor.
            let p = unsafe { super::alloc(layout, idx) };
            assert!(
                p.is_null(),
                "bitmap::alloc must fail closed (null -> classical fallback) after EXIT_GUARD teardown"
            );
        }
    }
    thread_local! {
        pub(in super::super) static LATE: LateAllocInDtor = const { LateAllocInDtor };
    }
    let run = || {
        std::thread::spawn(|| {
            // Touch LATE first so EXIT_GUARD registers later and drops first.
            LATE.with(|_| {});
            let layout = Layout::from_size_align(64, 16).unwrap();
            let idx = crate::class::size_class(64).unwrap();
            let p = unsafe { super::alloc(layout, idx) };
            assert!(!p.is_null());
            unsafe { super::dealloc(p, layout) };
        })
        .join()
        .unwrap();
    };
    run();
    let before = ALLOCATED_PAGES.load(Ordering::Relaxed);
    for _ in 0..8 {
        run();
    }
    let after = ALLOCATED_PAGES.load(Ordering::Relaxed);
    assert_eq!(before, after, "bitmap teardown alloc leaked pages");
}
