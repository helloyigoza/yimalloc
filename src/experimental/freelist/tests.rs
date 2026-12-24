//! `tests` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
use std::collections::HashSet;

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

fn class_size(idx: usize) -> usize {
    crate::class::class_size(idx)
}

#[test]
fn round_trip_all_classes_and_alignments() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = crate::heap_stats();
    for idx in 0..crate::class::SMALL_CLASSES {
        let size = class_size(idx);
        for &align in &[8usize, 16usize] {
            let layout = Layout::from_size_align(size, align).unwrap();
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null(), "alloc failed idx={idx} size={size}");
            assert_eq!((p as usize) % align, 0);
            assert_eq!((p as usize) % 16, 0, "16-byte minimum alignment");
            unsafe { std::ptr::write_bytes(p, (idx & 0xff) as u8, size) };
            unsafe { super::dealloc(p, layout) };
        }
    }
    let after = crate::heap_stats();
    assert_eq!(after.live_bytes, before.live_bytes);
    assert_eq!(after.live_allocations, before.live_allocations);
}

#[test]
fn cross_thread_free_and_page_reuse() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = crate::heap_stats();
    let idx = 3usize;
    let size = class_size(idx);
    let layout = Layout::from_size_align(size, 16).unwrap();
    let mut ptrs = Vec::new();
    for _ in 0..128 {
        let p = unsafe { super::alloc(layout, idx as u8) };
        assert!(!p.is_null());
        ptrs.push(p);
    }
    let addrs: Vec<usize> = ptrs.into_iter().map(|p| p as usize).collect();
    std::thread::scope(|s| {
        s.spawn(move || {
            for addr in addrs {
                unsafe { super::dealloc(addr as *mut u8, layout) };
            }
        });
    });
    let mid = crate::heap_stats();
    assert_eq!(mid.live_bytes, before.live_bytes);
    for _ in 0..128 {
        let p = unsafe { super::alloc(layout, idx as u8) };
        assert!(!p.is_null());
        unsafe { super::dealloc(p, layout) };
    }
    let after = crate::heap_stats();
    assert_eq!(after.live_bytes, before.live_bytes);
}

#[test]
fn churn_10k_tags_and_no_overlaps() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = crate::heap_stats();
    let mut rng = Lcg(0x5eed_feed_1234);
    let mut live: Vec<(*mut u8, usize, Layout, u64)> = Vec::new();
    let mut addresses: HashSet<usize> = HashSet::new();
    let mut tag = 1u64;
    for _ in 0..10_000 {
        let act = rng.below(100);
        if act < 55 || live.is_empty() {
            let idx = rng.below(crate::class::SMALL_CLASSES);
            let size = class_size(idx);
            let layout = Layout::from_size_align(size, 16).unwrap();
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null(), "alloc failed idx={idx}");
            assert!(addresses.insert(p as usize), "overlapping block {p:?}");
            let my_tag = tag;
            tag += 1;
            unsafe { std::ptr::write(p.add(8) as *mut u64, my_tag) };
            live.push((p, idx, layout, my_tag));
        } else {
            let pos = rng.below(live.len());
            let (p, _idx, layout, my_tag) = live.swap_remove(pos);
            let read = unsafe { std::ptr::read(p.add(8) as *const u64) };
            assert_eq!(read, my_tag, "tag corruption / overlap");
            assert!(addresses.remove(&(p as usize)));
            unsafe { super::dealloc(p, layout) };
        }
    }
    for (p, _idx, layout, my_tag) in live.drain(..) {
        let read = unsafe { std::ptr::read(p.add(8) as *const u64) };
        assert_eq!(read, my_tag);
        unsafe { super::dealloc(p, layout) };
    }
    let after = crate::heap_stats();
    assert_eq!(after.live_bytes, before.live_bytes, "live_bytes leaked");
    assert_eq!(after.live_allocations, before.live_allocations);
}

/// A classical direct-VM page has user payload at its base, not a header.
/// Writing this module's MAGIC into the first block must not make dealloc
/// of a neighbouring block treat the page as a freelist page (no data race,
/// no corruption).
#[test]
fn classical_page_with_fake_magic_is_forwarded_safely() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // The bug is specific to the direct-VM out-of-line metadata layout
    // where slice 0 (not the user page base) holds PageFull. Under
    // `system-backing` the page base is the real header and user blocks
    // start after it, so the fake-magic condition cannot occur.
    if !crate::os::uses_direct_vm() {
        return;
    }
    // align > 16 forces the classical route even with an x-* feature on.
    // Allocate enough 16 KiB blocks to own a fresh page completely, then
    // find the block at offset 0 (the direct-VM payload base) and a
    // neighbour in the same page.
    let mut all = Vec::new();
    for _ in 0..32 {
        let p = crate::benchmark_alloc(16384, 16384);
        assert!(!p.is_null());
        all.push(p);
    }
    let base_block = all
        .iter()
        .copied()
        .find(|p| (*p as usize) & PAGE_MASK == 0)
        .expect("no block at classical page base");
    let base_addr = base_block as usize;
    let neighbour = all
        .iter()
        .copied()
        .find(|p| {
            let a = *p as usize;
            a != base_addr && (a & !PAGE_MASK) == base_addr
        })
        .expect("no neighbour in the same classical page");
    let base_i = all.iter().position(|&p| p == base_block).unwrap();
    let neigh_i = all.iter().position(|&p| p == neighbour).unwrap();
    // Overwrite the page base with this module's magic as user payload.
    unsafe { (base_block as *mut u64).write(MAGIC) };
    // Freeing the neighbour must forward to classical without reading the
    // fake magic at the page base.
    unsafe { crate::benchmark_dealloc(neighbour, 16384, 16384) };
    assert_eq!(unsafe { (base_block as *const u64).read() }, MAGIC);
    all.remove(neigh_i.max(base_i));
    all.remove(neigh_i.min(base_i));
    for p in all {
        unsafe { crate::benchmark_dealloc(p, 16384, 16384) };
    }
}

/// A chain parked on a FAR shard (9 hops away, outside the old 8-peer
/// window) must still be stolen: the scan covers all peers.
#[test]
fn chain_on_far_shard_is_stolen() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let idx = 3usize; // 64 B class
    let layout = Layout::from_size_align(class_size(idx), 16).unwrap();
    // Cache the shard id: it is stable for this thread, but reading it once
    // makes the intent explicit and keeps all victim math consistent.
    let my = tid();
    let far = (my + 9) % SHARD_COUNT;
    // Deterministic setup: clear every shard of this class so the steal has
    // exactly one possible source (the chain installed below). Stale
    // leftover blocks are deliberately leaked; they contain no user data.
    for shard in 0..SHARD_COUNT {
        let mut s = lock(&shards()[idx][shard]);
        s.head = 0;
        s.tail = 0;
        s.len = 0;
    }
    // `new_page` is a safe private constructor for a class page; it returns
    // block 0 and splices the rest onto `far`.
    let page = new_page(idx, far).expect("far-shard page allocation failed");
    assert!(!page.is_null());
    assert_ne!(lock(&shards()[idx][far]).head, 0, "far shard not populated");
    // SAFETY: valid layout and class; must steal from `far`, not allocate.
    let p = unsafe { super::alloc(layout, idx as u8) };
    assert!(!p.is_null(), "alloc did not find the far chain");
    // `new_page` returns `base + data_off`, not the page base, so compare
    // masked page bases.
    assert_eq!(
        (p as usize) & !PAGE_MASK,
        page as usize & !PAGE_MASK,
        "alloc returned a block from a different page"
    );
    // SAFETY: `p` is live and matches the layout.
    unsafe { super::dealloc(p, layout) };
}
