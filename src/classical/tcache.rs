//! `tcache` submodule.
#[allow(unused_imports)]
use super::*;

// ------------------------------------------------------------- thread cache

#[derive(Clone, Copy)]
pub(super) struct Bin {
    pub(super) head: usize,
    /// Remaining push slots before calling `flush_slow` (`0` when `FRESH`, disarmed, or `DEAD`).
    pub(super) space: u32,
    /// Monotonic slow-path tick when this bin was last touched (`0` = disarmed).
    pub(super) epoch: u32,
}

#[derive(Clone, Copy)]
pub(super) struct LargeSlot {
    pub(super) ptr: usize,
    pub(super) size: usize,
    pub(super) align: usize,
}

impl LargeSlot {
    pub(super) const EMPTY: Self = Self {
        ptr: 0,
        size: 0,
        align: 0,
    };
}

pub(super) const FRESH: u8 = 0;
pub(super) const ARMED: u8 = 1;
pub(super) const DEAD: u8 = 2;

pub(super) struct Tcache {
    pub(super) bins: [Bin; SMALL_CLASSES],
    pub(super) spares: [usize; SMALL_CLASSES],
    pub(super) large: [LargeSlot; MAX_LARGE_SLOTS],
    pub(super) large_bytes: usize,
    /// Conservative upper bound over armed bins (`epoch != 0`) and populated
    /// `spares` of `batch(c) * class_size(c)`, updated only on slow paths.
    pub(super) armed_bytes: usize,
    /// Bit `c` set iff `bin.epoch != 0` (only mutated on slow paths).
    pub(super) armed_mask: u64,
    /// Bit `c` set iff `spares[c] != 0`.
    pub(super) spare_mask: u64,
    /// Bit `i` set iff `large[i].ptr != 0` (for `i < large_slots`).
    pub(super) large_mask: u64,
    pub(super) large_slots: usize,
    pub(super) params: &'static PolicyParams,
    pub(super) hooks: &'static ProfileHooks,
    pub(super) large_cursor: usize,
    pub(super) epoch_clock: u32,
    pub(super) state: u8,
    pub(super) shard: u8,
    pub(super) hooks_registered: bool,
    pub(super) arm_exit_guard: fn(*mut Tcache) -> bool,
}

impl Tcache {
    pub(crate) const fn new(
        params: &'static PolicyParams,
        hooks: &'static ProfileHooks,
        arm_exit_guard: fn(*mut Tcache) -> bool,
    ) -> Self {
        Self {
            bins: [Bin {
                head: 0,
                space: 0,
                epoch: 0,
            }; SMALL_CLASSES],
            spares: [0; SMALL_CLASSES],
            large: [LargeSlot::EMPTY; MAX_LARGE_SLOTS],
            large_bytes: 0,
            armed_bytes: 0,
            armed_mask: 0,
            spare_mask: 0,
            large_mask: 0,
            large_slots: params.large_slots,
            params,
            hooks,
            large_cursor: 0,
            epoch_clock: 0,
            state: FRESH,
            shard: u8::MAX,
            hooks_registered: false,
            arm_exit_guard,
        }
    }
}

// Points at the calling thread's active tcache (whichever profile armed it).
// On Windows we use Win32 FLS instead of `std::thread_local!` to avoid
// `os::Value` heap boxing recursion when installed as `#[global_allocator]`.
#[cfg(not(all(target_os = "windows", not(miri))))]
thread_local! {
    pub(super) static CURRENT_TC: core::cell::Cell<*mut Tcache> = const {
        core::cell::Cell::new(core::ptr::null_mut())
    };
}

#[cfg(all(target_os = "windows", not(miri)))]
static CURRENT_TC: win_tls::FlsCurrent = win_tls::FlsCurrent::new();

#[inline(always)]
pub(super) fn get_current_tc() -> *mut Tcache {
    #[cfg(not(all(target_os = "windows", not(miri))))]
    {
        CURRENT_TC
            .try_with(|c| c.get())
            .unwrap_or(core::ptr::null_mut())
    }
    #[cfg(all(target_os = "windows", not(miri)))]
    {
        CURRENT_TC.get()
    }
}

#[inline(always)]
pub(super) fn set_current_tc(ptr: *mut Tcache) {
    #[cfg(not(all(target_os = "windows", not(miri))))]
    {
        let _ = CURRENT_TC.try_with(|cur| cur.set(ptr));
    }
    #[cfg(all(target_os = "windows", not(miri)))]
    {
        CURRENT_TC.set(ptr);
    }
}

#[inline]
pub(super) fn next_epoch(tc: &mut Tcache) -> u32 {
    let e = tc.epoch_clock.wrapping_add(1);
    let e = if e == 0 { 1 } else { e };
    tc.epoch_clock = e;
    e
}

/// Exact bytes retained in a non-FRESH/non-DEAD `Tcache` (same metric as
/// `cached_bytes_current_thread`).
pub(super) fn cached_bytes_of(tc: &Tcache) -> usize {
    if tc.state == FRESH || tc.state == DEAD {
        return 0;
    }
    let mut bytes = tc.large_bytes;
    for c in 0..SMALL_CLASSES {
        let b = batch_p(tc.params, c);
        let bin = &tc.bins[c];
        let mut blocks = if bin.epoch != 0 {
            b.saturating_sub(bin.space as usize)
        } else {
            0
        };
        if tc.spares[c] != 0 {
            blocks += b;
        }
        if blocks != 0 {
            bytes += blocks * class_size(c);
        }
    }
    bytes
}

/// Panic-free per-cache snapshot used by `ProfileHooks::cached_bytes` and
/// `<P as TcacheEngine>::tcache_cached_bytes_current_thread()`.
#[cfg(not(all(target_os = "windows", not(miri))))]
pub(super) fn cached_bytes_from_cell(cell: &UnsafeCell<Tcache>) -> usize {
    // SAFETY: reads the calling thread's own cache state only.
    cached_bytes_of(unsafe { &*cell.get() })
}

/// Number of blocks in a 0-terminated free chain.
///
/// # Safety
/// `head` is 0 or the head of a chain of free blocks of one class.
#[cfg(test)]
pub(super) unsafe fn chain_blocks(mut head: usize) -> usize {
    let mut n = 0usize;
    while head != 0 {
        n += 1;
        // SAFETY: caller guarantees a well-formed free chain.
        head = unsafe { next_of(head) };
    }
    n
}

/// Try popping an exact-layout large block from `tc` using `large_mask`.
#[inline(always)]
pub(super) fn large_cache_pop_for(tc: &mut Tcache, size: usize, align: usize) -> Option<*mut u8> {
    if cfg!(feature = "hardening-light") {
        #[cfg(feature = "profile")]
        crate::profile::note_large_cache_miss();
        return None;
    }
    let mut m = tc.large_mask;
    while m != 0 {
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        if i >= tc.large_slots {
            break;
        }
        let slot = &mut tc.large[i];
        if slot.ptr != 0 && slot.size == size && slot.align == align {
            let p = slot.ptr as *mut u8;
            tc.large_bytes -= size;
            *slot = LargeSlot::EMPTY;
            tc.large_mask &= !(1u64 << i);
            #[cfg(feature = "profile")]
            crate::profile::note_large_cache_hit();
            return Some(p);
        }
    }
    #[cfg(feature = "profile")]
    crate::profile::note_large_cache_miss();
    None
}

/// Cold slow-path eviction for `large_cache_push` so the fast hit path avoids
/// allocating or zeroing a stack eviction buffer.
#[cold]
#[inline(never)]
pub(super) fn large_cache_evict_and_push(
    t: *mut Tcache,
    ptr: *mut u8,
    size: usize,
    align: usize,
) -> bool {
    let mut evicted = [LargeSlot::EMPTY; MAX_LARGE_SLOTS];
    let mut n_evicted = 0usize;
    let stored = {
        let tc = unsafe { &mut *t };
        let free_mask = !tc.large_mask & ((1u64 << tc.large_slots) - 1);
        let mut empty_idx = if free_mask != 0 {
            Some(free_mask.trailing_zeros() as usize)
        } else {
            None
        };
        for _ in 0..tc.large_slots {
            let idx = tc.large_cursor % tc.large_slots;
            tc.large_cursor = tc.large_cursor.wrapping_add(1);
            let slot = tc.large[idx];
            if slot.ptr != 0 {
                tc.large[idx] = LargeSlot::EMPTY;
                tc.large_mask &= !(1u64 << idx);
                tc.large_bytes -= slot.size;
                evicted[n_evicted] = slot;
                n_evicted += 1;
                if empty_idx.is_none() {
                    empty_idx = Some(idx);
                }
                if tc.large_bytes + size <= tc.params.large_budget {
                    break;
                }
            }
        }
        if tc.large_bytes + size <= tc.params.large_budget {
            if let Some(i) = empty_idx {
                tc.large[i] = LargeSlot {
                    ptr: ptr as usize,
                    size,
                    align,
                };
                tc.large_mask |= 1u64 << i;
                tc.large_bytes += size;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    let params = unsafe { (*t).params };
    for slot in &evicted[..n_evicted] {
        if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
            // SAFETY: slot holds a live `os::big_alloc` allocation with this layout.
            unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
        }
    }
    stored
}

/// Try caching a freed large block; returns `true` if retained, `false` if caller must free.
#[inline(always)]
pub(super) fn large_cache_push_for(
    t: *mut Tcache,
    size: usize,
    align: usize,
    ptr: *mut u8,
) -> bool {
    #[cfg(feature = "profile")]
    crate::profile::note_large_cache_push();
    if cfg!(feature = "hardening-light") || size > unsafe { (*t).params.large_budget } {
        return false;
    }
    if unsafe { (*t).state } == FRESH {
        unsafe { try_arm(t, (*t).arm_exit_guard) };
    }
    let tc = unsafe { &mut *t };
    if tc.state == DEAD {
        return false;
    }
    if tc.large_bytes + size <= tc.params.large_budget {
        let free_mask = !tc.large_mask & ((1u64 << tc.large_slots) - 1);
        if free_mask != 0 {
            let i = free_mask.trailing_zeros() as usize;
            tc.large[i] = LargeSlot {
                ptr: ptr as usize,
                size,
                align,
            };
            tc.large_mask |= 1u64 << i;
            tc.large_bytes += size;
            return true;
        }
    }
    large_cache_evict_and_push(t, ptr, size, align)
}
