//! `tests` submodule.
#[allow(unused_imports)]
use super::*;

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
            assert!(!p.is_null(), "alloc failed idx={idx}");
            assert_eq!((p as usize) % align, 0);
            assert_eq!((p as usize) % 16, 0);
            unsafe { std::ptr::write_bytes(p, (idx & 0xff) as u8, size) };
            unsafe { super::dealloc(p, layout) };
        }
    }
    let after = crate::heap_stats();
    assert_eq!(after.live_bytes, before.live_bytes);
}

#[test]
fn cross_thread_free_and_message_queue_reuse() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = crate::heap_stats();
    let idx = 2usize;
    let layout = Layout::from_size_align(class_size(idx), 16).unwrap();
    let mut ptrs = Vec::new();
    for _ in 0..64 {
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
    assert!(lock(&remote()[idx]).len >= 64);
    let slabs_before = N_SLABS.load(Ordering::Relaxed);
    for _ in 0..64 {
        let p = unsafe { super::alloc(layout, idx as u8) };
        assert!(!p.is_null());
        unsafe { super::dealloc(p, layout) };
    }
    assert_eq!(
        N_SLABS.load(Ordering::Relaxed),
        slabs_before,
        "new slab despite queued frees"
    );
    let after = crate::heap_stats();
    assert_eq!(after.live_bytes, before.live_bytes);
}

#[test]
fn churn_10k_tags_and_no_overlaps() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let before = crate::heap_stats();
    let mut rng = Lcg(0x5eed_534c_4142_5678);
    let mut live: Vec<(*mut u8, usize, Layout, u64)> = Vec::new();
    let mut addresses: HashSet<usize> = HashSet::new();
    let mut tag = 1u64;
    for _ in 0..10_000 {
        if rng.below(100) < 55 || live.is_empty() {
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

#[test]
fn foreign_classical_block_is_forwarded_not_corrupted() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let layout = Layout::from_size_align(64, 16).unwrap();
    let idx = crate::class::size_class(64).unwrap();
    let p = unsafe { crate::classical::alloc(layout, idx) };
    assert!(!p.is_null());
    unsafe { std::ptr::write_bytes(p, 0xC7, 64) };
    unsafe { super::dealloc(p, layout) };
    let q = unsafe { crate::classical::alloc(layout, idx) };
    assert!(!q.is_null(), "classical route broken after forwarded free");
    unsafe { std::ptr::write_bytes(q, 0x5A, 64) };
    unsafe { crate::classical::dealloc(q, layout) };
}

/// See the freelist equivalent: classical direct-VM payload at the page
/// base can contain this module's MAGIC without being a slab.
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

/// `free_map` is monotonic ("ever handed out") and REMOTE is the free
/// list, so a freed block must come back from REMOTE exactly once and the
/// bitmap must never hand out an already-handed-out slot.
#[test]
fn remote_reuse_is_exact_and_no_double_handout() {
    let _g = crate::stats::TEST_STATS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 64-byte class: 64 blocks fit comfortably in one slab.
    let idx = crate::class::size_class(64).unwrap() as usize;
    let layout = Layout::from_size_align(crate::class::class_size(idx), 16).unwrap();
    // Empty the class queue first so the assertion below is about our 32.
    {
        let mut q = lock(&remote()[idx]);
        q.head = 0;
        q.len = 0;
    }
    let mut all = Vec::new();
    for _ in 0..64 {
        let p = unsafe { super::alloc(layout, idx as u8) };
        assert!(!p.is_null());
        all.push(p as usize);
    }
    assert_eq!(
        all.iter().collect::<HashSet<_>>().len(),
        64,
        "duplicate handout"
    );
    // Free exactly the first 32: they go to REMOTE in LIFO order.
    let freed: HashSet<usize> = all[..32].iter().copied().collect();
    for &addr in &all[..32] {
        unsafe { super::dealloc(addr as *mut u8, layout) };
    }
    assert_eq!(lock(&remote()[idx]).len, 32);
    // The next 32 allocations must come from REMOTE, i.e. be exactly the
    // freed addresses, with no duplicate and no overlap.
    let mut reused = Vec::new();
    for _ in 0..32 {
        let p = unsafe { super::alloc(layout, idx as u8) };
        assert!(!p.is_null());
        reused.push(p as usize);
    }
    let reused_set: HashSet<usize> = reused.iter().copied().collect();
    assert_eq!(reused_set.len(), 32, "REMOTE handed out a duplicate");
    assert_eq!(
        reused_set, freed,
        "REMOTE reuse did not return freed blocks"
    );
    assert_eq!(lock(&remote()[idx]).len, 0);
    // Free the 32 reused blocks plus the 32 never-freed ones, then verify
    // 64 distinct handouts: no slot double-handed-out, bitmap and REMOTE
    // never disagree.
    for p in reused {
        unsafe { super::dealloc(p as *mut u8, layout) };
    }
    for &addr in &all[32..] {
        unsafe { super::dealloc(addr as *mut u8, layout) };
    }
    let mut again = HashSet::new();
    for _ in 0..64 {
        let p = unsafe { super::alloc(layout, idx as u8) };
        assert!(!p.is_null(), "allocator exhausted after full free");
        assert!(again.insert(p as usize), "block handed out twice: {p:?}");
    }
    for addr in again {
        unsafe { super::dealloc(addr as *mut u8, layout) };
    }
}
