//! Mixed-size distribution benchmark: 70% small (<=256 B), 20% medium (256 B..8 KiB),
//! 10% large (8 KiB..1 MiB).
//!
//! Modes:
//! * `short`: every block is freed immediately (unchanged semantics).
//! * `long`: a live set of `live_limit` blocks is kept for the whole timed
//!   region; each op allocates a fresh block and frees a victim chosen from the
//!   live set (mostly FIFO ring, sometimes a deterministic pseudo-random slot),
//!   so blocks genuinely age and the size-class mix churns instead of the old
//!   "grow to 4096 then free the just-pushed pointer" pattern.
//! * `mixed`: half immediate frees, half live-set churn.
//!
//! Every variant uses the same default op count (`DEFAULT_OPS`, overridable by
//! `YIMALLOC_BENCH_OPS` identically for every variant), runs `WARMUP` discarded
//! rounds plus `ROUNDS` measured rounds, prints every measured round, and
//! reports the median (`median_ns_per_op`) as the headline number.

mod common;

use common::{
    alloc_name, bench_line, fmt3, median, mops, scaled_ops, sys_alloc, sys_dealloc, table, Lcg,
    ROUNDS, WARMUP,
};

const DEFAULT_OPS: usize = 200_000;
const DEFAULT_LIVE_LIMIT: usize = 4096;
const ALIGN: usize = 16;
/// Victim policy for `long`/`mixed`: 1 of 4 victims is a deterministic
/// LCG-chosen live-set slot, 3 of 4 advance a FIFO ring cursor.
const RANDOM_VICTIM_IN_4: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Short,
    Long,
    Mixed,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Mode::Short => "short",
            Mode::Long => "long",
            Mode::Mixed => "mixed",
        }
    }

    fn victim_policy(self) -> &'static str {
        match self {
            Mode::Short => "immediate_free",
            _ => "fifo_ring_3of4_or_rng_slot_1of4",
        }
    }

    fn live_limit(self, ops: usize) -> usize {
        match self {
            Mode::Short => 0,
            _ => DEFAULT_LIVE_LIMIT.min(ops).max(1),
        }
    }
}

/// 70% small / 20% medium / 10% large, per the documented distribution.
fn next_size(rng: &mut Lcg) -> usize {
    let bucket = match rng.below(10) {
        0..=6 => 0,
        7..=8 => 1,
        _ => 2,
    };
    match bucket {
        0 => 16 + rng.below(16) * 16,               // 16..=256, 70%
        1 => 272 + rng.below(16) * 496,             // 272..=7712 (256B..8KiB), 20%
        _ => 16 * 1024 + rng.below(64) * 16 * 1024, // 16 KiB..=1 MiB, 10%
    }
}

fn main() {
    let ops = scaled_ops(DEFAULT_OPS);
    let route = alloc_name();
    let rss_before = yimalloc::current_rss_bytes().unwrap_or(0);
    let peak_before = yimalloc::peak_rss_bytes();
    println!(
        "# suite=mixed alloc={route} ops={ops} rss_before={rss_before} hwm_before={peak_before}"
    );
    println!("# distribution: 70% <=256B, 20% 272B..7712B, 10% 16KiB..1MiB; interleaved A/B rounds (warmup={WARMUP}, measured={ROUNDS}, median reported)");
    println!("# ops: YIMALLOC_BENCH_OPS overrides the 200000 default identically for every variant; actual ops printed per row");

    let mut rows = Vec::new();
    for mode in [Mode::Short, Mode::Long, Mode::Mixed] {
        let live_limit = mode.live_limit(ops);
        let (yi, sys) = run_mode(mode, ops, live_limit);
        for (label, alloc_str, result) in [("yimalloc", route, &yi), ("system", "system", &sys)] {
            for (i, elapsed) in result.rounds_ns.iter().enumerate() {
                bench_line(
                    "mixed",
                    alloc_str,
                    &[
                        ("mode", mode.name().into()),
                        ("metric", "ns_per_op".into()),
                        ("value", fmt3(result.rounds_ns_per_op[i])),
                        ("mops", fmt3(result.rounds_mops[i])),
                        ("round", (i + 1).to_string()),
                        ("ops", ops.to_string()),
                        ("live_limit", live_limit.to_string()),
                        ("victim", mode.victim_policy().into()),
                        ("peak_rss_delta_bytes", result.peak_delta.to_string()),
                        ("median_ns_per_op", fmt3(result.median_ns_per_op)),
                        ("median_mops", fmt3(result.median_mops)),
                        ("elapsed_ns", elapsed.to_string()),
                    ],
                );
            }
            bench_line(
                "mixed",
                alloc_str,
                &[
                    ("mode", mode.name().into()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(result.median_ns_per_op)),
                    ("mops", fmt3(result.median_mops)),
                    ("ops", ops.to_string()),
                    ("live_limit", live_limit.to_string()),
                    ("victim", mode.victim_policy().into()),
                    ("peak_rss_delta_bytes", result.peak_delta.to_string()),
                    ("median_ns_per_op", fmt3(result.median_ns_per_op)),
                    ("median_mops", fmt3(result.median_mops)),
                    ("stat", "median".into()),
                ],
            );
            rows.push(vec![
                label.into(),
                mode.name().into(),
                ops.to_string(),
                live_limit.to_string(),
                fmt3(result.median_ns_per_op),
                fmt3(result.median_mops),
                result.peak_delta.to_string(),
            ]);
        }
    }
    println!();
    println!("# median ns/op (lower is better); peak RSS delta vs start of scenario");
    table(
        &[
            "alloc",
            "mode",
            "ops",
            "live_limit",
            "median_ns/op",
            "median_Mops/s",
            "peak_rss_delta_B",
        ],
        &rows,
    );
    println!(
        "# final RSS={} peak RSS={}",
        yimalloc::current_rss_bytes().unwrap_or(0),
        yimalloc::peak_rss_bytes()
    );
}

struct ArmResult {
    rounds_ns: Vec<u64>,
    rounds_ns_per_op: Vec<f64>,
    rounds_mops: Vec<f64>,
    median_ns_per_op: f64,
    median_mops: f64,
    peak_delta: i64,
}

fn arm(rounds_ns: Vec<u64>, peak_delta: i64, ops: usize) -> ArmResult {
    let ops_f = ops.max(1) as f64;
    let med_ns = median(&rounds_ns);
    let median_ns_per_op = med_ns as f64 / ops_f;
    let rounds_ns_per_op: Vec<f64> = rounds_ns.iter().map(|n| *n as f64 / ops_f).collect();
    let rounds_mops: Vec<f64> = rounds_ns_per_op.iter().map(|n| mops(*n)).collect();
    ArmResult {
        rounds_ns,
        rounds_ns_per_op,
        rounds_mops,
        median_ns_per_op,
        median_mops: mops(median_ns_per_op),
        peak_delta,
    }
}

/// Interleaved A/B rounds: a discarded warmup round per arm, then `ROUNDS`
/// measured rounds alternating which allocator goes first. `peak_delta` is the
/// max observed per-round VmHWM delta (HWM is monotonic, so max is meaningful).
fn run_mode(mode: Mode, ops: usize, live_limit: usize) -> (ArmResult, ArmResult) {
    let mut yi_ns: Vec<u64> = Vec::with_capacity(ROUNDS);
    let mut sys_ns: Vec<u64> = Vec::with_capacity(ROUNDS);
    let mut yi_peak = 0i64;
    let mut sys_peak = 0i64;

    // Warmup (discarded): both arms run the identical workload once.
    let _ = run(ops, false, mode, live_limit);
    let _ = run(ops, true, mode, live_limit);

    for round in 0..ROUNDS {
        let (yi, sys) = if round % 2 == 0 {
            let yi = run(ops, false, mode, live_limit);
            let sys = run(ops, true, mode, live_limit);
            (yi, sys)
        } else {
            let sys = run(ops, true, mode, live_limit);
            let yi = run(ops, false, mode, live_limit);
            (yi, sys)
        };
        yi_ns.push(yi.0);
        sys_ns.push(sys.0);
        yi_peak = yi_peak.max(yi.1);
        sys_peak = sys_peak.max(sys.1);
    }

    (arm(yi_ns, yi_peak, ops), arm(sys_ns, sys_peak, ops))
}

/// Run one scenario round, returning `(total_elapsed_ns, peak_rss_delta_bytes)`.
///
/// `short` keeps the original semantics: allocate, touch, free immediately.
/// `long` prefills a live set of `live_limit` blocks (untimed), then each timed
/// op allocates a fresh block and frees one victim from the live set, replacing
/// it; the remaining live blocks are freed after the timed region.
fn run(ops: usize, system: bool, mode: Mode, live_limit: usize) -> (u64, i64) {
    let peak_start = yimalloc::peak_rss_bytes() as i64;
    let mut rng = Lcg::new(0x3d5f_1234_5678_9abc);
    let mut live: Vec<(*mut u8, usize)> = Vec::with_capacity(live_limit);

    // Prefill the live set outside the timed region so early timed ops do not
    // pay one-time growth costs; the Vec's storage is allocated and touched here.
    if mode != Mode::Short {
        for _ in 0..live_limit {
            let size = next_size(&mut rng);
            let p = alloc_one(size, system);
            // SAFETY: allocation has at least `size` writable bytes.
            unsafe { std::ptr::write_volatile(p, 0x7e) };
            live.push((p, size));
        }
    }

    let mut cursor = 0usize;
    let start = std::time::Instant::now();
    for i in 0..ops {
        let size = next_size(&mut rng);
        let p = alloc_one(size, system);
        // SAFETY: block has at least `size` writable bytes.
        unsafe { std::ptr::write_bytes(p, 0x7e, size.min(64)) };

        let churn = mode != Mode::Short && (mode == Mode::Long || i % 2 == 0);
        if churn {
            let victim = if rng.below(4) < RANDOM_VICTIM_IN_4 {
                rng.below(live.len())
            } else {
                let v = cursor % live.len();
                cursor = cursor.wrapping_add(1);
                v
            };
            let (old_p, old_size) = live[victim];
            live[victim] = (p, size);
            free_one(old_p, old_size, system);
        } else {
            free_one(p, size, system);
        }
    }
    let elapsed_ns = start.elapsed().as_nanos() as u64;
    for &(p, size) in &live {
        free_one(p, size, system);
    }
    let peak_delta = yimalloc::peak_rss_bytes() as i64 - peak_start;
    (elapsed_ns.max(1), peak_delta)
}

fn alloc_one(size: usize, system: bool) -> *mut u8 {
    let p = if system {
        // SAFETY: non-zero size, power-of-two align, freed by `free_one`.
        unsafe { sys_alloc(size, ALIGN) }
    } else {
        // SAFETY: matching dealloc below; size <= 1 MiB (big path in lib).
        yimalloc::benchmark_alloc(size, ALIGN)
    };
    assert!(!p.is_null(), "allocation failed");
    p
}

fn free_one(p: *mut u8, size: usize, system: bool) {
    if system {
        // SAFETY: pointer came from sys_alloc with (size, ALIGN).
        unsafe { sys_dealloc(p, size, ALIGN) };
    } else {
        // SAFETY: pointer came from benchmark_alloc with (size, ALIGN).
        unsafe { yimalloc::benchmark_dealloc(p, size, ALIGN) };
    }
}
