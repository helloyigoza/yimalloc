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

