//! Realistic multi-thread R&D benchmark:
//! 1. `procon`: dedicated producer threads allocate and hand batches through a
//!    lock-free atomic ring to dedicated consumer threads (100% cross-thread free,
//!    xmalloc-test style).
//! 2. `larson`: worker threads share an atomic slot table of live blocks; each
//!    step swaps out an existing pointer (freeing another thread's allocation)
//!    and allocates a fresh random-sized block (16..1024 B) in its place.
//! 3. `vec_grow`: realistic Vec-like geometric realloc growth ladder per worker.
//!
//! Both `yimalloc` and `System` run identically inside the same binary.

mod common;

use common::{alloc_name, bench_line, fmt3, scaled_ops, sys_alloc, sys_dealloc, table, Lcg};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::Layout;
use std::sync::Barrier;
use std::time::Instant;

const DEFAULT_PAIRS: usize = 2_000_000;
const PROCON_SIZE: usize = 64;
const BATCH: usize = 32;
const RING_CAP: usize = 256; // slots of [usize; BATCH] per pair

#[repr(align(64))]
struct PaddedAtomic(AtomicUsize);

struct RingSlot {
    ready: PaddedAtomic,
    ptrs: UnsafeCell<[usize; BATCH]>,
}

// SAFETY: `ptrs` is only accessed exclusively by the producer while `ready == 0`
// and by the consumer while `ready != 0`, synchronized by Acquire/Release on `ready`.
unsafe impl Sync for RingSlot {}

struct LockFreeRing {
    slots: Vec<RingSlot>,
}

impl LockFreeRing {
    fn new(cap: usize) -> Self {
        let mut slots = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots.push(RingSlot {
                ready: PaddedAtomic(AtomicUsize::new(0)),
                ptrs: UnsafeCell::new([0; BATCH]),
            });
        }
        Self { slots }
    }
}

fn main() {
    let total_ops = scaled_ops(DEFAULT_PAIRS);
    let route = alloc_name();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let pairs = (cpus / 2).clamp(1, 4); // up to 4 producers + 4 consumers = 8 threads
    let workers = cpus.min(8);

    println!("# suite=procon alloc={route} total_ops={total_ops} pairs={pairs} workers={workers}");
    println!("# method: lock-free SPSC rings for procon (100% cross-thread free), atomic slot table for larson, geometric grow for vec_grow");

    let mut rows = Vec::new();

    for (impl_name, system) in [(route, false), ("system", true)] {
        let procon = bench_procon(pairs, total_ops, system);
        let larson = bench_larson(workers, total_ops, system);
        let vec_grow = bench_vec_grow(workers, total_ops / 4, system);

        for (scenario, threads, ops, ns, mops) in [
            ("procon", pairs * 2, procon.0, procon.1, procon.2),
            ("larson", workers, larson.0, larson.1, larson.2),
            ("vec_grow", workers, vec_grow.0, vec_grow.1, vec_grow.2),
        ] {
            bench_line(
                "procon",
                impl_name,
                &[
                    ("scenario", scenario.into()),
                    ("threads", threads.to_string()),
                    ("achieved_ops", ops.to_string()),
                    ("elapsed_ns", ns.to_string()),
                    ("mops", fmt3(mops)),
                ],
            );
            rows.push(vec![
                scenario.into(),
                impl_name.into(),
                threads.to_string(),
                ops.to_string(),
                fmt3(mops),
            ]);
        }
    }

    println!();
    table(
        &["scenario", "alloc", "threads", "achieved_ops", "Mops/s"],
        &rows,
    );
}

#[inline(never)]
fn yi_alloc_ni(size: usize, align: usize) -> *mut u8 {
    yimalloc::benchmark_alloc(std::hint::black_box(size), std::hint::black_box(align))
}

#[inline(never)]
unsafe fn yi_dealloc_ni(p: *mut u8, size: usize, align: usize) {
    unsafe {
        yimalloc::benchmark_dealloc(
            std::hint::black_box(p),
            std::hint::black_box(size),
            std::hint::black_box(align),
        );
    }
}

#[inline(never)]
unsafe fn yi_realloc_ni(p: *mut u8, old: usize, align: usize, new: usize) -> *mut u8 {
    unsafe {
        yimalloc::benchmark_realloc(
            std::hint::black_box(p),
            std::hint::black_box(old),
            std::hint::black_box(align),
            std::hint::black_box(new),
        )
    }
}

#[inline(never)]
unsafe fn sys_alloc_ni(size: usize, align: usize) -> *mut u8 {
    unsafe { sys_alloc(std::hint::black_box(size), std::hint::black_box(align)) }
}

#[inline(never)]
unsafe fn sys_dealloc_ni(p: *mut u8, size: usize, align: usize) {
    unsafe {
        sys_dealloc(
            std::hint::black_box(p),
            std::hint::black_box(size),
            std::hint::black_box(align),
        );
    }
}

#[inline(never)]
unsafe fn sys_realloc_ni(p: *mut u8, old: usize, align: usize, new: usize) -> *mut u8 {
    unsafe {
        std::alloc::realloc(
            std::hint::black_box(p),
            Layout::from_size_align(std::hint::black_box(old), std::hint::black_box(align))
                .unwrap(),
            std::hint::black_box(new),
        )
    }
}

fn bench_procon(pairs: usize, total_ops: usize, system: bool) -> (u64, u128, f64) {
    let batches_per_pair = (total_ops / pairs / BATCH).max(64);
    let rings: Vec<LockFreeRing> = (0..pairs).map(|_| LockFreeRing::new(RING_CAP)).collect();
    let ready_barrier = Barrier::new(pairs * 2 + 1);
    let go_barrier = Barrier::new(pairs * 2 + 1);

    let start = std::thread::scope(|s| {
        for ring in &rings {
            let rb = &ready_barrier;
            let gb = &go_barrier;
            s.spawn(move || {
                rb.wait();
                gb.wait();
                for step in 0..batches_per_pair {
                    let slot_idx = step % RING_CAP;
                    // Wait for consumer to finish reading this slot (ready == 0).
                    while ring.slots[slot_idx].ready.0.load(Ordering::Acquire) != 0 {
                        core::hint::spin_loop();
                    }
                    // SAFETY: producer exclusively owns `ptrs` while `ready == 0`
                    // (established via Acquire above); `ready` is outside UnsafeCell.
                    let ptrs = unsafe { &mut *ring.slots[slot_idx].ptrs.get() };
                    for item in ptrs.iter_mut() {
                        let p = if system {
                            unsafe { sys_alloc_ni(PROCON_SIZE, 16) }
                        } else {
                            yi_alloc_ni(PROCON_SIZE, 16)
                        };
                        assert!(!p.is_null());
                        unsafe { std::ptr::write_volatile(p, 0x3A) };
                        *item = p as usize;
                    }
                    ring.slots[slot_idx].ready.0.store(1, Ordering::Release);
                }
            });
            s.spawn(move || {
                rb.wait();
                gb.wait();
                for step in 0..batches_per_pair {
                    let slot_idx = step % RING_CAP;
                    while ring.slots[slot_idx].ready.0.load(Ordering::Acquire) == 0 {
                        core::hint::spin_loop();
                    }
                    // SAFETY: consumer exclusively reads `ptrs` while `ready != 0`.
                    let ptrs = unsafe { &*ring.slots[slot_idx].ptrs.get() };
                    for &addr in ptrs.iter() {
                        let p = addr as *mut u8;
                        if system {
                            unsafe { sys_dealloc_ni(p, PROCON_SIZE, 16) };
                        } else {
                            // SAFETY: `p` came from `benchmark_alloc(PROCON_SIZE, 16)`.
                            unsafe { yi_dealloc_ni(p, PROCON_SIZE, 16) };
                        }
                    }
                    ring.slots[slot_idx].ready.0.store(0, Ordering::Release);
                }
            });
        }
        ready_barrier.wait();
        let start = Instant::now();
        go_barrier.wait();
        start
    });
    let elapsed_ns = start.elapsed().as_nanos().max(1);
    let achieved = (pairs * batches_per_pair * BATCH) as u64;
    let mops = achieved as f64 * 1000.0 / elapsed_ns as f64;
    (achieved, elapsed_ns, mops)
}

#[repr(align(64))]
struct LarsonSlot {
    ptr: AtomicUsize,
    size: AtomicUsize,
}

fn bench_larson(workers: usize, total_ops: usize, system: bool) -> (u64, u128, f64) {
    const TABLE_LEN: usize = 4096;
    let ops_per_worker = (total_ops / workers).max(10_000);
    let slots: Vec<LarsonSlot> = (0..TABLE_LEN)
        .map(|i| {
            let size = 16 + (i % 64) * 16;
            let p = if system {
                unsafe { sys_alloc(size, 16) }
            } else {
                yimalloc::benchmark_alloc(size, 16)
            };
            assert!(!p.is_null());
            LarsonSlot {
                ptr: AtomicUsize::new(p as usize),
                size: AtomicUsize::new(size),
            }
        })
        .collect();

    let ready_barrier = Barrier::new(workers + 1);
    let go_barrier = Barrier::new(workers + 1);
    let start = std::thread::scope(|s| {
        for tid in 0..workers {
            let slots_ref = &slots;
            let rb = &ready_barrier;
            let gb = &go_barrier;
            s.spawn(move || {
                let mut rng = Lcg::new(0x9E37_79B9_7F4A_7C15 ^ (tid as u64 + 1));
                rb.wait();
                gb.wait();
                for _ in 0..ops_per_worker {
                    let idx = rng.below(TABLE_LEN);
                    let new_size = 16 + rng.below(64) * 16;
                    let new_p = if system {
                        unsafe { sys_alloc_ni(new_size, 16) }
                    } else {
                        yi_alloc_ni(new_size, 16)
                    };
                    assert!(!new_p.is_null());
                    unsafe { std::ptr::write_volatile(new_p, 0x7C) };

                    // Claim slot exclusively with 0 sentinel, swap in new pointer.
                    let old_p = slots_ref[idx].ptr.swap(0, Ordering::AcqRel);
                    if old_p != 0 {
                        let old_size = slots_ref[idx].size.load(Ordering::Acquire);
                        slots_ref[idx].size.store(new_size, Ordering::Release);
                        slots_ref[idx].ptr.store(new_p as usize, Ordering::Release);
                        if system {
                            unsafe { sys_dealloc_ni(old_p as *mut u8, old_size, 16) };
                        } else {
                            // SAFETY: `old_p` came from `benchmark_alloc(old_size, 16)`.
                            unsafe { yi_dealloc_ni(old_p as *mut u8, old_size, 16) };
                        }
                    } else {
                        // Slot temporarily claimed by another thread: drop new_p directly.
                        if system {
                            unsafe { sys_dealloc_ni(new_p, new_size, 16) };
                        } else {
                            // SAFETY: `new_p` came from `benchmark_alloc(new_size, 16)`.
                            unsafe { yi_dealloc_ni(new_p, new_size, 16) };
                        }
                    }
                }
            });
        }
        ready_barrier.wait();
        let start = Instant::now();
        go_barrier.wait();
        start
    });
    let elapsed_ns = start.elapsed().as_nanos().max(1);

    for slot in slots {
        let p = slot.ptr.load(Ordering::Relaxed);
        if p != 0 {
            let size = slot.size.load(Ordering::Relaxed);
            if system {
                unsafe { sys_dealloc(p as *mut u8, size, 16) };
            } else {
                // SAFETY: `p` came from `benchmark_alloc(size, 16)`.
                unsafe { yimalloc::benchmark_dealloc(p as *mut u8, size, 16) };
            }
        }
    }

    let achieved = (workers * ops_per_worker) as u64;
    let mops = achieved as f64 * 1000.0 / elapsed_ns as f64;
    (achieved, elapsed_ns, mops)
}

fn bench_vec_grow(workers: usize, ops: usize, system: bool) -> (u64, u128, f64) {
    const STEPS: [usize; 10] = [32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384];
    let ops_per_worker = (ops / workers).max(2_000);
    let ready_barrier = Barrier::new(workers + 1);
    let go_barrier = Barrier::new(workers + 1);
    let start = std::thread::scope(|s| {
        for _ in 0..workers {
            let rb = &ready_barrier;
            let gb = &go_barrier;
            s.spawn(move || {
                rb.wait();
                gb.wait();
                for _ in 0..ops_per_worker {
                    let mut sz = STEPS[0];
                    let mut p = if system {
                        unsafe { sys_alloc_ni(sz, 16) }
                    } else {
                        yi_alloc_ni(sz, 16)
                    };
                    assert!(!p.is_null());
                    for &next in &STEPS[1..] {
                        p = if system {
                            unsafe { sys_realloc_ni(p, sz, 16, next) }
                        } else {
                            // SAFETY: `p` came from `benchmark_alloc`/`benchmark_realloc`.
                            unsafe { yi_realloc_ni(p, sz, 16, next) }
                        };
                        assert!(!p.is_null());
                        unsafe { std::ptr::write_volatile(p, 0x42) };
                        sz = next;
                    }
                    if system {
                        unsafe { sys_dealloc_ni(p, sz, 16) };
                    } else {
                        // SAFETY: `p` came from `benchmark_alloc`/`benchmark_realloc`.
                        unsafe { yi_dealloc_ni(p, sz, 16) };
                    }
                }
            });
        }
        ready_barrier.wait();
        let start = Instant::now();
        go_barrier.wait();
        start
    });
    let elapsed_ns = start.elapsed().as_nanos().max(1);
    let achieved = (workers * ops_per_worker * STEPS.len()) as u64;
    let mops = achieved as f64 * 1000.0 / elapsed_ns as f64;
    (achieved, elapsed_ns, mops)
}
