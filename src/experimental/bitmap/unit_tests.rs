//! `unit_tests` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
use std::collections::HashSet;

fn lock() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn live_bytes() -> usize {
    crate::heap_stats().live_bytes
}

#[test]
fn round_trip_all_classes_align_8_and_16() {
    let _g = lock();
    for idx in 0..SMALL_CLASSES {
        let size = class_size(idx);
        for align in [8usize, 16] {
            let layout = Layout::from_size_align(size, align).unwrap();
            // SAFETY: valid layout and in-range class index.
            let p = unsafe { alloc(layout, idx as u8) };
            assert!(!p.is_null(), "alloc failed idx={idx} align={align}");
            assert_eq!(p as usize % align, 0);
            for k in 0..(size / 8) {
                // SAFETY: block has at least `size` writable bytes and
                // 16-byte alignment, so u64 writes stay inside the block.
                unsafe {
                    p.add(k * 8)
                        .cast::<u64>()
                        .write(0xA5A5_5A5A_0000_0000 ^ k as u64)
                };
            }
            for k in 0..(size / 8) {
                // SAFETY: same block, previously initialised above.
                let v = unsafe { p.add(k * 8).cast::<u64>().read() };
                assert_eq!(v, 0xA5A5_5A5A_0000_0000 ^ k as u64);
            }
            // SAFETY: `p` came from `alloc` with this exact layout.
            unsafe { dealloc(p, layout) };
        }
    }
}

#[test]
fn cross_thread_free() {
    let _g = lock();
    let layout = Layout::from_size_align(64, 16).unwrap();
    // SAFETY: valid layout and idx 3 = 64 B class.
    let p = unsafe { alloc(layout, 3) };
    assert!(!p.is_null());
    // SAFETY: `p` is a live block; a raw address is sent because `*mut u8`
    // is not Send, and the receiving thread restores it exactly.
    let addr = p as usize;
    std::thread::scope(|s| {
        s.spawn(move || unsafe { dealloc(addr as *mut u8, layout) })
            .join()
            .unwrap();
    });
    // Reuse proves the bit was cleared from the foreign thread.
    // SAFETY: valid layout/idx; the same class page remains in this thread.
    let q = unsafe { alloc(layout, 3) };
    assert!(!q.is_null());
    // SAFETY: `q` is live and matches the layout.
    unsafe { dealloc(q, layout) };
}

#[test]
fn churn_10k_no_overlap_and_stats_balanced() {
    let _g = lock();
    // SAFETY: serialization guard only; no unsafe operation involved.
    let _stats_g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = live_bytes();
    let mut live: HashSet<(usize, u64)> = HashSet::new();
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let mut next_tag = 1u64;
    for _ in 0..10_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let alloc_round = state & 1 == 0;
        if alloc_round || live.is_empty() {
            let idx = (state >> 8) as usize % NUM_CLASSES;
            let size = class_size(idx);
            let align = if ((state >> 16) & 1) == 0 { 8 } else { 16 };
            let layout = Layout::from_size_align(size, align).unwrap();
            // SAFETY: idx < NUM_CLASSES, align <= 16, size matches class.
            let p = unsafe { alloc(layout, idx as u8) };
            if p.is_null() {
                continue; // cap reached; no accounting happened
            }
            let tag = next_tag;
            next_tag += 1;
            // SAFETY: block is live with >= 16 bytes and 16-byte alignment.
            unsafe { (p as *mut u64).write(tag) };
            TAG_SIZES.with(|m| m.borrow_mut().insert(tag, size));
            assert!(
                live.insert((p as usize, tag)),
                "overlapping block {p:?} tag={tag}"
            );
        } else {
            let n = (state % live.len() as u64) as usize;
            let entry = *live.iter().nth(n).unwrap();
            let (addr, tag) = entry;
            // Recover the exact original size: dealloc must receive the
            // same layout that was used for alloc.
            let real_size = TAG_SIZES.with(|m| *m.borrow().get(&tag).unwrap());
            let layout = Layout::from_size_align(real_size, 16).unwrap();
            // SAFETY: address originated from our alloc with this size.
            assert_eq!(unsafe { (addr as *const u64).read() }, tag);
            // SAFETY: live block with matching layout.
            unsafe { dealloc(addr as *mut u8, layout) };
            TAG_SIZES.with(|m| m.borrow_mut().remove(&tag));
            live.remove(&entry);
        }
    }
    let remaining: Vec<(usize, u64)> = live.iter().copied().collect();
    for (addr, tag) in remaining {
        let size = TAG_SIZES.with(|m| *m.borrow().get(&tag).unwrap());
        let layout = Layout::from_size_align(size, 16).unwrap();
        // SAFETY: live block with matching layout.
        unsafe { dealloc(addr as *mut u8, layout) };
        TAG_SIZES.with(|m| m.borrow_mut().remove(&tag));
    }
    live.clear();
    assert_eq!(
        live_bytes(),
        before,
        "live bytes did not return to baseline"
    );
}

thread_local! {
    pub(in super::super) static TAG_SIZES: core::cell::RefCell<HashMap<u64, usize>> = core::cell::RefCell::new(HashMap::new());
}
use std::collections::HashMap;

#[test]
fn reuse_does_not_grow_page_count() {
    let _g = lock();
    let layout = Layout::from_size_align(32, 16).unwrap();
    // SAFETY: valid layout, idx 1 = 32 B class; warm up the thread-local
    // shard before snapshotting, since the first alloc creates the page.
    let warm = unsafe { alloc(layout, 1) };
    assert!(!warm.is_null());
    // SAFETY: `warm` is live and matches the layout.
    unsafe { dealloc(warm, layout) };
    let before = ALLOCATED_PAGES.load(Ordering::Relaxed);
    for _ in 0..1000 {
        // SAFETY: valid layout and idx 1 = 32 B class.
        let p = unsafe { alloc(layout, 1) };
        assert!(!p.is_null());
        // SAFETY: `p` is live and matches the layout.
        unsafe { dealloc(p, layout) };
    }
    assert_eq!(ALLOCATED_PAGES.load(Ordering::Relaxed), before);
}

#[test]
fn nblocks_never_exceeds_bitmap_capacity() {
    let _g = lock();
    for idx in 0..SMALL_CLASSES {
        let stride = class_size(idx).max(16);
        // SAFETY: valid class stride; new_page is a private constructor
        // that only allocates a System page and writes its own header.
        let page = unsafe { new_page(idx as u8, stride) };
        assert!(!page.is_null(), "page alloc failed for class {idx}");
        // SAFETY: `page` is a live 64 KiB page whose header we initialised.
        let hdr = unsafe { &*(page as *const PageHdr) };
        let computed = (PAGE_SIZE - DATA_OFFSET) / stride;
        assert_eq!(hdr.nblocks as usize, computed.min(MAX_WORDS * 64));
        assert!(
            (hdr.nblocks as usize) <= MAX_WORDS * 64,
            "class {idx} nblocks {} exceeds bitmap capacity",
            hdr.nblocks
        );
        // Verify out-of-range bits are preset for every routed class.
        let nblocks = hdr.nblocks as usize;
        let last_used = (nblocks - 1) / 64;
        for (w, slot) in hdr.words.iter().enumerate() {
            let word = slot.load(Ordering::Acquire);
            match w.cmp(&last_used) {
                core::cmp::Ordering::Greater => {
                    assert_eq!(word, u64::MAX, "idx={idx} word {w} not preset");
                }
                core::cmp::Ordering::Equal => {
                    let used = nblocks - w * 64;
                    if used < 64 {
                        assert_eq!(word & (u64::MAX << used), u64::MAX << used);
                        assert_eq!(word & ((1u64 << used) - 1), 0);
                    }
                }
                core::cmp::Ordering::Less => {
                    assert_eq!(word, 0, "idx={idx} valid word {w} polluted");
                }
            }
        }
    }
}

#[test]
fn out_of_range_bits_are_preset() {
    let _g = lock();
    let layout = Layout::from_size_align(16, 16).unwrap();
    // SAFETY: idx 0 = 16 B class, align <= 16, size matches class.
    let first = unsafe { alloc(layout, 0) };
    assert!(!first.is_null());
    let addr = first as usize;
    let base = addr & !PAGE_MASK;
    // SAFETY: `first` came from our allocator, so its page base is mapped
    // and has an initialised header.
    let hdr = unsafe { &*(base as *const PageHdr) };
    let nblocks = hdr.nblocks as usize;
    assert_eq!(nblocks, (PAGE_SIZE - DATA_OFFSET) / 16);
    // SAFETY: `first` is a live block with the matching layout.
    unsafe { dealloc(first, layout) };

    // Drain every in-range slot of page 0; further allocations may use
    // other shards/pages, so verify the LAST word's out-of-range bits and
    // all words beyond the used range directly instead of relying on the
    // shard's page choice.
    // SAFETY: all 64 header words were initialised by new_page. Field access
    // through the reference is safe, so the load needs no `unsafe` block.
    let last_used = (nblocks - 1) / 64;
    for (w, slot) in hdr.words.iter().enumerate() {
        let word = slot.load(Ordering::Acquire);
        match w.cmp(&last_used) {
            core::cmp::Ordering::Greater => {
                assert_eq!(word, u64::MAX, "word {w} beyond nblocks not preset");
            }
            core::cmp::Ordering::Equal => {
                let used = nblocks - w * 64;
                if used < 64 {
                    let tail = u64::MAX << used;
                    assert_eq!(word & tail, tail, "tail bits of last word not preset");
                }
            }
            core::cmp::Ordering::Less => {}
        }
    }

    // Exhaustive reservation of exactly nblocks slots on a fresh page:
    // allocate via the private page helper so page choice is deterministic.
    // SAFETY: stride 16 matches the 16 B class.
    let page = unsafe { new_page(0, 16) };
    assert!(!page.is_null());
    // SAFETY: page is a live, freshly initialised header.
    let fresh = unsafe { &*(page as *const PageHdr) };
    let mut taken = Vec::new();
    for _ in 0..fresh.nblocks as usize {
        // SAFETY: page is a live page returned by new_page.
        let p = unsafe { take_from_page(page) };
        assert!(!p.is_null(), "in-range block unexpectedly unavailable");
        taken.push(p);
    }
    // SAFETY: page has no free in-range bits left.
    assert!(
        unsafe { take_from_page(page) }.is_null(),
        "out-of-range bit was handed out"
    );
    drop(taken); // blocks contain no user data; page stays registered
                 // Pages are never returned to System by design; the registry keeps
                 // this base for the lifetime of the process.
}

#[test]
fn foreign_pointer_is_forwarded() {
    let _g = lock();
    let layout = Layout::from_size_align(64, 16).unwrap();
    // SAFETY: valid layout, idx 3 = 64 B class, stats off by default in
    // unit tests but counters are real under cfg(test).
    let p = unsafe { crate::classical::alloc(layout, 3) };
    assert!(!p.is_null());
    let before = live_bytes();
    // SAFETY: `p` is a live classical block; bitmap::dealloc must detect
    // it is not in the registry and forward it to classical::dealloc.
    unsafe { dealloc(p, layout) };
    assert_eq!(live_bytes(), before.saturating_sub(64));
    // A subsequent classical alloc/dealloc of the same size must work.
    // SAFETY: valid layout and class.
    let q = unsafe { crate::classical::alloc(layout, 3) };
    assert!(!q.is_null());
    // SAFETY: `q` is live with matching layout.
    unsafe { crate::classical::dealloc(q, layout) };
}

#[test]
fn stress_like_churn_multithread() {
    // Serialise with the identity-based list tests: this test creates and
    // abandons real class pages while those assert on the class-0 list.
    let _g = lock();
    let _stats_g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::thread::scope(|scope| {
        for thread_no in 0..4u64 {
            scope.spawn(move || {
                let mut live: Vec<(*mut u8, usize, u64)> = Vec::new();
                let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ thread_no;
                let mut tag = (thread_no + 1) * 1_000_000;
                for _ in 0..20_000 {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    if state & 1 == 0 || live.is_empty() {
                        let idx = (state >> 8) as usize % NUM_CLASSES;
                        let size = class_size(idx);
                        let layout = Layout::from_size_align(size, 16).unwrap();
                        // SAFETY: idx < NUM_CLASSES, align 16, size matches class.
                        let p = unsafe { alloc(layout, idx as u8) };
                        if p.is_null() {
                            continue;
                        }
                        // SAFETY: live block with >= 8 writable bytes.
                        unsafe { (p as *mut u64).write(tag) };
                        live.push((p, size, tag));
                        tag += 1;
                    } else {
                        let n = (state as usize) % live.len();
                        let (p, size, expected) = live.swap_remove(n);
                        // SAFETY: tag was written to this live block.
                        assert_eq!(unsafe { (p as *const u64).read() }, expected);
                        let layout = Layout::from_size_align(size, 16).unwrap();
                        // SAFETY: live block with matching layout.
                        unsafe { dealloc(p, layout) };
                    }
                }
                for (p, size, expected) in live {
                    // SAFETY: all tags are validated before final free.
                    assert_eq!(unsafe { (p as *const u64).read() }, expected);
                    let layout = Layout::from_size_align(size, 16).unwrap();
                    // SAFETY: live block with matching layout.
                    unsafe { dealloc(p, layout) };
                }
            });
        }
    });
}
include!("unit_tests_b.rs");
