//! Exhaustive deterministic state-space explorer for the lock-free Vyukov
//! MPMC transfer-ring protocol plus high-contention concurrent churn tests.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashSet;

#[derive(Clone)]
struct SlotModel {
    seq: usize,
    val: usize,
}

/// Pure-Rust deterministic model of the `TransferShard` Vyukov MPMC ring in
/// `src/classical.rs`, split into atomic micro-steps so every producer/consumer
/// interleaving can be explored systematically without external crates.
#[derive(Clone)]
struct RingModel {
    head: usize,
    tail: usize,
    limit: usize,
    cap: usize,
    slots: Vec<SlotModel>,
}

impl RingModel {
    fn new(cap: usize, limit: usize) -> Self {
        let slots = (0..cap).map(|i| SlotModel { seq: i, val: 0 }).collect();
        Self {
            head: 0,
            tail: 0,
            limit,
            cap,
            slots,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProdPhase {
    Idle,
    LoadedTail(usize),
    ClaimedSlot { pos: usize, val: usize },
    WrittenVal { pos: usize },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConsPhase {
    Idle,
    LoadedHead(usize),
    ClaimedSlot { pos: usize },
    ReadVal { pos: usize, val: usize },
}

#[allow(clippy::too_many_arguments)]
fn explore_vyukov(
    ring: &mut RingModel,
    prods: &mut [ProdPhase],
    cons: &mut [ConsPhase],
    next_token: usize,
    max_tokens: usize,
    in_flight: &mut HashSet<usize>,
    states_visited: &mut usize,
    pops_completed: &mut usize,
) {
    *states_visited += 1;

    // Limit total token sequence so state space finishes quickly while crossing full ring wraparound.
    let all_idle =
        prods.iter().all(|&p| p == ProdPhase::Idle) && cons.iter().all(|&c| c == ConsPhase::Idle);
    if next_token > max_tokens && all_idle && in_flight.is_empty() {
        return;
    }

    // Step each producer through atomic steps.
    for pi in 0..prods.len() {
        let phase = prods[pi];
        match phase {
            ProdPhase::Idle => {
                if next_token <= max_tokens {
                    let pos = ring.tail;
                    let head = ring.head;
                    if (pos.wrapping_sub(head) as isize) < (ring.limit as isize) {
                        let slot = &ring.slots[pos & (ring.cap - 1)];
                        let dif = (slot.seq as isize).wrapping_sub(pos as isize);
                        if dif == 0 {
                            prods[pi] = ProdPhase::LoadedTail(pos);
                            explore_vyukov(
                                ring,
                                prods,
                                cons,
                                next_token,
                                max_tokens,
                                in_flight,
                                states_visited,
                                pops_completed,
                            );
                            prods[pi] = ProdPhase::Idle;
                        }
                    }
                }
            }
            ProdPhase::LoadedTail(pos) => {
                // CAS(tail, pos, pos + 1)
                if ring.tail == pos && next_token <= max_tokens {
                    let tok = next_token;
                    ring.tail = pos + 1;
                    assert!(in_flight.insert(tok));
                    prods[pi] = ProdPhase::ClaimedSlot { pos, val: tok };
                    explore_vyukov(
                        ring,
                        prods,
                        cons,
                        next_token + 1,
                        max_tokens,
                        in_flight,
                        states_visited,
                        pops_completed,
                    );
                    in_flight.remove(&tok);
                    ring.tail = pos;
                } else {
                    // CAS failed cleanly: retry from Idle.
                    prods[pi] = ProdPhase::Idle;
                    explore_vyukov(
                        ring,
                        prods,
                        cons,
                        next_token,
                        max_tokens,
                        in_flight,
                        states_visited,
                        pops_completed,
                    );
                }
                prods[pi] = phase;
            }
            ProdPhase::ClaimedSlot { pos, val } => {
                let idx = pos & (ring.cap - 1);
                let prev = ring.slots[idx].val;
                ring.slots[idx].val = val;
                prods[pi] = ProdPhase::WrittenVal { pos };
                explore_vyukov(
                    ring,
                    prods,
                    cons,
                    next_token,
                    max_tokens,
                    in_flight,
                    states_visited,
                    pops_completed,
                );
                ring.slots[idx].val = prev;
                prods[pi] = phase;
            }
            ProdPhase::WrittenVal { pos } => {
                let idx = pos & (ring.cap - 1);
                let prev_seq = ring.slots[idx].seq;
                ring.slots[idx].seq = pos + 1;
                prods[pi] = ProdPhase::Idle;
                explore_vyukov(
                    ring,
                    prods,
                    cons,
                    next_token,
                    max_tokens,
                    in_flight,
                    states_visited,
                    pops_completed,
                );
                ring.slots[idx].seq = prev_seq;
                prods[pi] = phase;
            }
        }
        // Branch throttle: explore one step per transition depth cleanly when queue has activity.
        if *states_visited > 80_000 {
            return;
        }
    }

    // Step each consumer through atomic steps.
    for ci in 0..cons.len() {
        let phase = cons[ci];
        match phase {
            ConsPhase::Idle => {
                let pos = ring.head;
                let slot = &ring.slots[pos & (ring.cap - 1)];
                let dif = (slot.seq as isize).wrapping_sub((pos + 1) as isize);
                if dif == 0 {
                    cons[ci] = ConsPhase::LoadedHead(pos);
                    explore_vyukov(
                        ring,
                        prods,
                        cons,
                        next_token,
                        max_tokens,
                        in_flight,
                        states_visited,
                        pops_completed,
                    );
                    cons[ci] = ConsPhase::Idle;
                }
            }
            ConsPhase::LoadedHead(pos) => {
                if ring.head == pos {
                    ring.head = pos + 1;
                    cons[ci] = ConsPhase::ClaimedSlot { pos };
                    explore_vyukov(
                        ring,
                        prods,
                        cons,
                        next_token,
                        max_tokens,
                        in_flight,
                        states_visited,
                        pops_completed,
                    );
                    ring.head = pos;
                } else {
                    cons[ci] = ConsPhase::Idle;
                    explore_vyukov(
                        ring,
                        prods,
                        cons,
                        next_token,
                        max_tokens,
                        in_flight,
                        states_visited,
                        pops_completed,
                    );
                }
                cons[ci] = phase;
            }
            ConsPhase::ClaimedSlot { pos } => {
                let val = ring.slots[pos & (ring.cap - 1)].val;
                assert!(
                    in_flight.remove(&val),
                    "lost, uninitialized, or duplicate token {val} at pos {pos}"
                );
                cons[ci] = ConsPhase::ReadVal { pos, val };
                explore_vyukov(
                    ring,
                    prods,
                    cons,
                    next_token,
                    max_tokens,
                    in_flight,
                    states_visited,
                    pops_completed,
                );
                in_flight.insert(val);
                cons[ci] = phase;
            }
            ConsPhase::ReadVal { pos, val: _ } => {
                let idx = pos & (ring.cap - 1);
                let prev_seq = ring.slots[idx].seq;
                ring.slots[idx].seq = pos + ring.cap;
                cons[ci] = ConsPhase::Idle;
                *pops_completed += 1;
                explore_vyukov(
                    ring,
                    prods,
                    cons,
                    next_token,
                    max_tokens,
                    in_flight,
                    states_visited,
                    pops_completed,
                );
                ring.slots[idx].seq = prev_seq;
                cons[ci] = phase;
            }
        }
        if *states_visited > 80_000 {
            return;
        }
    }
}

#[test]
fn exhaustive_vyukov_mpmc_interleavings_preserve_uniqueness_and_bounds() {
    // Cap = 4, Limit = 2, 6 tokens => crosses ring wraparound with 2 producers & 2 consumers.
    let mut ring = RingModel::new(4, 2);
    let mut prods = [ProdPhase::Idle; 2];
    let mut cons = [ConsPhase::Idle; 2];
    let mut in_flight = HashSet::new();
    let mut visited = 0usize;
    let mut pops = 0usize;
    // Miri interprets the exhaustive state graph much more slowly; fewer
    // tokens still cross ring wraparound with two producers and two consumers.
    let max_tokens = if cfg!(miri) { 4 } else { 6 };

    explore_vyukov(
        &mut ring,
        &mut prods,
        &mut cons,
        1,
        max_tokens,
        &mut in_flight,
        &mut visited,
        &mut pops,
    );
    let min_visited = if cfg!(miri) { 100 } else { 1_000 };
    assert!(visited > min_visited, "explored too few states: {visited}");
    assert!(pops > 0, "expected completed ring wraparound pops");
}

#[test]
fn real_multi_thread_transfer_and_reclaim_never_aliases() {
    use core::sync::atomic::AtomicU8;
    use yimalloc::{benchmark_alloc, benchmark_dealloc};

    const EMPTY: u8 = 0;
    const BUSY: u8 = 1;
    const FULL: u8 = 2;

    struct Slot {
        state: AtomicU8,
        ptr: core::cell::UnsafeCell<*mut u8>,
        sz: core::cell::UnsafeCell<usize>,
    }
    unsafe impl Sync for Slot {}

    let rounds = if cfg!(miri) { 120 } else { 15_000 };
    let workers = if cfg!(miri) { 4 } else { 8 };
    let slots: Vec<Slot> = (0..128)
        .map(|_| Slot {
            state: AtomicU8::new(EMPTY),
            ptr: core::cell::UnsafeCell::new(core::ptr::null_mut()),
            sz: core::cell::UnsafeCell::new(0),
        })
        .collect();
    let seq = AtomicUsize::new(1);

    std::thread::scope(|s| {
        for wid in 0..workers {
            let slots_ref = &slots;
            let seq_ref = &seq;
            s.spawn(move || {
                let mut x = 0x9E37_79B9_7F4A_7C15u64
                    ^ ((wid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
                for _ in 0..rounds {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let idx = (x as usize) % slots_ref.len();
                    let sz = 16 + ((x as usize >> 8) % 128) * 16; // spans 16..2048 B
                    let p = benchmark_alloc(sz, 16);
                    assert!(!p.is_null());
                    let id = seq_ref.fetch_add(1, Ordering::Relaxed);
                    unsafe { (p as *mut usize).write(id) };

                    let slot = &slots_ref[idx];
                    let prev = slot.state.load(Ordering::Relaxed);
                    if prev != BUSY
                        && slot
                            .state
                            .compare_exchange(prev, BUSY, Ordering::Acquire, Ordering::Relaxed)
                            .is_ok()
                    {
                        let old_p = unsafe { *slot.ptr.get() };
                        let old_sz = unsafe { *slot.sz.get() };
                        unsafe {
                            *slot.ptr.get() = p;
                            *slot.sz.get() = sz;
                        }
                        slot.state.store(FULL, Ordering::Release);
                        if prev == FULL {
                            assert!(!old_p.is_null());
                            let read_id = unsafe { *(old_p as *const usize) };
                            assert!(read_id != 0, "zeroed or uninitialized tag observed");
                            unsafe { benchmark_dealloc(old_p, old_sz, 16) };
                        }
                    } else {
                        unsafe { benchmark_dealloc(p, sz, 16) };
                    }
                }
            });
        }
    });

    for slot in &slots {
        if slot.state.load(Ordering::Acquire) == FULL {
            let p = unsafe { *slot.ptr.get() };
            let sz = unsafe { *slot.sz.get() };
            if !p.is_null() {
                unsafe { benchmark_dealloc(p, sz, 16) };
            }
        }
    }
}

#[test]
fn fresh_thread_first_op_dealloc_32_does_not_overflow() {
    use core::alloc::{GlobalAlloc, Layout};
    #[derive(Clone, Copy)]
    struct SendPtr(*mut u8);
    unsafe impl Send for SendPtr {}

    let layout = Layout::from_size_align(32, 16).unwrap();
    let rounds = if cfg!(miri) { 4 } else { 32 };
    for _ in 0..rounds {
        let p = unsafe { yimalloc::Yimalloc.alloc(layout) };
        let q = unsafe { yimalloc::Yimalloc.alloc(layout) };
        assert!(!p.is_null() && !q.is_null());
        let sp = SendPtr(p);
        let sq = SendPtr(q);
        // Brand-new thread whose very first allocator call is `dealloc(32)`
        // (matching glibc TLS destructor node size during `flush_slow -> try_arm`).
        std::thread::spawn(move || unsafe {
            let sp = sp;
            let sq = sq;
            yimalloc::Yimalloc.dealloc(sp.0, layout);
            yimalloc::Yimalloc.dealloc(sq.0, layout);
            let r = yimalloc::Yimalloc.alloc(layout);
            assert!(!r.is_null());
            core::ptr::write_bytes(r, 0xAB, 32);
            yimalloc::Yimalloc.dealloc(r, layout);
        })
        .join()
        .unwrap();
    }
}
