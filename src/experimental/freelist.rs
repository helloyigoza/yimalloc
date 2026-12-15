//! `x-freelist` experiment: mimalloc-style sharded intrusive free lists.
//!
//! Every page is a 64 KiB, 64 KiB-aligned block obtained from `std::alloc::System`.
//! Its base is recovered on free with `ptr & !0xffff`; the immutable page header
//! at that base carries class/stride/offset metadata. Free blocks are intrusive
//! stacks owned by 64 statically allocated shards.
//!
//! Pages are never returned to System (fixed cap: 4096 pages / 256 MiB).
//! On exhaustion `alloc` returns null and the dispatcher falls back to classical.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread_local;

const PAGE_SIZE: usize = 64 * 1024;
const PAGE_MASK: usize = PAGE_SIZE - 1;
const SHARD_COUNT: usize = 64;
const MAX_CLASSES: usize = crate::class::NUM_CLASSES;
const MAX_PAGES: usize = 4096;
const MAGIC: u64 = 0x5946_5245_454C_4953; // "YFREELIS"

static REGISTRY: crate::experimental::registry::PageRegistry =
    crate::experimental::registry::PageRegistry::new();

#[repr(C)]
struct PageHdr {
    magic: u64,
    class: u8,
    _pad: [u8; 3],
    stride: u32,
    data_off: u32,
    blocks: u32,
    _pad2: u32,
}

#[derive(Clone, Copy)]
struct Shard {
    head: usize,
    tail: usize,
    len: usize,
}

impl Shard {
    const EMPTY: Self = Self {
        head: 0,
        tail: 0,
        len: 0,
    };
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_SHARD: Mutex<Shard> = Mutex::new(Shard::EMPTY);
#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_CLASS_SHARDS: [Mutex<Shard>; SHARD_COUNT] = [EMPTY_SHARD; SHARD_COUNT];
static SHARDS: [[Mutex<Shard>; SHARD_COUNT]; MAX_CLASSES] = [EMPTY_CLASS_SHARDS; MAX_CLASSES];

#[inline]
fn shards() -> &'static [[Mutex<Shard>; SHARD_COUNT]; MAX_CLASSES] {
    &SHARDS
}

static PAGES_RESERVED: AtomicUsize = AtomicUsize::new(0);
static NEXT_TID: AtomicUsize = AtomicUsize::new(1);

thread_local! {
    static TID: Cell<usize> = const { Cell::new(usize::MAX) };
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn tid() -> usize {
    let cached = TID.with(Cell::get);
    if cached == usize::MAX {
        let assigned = NEXT_TID.fetch_add(1, Ordering::Relaxed) & (SHARD_COUNT - 1);
        TID.with(|c| c.set(assigned));
        assigned
    } else {
        cached
    }
}

#[inline]
fn align_up(x: usize, align: usize) -> usize {
    (x + align - 1) & !(align - 1)
}

/// Splice a chain `(head, tail, len)` onto `shard` without overwriting
/// any concurrently freed blocks already on `shard`.
///
/// # Safety
/// `head..=tail` must be a valid intrusive list of `len` free blocks (`tail.next == 0`).
unsafe fn splice_onto(shard: &mut Shard, head: usize, tail: usize, len: usize) {
    if len == 0 || head == 0 {
        return;
    }
    unsafe { *(tail as *mut usize) = shard.head };
    if shard.head == 0 {
        shard.tail = tail;
    }
    shard.head = head;
    shard.len += len;
}

/// Allocate a block for `layout` in size-class `idx`. Returns null on failure.
///
/// # Safety
/// `idx` must be the dispatcher's size-class index for `layout.size()`, and
/// `layout.align()` must be <= 16.
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    let size = layout.size();
    if size == 0 || usize::from(idx) >= MAX_CLASSES {
        return core::ptr::null_mut();
    }
    debug_assert!(layout.align() <= 16, "freelist route requires align <= 16");

    let c = usize::from(idx);
    let my = tid();
    if let Some(p) = pop(c, my) {
        crate::stats::note_alloc(size);
        return p;
    }

    // Steal an entire chain from another shard in O(1). The scan covers every
    // peer (`1..SHARD_COUNT`): a bounded 8-peer window can strand free blocks
    // when every nearby shard is empty while a far shard holds a chain, which
    // surfaces as an unnecessary `new_page` (or a null fallback) on a
    // non-empty heap.
    //
    // Worst-case cost: up to `SHARD_COUNT - 1 = 63` uncontended mutex
    // acquisitions on this cold path (no chain found anywhere), each a single
    // short critical section. The hot path (own shard non-empty) is unchanged.
    for step in 1..SHARD_COUNT {
        let victim = (my + step) & (SHARD_COUNT - 1);
        if let Some((head, tail, stolen_len)) = take_chain(c, victim) {
            // Return the first block directly to caller; splice any remainder
            // onto `my` without walking the list or clobbering concurrent frees.
            let rest = unsafe { *(head as *const usize) };
            let rest_len = stolen_len - 1;
            if rest_len > 0 && rest != 0 {
                unsafe {
                    let mut shard = lock(&shards()[c][my]);
                    splice_onto(&mut shard, rest, tail, rest_len);
                }
            }
            crate::stats::note_alloc(size);
            return head as *mut u8;
        }
    }

    if let Some(p) = new_page(c, my) {
        crate::stats::note_alloc(size);
        return p;
    }
    core::ptr::null_mut()
}

/// Free a block previously returned by this module (or forward classical blocks).
///
/// # Safety
/// `ptr` must come from `freelist::alloc` or `classical::alloc` fallback.
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    let addr = ptr as usize;
    let base = addr & !PAGE_MASK;
    // Never inspect the candidate page before confirming this module owns it:
    // classical direct-VM pages have user data at their base (no header), and
    // reading it could race with another thread or be mistaken for MAGIC.
    if !REGISTRY.contains(base) {
        // SAFETY: `ptr`/`layout` satisfy classical's dealloc contract.
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    // SAFETY: base was registered only by `new_page` after the header write.
    let hdr = unsafe { &*(base as *const PageHdr) };
    let idx = usize::from(hdr.class);
    if idx >= MAX_CLASSES {
        debug_assert!(false, "freelist page has invalid class");
        return;
    }
    #[cfg(debug_assertions)]
    {
        let data_off = hdr.data_off as usize;
        let stride = hdr.stride as usize;
        assert!(
            stride != 0 && addr >= base + data_off && (addr - base - data_off) % stride == 0,
            "freelist dealloc of a misaligned pointer"
        );
    }
    let shard = tid();
    unsafe {
        let mut s = lock(&shards()[idx][shard]);
        *(ptr as *mut usize) = s.head;
        if s.head == 0 {
            s.tail = addr;
        }
        s.head = addr;
        s.len += 1;
    }
    crate::stats::note_dealloc(layout.size());
}

fn pop(idx: usize, shard: usize) -> Option<*mut u8> {
    let mut s = lock(&shards()[idx][shard]);
    let head = s.head;
    if head == 0 || s.len == 0 {
        return None;
    }
    let next = unsafe { *(head as *const usize) };
    s.head = next;
    if next == 0 {
        s.tail = 0;
    }
    s.len -= 1;
    Some(head as *mut u8)
}

fn take_chain(idx: usize, shard: usize) -> Option<(usize, usize, usize)> {
    let mut s = lock(&shards()[idx][shard]);
    if s.head == 0 || s.len == 0 {
        return None;
    }
    let head = s.head;
    let tail = s.tail;
    let len = s.len;
    s.head = 0;
    s.tail = 0;
    s.len = 0;
    Some((head, tail, len))
}

fn reserve_page_slot() -> bool {
    let mut cur = PAGES_RESERVED.load(Ordering::Relaxed);
    loop {
        if cur >= MAX_PAGES {
            return false;
        }
        match PAGES_RESERVED.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(v) => cur = v,
        }
    }
}

fn new_page(idx: usize, shard: usize) -> Option<*mut u8> {
    let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).ok()?;
    if !reserve_page_slot() {
        return None;
    }
    // SAFETY: valid layout, System explicit.
    let base_ptr = unsafe { System.alloc(layout) };
    if base_ptr.is_null() {
        PAGES_RESERVED.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    let base = base_ptr as usize;
    debug_assert_eq!(base & PAGE_MASK, 0, "System page must be 64 KiB aligned");

    let data_off = align_up(core::mem::size_of::<PageHdr>(), 16);
    let stride = align_up(crate::class::class_size(idx).max(16), 16);
    let blocks = PAGE_SIZE
        .saturating_sub(data_off)
        .checked_div(stride)
        .unwrap_or(0);
    if blocks == 0 {
        // SAFETY: fresh unused System allocation.
        unsafe { System.dealloc(base_ptr, layout) };
        PAGES_RESERVED.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    if !REGISTRY.register(base) {
        // SAFETY: fresh unused System allocation.
        unsafe { System.dealloc(base_ptr, layout) };
        PAGES_RESERVED.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    unsafe {
        core::ptr::write(
            base as *mut PageHdr,
            PageHdr {
                magic: MAGIC,
                class: idx as u8,
                _pad: [0; 3],
                stride: stride as u32,
                data_off: data_off as u32,
                blocks: blocks as u32,
                _pad2: 0,
            },
        );
    }

    // Reserve block 0 for the caller; splice blocks 1..blocks onto `shard`.
    let ret = (base + data_off) as *mut u8;
    if blocks > 1 {
        unsafe {
            let head = base + data_off + (blocks - 1) * stride;
            let tail = base + data_off + stride;
            for i in 1..blocks {
                let p = base + data_off + i * stride;
                let next = if i > 1 { p - stride } else { 0 };
                *(p as *mut usize) = next;
            }
            let mut s = lock(&shards()[idx][shard]);
            splice_onto(&mut s, head, tail, blocks - 1);
        }
    }
    Some(ret)
}

#[cfg(test)]
mod tests {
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
}
