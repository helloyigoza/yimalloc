//! Multi-thread cache-scratch style benchmark: 64 blocks/thread of 64 B,
//! alloc-all then free-all cycles, plus a cross-thread free test.
//!
//! Accounting contract (post-fix):
//! * every worker reports the number of allocation pairs IT actually completed;
//!   pairs are summed to `achieved_ops` in the main thread;
//! * one `Instant` immediately before barrier release and one after all joins
//!   bounds the measured region — nothing else runs inside it;
//! * `ops_per_s = achieved_ops / elapsed`, and both operands are printed so a
//!   reader can re-derive the rate;
//! * TOTAL work is constant across thread counts (`cycles_per_thread =
//!   TOTAL_CYCLES / threads`, floor 1), so wall time shrinks with threads;
//! * `YIMALLOC_MT_BUDGET_S` (default 60 s) may truncate; truncated rows still
//!   report achieved ops over the measured window only.
//! * a loud `check=implausible_scaling` line is emitted if a thread count's
//!   rate exceeds the 1-thread rate by more than `threads * 1.15`.
//!
//! Cross-thread free no longer routes blocks through a global
//! `Arc<Mutex<Vec<...>>>` inside the timed region (that measured mutex
//! contention, not the allocator). Each worker now gets a dedicated
//! lock-free SPSC ring to its successor: worker `i` allocates and publishes to
//! `ring[i]`, and frees everything drained from `ring[i-1]`. Handoff uses only
//! CAS-free Acquire/Release index updates on preallocated slots; spin
//! iterations are counted and reported as `handoff_spins` so the handoff cost
//! stays visible without an `Instant` per operation.
//!
//! Every scenario runs `WARMUP` discarded rounds plus `ROUNDS` measured rounds;
//! every round is printed and `stat=median` rows carry the median.

mod common;

use common::{
    alloc_name, bench_line, fmt3, scaled_ops, sys_alloc, sys_dealloc, table, threads_of_interest,
    ROUNDS, WARMUP,
};
use core::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const SET_SIZE: usize = 64;
const BLOCK_SIZE: usize = 64;
/// Default total allocation pairs per scratch round (12.8M pairs across threads).
const DEFAULT_TOTAL_CYCLES: usize = 200_000;
const DEFAULT_BUDGET_S: f64 = 60.0;
/// Capacity of each cross-thread SPSC handoff ring, in pointers.
const HANDOFF_CAP: usize = 64;
/// Max blocks drained from the incoming ring per producer iteration.
const DRAIN_BATCH: usize = 16;

#[derive(Clone)]
struct ScenarioResult {
    achieved_ops: u64,
    elapsed_ns: u128,
    ops_per_s: f64,
    truncated: bool,
    /// Only meaningful for the cross-thread handoff scenario.
    handoff_spins: u64,
}

fn budget() -> Duration {
    let seconds = std::env::var("YIMALLOC_MT_BUDGET_S")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|s| *s > 0.0)
        .unwrap_or(DEFAULT_BUDGET_S);
    Duration::from_secs_f64(seconds)
}

fn main() {
    let total_cycles = scaled_ops(DEFAULT_TOTAL_CYCLES).max(1);
    let wall_budget = budget();
    let route = alloc_name();
    let threads = threads_of_interest();
    println!(
        "# suite=multithread alloc={route} block_size={BLOCK_SIZE} set_size={SET_SIZE} total_cycles={total_cycles} budget_s={} warmup={WARMUP} rounds={ROUNDS}",
        wall_budget.as_secs_f64()
    );
    println!("# method: constant total work; one timed window per round after {WARMUP} discarded warmup round(s); median of {ROUNDS} measured rounds; achieved_ops/elapsed_ns printed with every row; superlinear self-check enabled");
    println!("# ops: YIMALLOC_BENCH_OPS overrides the {DEFAULT_TOTAL_CYCLES} default identically for yimalloc and System");

    let mut scratch_rows = Vec::new();
    let mut cross_rows = Vec::new();
    let mut yi_single = 0.0f64;

    for &t in &threads {
        let cycles_per_thread = (total_cycles / t).max(1);

        let yi = run_rounds(|_| run_scratch(t, cycles_per_thread, false, wall_budget));
        let sys = run_rounds(|_| run_scratch(t, cycles_per_thread, true, wall_budget));
        if t == 1 {
            yi_single = yi.median.ops_per_s;
        }
        check_scaling("scratch", t, yi.median.ops_per_s, yi_single);

        for (alloc, impl_name, agg) in [(route, "yimalloc", &yi), ("system", "system", &sys)] {
            for (i, r) in agg.rounds.iter().enumerate() {
                bench_line(
                    "multithread",
                    alloc,
                    &[
                        ("scenario", "scratch".into()),
                        ("threads", t.to_string()),
                        ("impl", impl_name.into()),
                        ("round", (i + 1).to_string()),
                        ("achieved_ops", r.achieved_ops.to_string()),
                        ("elapsed_ns", r.elapsed_ns.to_string()),
                        ("ops_per_s", fmt3(r.ops_per_s)),
                        ("median_ops_per_s", fmt3(agg.median.ops_per_s)),
                        ("truncated", r.truncated.to_string()),
                    ],
                );
            }
            bench_line(
                "multithread",
                alloc,
                &[
                    ("scenario", "scratch".into()),
                    ("threads", t.to_string()),
                    ("impl", impl_name.into()),
                    ("achieved_ops", agg.median.achieved_ops.to_string()),
                    ("elapsed_ns", agg.median.elapsed_ns.to_string()),
                    ("ops_per_s", fmt3(agg.median.ops_per_s)),
                    ("median_ops_per_s", fmt3(agg.median.ops_per_s)),
                    ("truncated", agg.median.truncated.to_string()),
                    ("stat", "median".into()),
                ],
            );
        }
        scratch_rows.push(vec![
            t.to_string(),
            yi.median.achieved_ops.to_string(),
            yi.median.elapsed_ns.to_string(),
            fmt3(yi.median.ops_per_s),
            fmt3(sys.median.ops_per_s),
            fmt3(if yi_single > 0.0 {
                yi.median.ops_per_s / yi_single
            } else {
                0.0
            }),
            yi.median.truncated.to_string(),
        ]);

        for (alloc, imp, system) in [(route, "yimalloc", false), ("system", "system", true)] {
            let cross =
                run_rounds(|_| run_cross_free(t, total_cycles * SET_SIZE, wall_budget, system));
            for (i, r) in cross.rounds.iter().enumerate() {
                bench_line(
                    "multithread",
                    alloc,
                    &[
                        ("scenario", "cross_thread_free".into()),
                        ("threads", t.to_string()),
                        ("impl", imp.into()),
                        ("round", (i + 1).to_string()),
                        ("achieved_ops", r.achieved_ops.to_string()),
                        ("elapsed_ns", r.elapsed_ns.to_string()),
                        ("ops_per_s", fmt3(r.ops_per_s)),
                        ("median_ops_per_s", fmt3(cross.median.ops_per_s)),
                        ("truncated", r.truncated.to_string()),
                        ("handoff_spins", r.handoff_spins.to_string()),
                    ],
                );
            }
            bench_line(
                "multithread",
                alloc,
                &[
                    ("scenario", "cross_thread_free".into()),
                    ("threads", t.to_string()),
                    ("impl", imp.into()),
                    ("achieved_ops", cross.median.achieved_ops.to_string()),
                    ("elapsed_ns", cross.median.elapsed_ns.to_string()),
                    ("ops_per_s", fmt3(cross.median.ops_per_s)),
                    ("median_ops_per_s", fmt3(cross.median.ops_per_s)),
                    ("truncated", cross.median.truncated.to_string()),
                    ("handoff_spins", cross.median.handoff_spins.to_string()),
                    ("handoff", "spsc_ring_no_global_lock".into()),
                    ("stat", "median".into()),
                ],
            );
            if !system {
                cross_rows.push(vec![
                    t.to_string(),
                    cross.median.achieved_ops.to_string(),
                    cross.median.elapsed_ns.to_string(),
                    fmt3(cross.median.ops_per_s),
                    String::new(),
                    cross.median.truncated.to_string(),
                ]);
            } else if let Some(last) = cross_rows.last_mut() {
                last[4] = fmt3(cross.median.ops_per_s);
            }
        }
    }

    println!();
    println!("# scratch: achieved allocation pairs vs 1-thread rate (ideal scaling = threads); median of {ROUNDS} rounds");
    table(
        &[
            "threads",
            "achieved_ops",
            "elapsed_ns",
            "yi_ops/s",
            "sys_ops/s",
            "speedup",
            "trunc",
        ],
        &scratch_rows,
    );
    println!();
    println!("# cross-thread free: achieved allocations with cross-thread deallocation, lock-free SPSC handoff; median of {ROUNDS} rounds");
    table(
        &[
            "threads",
            "achieved_ops",
            "elapsed_ns",
            "yi_ops/s",
            "sys_ops/s",
            "trunc",
        ],
        &cross_rows,
    );
}

/// Aggregate of `WARMUP` discarded rounds plus `ROUNDS` measured rounds.
struct Aggregate {
    rounds: Vec<ScenarioResult>,
    median: ScenarioResult,
}

/// Run `round` discard times, then `ROUNDS` measured times; keep every measured
/// round and select the median by `ops_per_s` (rate, not wall time, is the
/// headline metric; with equal achieved work the two orderings agree).
fn run_rounds<F>(mut round: F) -> Aggregate
where
    F: FnMut(usize) -> ScenarioResult,
{
    for i in 0..WARMUP {
        let _ = round(i);
    }
    let rounds: Vec<ScenarioResult> = (0..ROUNDS).map(round).collect();
    let mut sorted: Vec<f64> = rounds.iter().map(|r| r.ops_per_s).collect();
    sorted.sort_by(f64::total_cmp);
    let med_rate = sorted[sorted.len() / 2];
    let idx = rounds
        .iter()
        .position(|r| r.ops_per_s == med_rate)
        .unwrap_or(rounds.len() / 2);
    let median = rounds[idx].clone();
    Aggregate { rounds, median }
}

/// Loud, machine-readable warning when a measured speedup is physically
/// implausible (beyond 15% noise above the ideal linear factor).
fn check_scaling(scenario: &str, threads: usize, rate: f64, single: f64) {
    if threads > 1 && single > 0.0 && rate > single * threads as f64 * 1.15 {
        println!(
            "BENCH|suite=multithread|check=implausible_scaling|scenario={scenario}|threads={threads}|rate_ns={}|single_ns={}",
            fmt3(rate),
            fmt3(single)
        );
    }
}

/// Build a result from an already-finished timed region.
fn finish(
    achieved_ops: u64,
    start: Instant,
    truncated: bool,
    handoff_spins: u64,
) -> ScenarioResult {
    let elapsed_ns = start.elapsed().as_nanos();
    let elapsed_s = elapsed_ns as f64 / 1_000_000_000.0;
    ScenarioResult {
        achieved_ops,
        elapsed_ns,
        ops_per_s: achieved_ops as f64 / elapsed_s.max(1e-9),
        truncated,
        handoff_spins,
    }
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

/// Private working-set alloc-all/free-all cycles. Each pair counts as one op.
fn run_scratch(
    threads: usize,
    cycles_per_thread: usize,
    system: bool,
    wall_budget: Duration,
) -> ScenarioResult {
    let ready_barrier = Barrier::new(threads + 1);
    let go_barrier = Barrier::new(threads + 1);
    let (start, completed) = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let rb = &ready_barrier;
            let gb = &go_barrier;
            handles.push(scope.spawn(move || {
                let mut slots: Vec<*mut u8> = Vec::with_capacity(SET_SIZE);
                rb.wait();
                gb.wait();
                let worker_start = Instant::now();
                let mut cycles_done = 0usize;
                let mut truncated = false;
                for _ in 0..cycles_per_thread {
                    slots.clear();
                    for _ in 0..SET_SIZE {
                        let p = if system {
                            // SAFETY: valid non-empty layout; freed below with the same layout.
                            unsafe { sys_alloc_ni(BLOCK_SIZE, 16) }
                        } else {
                            // SAFETY: internal instance, size <= 65536, matching dealloc below.
                            yi_alloc_ni(BLOCK_SIZE, 16)
                        };
                        assert!(!p.is_null(), "allocation failed");
                        // SAFETY: block has >= BLOCK_SIZE writable bytes.
                        unsafe { std::ptr::write_bytes(p, 0x5a, BLOCK_SIZE) };
                        slots.push(p);
                    }
                    for &p in &slots {
                        if system {
                            // SAFETY: pointer came from sys_alloc with this layout.
                            unsafe { sys_dealloc_ni(p, BLOCK_SIZE, 16) };
                        } else {
                            // SAFETY: pointer came from benchmark_alloc with this layout.
                            unsafe { yi_dealloc_ni(p, BLOCK_SIZE, 16) };
                        }
                    }
                    cycles_done += 1;
                    if (cycles_done & 1023) == 0 && worker_start.elapsed() >= wall_budget {
                        truncated = true;
                        break;
                    }
                }
                ((cycles_done * SET_SIZE) as u64, truncated)
            }));
        }
        ready_barrier.wait();
        let start = Instant::now();
        go_barrier.wait();
        let completed: Vec<(u64, bool)> = handles
            .into_iter()
            .map(|h| h.join().expect("bench worker panicked"))
            .collect();
        (start, completed)
    });
    let achieved: u64 = completed.iter().map(|c| c.0).sum();
    let truncated = completed.iter().any(|c| c.1);
    finish(achieved, start, truncated, 0)
}

/// Single-producer/single-consumer ring of raw pointer values. No allocation
/// and no global lock inside push/pop: only Acquire/Release index stores on
/// storage that was allocated before the timed region.
struct SpscRing {
    slots: UnsafeCell<[usize; HANDOFF_CAP]>,
    /// Next slot to write (producer-owned).
    tail: CachePadded<AtomicUsize>,
    /// Next slot to read (consumer-owned).
    head: CachePadded<AtomicUsize>,
}

// SAFETY: each slot is written only by the producer (between publishing `tail`)
// and read only by the consumer (between publishing `head`); indices use
// Acquire/Release so a slot is never accessed by both sides at once.
unsafe impl Sync for SpscRing {}

#[repr(align(64))]
struct CachePadded<T>(T);

impl SpscRing {
    fn new() -> Self {
        Self {
            slots: UnsafeCell::new([0; HANDOFF_CAP]),
            tail: CachePadded(AtomicUsize::new(0)),
            head: CachePadded(AtomicUsize::new(0)),
        }
    }

    /// Producer side. Returns false when full (caller spins and retries).
    fn push(&self, value: usize) -> bool {
        let tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= HANDOFF_CAP {
            return false;
        }
        // SAFETY: producer exclusively owns slot `tail % HANDOFF_CAP` while the
        // ring is not full (guaranteed by the Acquire load of `head`).
        unsafe {
            (*self.slots.get())[tail % HANDOFF_CAP] = value;
        }
        self.tail.0.store(tail.wrapping_add(1), Ordering::Release);
        true
    }

    /// Consumer side. Returns None when empty.
    fn pop(&self) -> Option<usize> {
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: consumer exclusively owns slot `head % HANDOFF_CAP` while the
        // ring is not empty (guaranteed by the Acquire load of `tail`).
        let value = unsafe { (*self.slots.get())[head % HANDOFF_CAP] };
        self.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }
}

/// Cross-thread free over a ring of dedicated SPSC handoff channels: worker `i`
/// allocates blocks and publishes them to channel `i`, and frees blocks drained
/// from channel `i-1`. Every block is thus allocated by one thread and freed by
/// another (true cross-thread free), with no global mutex and no allocation in
/// the handoff path.
///
/// Progress rule: a worker that finds its outgoing ring full keeps draining its
/// incoming ring before retrying, so a full ring cycle cannot deadlock (the
/// predecessor always regains space). A worker stops only once it has both
/// produced and freed `per_thread` blocks; truncation is checked on the same
/// cadence as `run_scratch`.
///
/// Blocks still queued at timeout stay allocated until the process exits (bench
/// processes may leak; this is not an allocator test).
fn run_cross_free(
    threads: usize,
    total_blocks: usize,
    wall_budget: Duration,
    system: bool,
) -> ScenarioResult {
    let per_thread = (total_blocks / threads).max(SET_SIZE);
    let rings: Vec<SpscRing> = (0..threads).map(|_| SpscRing::new()).collect();
    let ready_barrier = Barrier::new(threads + 1);
    let go_barrier = Barrier::new(threads + 1);

    let (start, done) = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let rb = &ready_barrier;
            let gb = &go_barrier;
            let out = &rings[tid];
            let inc = &rings[(tid + threads - 1) % threads];
            handles.push(scope.spawn(move || {
                rb.wait();
                gb.wait();
                let worker_start = Instant::now();
                let mut truncated = false;
                let mut produced = 0usize;
                let mut freed = 0usize;
                let mut spins = 0u64;
                let mut rounds = 0u32;
                'work: while produced < per_thread || freed < per_thread {
                    // Drain first so a predecessor blocked on a full ring can
                    // always make progress.
                    let mut drained = 0usize;
                    while drained < DRAIN_BATCH {
                        match inc.pop() {
                            Some(addr) => {
                                // SAFETY: pointer allocated by the predecessor with
                                // matching layout; each pointer is popped exactly once.
                                if system {
                                    unsafe { sys_dealloc_ni(addr as *mut u8, BLOCK_SIZE, 16) };
                                } else {
                                    unsafe { yi_dealloc_ni(addr as *mut u8, BLOCK_SIZE, 16) };
                                }
                                freed += 1;
                                drained += 1;
                            }
                            None => break,
                        }
                    }
                    if produced < per_thread {
                        // SAFETY: freed by the successor thread (or by this thread
                        // when `threads == 1`) via the matching layout below.
                        let p = if system {
                            unsafe { sys_alloc_ni(BLOCK_SIZE, 16) }
                        } else {
                            yi_alloc_ni(BLOCK_SIZE, 16)
                        };
                        assert!(!p.is_null(), "allocation failed");
                        // SAFETY: block has >= BLOCK_SIZE writable bytes.
                        unsafe { std::ptr::write_bytes(p, 0xa5, BLOCK_SIZE) };
                        loop {
                            if out.push(p as usize) {
                                produced += 1;
                                break;
                            }
                            spins += 1;
                            core::hint::spin_loop();
                            // Ring full: drain the incoming ring so its producer
                            // (our predecessor) can complete its push.
                            while let Some(addr) = inc.pop() {
                                // SAFETY: as above.
                                if system {
                                    unsafe { sys_dealloc_ni(addr as *mut u8, BLOCK_SIZE, 16) };
                                } else {
                                    unsafe { yi_dealloc_ni(addr as *mut u8, BLOCK_SIZE, 16) };
                                }
                                freed += 1;
                            }
                            if worker_start.elapsed() >= wall_budget {
                                // Give up; `p` stays allocated for process lifetime
                                // (bench processes may leak; not an allocator test).
                                truncated = true;
                                break 'work;
                            }
                        }
                    } else if drained == 0 {
                        // Everything produced; wait for the successor to free our
                        // blocks and stop as soon as the quota is reached.
                        spins += 1;
                        core::hint::spin_loop();
                    }
                    rounds += 1;
                    if (rounds & 255) == 0 && worker_start.elapsed() >= wall_budget {
                        truncated = true;
                        break;
                    }
                }
                (freed as u64, truncated, spins)
            }));
        }
        ready_barrier.wait();
        let start = Instant::now();
        go_barrier.wait();
        let done: Vec<(u64, bool, u64)> = handles
            .into_iter()
            .map(|h| h.join().expect("bench worker panicked"))
            .collect();
        (start, done)
    });
    let achieved: u64 = done.iter().map(|d| d.0).sum();
    let truncated = done.iter().any(|d| d.1);
    let spins: u64 = done.iter().map(|d| d.2).sum();
    finish(achieved, start, truncated, spins)
}
