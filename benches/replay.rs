//! Deterministic replay workloads modelled on the two target app shapes.
//!
//! Suites (all deterministic LCG size/pattern sequences):
//! * `small_churn`  - 16..=256 B alloc/free churn over a 256-slot live set.
//! * `medium_churn` - 1 KiB..=64 KiB alloc/free churn over a 64-slot live set.
//! * `cross_thread` - producer allocates small/medium blocks, a worker thread
//!   verifies and frees them (cross-thread handoff).
//! * `snapshot_5m`  - 5 MiB buffer allocation, sampled page touch, and free
//!   with one previous buffer retained live (double-buffer snapshot churn).
//!
//! Every suite compares yimalloc's internal instance against
//! `std::alloc::System` (via `common::sys_alloc` / `common::sys_dealloc`) with
//! identical LCG sequences: `WARMUP` discarded round per arm, then `ROUNDS`
//! interleaved measured rounds, reporting min/median/max and `stat=median`.
//!
//! Runtime scaling: `YIMALLOC_REPLAY_SCALE` takes precedence; otherwise the
//! shared `YIMALLOC_BENCH_OPS_SCALE` knob applies. `YIMALLOC_BENCH_OPS`
//! overrides every workload's op count when set.
//!
//! Usage: `cargo bench --bench replay`
//!        `YIMALLOC_BENCH_OPS_SCALE=0.01 cargo bench --bench replay`

mod common;

use common::{
    alloc_name, bench_line, fmt3, mops, ops_override, ops_scale, sys_alloc, sys_dealloc, table,
    Lcg, ROUNDS, WARMUP,
};
use std::hint::black_box;
use std::sync::mpsc;
use std::time::Instant;

const SMALL_OPS: usize = 50_000;
const SMALL_LIVE: usize = 256;
const MEDIUM_OPS: usize = 20_000;
const MEDIUM_LIVE: usize = 64;
const CROSS_PAIRS: usize = 20_000;
const CROSS_CHUNK: usize = 32;
const SNAPSHOT_OPS: usize = 64;
const SNAPSHOT_BYTES: usize = 5 * 1024 * 1024;
const PAGE_STRIDE: usize = 4096;

fn scale_for(default_ops: usize) -> usize {
    if let Some(n) = ops_override() {
        return n;
    }
    let scale = match std::env::var("YIMALLOC_REPLAY_SCALE") {
        Ok(s) => s.parse::<f64>().unwrap_or(1.0).max(0.000001),
        Err(_) => ops_scale(),
    };
    ((default_ops as f64) * scale).round().max(1.0) as usize
}

struct RoundResult {
    ns_per_op: f64,
    checksum: u64,
}

struct ScenarioStats {
    workload: &'static str,
    ops: usize,
    yi_min: f64,
    yi_med: f64,
    yi_max: f64,
    sys_min: f64,
    sys_med: f64,
    sys_max: f64,
    checksum: u64,
}

#[inline]
unsafe fn do_alloc(system: bool, size: usize, align: usize) -> *mut u8 {
    if system {
        // SAFETY: forwarded caller contract (non-zero size, power-of-two align).
        unsafe { sys_alloc(black_box(size), black_box(align)) }
    } else {
        yimalloc::benchmark_alloc(black_box(size), black_box(align))
    }
}

#[inline]
unsafe fn do_dealloc(system: bool, p: *mut u8, size: usize, align: usize) {
    if system {
        // SAFETY: pointer came from `do_alloc(true, size, align)`.
        unsafe { sys_dealloc(p, size, align) };
    } else {
        // SAFETY: pointer came from `benchmark_alloc(size, align)`.
        unsafe { yimalloc::benchmark_dealloc(p, size, align) };
    }
}

fn emit_round(workload: &str, ops: usize, route: &str, round: usize, system: bool, ns: f64) {
    bench_line(
        "replay",
        if system { "system" } else { route },
        &[
            ("workload", workload.into()),
            ("ops", ops.to_string()),
            ("round", round.to_string()),
            ("metric", "ns_per_op".into()),
            ("value", fmt3(ns)),
            ("mops", fmt3(mops(ns))),
            (
                "impl",
                if system {
                    "system".into()
                } else {
                    "yimalloc".into()
                },
            ),
        ],
    );
}

fn emit_summary(workload: &str, ops: usize, route: &str, system: bool, stat: &str, ns: f64) {
    bench_line(
        "replay",
        if system { "system" } else { route },
        &[
            ("workload", workload.into()),
            ("ops", ops.to_string()),
            ("metric", "ns_per_op".into()),
            ("value", fmt3(ns)),
            ("mops", fmt3(mops(ns))),
            ("stat", stat.into()),
            (
                "impl",
                if system {
                    "system".into()
                } else {
                    "yimalloc".into()
                },
            ),
        ],
    );
}

fn summarize(
    workload: &'static str,
    ops: usize,
    route: &str,
    checksum: u64,
    yi: Vec<f64>,
    sys: Vec<f64>,
) -> ScenarioStats {
    let mut yi_sorted = yi;
    yi_sorted.sort_by(f64::total_cmp);
    let mut sys_sorted = sys;
    sys_sorted.sort_by(f64::total_cmp);
    for (stat, idx) in [
        ("min", 0),
        ("median", yi_sorted.len() / 2),
        ("max", yi_sorted.len() - 1),
    ] {
        emit_summary(workload, ops, route, false, stat, yi_sorted[idx]);
        emit_summary(workload, ops, route, true, stat, sys_sorted[idx]);
    }
    let (yi_min, yi_med, yi_max) = (
        yi_sorted[0],
        yi_sorted[yi_sorted.len() / 2],
        yi_sorted[yi_sorted.len() - 1],
    );
    let (sys_min, sys_med, sys_max) = (
        sys_sorted[0],
        sys_sorted[sys_sorted.len() / 2],
        sys_sorted[sys_sorted.len() - 1],
    );
    ScenarioStats {
        workload,
        ops,
        yi_min,
        yi_med,
        yi_max,
        sys_min,
        sys_med,
        sys_max,
        checksum,
    }
}

fn run_scenario<F>(workload: &'static str, ops: usize, route: &str, mut run: F) -> ScenarioStats
where
    F: FnMut(usize, bool) -> RoundResult,
{
    for &system in &[false, true] {
        let _ = run(ops, system); // discarded warmup round
    }
    let mut yi = Vec::with_capacity(ROUNDS);
    let mut sys = Vec::with_capacity(ROUNDS);
    let mut checksum = 0u64;
    for round in 0..ROUNDS {
        // Interleave A/B order on alternating rounds to cancel drift.
        let (yi_ns, sys_ns, yi_sum, sys_sum) = if round % 2 == 0 {
            let a = run(ops, false);
            let b = run(ops, true);
            (a.ns_per_op, b.ns_per_op, a.checksum, b.checksum)
        } else {
            let b = run(ops, true);
            let a = run(ops, false);
            (a.ns_per_op, b.ns_per_op, a.checksum, b.checksum)
        };
        assert_eq!(
            yi_sum,
            sys_sum,
            "{workload} round {} checksum mismatch between yimalloc and System",
            round + 1
        );
        emit_round(workload, ops, route, round + 1, false, yi_ns);
        emit_round(workload, ops, route, round + 1, true, sys_ns);
        yi.push(yi_ns);
        sys.push(sys_ns);
        checksum = yi_sum;
    }
    summarize(workload, ops, route, checksum, yi, sys)
}

fn small_churn_once(ops: usize, system: bool) -> RoundResult {
    let mut rng = Lcg::new(0x534D_414C_4C43_4855);
    let live_len = SMALL_LIVE.min(ops.max(1));
    let mut slots: Vec<Option<(usize, usize, u8)>> = vec![None; live_len];
    let mut checksum = 0u64;

    let start = Instant::now();
    for i in 0..ops {
        let idx = rng.below(live_len);
        if let Some((ptr, size, tag)) = slots[idx].take() {
            let first = unsafe { *(ptr as *const u8) };
            let last = unsafe { *((ptr + size - 1) as *const u8) };
            assert_eq!(first, tag, "small_churn first-byte corruption");
            assert_eq!(last, tag ^ 0x5A, "small_churn last-byte corruption");
            unsafe { do_dealloc(system, ptr as *mut u8, size, 16) };
            checksum = checksum.rotate_left(5) ^ (size as u64) ^ (tag as u64);
        } else {
            let size = 16 + rng.below(16) * 16;
            let p = unsafe { do_alloc(system, size, 16) };
            assert!(!p.is_null(), "small_churn alloc failed");
            let ptr = p as usize;
            let tag = ((i as u8) | 1) ^ (idx as u8);
            unsafe {
                *(ptr as *mut u8) = tag;
                *((ptr + size - 1) as *mut u8) = tag ^ 0x5A;
            }
            slots[idx] = Some((ptr, size, tag));
            checksum = checksum.rotate_left(7) ^ ((size as u64) << 8);
        }
    }
    for slot in slots.iter_mut() {
        if let Some((ptr, size, _tag)) = slot.take() {
            unsafe { do_dealloc(system, ptr as *mut u8, size, 16) };
        }
    }
    RoundResult {
        ns_per_op: start.elapsed().as_secs_f64() * 1e9 / ops as f64,
        checksum,
    }
}

fn medium_churn_once(ops: usize, system: bool) -> RoundResult {
    let mut rng = Lcg::new(0x4D45_4449_554D_4348);
    let live_len = MEDIUM_LIVE.min(ops.max(1));
    let mut slots: Vec<Option<(usize, usize, u8)>> = vec![None; live_len];
    let mut checksum = 0u64;

    let start = Instant::now();
    for i in 0..ops {
        let idx = rng.below(live_len);
        if let Some((ptr, size, tag)) = slots[idx].take() {
            let first = unsafe { *(ptr as *const u8) };
            let last = unsafe { *((ptr + size - 1) as *const u8) };
            assert_eq!(first, tag, "medium_churn first-byte corruption");
            assert_eq!(last, tag ^ 0xA5, "medium_churn last-byte corruption");
            unsafe { do_dealloc(system, ptr as *mut u8, size, 16) };
            checksum = checksum.rotate_left(3) ^ (size as u64) ^ (tag as u64);
        } else {
            // 1 KiB ..= 64 KiB inclusive.
            let size = 1024 + rng.below(64 * 1024 - 1024 + 1);
            let p = unsafe { do_alloc(system, size, 16) };
            assert!(!p.is_null(), "medium_churn alloc failed");
            let ptr = p as usize;
            let tag = ((i as u8) | 1).wrapping_mul(3) ^ (idx as u8);
            unsafe {
                *(ptr as *mut u8) = tag;
                *((ptr + size - 1) as *mut u8) = tag ^ 0xA5;
            }
            slots[idx] = Some((ptr, size, tag));
            checksum = checksum.rotate_left(11) ^ (size as u64);
        }
    }
    for slot in slots.iter_mut() {
        if let Some((ptr, size, _tag)) = slot.take() {
            unsafe { do_dealloc(system, ptr as *mut u8, size, 16) };
        }
    }
    RoundResult {
        ns_per_op: start.elapsed().as_secs_f64() * 1e9 / ops as f64,
        checksum,
    }
}

fn cross_thread_once(pairs: usize, system: bool) -> RoundResult {
    let (tx, rx) = mpsc::channel::<Vec<(usize, usize, u8)>>();
    let (ack_tx, ack_rx) = mpsc::channel::<u64>();
    let worker = std::thread::spawn(move || {
        let mut checksum = 0u64;
        while let Ok(chunk) = rx.recv() {
            for (ptr, size, tag) in chunk {
                let first = unsafe { *(ptr as *const u8) };
                let last = unsafe { *((ptr + size - 1) as *const u8) };
                assert_eq!(first, tag, "cross_thread first-byte corruption");
                assert_eq!(last, tag ^ 0x3C, "cross_thread last-byte corruption");
                unsafe { do_dealloc(system, ptr as *mut u8, size, 16) };
                checksum = checksum.rotate_left(5) ^ (size as u64) ^ (tag as u64);
            }
        }
        let _ = ack_tx.send(checksum);
    });

    let mut rng = Lcg::new(0x4352_4F53_5354_4852);
    let start = Instant::now();
    let mut sent = 0usize;
    while sent < pairs {
        let n = CROSS_CHUNK.min(pairs - sent);
        let mut chunk = Vec::with_capacity(n);
        for _ in 0..n {
            let size = 16 + rng.below(64) * 8; // 16..=520 B
            let p = unsafe { do_alloc(system, size, 16) };
            assert!(!p.is_null(), "cross_thread alloc failed");
            let ptr = p as usize;
            let tag = ((sent as u8) | 1).wrapping_mul(5) ^ (size as u8);
            unsafe {
                *(ptr as *mut u8) = tag;
                *((ptr + size - 1) as *mut u8) = tag ^ 0x3C;
            }
            chunk.push((ptr, size, tag));
            sent += 1;
        }
        tx.send(chunk).expect("worker channel closed");
    }
    drop(tx);
    let checksum = ack_rx.recv().expect("worker did not finish");
    worker.join().expect("worker panicked");
    RoundResult {
        ns_per_op: start.elapsed().as_secs_f64() * 1e9 / pairs as f64,
        checksum,
    }
}

fn snapshot_5m_once(ops: usize, system: bool) -> RoundResult {
    let mut checksum = 0u64;
    let mut prev: Option<usize> = None;
    let size = SNAPSHOT_BYTES;

    let start = Instant::now();
    for i in 0..ops {
        let p = unsafe { do_alloc(system, size, 16) };
        assert!(!p.is_null(), "snapshot_5m alloc failed");
        let ptr = p as usize;
        let fill = (i as u8).wrapping_mul(37).wrapping_add(1);
        let mut off = 0usize;
        while off < size {
            unsafe { *((ptr + off) as *mut u8) = fill };
            off += PAGE_STRIDE;
        }
        checksum = checksum.rotate_left(3) ^ (fill as u64) ^ (size as u64);
        if let Some(old) = prev.take() {
            unsafe { do_dealloc(system, old as *mut u8, size, 16) };
        }
        prev = Some(ptr);
    }
    if let Some(old) = prev.take() {
        unsafe { do_dealloc(system, old as *mut u8, size, 16) };
    }
    RoundResult {
        ns_per_op: start.elapsed().as_secs_f64() * 1e9 / ops as f64,
        checksum,
    }
}

fn main() {
    let route = alloc_name();
    let small_ops = scale_for(SMALL_OPS);
    let medium_ops = scale_for(MEDIUM_OPS);
    let cross_ops = scale_for(CROSS_PAIRS);
    let snapshot_ops = scale_for(SNAPSHOT_OPS);
    println!(
        "# suite=replay alloc={route} small_ops={small_ops} medium_ops={medium_ops} cross_ops={cross_ops} snapshot_ops={snapshot_ops} warmup={WARMUP} rounds={ROUNDS}"
    );
    println!(
        "# method: deterministic LCG workloads vs System; {WARMUP} warmup + {ROUNDS} interleaved A/B rounds (min/median/max); YIMALLOC_REPLAY_SCALE overrides YIMALLOC_BENCH_OPS_SCALE; YIMALLOC_BENCH_OPS overrides op counts"
    );

    let stats = [
        run_scenario("small_churn", small_ops, route, small_churn_once),
        run_scenario("medium_churn", medium_ops, route, medium_churn_once),
        run_scenario("cross_thread", cross_ops, route, cross_thread_once),
        run_scenario("snapshot_5m", snapshot_ops, route, snapshot_5m_once),
    ];

    println!();
    println!(
        "# replay ns/op min / median / max over {ROUNDS} rounds (lower is better); ratio = yi_med/sys_med"
    );
    let mut rows = Vec::new();
    for s in &stats {
        rows.push(vec![
            s.workload.into(),
            s.ops.to_string(),
            format!("{}/{}/{}", fmt3(s.yi_min), fmt3(s.yi_med), fmt3(s.yi_max)),
            format!(
                "{}/{}/{}",
                fmt3(s.sys_min),
                fmt3(s.sys_med),
                fmt3(s.sys_max)
            ),
            fmt3(s.yi_med / s.sys_med),
            format!("{:016x}", s.checksum),
        ]);
    }
    table(
        &[
            "workload",
            "ops",
            "yi ns/op (min/med/max)",
            "sys ns/op (min/med/max)",
            "ratio",
            "checksum",
        ],
        &rows,
    );
}
