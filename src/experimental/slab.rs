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
const MAX_CLASSES: usize = 96;
const MAX_SLABS: usize = 4096;
const MAP_WORDS: usize = 64;
const MAGIC: u64 = 0x5949_534C_4142_5331; // "YISLABS1"

#[repr(C)]
struct SlabHdr {
    magic: u64,
    class: u8,
    _pad: [u8; 3],
    slot: u32,
    data_off: u32,
    nslots: u32,
    free_map: [AtomicU64; MAP_WORDS],
    nfree: AtomicU32,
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
    for w in 0..MAP_WORDS {
        loop {
            let word = hdr.free_map[w].load(Ordering::Relaxed);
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
            if hdr.free_map[w]
                .compare_exchange_weak(word, word | mask, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                hdr.nfree.fetch_sub(1, Ordering::Relaxed);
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
                nfree: AtomicU32::new(nslots as u32),
            },
        );
    }
    let hdr = unsafe { &*(base as *const SlabHdr) };
    hdr.free_map[0].store(1, Ordering::Relaxed);
    hdr.nfree.store((nslots - 1) as u32, Ordering::Relaxed);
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
    // Read only the 8-byte magic via raw pointer before forming `&SlabHdr`,
    // avoiding cross-type aliasing if `base` is a classical page.
    let magic = unsafe { core::ptr::read(base as *const u64) };
    if magic != MAGIC {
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
        for idx in 0..80 {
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
                let idx = rng.below(64);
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
}
