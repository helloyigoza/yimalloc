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
//!
//! Methodology: every scenario runs `WARMUP` discarded round(s) followed by
//! `ROUNDS` measured rounds; every measured round is printed, and the median
//! round is the headline `stat=median` row. The default operation count is the
//! same (`DEFAULT_PAIRS`) for every allocator variant; `YIMALLOC_BENCH_OPS`
//! overrides it identically for yimalloc and System (never per-variant).

mod common;

use common::{
    alloc_name, bench_line, fmt3, measure_median, median, mops, scaled_ops, sys_alloc, sys_dealloc,
    table, Lcg, ROUNDS, WARMUP,
};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::Layout;
use std::sync::Barrier;
use std::time::Instant;

/// Equal default for every variant (baseline used to run 2M here while
/// `YIMALLOC_BENCH_OPS=200000` cut `v3`/`LD_PRELOAD` runs to 200k — the default
/// is now the same 200k for everyone, and the env override is the only knob).
const DEFAULT_PAIRS: usize = 200_000;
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

    println!(
        "# suite=procon alloc={route} total_ops={total_ops} pairs={pairs} workers={workers} warmup={WARMUP} rounds={ROUNDS}"
    );
    println!(
        "# method: lock-free SPSC rings for procon (100% cross-thread free), atomic slot table for larson, geometric grow for vec_grow;"
    );
    println!(
        "#         {WARMUP} discarded warmup round(s) + {ROUNDS} measured rounds per scenario; median is the headline; every round printed"
    );
    println!(
        "# ops: YIMALLOC_BENCH_OPS overrides the 200000 default identically for yimalloc and System; achieved_ops/target_ops printed per row"
    );

    let mut rows = Vec::new();

    for (impl_name, system) in [(route, false), ("system", true)] {
        let (procon, procon_rounds) = bench_procon(pairs, total_ops, system);
        emit_scenario(
            "procon",
            impl_name,
            pairs * 2,
            total_ops as u64,
            procon,
            &procon_rounds,
            &mut rows,
        );

        let (larson, larson_rounds) = bench_larson(workers, total_ops, system);
        emit_scenario(
            "larson",
            impl_name,
            workers,
            total_ops as u64,
            larson,
            &larson_rounds,
            &mut rows,
        );

        let vec_ops = total_ops / 4;
        let (vec_grow, vec_rounds) = bench_vec_grow(workers, vec_ops, system);
        emit_scenario(
            "vec_grow",
            impl_name,
            workers,
            vec_ops as u64,
            vec_grow,
            &vec_rounds,
            &mut rows,
        );
    }

    println!();
    table(
        &[
            "scenario",
            "alloc",
            "threads",
            "achieved_ops",
            "median Mops/s",
        ],
        &rows,
    );
}

/// Print one round row per measured round plus a `stat=median` headline row.
/// `achieved` is constant across rounds (no wall-clock truncation in procon).
fn emit_scenario(
    scenario: &str,
    impl_name: &str,
    threads: usize,
    target_ops: u64,
    achieved: u64,
    rounds_ns: &[u64],
    rows: &mut Vec<Vec<String>>,
) {
    let med_ns = median(rounds_ns);
    let med_mops = mops(med_ns as f64 / achieved.max(1) as f64);
    for (i, ns) in rounds_ns.iter().enumerate() {
        let round_mops = mops(*ns as f64 / achieved.max(1) as f64);
        bench_line(
            "procon",
            impl_name,
            &[
                ("scenario", scenario.into()),
                ("threads", threads.to_string()),
                ("round", (i + 1).to_string()),
                ("target_ops", target_ops.to_string()),
                ("achieved_ops", achieved.to_string()),
                ("elapsed_ns", ns.to_string()),
                ("mops", fmt3(round_mops)),
                ("median_mops", fmt3(med_mops)),
            ],
        );
    }
    bench_line(
        "procon",
        impl_name,
        &[
            ("scenario", scenario.into()),
            ("threads", threads.to_string()),
            ("target_ops", target_ops.to_string()),
            ("achieved_ops", achieved.to_string()),
            ("elapsed_ns", med_ns.to_string()),
            ("mops", fmt3(med_mops)),
            ("median_mops", fmt3(med_mops)),
            ("stat", "median".into()),
        ],
    );
    rows.push(vec![
        scenario.into(),
        impl_name.into(),
        threads.to_string(),
        achieved.to_string(),
        fmt3(med_mops),
    ]);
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

/// Returns `(achieved_ops, measured_round_elapsed_ns)`; setup (ring allocation,
/// thread spawn) is outside the timed window, and `WARMUP` rounds are discarded.
fn bench_procon(pairs: usize, total_ops: usize, system: bool) -> (u64, Vec<u64>) {
    let batches_per_pair = (total_ops / pairs / BATCH).max(1);
    let achieved = (pairs * batches_per_pair * BATCH) as u64;
    let rounds = measure_median(WARMUP, ROUNDS, || {
        run_procon_once(pairs, batches_per_pair, system)
    });
    (achieved, rounds)
}

fn run_procon_once(pairs: usize, batches_per_pair: usize, system: bool) -> u64 {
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
    // Timed window ends only after the scope joins every worker.
    start.elapsed().as_nanos().max(1) as u64
}

#[repr(align(64))]
struct LarsonSlot {
    ptr: AtomicUsize,
    size: AtomicUsize,
}

/// Returns `(achieved_ops, measured_round_elapsed_ns)`; table prefill and final
/// drain happen outside the timed window, warmup rounds are discarded.
fn bench_larson(workers: usize, total_ops: usize, system: bool) -> (u64, Vec<u64>) {
    let ops_per_worker = (total_ops / workers).max(1);
    let achieved = (workers * ops_per_worker) as u64;
    let rounds = measure_median(WARMUP, ROUNDS, || {
        run_larson_once(workers, ops_per_worker, system)
    });
    (achieved, rounds)
}

fn run_larson_once(workers: usize, ops_per_worker: usize, system: bool) -> u64 {
    const TABLE_LEN: usize = 4096;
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
    // Timed window ends only after the scope joins every worker.
    let elapsed_ns = start.elapsed().as_nanos().max(1) as u64;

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
    elapsed_ns
}

/// Returns `(achieved_ops, measured_round_elapsed_ns)`. `ops` is the requested
/// ladder count; `achieved = workers * floor(ops/workers) * STEPS.len()` and is
/// printed so integer-division rounding is visible. Warmup rounds are discarded.
fn bench_vec_grow(workers: usize, ops: usize, system: bool) -> (u64, Vec<u64>) {
    const STEPS: [usize; 10] = [32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384];
    let ops_per_worker = (ops / workers).max(1);
    let achieved = (workers * ops_per_worker * STEPS.len()) as u64;
    let rounds = measure_median(WARMUP, ROUNDS, || {
        run_vec_grow_once(workers, ops_per_worker, system)
    });
    (achieved, rounds)
}

fn run_vec_grow_once(workers: usize, ops_per_worker: usize, system: bool) -> u64 {
    const STEPS: [usize; 10] = [32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384];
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
    // Timed window ends only after the scope joins every worker.
    start.elapsed().as_nanos().max(1) as u64
}
