//! `bitmap` submodule.
#[allow(unused_imports)]
use super::*;

// --------------------------------------------------- lock-free 2 MiB segment radix bitmap (`c-abi`)

/// Static L1 directory for 48-bit VA (`2048 * 65536` segments x 2 MiB = 256 TiB),
/// occupying 16 KiB in `.bss` with zero startup `mmap`. Each populated 128 GiB
/// region lazily faults a single 16 KiB leaf.
#[cfg(feature = "c-abi")]
pub(super) static SEG_ROOT_LOW: [AtomicPtr<AtomicU64>; SEG_ROOT_LEN] =
    [const { AtomicPtr::new(null_mut()) }; SEG_ROOT_LEN];
/// Sparse upper directory extending coverage to 57-bit Linux VA (`LA57`).
#[cfg(feature = "c-abi")]
pub(super) static SEG_ROOT_HIGH: [AtomicPtr<AtomicPtr<AtomicU64>>; SEG_HIGH_SLOTS] =
    [const { AtomicPtr::new(null_mut()) }; SEG_HIGH_SLOTS];
#[cfg(feature = "c-abi")]
pub(super) static SEG_BITMAP_INIT_LOCK: ForkMutex<()> = ForkMutex::new(());

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(super) fn radix_leaf_get(idx: usize) -> *const AtomicU64 {
    let top = idx >> 16;
    if top < SEG_ROOT_LEN {
        return SEG_ROOT_LOW[top].load(Ordering::Acquire);
    }
    let hi = top >> 11;
    if hi >= SEG_HIGH_SLOTS {
        return null_mut();
    }
    let dir = SEG_ROOT_HIGH[hi].load(Ordering::Acquire);
    if dir.is_null() {
        return null_mut();
    }
    let lo = top & (SEG_ROOT_LEN - 1);
    // SAFETY: `dir` holds `SEG_ROOT_LEN` initialized `AtomicPtr` slots.
    unsafe { (&*dir.add(lo)).load(Ordering::Acquire) }
}

#[cfg(feature = "c-abi")]
pub(super) fn alloc_zeroed_radix_table(bytes: usize) -> *mut u8 {
    let sz = align_up(bytes, page_size());
    let raw = unsafe { raw_mmap(sz) };
    if !raw.is_null() {
        advise_nohugepage(raw, sz);
    }
    raw
}

#[cfg(feature = "c-abi")]
pub(super) fn radix_leaf_get_or_alloc(idx: usize) -> *const AtomicU64 {
    let existing = radix_leaf_get(idx);
    if !existing.is_null() {
        return existing;
    }
    let top = idx >> 16;
    let hi = top >> 11;
    if hi >= SEG_HIGH_SLOTS {
        return null_mut();
    }
    let _g = lock(&SEG_BITMAP_INIT_LOCK);
    let slot: &AtomicPtr<AtomicU64> = if top < SEG_ROOT_LEN {
        &SEG_ROOT_LOW[top]
    } else {
        let mut dir = SEG_ROOT_HIGH[hi].load(Ordering::Relaxed);
        if dir.is_null() {
            let raw_dir = alloc_zeroed_radix_table(SEG_ROOT_LEN * core::mem::size_of::<usize>());
            if raw_dir.is_null() {
                return null_mut();
            }
            dir = raw_dir as *mut AtomicPtr<AtomicU64>;
            SEG_ROOT_HIGH[hi].store(dir, Ordering::Release);
        }
        let lo = top & (SEG_ROOT_LEN - 1);
        // SAFETY: `dir` has `SEG_ROOT_LEN` zeroed `AtomicPtr` slots.
        unsafe { &*dir.add(lo) }
    };
    let leaf = slot.load(Ordering::Relaxed);
    if !leaf.is_null() {
        return leaf;
    }
    let raw_leaf = alloc_zeroed_radix_table(SEG_RADIX_LEAF_BYTES);
    if raw_leaf.is_null() {
        return null_mut();
    }
    let mem = raw_leaf as *mut AtomicU64;
    slot.store(mem, Ordering::Release);
    mem
}

#[inline]
pub(super) fn set_seg_bitmap(seg_base: usize, tag: u8) -> bool {
    #[cfg(feature = "c-abi")]
    {
        let idx = seg_base >> SEG_SHIFT;
        let leaf = if tag == SEG_TAG_UNKNOWN {
            let p = radix_leaf_get(idx);
            if p.is_null() {
                return true;
            }
            p
        } else {
            let p = radix_leaf_get_or_alloc(idx);
            if p.is_null() {
                return false;
            }
            p
        };
        let sub = idx & (SEG_RADIX_LEAF_SEGS - 1);
        let word_idx = sub >> 5;
        let shift = (sub & 31) << 1;
        let mask = 3u64 << shift;
        let bits = (u64::from(tag) & 3) << shift;
        // SAFETY: `word_idx < SEG_RADIX_LEAF_WORDS`, mapped for the process lifetime.
        let word = unsafe { &*leaf.add(word_idx) };
        let mut cur = word.load(Ordering::Relaxed);
        loop {
            let next = (cur & !mask) | bits;
            match word.compare_exchange_weak(cur, next, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }
    #[cfg(not(feature = "c-abi"))]
    {
        let _ = (seg_base, tag);
        true
    }
}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) fn seg_bitmap_tag(ptr: usize) -> u8 {
    let idx = ptr >> SEG_SHIFT;
    let leaf = radix_leaf_get(idx);
    if leaf.is_null() {
        return SEG_TAG_UNKNOWN;
    }
    let sub = idx & (SEG_RADIX_LEAF_SEGS - 1);
    let word_idx = sub >> 5;
    let shift = (sub & 31) << 1;
    // SAFETY: `word_idx < SEG_RADIX_LEAF_WORDS`.
    let w = unsafe { (&*leaf.add(word_idx)).load(Ordering::Acquire) };
    ((w >> shift) & 3) as u8
}

#[allow(dead_code)]
#[inline(always)]
pub(crate) fn seg_bitmap_contains_small_page(ptr: usize) -> bool {
    #[cfg(feature = "c-abi")]
    {
        seg_bitmap_tag(ptr) == SEG_TAG_SMALL
    }
    #[cfg(not(feature = "c-abi"))]
    {
        let _ = ptr;
        false
    }
}

#[cfg(feature = "c-abi")]
#[inline(always)]
pub(super) fn large_seg_slot(addr: usize) -> Option<&'static AtomicU64> {
    let seg_base = addr & !(SEG_SIZE - 1);
    let offset = addr - seg_base;
    if offset < LARGE_META_GRANULES * OS_PAGE || (offset & (OS_PAGE - 1)) != 0 {
        return None;
    }
    let granule = offset >> OS_PAGE_SHIFT;
    debug_assert!(granule < GRANULES_PER_SEG);
    // SAFETY: caller verified `SEG_TAG_LARGE` in `SEG_BITMAP` so `seg_base` is a live
    // 2 MiB `LargeSeg` whose granule 0 stores `[AtomicU64; GRANULES_PER_SEG]`.
    Some(unsafe { &*(seg_base as *const AtomicU64).add(granule) })
}

#[cfg(feature = "c-abi")]
#[inline]
pub(crate) unsafe fn large_seg_set_meta(addr: usize, req_size: usize, align: usize) {
    if let Some(slot) = large_seg_slot(addr) {
        let align_shift = align.max(1).trailing_zeros() as u64;
        let packed = (req_size as u64) | (align_shift << 32);
        slot.store(packed, Ordering::Release);
    }
}

#[cfg(feature = "c-abi")]
#[inline]
pub(crate) unsafe fn large_seg_lookup_meta(addr: usize) -> Option<(usize, usize)> {
    let slot = large_seg_slot(addr)?;
    let v = slot.load(Ordering::Acquire);
    if v == 0 {
        return None;
    }
    let req_size = (v & 0xFFFF_FFFF) as usize;
    let align = 1usize << ((v >> 32) & 0x3F);
    Some((req_size, align))
}

#[cfg(feature = "c-abi")]
#[inline]
pub(crate) unsafe fn large_seg_usable_size(addr: usize) -> Option<usize> {
    let (req_size, _) = unsafe { large_seg_lookup_meta(addr)? };
    Some(canonical_large_size(req_size))
}

#[cfg(feature = "c-abi")]
#[inline]
pub(crate) unsafe fn large_seg_take_meta(addr: usize) -> Option<(usize, usize)> {
    let slot = large_seg_slot(addr)?;
    let v = slot.swap(0, Ordering::AcqRel);
    if v == 0 {
        return None;
    }
    let req_size = (v & 0xFFFF_FFFF) as usize;
    let align = 1usize << ((v >> 32) & 0x3F);
    Some((req_size, align))
}
