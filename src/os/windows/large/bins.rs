//! `bins` submodule.
#[allow(unused_imports)]
use super::*;

#[derive(Clone, Copy)]
pub(super) struct Standalone {
    pub(super) user: usize,
    pub(super) mapping: Mapping,
}

pub(super) struct StandaloneTable {
    pub(super) entries: Table<Standalone>,
}

pub(super) static STANDALONE: ForkMutex<StandaloneTable> = ForkMutex::new(StandaloneTable {
    entries: Table::new(),
});

#[derive(Clone, Copy)]
pub(super) struct Bin {
    pub(super) head: usize,
    pub(super) count: usize,
}

pub(super) struct BinSlot(pub(super) ForkMutex<Bin>);

#[allow(clippy::declare_interior_mutable_const)]
pub(super) const BIN_INIT: BinSlot = BinSlot(ForkMutex::new(Bin { head: 0, count: 0 }));
pub(super) static LARGE_BINS_ARR: [BinSlot; LARGE_BINS] = [BIN_INIT; LARGE_BINS];
pub(super) static LARGE_BIN_TOTAL_BYTES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
pub(super) struct HugeSlot {
    pub(super) user: usize,
    pub(super) mapping: Mapping,
    pub(super) mapped: usize,
    #[cfg_attr(feature = "hardening", allow(dead_code))]
    pub(super) stamp_ms: u64,
}

pub(super) struct HugeCache {
    pub(super) slots: [HugeSlot; HUGE_CACHE_SLOTS],
    pub(super) len: usize,
    pub(super) total_bytes: usize,
}

pub(super) static HUGE_CACHE: ForkMutex<HugeCache> = ForkMutex::new(HugeCache {
    slots: [HugeSlot {
        user: 0,
        mapping: Mapping::EMPTY,
        mapped: 0,
        stamp_ms: 0,
    }; HUGE_CACHE_SLOTS],
    len: 0,
    total_bytes: 0,
});

#[cfg_attr(not(test), allow(dead_code))]
pub(in super::super) const fn canonical_large_size(size: usize) -> usize {
    if size > 16384 && size <= 1024 * 1024 {
        let bits = usize::BITS - 1 - (size - 1).leading_zeros();
        let step = 1usize << (bits - 1);
        (size + step - 1) & !(step - 1)
    } else {
        size
    }
}

pub(in super::super) const fn bin_canonical_size(idx: usize) -> usize {
    let b = 14 + idx / 2;
    let half = 1usize << (b - 1);
    if idx % 2 == 0 {
        3 * half
    } else {
        4 * half
    }
}

pub(in super::super) fn large_bucket_index(size: usize) -> Option<usize> {
    if size <= 16384 || size > LARGE_POOL_MAX {
        return None;
    }
    let bits = (usize::BITS - 1 - (size - 1).leading_zeros()) as usize;
    let half = 1usize << (bits - 1);
    let sub = usize::from(size > (half * 3));
    let idx = (bits - 14) * 2 + sub;
    if idx < LARGE_BINS {
        Some(idx)
    } else {
        None
    }
}

pub(super) fn uses_large_pool(layout: Layout) -> bool {
    !cfg!(feature = "hardening") && layout.size() <= LARGE_POOL_MAX && layout.align() <= OS_PAGE
}

pub(super) fn uses_huge_cache(layout: Layout) -> bool {
    !cfg!(feature = "hardening")
        && layout.size() > LARGE_POOL_MAX
        && layout.size() <= HUGE_CACHE_MAX_SIZE
        && layout.align() <= vm::page_size()
}

pub(super) fn remember_standalone(user: *mut u8, mapping: Mapping) -> bool {
    let mut table = STANDALONE.lock();
    table.entries.push(Standalone {
        user: user as usize,
        mapping,
    })
}

pub(super) fn take_standalone(user: *mut u8) -> Option<Mapping> {
    let mut table = STANDALONE.lock();
    for i in 0..table.entries.len() {
        if table.entries.get(i).user == user as usize {
            return table.entries.swap_remove(i).map(|e| e.mapping);
        }
    }
    None
}

pub(super) fn try_shrink_standalone(ptr: *mut u8, old_layout: Layout, new_layout: Layout) -> bool {
    if cfg!(feature = "hardening") {
        return false;
    }
    // Large-pool blocks stay fully committed at their canonical bin size;
    // partial `MEM_DECOMMIT` would cause access violations on subsequent reuse.
    if uses_large_pool(old_layout) || uses_large_pool(new_layout) {
        return false;
    }
    if old_layout.align() != new_layout.align() {
        return false;
    }
    let page = vm::page_size();
    let old_mapped = align_up(old_layout.size().max(1), page);
    let new_mapped = align_up(new_layout.size().max(1), page);
    if new_mapped > old_mapped {
        return false;
    }
    if new_mapped == old_mapped {
        return true;
    }
    let mut table = STANDALONE.lock();
    for i in 0..table.entries.len() {
        if table.entries.get(i).user == ptr as usize {
            let mapping = table.entries.get(i).mapping;
            if new_mapped > mapping.user_len {
                return false;
            }
            let tail = (ptr as usize + new_mapped) as *mut u8;
            let tail_len = old_mapped - new_mapped;
            if tail_len != 0 && !unsafe { vm::decommit(tail, tail_len) } {
                return false;
            }
            table.entries.get_mut(i).mapping.user_len = new_mapped;
            return true;
        }
    }
    false
}

pub(super) unsafe fn map_standalone(layout: Layout) -> *mut u8 {
    let page = vm::page_size();
    let req = align_up(layout.size().max(1), page);
    let align = layout.align().max(page);
    #[cfg(feature = "hardening")]
    {
        let total = match req.checked_add(align).and_then(|v| v.checked_add(page * 2)) {
            Some(t) => t,
            None => return null_mut(),
        };
        let mapping = unsafe { vm::map_aligned(total, page) };
        if mapping.is_null() {
            return null_mut();
        }
        let addr = mapping.user as usize;
        let user = align_up(addr + page, align);
        let guard_pre = user - page;
        let guard_post = user + req;
        if guard_post + page > addr + mapping.user_len {
            unsafe { mapping.release() };
            return null_mut();
        }
        if !unsafe { vm::protect_none(guard_pre as *mut u8, page) }
            || !unsafe { vm::protect_none(guard_post as *mut u8, page) }
        {
            unsafe { mapping.release() };
            return null_mut();
        }
        if !remember_standalone(user as *mut u8, mapping) {
            unsafe { mapping.release() };
            return null_mut();
        }
        user as *mut u8
    }
    #[cfg(not(feature = "hardening"))]
    {
        let mapping = unsafe { vm::map_aligned(req, align) };
        if mapping.is_null() {
            return null_mut();
        }
        if !remember_standalone(mapping.user, mapping) {
            unsafe { mapping.release() };
            return null_mut();
        }
        mapping.user
    }
}

pub(super) unsafe fn unmap_standalone(ptr: *mut u8) {
    if let Some(mapping) = take_standalone(ptr) {
        unsafe { mapping.release() };
    }
}

pub(super) fn pop_bin(bin_idx: usize) -> *mut u8 {
    let canonical = bin_canonical_size(bin_idx);
    let mut bin = LARGE_BINS_ARR[bin_idx].0.lock();
    let head = bin.head;
    if head == 0 {
        return null_mut();
    }
    let next = unsafe { *(head as *const usize) };
    bin.head = next;
    bin.count -= 1;
    LARGE_BIN_TOTAL_BYTES.fetch_sub(canonical, Ordering::Release);
    head as *mut u8
}

pub(super) fn try_push_bin<P: AllocPolicy>(ptr: *mut u8, bin_idx: usize) -> bool {
    let canonical = bin_canonical_size(bin_idx);
    if LARGE_BIN_TOTAL_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(canonical)
        > <P as AllocPolicy>::LARGE_BIN_MAX_BYTES
    {
        return false;
    }
    let mut bin = LARGE_BINS_ARR[bin_idx].0.lock();
    if bin.count.saturating_add(1).saturating_mul(canonical)
        > <P as AllocPolicy>::LARGE_BIN_PER_BIN_BYTES
    {
        return false;
    }
    unsafe { *(ptr as *mut usize) = bin.head };
    bin.head = ptr as usize;
    bin.count += 1;
    LARGE_BIN_TOTAL_BYTES.fetch_add(canonical, Ordering::Release);
    true
}
