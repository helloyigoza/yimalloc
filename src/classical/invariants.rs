//! `invariants` submodule.
#[allow(unused_imports)]
use super::*;

/// Test-only structural auditor for the classical allocator's internal state.
///
/// Black-box tests can only observe that a program does not crash. These checks
/// walk the allocator's own metadata and assert the accounting identities that
/// the design depends on, so a corruption that happens to stay inside mapped
/// memory (e.g. a leaked block, a broken chain length, a page counted twice)
/// still fails the test.
/// Number of blocks on a page's own free list.
///
/// # Safety
/// `base` must be a live page of class `c` and the caller must hold
/// `CENTRAL[c]`.
unsafe fn page_free_blocks(base: usize, stride: usize, capacity: usize) -> usize {
    let p = unsafe { &*meta_ptr(base) };
    let data_off =
        unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) }.data_off as usize;
    let mut n = 0usize;
    let mut cur = p.free_list;
    while cur != 0 {
        assert!(
            // The first block of a page sits exactly at `base + data_off`.
            cur >= base + data_off && cur < base + PAGE_SIZE,
            "classical invariant: free-list block {cur:#x} outside page {base:#x}"
        );
        assert_eq!(
            (cur - base - data_off) % stride,
            0,
            "classical invariant: free-list block misaligned to stride"
        );
        n += 1;
        assert!(
            n <= capacity,
            "classical invariant: free list longer than capacity (cycle)"
        );
        // SAFETY: blocks on the free list are free blocks of this class.
        cur = unsafe { next_of(cur) };
    }
    n
}

/// Absolute node cap for the loose-list walk, independent of class.
const LOOSE_WALK_ABS_CAP: usize = 4096;

/// Bounded structural walk of `central.loose`.
///
/// A legitimate loose list is always the remainder of one `batch(c)` chain
/// (it is only ever produced by `refill` steps 2 and 3), so its length is
/// `< batch(c)`. `4 * batch(c) + 64` is generous slack for that contract;
/// the absolute cap keeps the walk cheap for the largest classes. Hitting
/// the cap therefore means a cycle or an over-long list, not a bug in the
/// bound.
///
/// # Safety
/// Caller must hold `CENTRAL[c]`.
unsafe fn check_loose(
    central: &Central,
    c: usize,
    stride: usize,
    data_off: usize,
    capacity: usize,
) {
    let cap = (4 * batch(c) + 64).min(LOOSE_WALK_ABS_CAP);
    let mut cur = central.loose;
    let mut nodes = 0usize;
    while cur != 0 {
        nodes += 1;
        assert!(
            nodes <= cap,
            "classical invariant: class {c} loose list exceeds {cap} nodes (cycle?)"
        );
        let base = cur & !(PAGE_SIZE - 1);
        let hdr = unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) };
        assert_eq!(
            hdr.magic, MAGIC,
            "classical invariant: loose block {cur:#x} has bad page magic"
        );
        assert_eq!(
            usize::from(hdr.class),
            c,
            "classical invariant: loose block {cur:#x} belongs to another class"
        );
        assert_eq!(
            hdr.stride as usize, stride,
            "classical invariant: loose block page stride != class size"
        );
        assert_eq!(
            hdr.data_off as usize, data_off,
            "classical invariant: loose block page data_off != page_data_off(c)"
        );
        let start = base + data_off;
        let end = start + capacity * stride;
        assert!(
            (start..end).contains(&cur),
            "classical invariant: loose block {cur:#x} outside its page body"
        );
        assert_eq!(
            (cur - start) % stride,
            0,
            "classical invariant: loose block {cur:#x} misaligned to stride"
        );
        // SAFETY: loose nodes are free blocks linked through word 0.
        cur = unsafe { next_of(cur) };
    }
}

/// Audit the `TRANSFER_SHARDS` lock-free rings of class `c`.
///
/// Unlike `CENTRAL`, the shards are mutated without a lock, so this check
/// is only meaningful as a snapshot and must tolerate a concurrent
/// allocator. `slot.val` is deliberately not inspected: while `seq` shows
/// the slot as empty, a stale non-zero `val` is legal (the next producer
/// overwrites it before publishing). The real per-slot invariant is pure
/// `seq`: a slot always holds a position whose slot index is its own,
/// either as the next writable position (`seq`) or as the published one
/// (`seq - 1`, the value written by a producer at `seq - 1`).
fn check_transfer(c: usize) {
    use core::sync::atomic::Ordering::Acquire;
    let shard_cap = (MAX_CHAINS[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS) as isize;
    for (i, shard) in TRANSFER[c].iter().enumerate() {
        // Consistent snapshot: read `head`, then `tail`, then `head` again.
        // `head` only grows (a pop completes only after a publish), so equal
        // head reads mean no pop completed in between and `tail - head` is
        // the exact occupancy at the instant of the `tail` load. That value
        // is always in `0..=shard_cap`: a producer only advances `tail`
        // while its own `tail - head` read is below the cap, and `head` was
        // unchanged across the window.
        let mut snapshot = None;
        for _ in 0..16 {
            let h1 = shard.head.0.load(Acquire);
            let t = shard.tail.0.load(Acquire);
            let h2 = shard.head.0.load(Acquire);
            if h1 == h2 {
                snapshot = Some(t.wrapping_sub(h1) as isize);
                break;
            }
            core::hint::spin_loop();
        }
        let Some(occupancy) = snapshot else {
            panic!("classical invariant: class {c} transfer shard {i} head kept moving");
        };
        assert!(
            (0..=shard_cap).contains(&occupancy),
            "classical invariant: class {c} transfer shard {i} occupancy \
             {occupancy} outside 0..={shard_cap} (ring over-filled)"
        );
        for (j, slot) in shard.slots.iter().enumerate() {
            let seq = slot.seq.load(Acquire);
            assert!(
                ring_slot_idx(seq) == j || ring_slot_idx(seq.wrapping_sub(1)) == j,
                "classical invariant: class {c} shard {i} slot {j} \
                 holds seq {seq} for a different slot"
            );
        }
    }
}

/// Audit one class: chain stack, chain lengths, loose list, TRANSFER
/// shards, doubly-linked avail list, per-page accounting, and the retained
/// empty page.
pub(crate) fn check_class(c: usize) {
    let central = lock(&CENTRAL[c].0);
    let stride = class_size(c);
    let data_off = page_data_off(c);
    let capacity = (PAGE_SIZE - data_off) / stride;
    assert!((1..=4096).contains(&capacity));

    // --- chain stack: every chain must hold exactly batch(c) blocks.
    //
    // Two distinct link fields are involved and mixing them up silently
    // breaks the audit: word 0 (`next_of`) links blocks *within* one chain,
    // while word 1 (`chain_link`) links the chain *stack* together.
    let mut chains_walked = 0usize;
    let mut chain_head = central.chains;
    while chain_head != 0 {
        let mut n = 0usize;
        let mut cur = chain_head;
        while cur != 0 {
            n += 1;
            assert!(
                n <= batch(c),
                "classical invariant: chain longer than batch(c) (cycle?)"
            );
            // SAFETY: within a chain, blocks are linked through word 0.
            cur = unsafe { next_of(cur) };
        }
        assert_eq!(
            n,
            batch(c),
            "classical invariant: class {c} chain holds {n} blocks, expected {}",
            batch(c)
        );
        chains_walked += 1;
        assert!(
            chains_walked <= MAX_CHAINS[c],
            "classical invariant: chain stack longer than MAX_CHAINS (cycle)"
        );
        // SAFETY: `central.chains` is a stack of chains linked through word 1.
        chain_head = unsafe { chain_link(chain_head) };
    }
    assert_eq!(
        chains_walked, central.num_chains,
        "classical invariant: class {c} num_chains={} but walked {chains_walked}",
        central.num_chains
    );

    // --- loose list: reachable, same-class, in-page, stride-aligned, acyclic.
    //
    // `Central::loose` is produced by `refill` step 3 (the tail of a split
    // chain, so at most `batch(c) - 1` nodes) and drained by step 2; the
    // walk is defensive so a future producer cannot go unnoticed.
    // SAFETY: holding `CENTRAL[c]`; loose nodes are free blocks of class c.
    unsafe { check_loose(&central, c, stride, data_off, capacity) };

    // --- TRANSFER rings: occupancy bound and per-slot seq placement.
    check_transfer(c);

    // --- avail list: doubly linked, every page fully accounted for.
    let mut prev = 0usize;
    let mut cur = central.avail_head;
    let mut seen = 0usize;
    while cur != 0 {
        let hdr = unsafe { core::ptr::read(page_full_addr(cur) as *const PageHdr) };
        assert_eq!(hdr.magic, MAGIC, "classical invariant: avail page magic");
        assert_eq!(
            usize::from(hdr.class),
            c,
            "classical invariant: avail page class mismatch"
        );
        assert_eq!(
            hdr.stride as usize, stride,
            "classical invariant: page stride != class size"
        );
        assert_eq!(
            hdr.data_off as usize, data_off,
            "classical invariant: page data_off != page_data_off(c)"
        );
        let p = unsafe { &*meta_ptr(cur) };
        assert_eq!(p.in_avail, 1, "classical invariant: avail page not flagged");
        assert_eq!(
            p.prev_avail, prev,
            "classical invariant: avail back-link mismatch"
        );
        assert_eq!(
            p.capacity as usize, capacity,
            "classical invariant: page capacity mismatch"
        );
        assert!(
            p.in_use as usize <= capacity,
            "classical invariant: in_use exceeds capacity"
        );
        assert!(p.bump <= p.end, "classical invariant: bump past end");
        assert_eq!(
            (p.end - p.bump) % stride,
            0,
            "classical invariant: bump region not stride-aligned"
        );
        let bump_blocks = (p.end - p.bump) / stride;
        // SAFETY: `cur` is a live page whose metadata we hold the lock for.
        let free_blocks = unsafe { page_free_blocks(cur, stride, capacity) };
        assert_eq!(
            p.in_use as usize + bump_blocks + free_blocks,
            capacity,
            "classical invariant: class {c} page {cur:#x} \
             in_use={} + bump={bump_blocks} + free={free_blocks} != capacity={capacity}",
            p.in_use
        );
        prev = cur;
        cur = p.next_avail;
        seen += 1;
        assert!(
            seen < 1_000_000,
            "classical invariant: avail list cycle at class {c}"
        );
    }

    // --- retained empty page: must be empty and off the avail list.
    if central.empty_page != 0 {
        let p = unsafe { &*meta_ptr(central.empty_page) };
        assert_eq!(
            p.in_use, 0,
            "classical invariant: empty_page still has live blocks"
        );
        assert_eq!(
            p.in_avail, 0,
            "classical invariant: empty_page is also on the avail list"
        );
    }
}

/// Audit every small class.
pub(crate) fn check_all() {
    for c in 0..SMALL_CLASSES {
        check_class(c);
    }
}
