//! `central` submodule.
#[allow(unused_imports)]
use super::*;

pub(crate) fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
    #[cfg(feature = "profile")]
    crate::profile::note_central_lock();
    m.lock()
}

#[cfg(test)]
pub(super) static PAGES_CARVED: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

// ------------------------------------------------------------ central lists

#[allow(dead_code)]
pub(crate) struct Central {
    /// Stack of full chains (each `batch(c)` blocks), linked through word 1.
    pub(super) chains: usize,
    pub(super) num_chains: usize,
    /// Loose free blocks linked through word 0.
    pub(super) loose: usize,
    /// Doubly-linked list of pages with free blocks (`free_list != 0` or `bump < end`).
    pub(super) avail_head: usize,
    /// Single empty page retained per class for hysteresis.
    pub(super) empty_page: usize,
}

#[repr(align(64))]
pub(super) struct Slot(pub(super) ForkMutex<Central>);

#[allow(clippy::declare_interior_mutable_const)]
pub(super) const SLOT_INIT: Slot = Slot(ForkMutex::new(Central {
    chains: 0,
    num_chains: 0,
    loose: 0,
    avail_head: 0,
    empty_page: 0,
}));

pub(super) static CENTRAL: [Slot; SMALL_CLASSES] = [SLOT_INIT; SMALL_CLASSES];

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_prepare() {
    // Deliberately NO `quar_flush_to_pages()` here: this hook runs in the
    // PARENT inside `fork()`, so flushing would lock `CENTRAL[c]` and bump the
    // parent's observable `central_lock` profile counter — `fork()` must not
    // alter the parent's profile state (tests/profile.rs
    // `fork_child_resets_profile_and_parent_is_unaffected`). The child's
    // inherited ring is drained by `atfork_child` *after* the fork-child lock
    // reset, which is the async-signal-safe position (see `quar_flush_to_pages`
    // docs), so no blocks are leaked and none are double-returned.
    for slot in &CENTRAL {
        // SAFETY: fixed ascending class order for fork serialization.
        unsafe { slot.0.lock_raw() };
    }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_parent() {
    for slot in CENTRAL.iter().rev() {
        // SAFETY: balanced reverse unlock after `atfork_prepare`.
        unsafe { slot.0.unlock_raw() };
    }
}

#[cfg(feature = "hardening-light")]
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn rekey_next_list(mut node: usize, old_cookie: usize, new_cookie: usize) {
    while node != 0 {
        // SAFETY: `node` is a valid free block on an exclusive list during fork/test.
        let raw = unsafe { *(node as *const usize) };
        if raw == 0 {
            break;
        }
        let next = raw ^ mix_mask_with(node, 0, old_cookie);
        debug_assert_eq!(next & 0xF, 0);
        // SAFETY: update word 0 with mask derived from `new_cookie`.
        unsafe { *(node as *mut usize) = next ^ mix_mask_with(node, 0, new_cookie) };
        node = next;
    }
}

#[cfg(feature = "hardening-light")]
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(super) unsafe fn reseed_hardening_cookie_after_fork() {
    use core::sync::atomic::Ordering::{Acquire, Release};
    let old = HARDENING_COOKIE.load(Acquire);
    let mut new = compute_hardening_cookie();
    if new == old {
        new ^= 0x5555_AAAA_5555_AAAAusize;
        #[cfg(target_pointer_width = "64")]
        {
            new |= 0xA5A5_0001_0001_0001usize;
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            new |= 0xA5A5_0001usize;
        }
    }
    if old == 0 {
        HARDENING_COOKIE.store(new, Release);
        return;
    }
    let word_sz = core::mem::size_of::<usize>();
    for slot in &CENTRAL {
        let central = lock(&slot.0);
        unsafe { rekey_next_list(central.loose, old, new) };
        let mut ch = central.chains;
        while ch != 0 {
            // SAFETY: chain head stores word-1 chain link.
            let raw_ch = unsafe { *((ch + word_sz) as *const usize) };
            let next_ch = if raw_ch == 0 {
                0
            } else {
                raw_ch ^ mix_mask_with(ch, CHAIN_SALT, old)
            };
            let stored = if next_ch == 0 {
                0
            } else {
                next_ch ^ mix_mask_with(ch, CHAIN_SALT, new)
            };
            // SAFETY: re-encode chain link under `new`.
            unsafe { *((ch + word_sz) as *mut usize) = stored };
            unsafe { rekey_next_list(ch, old, new) };
            ch = next_ch;
        }
        let mut page = central.avail_head;
        while page != 0 {
            // SAFETY: active page in `avail_head`.
            let pm = unsafe { &*meta_ptr(page) };
            unsafe { rekey_next_list(pm.free_list, old, new) };
            page = pm.next_avail;
        }
        if central.empty_page != 0 {
            // SAFETY: retained empty page; its free list is normally empty, but
            // re-keying defensively keeps the invariant total.
            let pm = unsafe { &*meta_ptr(central.empty_page) };
            unsafe { rekey_next_list(pm.free_list, old, new) };
        }
    }
    HARDENING_COOKIE.store(new, Release);
    unsafe { fork_rekey_all_tcaches(old, new) };
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_child() {
    for slot in CENTRAL.iter().rev() {
        // SAFETY: resets lock word in single-threaded fork child.
        unsafe { slot.0.unlock_fork_child() };
    }
    reset_transfer_shards();
    quar_flush_to_pages();
    #[cfg(feature = "hardening-light")]
    unsafe {
        reseed_hardening_cookie_after_fork();
    }
}

/// Reclaim published chains from and reinitialise every transfer ring after `fork()`.
///
/// A producer preempted between its `tail` CAS and the `seq` publication leaves
/// an unpublished slot whose `seq != pos + 1` (bounded by one chain per shard).
/// Every slot in `head..tail` that completed `seq == pos + 1` holds a valid
/// chain that has not yet been consumed; in the single-threaded fork child we
/// return those published chains to `CENTRAL[c]` so their pages are not leaked.
pub(super) fn reset_transfer_shards() {
    use core::sync::atomic::Ordering::Relaxed;
    for (c, class) in TRANSFER.iter().enumerate() {
        let mut reclaimed = 0usize;
        for shard in class.iter() {
            let head_pos = shard.head.0.load(Relaxed);
            let tail_pos = shard.tail.0.load(Relaxed);
            let mut pos = head_pos;
            let mut steps = 0usize;
            while pos != tail_pos && steps < TRANSFER_RING_CAP {
                let slot = &shard.slots[ring_slot_idx(pos)];
                if slot.seq.load(Relaxed) == pos.wrapping_add(1) {
                    let chain = slot.val.load(Relaxed);
                    if chain != 0 {
                        // SAFETY: published unconsumed `batch(c)` chain; word 1 links list.
                        unsafe { set_chain_link(chain, reclaimed) };
                        reclaimed = chain;
                    }
                }
                pos = pos.wrapping_add(1);
                steps += 1;
            }
            shard.head.0.store(0, Relaxed);
            shard.tail.0.store(0, Relaxed);
            for (j, slot) in shard.slots.iter().enumerate() {
                slot.val.store(0, Relaxed);
                slot.seq.store(ring_slot_idx(j), Relaxed);
            }
        }
        if reclaimed != 0 {
            let mut unmap = 0usize;
            {
                let mut central = lock(&CENTRAL[c].0);
                let mut cur = reclaimed;
                while cur != 0 {
                    // SAFETY: read word 1 before returning blocks linked via word 0.
                    let next = unsafe { chain_link(cur) };
                    unsafe { return_blocks_to_pages(&mut central, cur, c, &mut unmap) };
                    cur = next;
                }
            }
            unsafe { unmap_pages(unmap) };
        }
    }
}

/// Pointer to the mutable metadata immediately following `PageHdr`.
#[inline]
pub(super) unsafe fn meta_ptr(base: usize) -> *mut PageMeta {
    (page_full_addr(base) + core::mem::size_of::<PageHdr>()) as *mut PageMeta
}

pub(super) unsafe fn avail_push(central: &mut Central, base: usize) {
    let p = unsafe { &mut *meta_ptr(base) };
    if p.in_avail != 0 {
        return;
    }
    let old = central.avail_head;
    p.prev_avail = 0;
    p.next_avail = old;
    p.in_avail = 1;
    if old != 0 {
        unsafe { (*meta_ptr(old)).prev_avail = base };
    }
    central.avail_head = base;
}

pub(super) unsafe fn avail_remove(central: &mut Central, base: usize) {
    let p = unsafe { &mut *meta_ptr(base) };
    if p.in_avail == 0 {
        return;
    }
    let prev = p.prev_avail;
    let next = p.next_avail;
    if prev != 0 {
        unsafe { (*meta_ptr(prev)).next_avail = next };
    } else {
        central.avail_head = next;
    }
    if next != 0 {
        unsafe { (*meta_ptr(next)).prev_avail = prev };
    }
    p.prev_avail = 0;
    p.next_avail = 0;
    p.in_avail = 0;
}

/// Allocate and initialize a fresh 64 KiB page for class `c` (caller holds `CENTRAL[c]`).
pub(super) fn new_page_for(params: &PolicyParams, c: usize) -> Option<usize> {
    // SAFETY: returns a 64 KiB-aligned page base from `os::alloc_small_page_for`.
    let base_ptr = (params.alloc_small_page)();
    if base_ptr.is_null() {
        return None;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_new_page();
    let base = base_ptr as usize;
    let stride = class_size(c);
    let data_off = page_data_off(c);
    let capacity = (PAGE_SIZE - data_off) / stride;
    debug_assert!(capacity >= 1);
    // SAFETY: fresh, exclusive, 64 KiB-aligned page.
    unsafe {
        core::ptr::write(
            page_full_addr(base) as *mut PageFull,
            PageFull {
                hdr: PageHdr {
                    magic: MAGIC,
                    class: c as u8,
                    _pad: [0; 3],
                    data_off: data_off as u32,
                    stride: stride as u32,
                },
                meta: PageMeta {
                    in_use: 0,
                    capacity: capacity as u16,
                    in_avail: 0,
                    _pad2: [0; 3],
                    bump: base + data_off,
                    end: base + data_off + capacity * stride,
                    free_list: 0,
                    prev_avail: 0,
                    next_avail: 0,
                },
                #[cfg(feature = "hardening-light")]
                alloc_bits: [const { core::sync::atomic::AtomicU64::new(0) }; 64],
            },
        );
    }
    #[cfg(test)]
    PAGES_CARVED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    Some(base)
}

#[cfg(test)]
pub(super) fn new_page(c: usize) -> Option<usize> {
    new_page_for(&yimalloc_tc::PARAMS, c)
}

pub(super) unsafe fn reset_page_empty(base: usize) {
    let full = page_full_addr(base);
    let hdr = unsafe { core::ptr::read(full as *const PageHdr) };
    let p = unsafe { &mut *meta_ptr(base) };
    p.in_use = 0;
    p.bump = base + hdr.data_off as usize;
    p.free_list = 0;
    #[cfg(feature = "hardening-light")]
    {
        let bits = unsafe {
            &*((full + core::mem::offset_of!(PageFull, alloc_bits))
                as *const [core::sync::atomic::AtomicU64; 64])
        };
        debug_assert!(
            bits.iter()
                .all(|w| w.load(core::sync::atomic::Ordering::Relaxed) == 0),
            "classical hardening: recycled empty page retains alloc_bits"
        );
        for w in bits {
            w.store(0, core::sync::atomic::Ordering::Release);
        }
        let _ = bits;
    }
}

/// Return a list of blocks (word-0 linked, 0-terminated) to their owning pages.
/// Caller holds `CENTRAL[c]` lock. Any excess empty pages are prepended to
/// `unmap_head` (linked via `PageMeta::next_avail`) so the caller can unmap
/// them via [`unmap_pages`] *after* releasing `CENTRAL[c]`.
pub(crate) unsafe fn return_blocks_to_pages(
    central: &mut Central,
    mut head: usize,
    c: usize,
    unmap_head: &mut usize,
) {
    let _ = c;

    while head != 0 {
        let block = head;
        head = unsafe { next_of(block) };
        let base = block & !(PAGE_SIZE - 1);
        #[cfg(any(debug_assertions, feature = "hardening-light"))]
        {
            let hdr = unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) };
            assert_eq!(
                hdr.magic, MAGIC,
                "classical return_blocks_to_pages: bad page magic"
            );
            assert_eq!(
                usize::from(hdr.class),
                c,
                "classical return_blocks_to_pages: class mismatch"
            );
        }
        let (in_use, in_avail) = {
            let p = unsafe { &mut *meta_ptr(base) };
            unsafe { set_next(block, p.free_list) };
            p.free_list = block;
            p.in_use -= 1;
            (p.in_use, p.in_avail)
        };

        if in_use == 0 {
            unsafe { avail_remove(central, base) };
            if central.empty_page == 0 {
                unsafe { reset_page_empty(base) };
                central.empty_page = base;
            } else {
                unsafe { (*meta_ptr(base)).next_avail = *unmap_head };
                *unmap_head = base;
            }
        } else if in_avail == 0 {
            unsafe { avail_push(central, base) };
        }
    }
}

/// Unmap empty pages collected by `return_blocks_to_pages` without holding `CENTRAL[c]`,
/// returning the total number of bytes unmapped (`PAGE_SIZE` per page).
#[cold]
#[inline(never)]
pub(super) unsafe fn unmap_pages_count_for(params: &PolicyParams, mut head: usize) -> usize {
    let mut freed = 0usize;
    while head != 0 {
        #[cfg(feature = "profile")]
        crate::profile::note_page_unmap();
        // SAFETY: `head` is an empty page (`in_use == 0`) exclusively queued here.
        let next = unsafe { (*meta_ptr(head)).next_avail };
        // SAFETY: `in_use == 0`, unlinked from `avail_head` and `empty_page`.
        unsafe {
            core::ptr::addr_of_mut!((*(page_full_addr(head) as *mut PageHdr)).magic).write(0);
            (params.free_small_page)(head as *mut u8);
        }
        freed += PAGE_SIZE;
        head = next;
    }
    freed
}

/// Unmap empty pages collected by `return_blocks_to_pages` without holding `CENTRAL[c]`.
#[cold]
#[inline(never)]
pub(super) unsafe fn unmap_pages_for(params: &PolicyParams, head: usize) {
    let _ = unsafe { unmap_pages_count_for(params, head) };
}

pub(super) unsafe fn unmap_pages(head: usize) {
    unsafe { unmap_pages_for(&yimalloc_tc::PARAMS, head) }
}

/// Release every reclaimable page back to the OS (`TRANSFER` shards, `central.chains`,
/// `central.loose`, and `central.empty_page`); returns bytes freed.
///
/// Lock-free `TRANSFER` shards are drained first (bounded by ring capacity per
/// shard so concurrent producers cannot starve `purge()`), then `CENTRAL[c]` locks
/// are visited one at a time in ascending class order (`atfork_prepare` order).
/// Emptied pages are queued under `CENTRAL[c]` and unmapped after releasing the lock.
pub(crate) fn purge_central_for(params: &PolicyParams) -> usize {
    quar_flush_to_pages();
    let mut freed = 0usize;
    for c in 0..SMALL_CLASSES {
        let mut ring_chains = 0usize;
        for shard in &TRANSFER[c] {
            for _ in 0..TRANSFER_RING_CAP {
                let Some(chain) = transfer_pop_shard(shard) else {
                    break;
                };
                // SAFETY: `chain` is a detached `batch(c)` list; linking chains via
                // word 1 leaves word 0 intact for `return_blocks_to_pages`.
                unsafe { set_chain_link(chain, ring_chains) };
                ring_chains = chain;
            }
        }

        let mut unmap = 0usize;
        {
            let mut central = lock(&CENTRAL[c].0);
            while central.chains != 0 {
                let chain = central.chains;
                // SAFETY: `chain` is a central chain list head.
                central.chains = unsafe { chain_link(chain) };
                central.num_chains -= 1;
                unsafe { return_blocks_to_pages(&mut central, chain, c, &mut unmap) };
            }
            let loose = central.loose;
            central.loose = 0;
            if loose != 0 {
                unsafe { return_blocks_to_pages(&mut central, loose, c, &mut unmap) };
            }
            let mut cur = ring_chains;
            while cur != 0 {
                // SAFETY: read word 1 before returning the blocks in word 0.
                let next = unsafe { chain_link(cur) };
                unsafe { return_blocks_to_pages(&mut central, cur, c, &mut unmap) };
                cur = next;
            }
            // Clear `empty_page` LAST so we collect both any pre-existing empty
            // page and the first page emptied by `return_blocks_to_pages` above.
            let page = central.empty_page;
            central.empty_page = 0;
            if page != 0 {
                // SAFETY: retained empty page (`in_use == 0`), unlinked from `avail_head`.
                unsafe { (*meta_ptr(page)).next_avail = unmap };
                unmap = page;
            }
        }
        freed += unsafe { unmap_pages_count_for(params, unmap) };
    }
    freed
}

pub(crate) fn purge_central() -> usize {
    purge_central_for(&yimalloc_tc::PARAMS)
}
