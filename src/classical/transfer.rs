//! `transfer` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) const TRANSFER_SHARDS: usize = 4;
pub(super) const MAX_SHARD_CHAINS: usize = 8;
pub(super) const TRANSFER_RING_CAP: usize = 16;

#[repr(C)]
pub(super) struct TransferRingSlot {
    pub(super) seq: core::sync::atomic::AtomicUsize,
    pub(super) val: core::sync::atomic::AtomicUsize,
}

#[repr(align(64))]
pub(super) struct PaddedPos(pub(super) core::sync::atomic::AtomicUsize);

#[repr(align(64))]
pub(super) struct TransferShard {
    pub(super) head: PaddedPos,
    pub(super) tail: PaddedPos,
    pub(super) slots: [TransferRingSlot; TRANSFER_RING_CAP],
}

#[inline(always)]
pub(super) const fn ring_slot_idx(pos: usize) -> usize {
    // Swap low/high 2-bit nibbles within `0..16` (involution bijection) so
    // consecutive sequence indices land on distinct 64-byte cache lines.
    ((pos & 3) << 2) | ((pos & 12) >> 2)
}

pub(super) const fn make_transfer_shard() -> TransferShard {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO_SLOT: TransferRingSlot = TransferRingSlot {
        seq: core::sync::atomic::AtomicUsize::new(0),
        val: core::sync::atomic::AtomicUsize::new(0),
    };
    let mut slots = [ZERO_SLOT; TRANSFER_RING_CAP];
    let mut j = 0;
    while j < TRANSFER_RING_CAP {
        slots[j] = TransferRingSlot {
            seq: core::sync::atomic::AtomicUsize::new(ring_slot_idx(j)),
            val: core::sync::atomic::AtomicUsize::new(0),
        };
        j += 1;
    }
    TransferShard {
        head: PaddedPos(core::sync::atomic::AtomicUsize::new(0)),
        tail: PaddedPos(core::sync::atomic::AtomicUsize::new(0)),
        slots,
    }
}

#[allow(clippy::declare_interior_mutable_const)]
pub(super) const TRANSFER_INIT: TransferShard = make_transfer_shard();
#[allow(clippy::declare_interior_mutable_const)]
pub(super) const TRANSFER_CLASS_INIT: [TransferShard; TRANSFER_SHARDS] =
    [TRANSFER_INIT; TRANSFER_SHARDS];

pub(super) static TRANSFER: [[TransferShard; TRANSFER_SHARDS]; SMALL_CLASSES] =
    [TRANSFER_CLASS_INIT; SMALL_CLASSES];

pub(super) static NEXT_SHARD_HINT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[inline]
pub(crate) fn shard_hint(shard: &mut u8) -> usize {
    let h = *shard;
    if h != u8::MAX {
        h as usize
    } else {
        let assigned = NEXT_SHARD_HINT.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            & (TRANSFER_SHARDS - 1);
        *shard = assigned as u8;
        assigned
    }
}

#[inline]
pub(super) fn transfer_pop_shard(shard: &TransferShard) -> Option<usize> {
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let mut spins = 0u32;
    loop {
        let pos = shard.head.0.load(Relaxed);
        // SAFETY: `ring_slot_idx(pos) < TRANSFER_RING_CAP`.
        let slot = unsafe { shard.slots.get_unchecked(ring_slot_idx(pos)) };
        let seq = slot.seq.load(Acquire);
        let dif = (seq as isize).wrapping_sub((pos.wrapping_add(1)) as isize);
        match dif.cmp(&0) {
            core::cmp::Ordering::Equal => {
                if shard
                    .head
                    .0
                    .compare_exchange(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                    .is_ok()
                {
                    let h = slot.val.load(Relaxed);
                    slot.seq.store(pos.wrapping_add(TRANSFER_RING_CAP), Release);
                    return Some(h);
                }
            }
            core::cmp::Ordering::Less => return None, // shard empty
            core::cmp::Ordering::Greater => {}
        }
        spins += 1;
        if spins >= 16 {
            return None;
        }
        core::hint::spin_loop();
    }
}

/// Lock-free pop of one full `batch(c)` chain from a Vyukov MPMC transfer shard.
#[inline]
pub(super) fn transfer_pop(c: usize, hint: usize) -> Option<usize> {
    #[cfg(feature = "profile")]
    crate::profile::note_transfer_pop();
    let shards = &TRANSFER[c];
    for step in 0..TRANSFER_SHARDS {
        let shard = &shards[(hint + step) & (TRANSFER_SHARDS - 1)];
        if let Some(h) = transfer_pop_shard(shard) {
            return Some(h);
        }
    }
    None
}

/// Lock-free push of one full `batch(c)` chain into a non-full transfer shard.
#[inline]
pub(super) fn transfer_push_for(
    params: &PolicyParams,
    c: usize,
    hint: usize,
    chain: usize,
) -> bool {
    #[cfg(feature = "profile")]
    crate::profile::note_transfer_push();
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let shards = &TRANSFER[c];
    let limit = (params.max_chains[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS) as isize;
    for step in 0..TRANSFER_SHARDS {
        let shard = &shards[(hint + step) & (TRANSFER_SHARDS - 1)];
        let mut spins = 0u32;
        loop {
            let pos = shard.tail.0.load(Relaxed);
            let head = shard.head.0.load(Relaxed);
            if (pos.wrapping_sub(head) as isize) >= limit {
                break;
            }
            // SAFETY: `ring_slot_idx(pos) < TRANSFER_RING_CAP`.
            let slot = unsafe { shard.slots.get_unchecked(ring_slot_idx(pos)) };
            let seq = slot.seq.load(Acquire);
            let dif = (seq as isize).wrapping_sub(pos as isize);
            match dif.cmp(&0) {
                core::cmp::Ordering::Equal => {
                    if shard
                        .tail
                        .0
                        .compare_exchange(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                        .is_ok()
                    {
                        slot.val.store(chain, Relaxed);
                        slot.seq.store(pos.wrapping_add(1), Release);
                        return true;
                    }
                }
                core::cmp::Ordering::Less => break, // shard physically full
                core::cmp::Ordering::Greater => {}
            }
            spins += 1;
            if spins >= 16 {
                break;
            }
            core::hint::spin_loop();
        }
    }
    false
}

/// Fetch up to `want` blocks of class `c` as a 0-terminated list.
pub(crate) fn refill_for(params: &PolicyParams, c: usize, want: usize) -> (usize, usize) {
    #[cfg(feature = "profile")]
    crate::profile::note_refill();
    let stride = class_size(c);
    let batch_c = batch_p(params, c);
    let mut central = lock(&CENTRAL[c].0);

    // 1) A whole chain: O(1).
    if want == batch_c && central.chains != 0 {
        let h = central.chains;
        // SAFETY: chain heads are free blocks of this class.
        central.chains = unsafe { chain_link(h) };
        central.num_chains -= 1;
        return (h, want);
    }

    // 2) Loose blocks.
    let mut head = 0usize;
    let mut tail = 0usize;
    let mut n = 0usize;
    if central.loose != 0 {
        head = central.loose;
        tail = head;
        n = 1;
        // SAFETY: loose nodes are free blocks linked through word 0.
        unsafe {
            while n < want {
                let nx = next_of(tail);
                if nx == 0 {
                    break;
                }
                tail = nx;
                n += 1;
            }
            central.loose = next_of(tail);
            set_next(tail, 0);
        }
        if n == want {
            return (head, n);
        }
    }

    // 3) Split a chain (only for partial requests: the DEAD path's `want == 1`).
    //
    // `refill` is only called with `want == batch(c)` or `want == 1` (DEAD).
    // For `want == batch(c)` this block is unreachable: step 1 already returned
    // when `chains != 0`, and `CENTRAL[c]` is held throughout, so no producer
    // can push a chain between step 1 and here. For `want == 1`, step 2 returns
    // whenever `loose != 0`, so `n == 0`, `tail == 0` and `need == 1` here.
    // Consequently the `for 1..need` loop body never runs and the `tail != 0`
    // branch below is dead; both are kept because they are the obviously
    // correct general form of the split.
    if central.chains != 0 {
        let h = central.chains;
        let need = want - n;
        debug_assert!((1..=batch_c).contains(&need), "refill: bad split length");
        // SAFETY: a chain holds `batch(c) >= need` linked free blocks.
        unsafe {
            central.chains = chain_link(h);
            central.num_chains -= 1;
            let mut last = h;
            for _ in 1..need {
                last = next_of(last);
            }
            central.loose = next_of(last);
            set_next(last, 0);
            if tail != 0 {
                set_next(tail, h);
            } else {
                head = h;
            }
        }
        return (head, want);
    }

    // 4) Take blocks from available pages (free_list first, then bump region).
    while n < want {
        if central.avail_head == 0 {
            let page = if central.empty_page != 0 {
                let p = central.empty_page;
                central.empty_page = 0;
                p
            } else {
                match new_page_for(params, c) {
                    Some(p) => p,
                    None => return (head, n),
                }
            };
            unsafe { avail_push(&mut central, page) };
        }

        let base = central.avail_head;
        let p = unsafe { &mut *meta_ptr(base) };

        // 4a) Drain page's own free_list.
        while n < want && p.free_list != 0 {
            let b = p.free_list;
            p.free_list = unsafe { next_of(b) };
            p.in_use += 1;
            unsafe { set_next(b, head) };
            head = b;
            n += 1;
        }

        // 4b) Carve from bump region in reverse so blocks pop in ascending order.
        if n < want && p.bump < p.end {
            let k = (want - n).min((p.end - p.bump) / stride);
            let start = p.bump;
            p.bump += k * stride;
            p.in_use += k as u16;
            for i in (0..k).rev() {
                let b = start + i * stride;
                #[cfg(feature = "hardening")]
                if stride > 16 {
                    // SAFETY: newly carved block of `stride` bytes (`b` is unshared until returned).
                    unsafe { core::ptr::write_bytes((b as *mut u8).add(16), 0xDF, stride - 16) };
                }
                unsafe { set_next(b, head) };
                head = b;
            }
            n += k;
        }

        if p.free_list == 0 && p.bump == p.end {
            unsafe { avail_remove(&mut central, base) };
        }
    }

    (head, n)
}

/// Push a detached chain back to lock-free `TRANSFER[c]`, `central.chains`, or
/// owning pages under profile `P`.
pub(super) fn flush_chain_to_backend_for(
    params: &PolicyParams,
    c: usize,
    chain: usize,
    blocks: usize,
    hint: usize,
) {
    let b = batch_p(params, c);
    if blocks == b && transfer_push_for(params, c, hint, chain) {
        return;
    }
    let mut unmap = 0usize;
    {
        let mut central = lock(&CENTRAL[c].0);
        if blocks == b && central.num_chains < params.max_chains[c].min(2) {
            // SAFETY: `chain` is a full `batch(c)` chain we own.
            unsafe { set_chain_link(chain, central.chains) };
            central.chains = chain;
            central.num_chains += 1;
        } else {
            // SAFETY: return blocks directly to owning 64 KiB pages.
            unsafe { return_blocks_to_pages(&mut central, chain, c, &mut unmap) };
        }
    }
    unsafe { unmap_pages_for(params, unmap) };
}
