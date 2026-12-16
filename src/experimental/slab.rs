//! `x-slab` experiment: snmalloc-style 64 KiB slabs with message-passing frees.
//!
//! Each slab is a 64 KiB / 64 KiB-aligned block from System. Its header stores
//! a free bitmap (`AtomicU64` words); allocation claims bits with CAS. On
//! dealloc the freeing thread pushes the block onto a per-class `REMOTE`
//! queue. Allocation drains `REMOTE` first, then falls back to the bitmap or
//! a fresh slab.
//!
//! Slabs are never returned to System; MAX_SLABS caps the design at 4096 slabs
//! (256 MiB). On exhaustion `alloc` returns null (dispatcher falls back to
//! classical).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::{Mutex, MutexGuard, PoisonError};

const PAGE_SIZE: usize = 64 * 1024;
const PAGE_MASK: usize = PAGE_SIZE - 1;
const MAX_CLASSES: usize = crate::class::NUM_CLASSES;
const MAX_SLABS: usize = 4096;
const MAP_WORDS: usize = 64;
const MAGIC: u64 = 0x5949_534C_4142_5331; // "YISLABS1"

static REGISTRY: crate::experimental::registry::PageRegistry =
    crate::experimental::registry::PageRegistry::new();

#[repr(C)]
struct SlabHdr {
    magic: u64,
    class: u8,
    _pad: [u8; 3],
    slot: u32,
    data_off: u32,
    nslots: u32,
    // Monotonic "ever handed out" bitmap: `claim_from_slab` sets a bit, and
    // `dealloc` deliberately does NOT clear it. Freed blocks are returned to
    // the per-class `REMOTE` queue, which is the free list. Clearing the bit
    // here would let both REMOTE and the bitmap hand out the same block
    // (double allocation), so the bitmap is not a free map and must never be
    // used as one.
    free_map: [AtomicU64; MAP_WORDS],
}

#[derive(Clone, Copy)]
struct RemoteQ {
    head: usize,
    len: usize,
}

impl RemoteQ {
    const EMPTY: Self = Self { head: 0, len: 0 };
}

#[derive(Clone, Copy)]
struct CurSlab {
    base: usize,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_REMOTE: Mutex<RemoteQ> = Mutex::new(RemoteQ::EMPTY);
#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_CUR: Mutex<CurSlab> = Mutex::new(CurSlab { base: 0 });

static REMOTE: [Mutex<RemoteQ>; MAX_CLASSES] = [EMPTY_REMOTE; MAX_CLASSES];
static CURRENT: [Mutex<CurSlab>; MAX_CLASSES] = [EMPTY_CUR; MAX_CLASSES];
static N_SLABS: AtomicU32 = AtomicU32::new(0);

#[inline]
fn remote() -> &'static [Mutex<RemoteQ>; MAX_CLASSES] {
    &REMOTE
}

#[inline]
fn current() -> &'static [Mutex<CurSlab>; MAX_CLASSES] {
    &CURRENT
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[inline]
fn align_up(x: usize, align: usize) -> usize {
    (x + align - 1) & !(align - 1)
}

/// Allocate a block for `layout` in size-class `idx`; null on failure.
///
/// # Safety
/// `idx` must be the dispatcher's class index for `layout.size()`, and
/// `layout.align()` must be <= 16.
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    let size = layout.size();
    let c = usize::from(idx);
    if size == 0 || c >= MAX_CLASSES {
        return core::ptr::null_mut();
    }
    debug_assert!(layout.align() <= 16, "slab route requires align <= 16");

    let taken = {
        let mut q = lock(&remote()[c]);
        let head = q.head;
        if head == 0 || q.len == 0 {
            None
        } else {
            let next = unsafe { *(head as *const usize) };
            q.head = next;
            q.len -= 1;
            Some(head as *mut u8)
        }
    };
    if let Some(p) = taken {
        crate::stats::note_alloc(size);
        return p;
    }

    if let Some(p) = claim_from_current(c) {
        crate::stats::note_alloc(size);
        return p;
    }

    if let Some(p) = new_slab(c) {
        crate::stats::note_alloc(size);
        return p;
    }
    core::ptr::null_mut()
}

fn claim_from_slab(base: usize, c: usize) -> Option<*mut u8> {
    if base == 0 {
        return None;
    }
    // SAFETY: `base` is a live 64 KiB slab with initialised header.
    let hdr = unsafe { &*(base as *const SlabHdr) };
    if hdr.magic != MAGIC || hdr.class as usize != c {
        debug_assert!(false, "bad current slab header");
        return None;
    }
    let data_off = hdr.data_off as usize;
    let slot = hdr.slot as usize;
    let nslots = hdr.nslots as usize;
    for (w, map_slot) in hdr.free_map.iter().enumerate() {
        loop {
            let word = map_slot.load(Ordering::Relaxed);
            let clear = !word;
            if clear == 0 {
                break;
            }
            let bit = clear.trailing_zeros() as usize;
            let idx = w * 64 + bit;
            if idx >= nslots {
                break;
            }
            let mask = 1u64 << bit;
            if map_slot
                .compare_exchange_weak(word, word | mask, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some((base + data_off + idx * slot) as *mut u8);
            }
        }
    }
    None
}

fn claim_from_current(c: usize) -> Option<*mut u8> {
    let base = lock(&current()[c]).base;
    claim_from_slab(base, c)
}

fn reserve_slab_slot() -> bool {
    let mut cur = N_SLABS.load(Ordering::Relaxed);
    loop {
        if cur as usize >= MAX_SLABS {
            return false;
        }
        match N_SLABS.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(v) => cur = v,
        }
    }
}

fn new_slab(c: usize) -> Option<*mut u8> {
    let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).ok()?;
    // Lock `current()[c]` before reserving so concurrent callers don't each
    // carve a fresh slab and overwrite/strand each other's unused slots.
    let mut cur = lock(&current()[c]);
    // Re-check under the lock: another thread may have installed a slab whose
    // bitmap still has untouched slots. Returning one of those avoids burning
    // a slab slot. If this returns None, the current slab has no HANDED-OUT
    // bit left to set; every slot is either handed out or waiting in REMOTE
    // (the free list), so replacing `cur.base` below cannot drop free slots:
    // any freed slot is reachable through REMOTE, not through `free_map`.
    if let Some(p) = claim_from_slab(cur.base, c) {
        return Some(p);
    }
    if !reserve_slab_slot() {
        return None;
    }
    let base_ptr = unsafe { System.alloc(layout) };
    if base_ptr.is_null() {
        N_SLABS.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    let base = base_ptr as usize;
    debug_assert_eq!(base & PAGE_MASK, 0);

    let class = crate::class::class_size(c);
    if class == 0 {
        unsafe { System.dealloc(base_ptr, layout) };
        N_SLABS.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    let slot = align_up(class.max(16), 16);
    let data_off = align_up(core::mem::size_of::<SlabHdr>(), 16);
    let nslots = PAGE_SIZE.saturating_sub(data_off) / slot;
    if nslots == 0 {
        unsafe { System.dealloc(base_ptr, layout) };
        N_SLABS.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    if !REGISTRY.register(base) {
        unsafe { System.dealloc(base_ptr, layout) };
        N_SLABS.fetch_sub(1, Ordering::Relaxed);
        return None;
    }

    unsafe {
        let map = core::array::from_fn(|_| AtomicU64::new(0));
        core::ptr::write(
            base as *mut SlabHdr,
            SlabHdr {
                magic: MAGIC,
                class: c as u8,
                _pad: [0; 3],
                slot: slot as u32,
                data_off: data_off as u32,
                nslots: nslots as u32,
                free_map: map,
            },
        );
    }
    let hdr = unsafe { &*(base as *const SlabHdr) };
    hdr.free_map[0].store(1, Ordering::Relaxed);
    // Block 0 (returned just below) is marked handed out; `free_map` is
    // monotonic, so this is its permanent "ever handed out" state.
    cur.base = base;
    Some((base + data_off) as *mut u8)
}

/// Free a block allocated by this module (or forward classical fallback blocks).
///
/// # Safety
/// `ptr` must be a live block from `slab::alloc` or `classical::alloc` fallback.
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    let addr = ptr as usize;
    let base = addr & !PAGE_MASK;
    // Never dereference a candidate base before confirming ownership through
    // the non-dereferencing registry (classical direct-VM pages have payload,
    // not a header, at their base).
    if !REGISTRY.contains(base) {
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    let hdr = unsafe { &*(base as *const SlabHdr) };
    let c = usize::from(hdr.class);
    if c >= MAX_CLASSES {
        debug_assert!(false, "slab page has invalid class");
        return;
    }
    #[cfg(debug_assertions)]
    {
        let data_off = hdr.data_off as usize;
        let slot = hdr.slot as usize;
        assert!(
            slot != 0 && addr >= base + data_off && (addr - base - data_off) % slot == 0,
            "slab dealloc of a misaligned pointer"
        );
    }
    unsafe {
        let mut q = lock(&remote()[c]);
        *(ptr as *mut usize) = q.head;
        q.head = addr;
        q.len += 1;
    }
    crate::stats::note_dealloc(layout.size());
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
}
