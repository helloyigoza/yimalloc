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

mod common;

use common::{
    alloc_name, bench_line, fmt3, scaled_ops, sys_alloc, sys_dealloc, table, threads_of_interest,
};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const SET_SIZE: usize = 64;
const BLOCK_SIZE: usize = 64;
const DEFAULT_TOTAL_CYCLES: usize = 200_000; // 12,800,000 allocation pairs total across threads
const DEFAULT_BUDGET_S: f64 = 60.0;

struct ScenarioResult {
    achieved_ops: u64,
    elapsed_ns: u128,
    ops_per_s: f64,
    truncated: bool,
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
        "# suite=multithread alloc={route} block_size={BLOCK_SIZE} set_size={SET_SIZE} total_cycles={total_cycles} budget_s={}",
        wall_budget.as_secs_f64()
    );
    println!("# method: constant total work; one timed window per scenario; achieved_ops/elapsed_ns printed with every row; superlinear self-check enabled");

    let mut scratch_rows = Vec::new();
    let mut cross_rows = Vec::new();
    let mut yi_single = 0.0f64;

    for &t in &threads {
        let cycles_per_thread = (total_cycles / t).max(1);
        let yi = run_scratch(t, cycles_per_thread, false, wall_budget);
        let sys = run_scratch(t, cycles_per_thread, true, wall_budget);
        if t == 1 {
            yi_single = yi.ops_per_s;
        }
        check_scaling("scratch", t, yi.ops_per_s, yi_single);
        for (alloc, impl_name, r) in [(route, "yimalloc", &yi), ("system", "system", &sys)] {
            bench_line(
                "multithread",
                alloc,
                &[
                    ("scenario", "scratch".into()),
                    ("threads", t.to_string()),
                    ("impl", impl_name.into()),
                    ("achieved_ops", r.achieved_ops.to_string()),
                    ("elapsed_ns", r.elapsed_ns.to_string()),
                    ("ops_per_s", fmt3(r.ops_per_s)),
                    ("truncated", r.truncated.to_string()),
                ],
            );
        }
        scratch_rows.push(vec![
            t.to_string(),
            yi.achieved_ops.to_string(),
            yi.elapsed_ns.to_string(),
            fmt3(yi.ops_per_s),
            fmt3(sys.ops_per_s),
            fmt3(if yi_single > 0.0 {
                yi.ops_per_s / yi_single
            } else {
                0.0
            }),
            yi.truncated.to_string(),
        ]);

        let cross = run_cross_free(t, total_cycles * SET_SIZE, wall_budget);
        bench_line(
            "multithread",
            route,
            &[
                ("scenario", "cross_thread_free".into()),
                ("threads", t.to_string()),
                ("impl", "yimalloc".into()),
                ("achieved_ops", cross.achieved_ops.to_string()),
                ("elapsed_ns", cross.elapsed_ns.to_string()),
                ("ops_per_s", fmt3(cross.ops_per_s)),
                ("truncated", cross.truncated.to_string()),
            ],
        );
        cross_rows.push(vec![
            t.to_string(),
            cross.achieved_ops.to_string(),
            cross.elapsed_ns.to_string(),
            fmt3(cross.ops_per_s),
            cross.truncated.to_string(),
        ]);
    }

    println!();
    println!("# scratch: achieved allocation pairs vs 1-thread rate (ideal scaling = threads)");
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
    println!("# cross-thread free: achieved allocations with cross-thread deallocation");
    table(
        &["threads", "achieved_ops", "elapsed_ns", "yi_ops/s", "trunc"],
        &cross_rows,
    );
    let _ = BLOCK_SIZE;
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
fn finish(achieved_ops: u64, start: Instant, truncated: bool) -> ScenarioResult {
    let elapsed_ns = start.elapsed().as_nanos();
    let elapsed_s = elapsed_ns as f64 / 1_000_000_000.0;
    ScenarioResult {
        achieved_ops,
        elapsed_ns,
        ops_per_s: achieved_ops as f64 / elapsed_s.max(1e-9),
        truncated,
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
    finish(achieved, start, truncated)
}

/// Cross-thread free with achieved-operation accounting and the same timed
/// window discipline. Blocks still queued at timeout stay allocated until the
/// benchmark process exits (bench processes may leak; not an allocator test).
fn run_cross_free(threads: usize, total_blocks: usize, wall_budget: Duration) -> ScenarioResult {
    use std::sync::{Arc, Mutex, PoisonError};

    // SAFETY: each pointer is produced by exactly one worker and consumed once
    // by the drain phase after a barrier. The newtype exists only to move raw
    // pointer ownership through the shared queue (raw pointers are !Send/!Sync).
    #[derive(Clone, Copy)]
    struct TransferPtr(*mut u8);
    unsafe impl Send for TransferPtr {}
    unsafe impl Sync for TransferPtr {}

    let per_thread = (total_blocks / threads).max(SET_SIZE);
    let queue: Arc<Mutex<Vec<TransferPtr>>> =
        Arc::new(Mutex::new(Vec::with_capacity(per_thread * threads)));
    let ready_barrier = Barrier::new(threads + 1);
    let go_barrier = Barrier::new(threads + 1);
    let worker_barrier = Barrier::new(threads);

    let (start, done) = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let rb = &ready_barrier;
            let gb = &go_barrier;
            let wb = &worker_barrier;
            let qref = &queue;
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(per_thread);
                rb.wait();
                gb.wait();
                let worker_start = Instant::now();
                let mut truncated = false;
                for i in 0..per_thread {
                    // SAFETY: matching dealloc in the drain phase below; size <= 65536.
                    let p = yi_alloc_ni(BLOCK_SIZE, 16);
                    assert!(!p.is_null(), "allocation failed");
                    // SAFETY: block has >= BLOCK_SIZE writable bytes.
                    unsafe { std::ptr::write_bytes(p, 0xa5, BLOCK_SIZE) };
                    local.push(TransferPtr(p));
                    if (i & 1023) == 1023 && worker_start.elapsed() >= wall_budget {
                        truncated = true;
                        break;
                    }
                }
                {
                    let mut q = qref.lock().unwrap_or_else(PoisonError::into_inner);
                    q.extend(local);
                }
                wb.wait(); // all published blocks are visible before any drain starts
                let mut freed = 0usize;
                loop {
                    let batch = {
                        let mut q = qref.lock().unwrap_or_else(PoisonError::into_inner);
                        if q.is_empty() {
                            break;
                        }
                        let split_at = q.len().saturating_sub(64);
                        q.split_off(split_at)
                    };
                    let freed_batch = batch.len();
                    for p in batch {
                        // SAFETY: pointer allocated in the publish phase with matching layout.
                        unsafe { yi_dealloc_ni(p.0, BLOCK_SIZE, 16) };
                    }
                    freed += freed_batch;
                    if (freed & 1023) == 0 && worker_start.elapsed() >= wall_budget {
                        truncated = true;
                        break;
                    }
                }
                wb.wait(); // keep the timer honest: all threads finished draining
                (freed as u64, truncated)
            }));
        }
        ready_barrier.wait();
        let start = Instant::now();
        go_barrier.wait();
        let done: Vec<(u64, bool)> = handles
            .into_iter()
            .map(|h| h.join().expect("bench worker panicked"))
            .collect();
        (start, done)
    });
    let achieved: u64 = done.iter().map(|d| d.0).sum();
    let truncated = done.iter().any(|d| d.1);
    finish(achieved, start, truncated)
}
