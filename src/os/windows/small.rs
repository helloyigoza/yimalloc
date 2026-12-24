//! 2 MiB small-segment pool: 32 × 64 KiB slices, slice 0 reserved for metadata.

use super::bitmap;
use super::table::Table;
use super::vm::{self, Mapping, PAGE_SIZE, SEG_SIZE, SMALL_USER_MASK};
use crate::profiles::AllocPolicy;
use crate::sync::ForkMutex;
use core::ptr::null_mut;

#[derive(Clone, Copy)]
struct SmallSeg {
    mapping: Mapping,
    free_mask: u32,
    dirty_mask: u32,
}

impl SmallSeg {
    fn base(self) -> usize {
        self.mapping.user as usize
    }
}

struct SmallPool {
    segs: Table<SmallSeg>,
    warm_dirty: usize,
    avail_hint: usize,
}

static SMALL_POOL: ForkMutex<SmallPool> = ForkMutex::new(SmallPool {
    segs: Table::new(),
    warm_dirty: 0,
    avail_hint: 0,
});

fn find_seg(pool: &SmallPool, base: usize) -> Option<usize> {
    let mut lo = 0usize;
    let mut hi = pool.segs.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let got = pool.segs.get(mid).base();
        if got == base {
            return Some(mid);
        }
        if got < base {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

fn insert_pos(pool: &SmallPool, base: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = pool.segs.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pool.segs.get(mid).base() < base {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn recommit_slice(base: usize, slice: usize) -> bool {
    let ptr = (base + slice * PAGE_SIZE) as *mut u8;
    // Windows `MEM_DECOMMIT` does not fault-in on access the way Linux
    // `MADV_DONTNEED` does, so every handed-out slice must be committed.
    unsafe { vm::commit(ptr, PAGE_SIZE) }
}

fn take_slice(pool: &mut SmallPool, index: usize, slice: usize, dirty: bool) -> *mut u8 {
    let bit = 1u32 << slice;
    let base = pool.segs.get(index).base();
    if !recommit_slice(base, slice) {
        return null_mut();
    }
    let seg = pool.segs.get_mut(index);
    seg.free_mask &= !bit;
    if dirty {
        seg.dirty_mask &= !bit;
        pool.warm_dirty -= 1;
    }
    pool.avail_hint = index;
    (base + slice * PAGE_SIZE) as *mut u8
}

pub(super) fn alloc_small_page_for<P: AllocPolicy>() -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_small_page_alloc();
    super::large::maybe_decay_huge_cache::<P>();

    let mut pool = SMALL_POOL.lock();
    let len = pool.segs.len();
    if pool.warm_dirty > 0 && len > 0 {
        let start = pool.avail_hint % len;
        for offset in 0..len {
            let i = (start + offset) % len;
            let dirty = {
                let seg = pool.segs.get(i);
                seg.free_mask & seg.dirty_mask
            };
            if dirty != 0 {
                let slice = dirty.trailing_zeros() as usize;
                let ptr = take_slice(&mut pool, i, slice, true);
                if !ptr.is_null() {
                    return ptr;
                }
                continue;
            }
        }
    }
    if len > 0 {
        let start = pool.avail_hint % len;
        for offset in 0..len {
            let i = (start + offset) % len;
            let free = pool.segs.get(i).free_mask;
            if free != 0 {
                let slice = free.trailing_zeros() as usize;
                let ptr = take_slice(&mut pool, i, slice, false);
                if !ptr.is_null() {
                    return ptr;
                }
                continue;
            }
        }
    }

    drop(pool);
    let mapping = unsafe { vm::map_aligned(SEG_SIZE, SEG_SIZE) };
    if mapping.is_null() {
        if super::large::purge_cached_va_on_oom() {
            let retry = unsafe { vm::map_aligned(SEG_SIZE, SEG_SIZE) };
            if retry.is_null() {
                return null_mut();
            }
            return finish_new_segment(retry);
        }
        return null_mut();
    }
    finish_new_segment(mapping)
}

fn finish_new_segment(mapping: Mapping) -> *mut u8 {
    let seg_base = mapping.user as usize;
    if !bitmap::set_tag(seg_base, {
        #[cfg(feature = "c-abi")]
        {
            bitmap::SEG_TAG_SMALL
        }
        #[cfg(not(feature = "c-abi"))]
        {
            1
        }
    }) {
        unsafe { mapping.release() };
        return null_mut();
    }
    let mut pool = SMALL_POOL.lock();
    let pos = insert_pos(&pool, seg_base);
    if pool.segs.insert_at(
        pos,
        SmallSeg {
            mapping,
            free_mask: SMALL_USER_MASK & !(1u32 << 1),
            dirty_mask: 0,
        },
    ) {
        pool.avail_hint = pos;
        (seg_base + PAGE_SIZE) as *mut u8
    } else {
        drop(pool);
        let _ = bitmap::set_tag(seg_base, 0);
        unsafe { mapping.release() };
        null_mut()
    }
}

pub(super) unsafe fn free_small_page_for<P: AllocPolicy>(ptr: *mut u8) {
    if ptr.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_small_page_free();
    let addr = ptr as usize;
    let seg_base = addr & !(SEG_SIZE - 1);
    let slice = (addr - seg_base) / PAGE_SIZE;
    if slice == 0 || slice >= 32 {
        return;
    }
    let bit = 1u32 << slice;

    {
        let mut pool = SMALL_POOL.lock();
        if let Some(i) = find_seg(&pool, seg_base) {
            let segs_len = pool.segs.len();
            let will_be_full = (pool.segs.get(i).free_mask | bit) == SMALL_USER_MASK;
            if will_be_full && segs_len > 1 {
                let dirty_count = pool.segs.get(i).dirty_mask.count_ones() as usize;
                pool.warm_dirty = pool.warm_dirty.saturating_sub(dirty_count);
                let mapping = pool.segs.get(i).mapping;
                pool.segs.remove(i);
                if pool.avail_hint >= pool.segs.len() {
                    pool.avail_hint = 0;
                }
                drop(pool);
                let _ = bitmap::set_tag(seg_base, 0);
                unsafe { mapping.release() };
                return;
            }
            if pool.warm_dirty < <P as AllocPolicy>::MAX_WARM_SMALL_SLICES {
                let seg = pool.segs.get_mut(i);
                seg.free_mask |= bit;
                seg.dirty_mask |= bit;
                pool.warm_dirty += 1;
                pool.avail_hint = i;
                return;
            }
        }
    }

    let _ = unsafe { vm::decommit(ptr, PAGE_SIZE) };

    let mut unmap = Mapping::EMPTY;
    {
        let mut pool = SMALL_POOL.lock();
        if let Some(i) = find_seg(&pool, seg_base) {
            let segs_len = pool.segs.len();
            let (full_free, dirty_count) = {
                let seg = pool.segs.get_mut(i);
                seg.free_mask |= bit;
                seg.dirty_mask &= !bit;
                (
                    seg.free_mask == SMALL_USER_MASK,
                    seg.dirty_mask.count_ones() as usize,
                )
            };
            if full_free && segs_len > 1 {
                pool.warm_dirty = pool.warm_dirty.saturating_sub(dirty_count);
                unmap = pool.segs.get(i).mapping;
                pool.segs.remove(i);
                if pool.avail_hint >= pool.segs.len() {
                    pool.avail_hint = 0;
                }
            } else {
                pool.avail_hint = i;
            }
        }
    }
    if !unmap.is_null() {
        let _ = bitmap::set_tag(seg_base, 0);
        unsafe { unmap.release() };
    }
}

pub(super) fn purge_warm_small() -> usize {
    let mut released = 0usize;
    loop {
        let mut target = None;
        {
            let mut pool = SMALL_POOL.lock();
            if pool.warm_dirty == 0 {
                break;
            }
            for i in 0..pool.segs.len() {
                let dirty = pool.segs.get(i).dirty_mask;
                if dirty != 0 {
                    let slice = dirty.trailing_zeros() as usize;
                    let bit = 1u32 << slice;
                    let base = pool.segs.get(i).base();
                    let seg = pool.segs.get_mut(i);
                    seg.dirty_mask &= !bit;
                    pool.warm_dirty -= 1;
                    // Keep the slice free; the next alloc recommits it.
                    target = Some((base + slice * PAGE_SIZE, bit, i));
                    break;
                }
            }
        }
        let Some((addr, _bit, _i)) = target else {
            break;
        };
        if unsafe { vm::decommit(addr as *mut u8, PAGE_SIZE) } {
            released += PAGE_SIZE;
        }
    }
    released
}

pub(super) fn purge_empty_small_segments() -> usize {
    let mut released = 0usize;
    loop {
        let mapping = {
            let mut pool = SMALL_POOL.lock();
            if pool.segs.len() <= 1 {
                break;
            }
            let mut found = None;
            for i in 0..pool.segs.len() {
                if pool.segs.get(i).free_mask == SMALL_USER_MASK {
                    found = Some(i);
                    break;
                }
            }
            let Some(i) = found else {
                break;
            };
            let dirty_count = pool.segs.get(i).dirty_mask.count_ones() as usize;
            pool.warm_dirty = pool.warm_dirty.saturating_sub(dirty_count);
            let mapping = pool.segs.get(i).mapping;
            let base = mapping.user as usize;
            pool.segs.remove(i);
            if pool.avail_hint >= pool.segs.len() {
                pool.avail_hint = 0;
            }
            let _ = bitmap::set_tag(base, 0);
            mapping
        };
        unsafe { mapping.release() };
        released += SEG_SIZE;
    }
    released
}

#[allow(dead_code)]
pub(super) fn unlock_raw() {
    unsafe { SMALL_POOL.unlock_raw() };
}

#[allow(dead_code)]
pub(super) fn unlock_fork_child() {
    unsafe { SMALL_POOL.unlock_fork_child() };
}

#[cfg(test)]
pub(super) fn check_small_pool() {
    let pool = SMALL_POOL.lock();
    let mut prev = 0usize;
    let mut dirty_total = 0usize;
    for i in 0..pool.segs.len() {
        let seg = pool.segs.get(i);
        assert_eq!(seg.base() % SEG_SIZE, 0, "small segment not 2 MiB aligned");
        assert_eq!(seg.free_mask & 1, 0, "metadata slice marked free");
        assert_eq!(seg.dirty_mask & 1, 0, "metadata slice marked dirty");
        assert_eq!(
            seg.dirty_mask & !seg.free_mask,
            0,
            "dirty slice is not free"
        );
        assert!(seg.base() > prev || i == 0);
        prev = seg.base();
        dirty_total += seg.dirty_mask.count_ones() as usize;
    }
    assert_eq!(dirty_total, pool.warm_dirty);
    if pool.segs.len() != 0 {
        assert!(pool.avail_hint < pool.segs.len());
    }
}
