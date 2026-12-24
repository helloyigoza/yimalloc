//! `core` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) const PAGE_SIZE: usize = 64 * 1024;
pub(super) const PAGE_MASK: usize = PAGE_SIZE - 1;
pub(super) const MAX_CLASSES: usize = crate::class::NUM_CLASSES;
pub(super) const MAX_SLABS: usize = 4096;
pub(super) const MAP_WORDS: usize = 64;
pub(super) const MAGIC: u64 = 0x5949_534C_4142_5331; // "YISLABS1"

pub(super) static REGISTRY: crate::experimental::registry::PageRegistry =
    crate::experimental::registry::PageRegistry::new();

#[repr(C)]
pub(super) struct SlabHdr {
    pub(super) magic: u64,
    pub(super) class: u8,
    pub(super) _pad: [u8; 3],
    pub(super) slot: u32,
    pub(super) data_off: u32,
    pub(super) nslots: u32,
    // Monotonic "ever handed out" bitmap: `claim_from_slab` sets a bit, and
    // `dealloc` deliberately does NOT clear it. Freed blocks are returned to
    // the per-class `REMOTE` queue, which is the free list. Clearing the bit
    // here would let both REMOTE and the bitmap hand out the same block
    // (double allocation), so the bitmap is not a free map and must never be
    // used as one.
    pub(super) free_map: [AtomicU64; MAP_WORDS],
}

#[derive(Clone, Copy)]
pub(super) struct RemoteQ {
    pub(super) head: usize,
    pub(super) len: usize,
}

impl RemoteQ {
    pub(super) const EMPTY: Self = Self { head: 0, len: 0 };
}

#[derive(Clone, Copy)]
pub(super) struct CurSlab {
    pub(super) base: usize,
}

#[allow(clippy::declare_interior_mutable_const)]
pub(super) const EMPTY_REMOTE: Mutex<RemoteQ> = Mutex::new(RemoteQ::EMPTY);
#[allow(clippy::declare_interior_mutable_const)]
pub(super) const EMPTY_CUR: Mutex<CurSlab> = Mutex::new(CurSlab { base: 0 });

pub(super) static REMOTE: [Mutex<RemoteQ>; MAX_CLASSES] = [EMPTY_REMOTE; MAX_CLASSES];
pub(super) static CURRENT: [Mutex<CurSlab>; MAX_CLASSES] = [EMPTY_CUR; MAX_CLASSES];
pub(super) static N_SLABS: AtomicU32 = AtomicU32::new(0);

#[inline]
pub(super) fn remote() -> &'static [Mutex<RemoteQ>; MAX_CLASSES] {
    &REMOTE
}

#[inline]
pub(super) fn current() -> &'static [Mutex<CurSlab>; MAX_CLASSES] {
    &CURRENT
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[inline]
pub(super) fn align_up(x: usize, align: usize) -> usize {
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

pub(super) fn claim_from_slab(base: usize, c: usize) -> Option<*mut u8> {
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

pub(super) fn claim_from_current(c: usize) -> Option<*mut u8> {
    let base = lock(&current()[c]).base;
    claim_from_slab(base, c)
}

pub(super) fn reserve_slab_slot() -> bool {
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

pub(super) fn new_slab(c: usize) -> Option<*mut u8> {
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
