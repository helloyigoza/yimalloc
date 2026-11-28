//! Mixed-size distribution benchmark: 70% small (<=256 B), 20% medium
//! (256 B..8 KiB), 10% large (8 KiB..1 MiB). Half the ops are short-lived
//! (freed immediately), half are long-lived (kept in a growing set, freed at
//! the end). Reports ns/op and peak RSS via `yimalloc::peak_rss_bytes()`.

mod common;

use common::{
    alloc_name, bench_line, fmt3, median, mops, scaled_ops, sys_alloc, sys_dealloc, table, Lcg,
};

const DEFAULT_OPS: usize = 100_000;
const ROUNDS: usize = 3;
const ALIGN: usize = 16;

fn size_for(bucket: usize, rng: &mut Lcg) -> usize {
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
    println!("# distribution: 70% <=256B, 20% 272B..7712B, 10% 16KiB..1MiB; interleaved A/B rounds (median of {ROUNDS})");

    let mut rows = Vec::new();
    for (mode, long_lived) in [("short", false), ("long", true), ("mixed", true)] {
        let live_limit = if long_lived { 4096 } else { 0 };
        let mut yi_ns = Vec::with_capacity(ROUNDS);
        let mut sys_ns = Vec::with_capacity(ROUNDS);
        let mut yi_peak = 0i64;
        let mut sys_peak = 0i64;
        for round in 0..ROUNDS {
            let (yi, sys) = if round % 2 == 0 {
                let yi = run(ops, false, long_lived, live_limit, mode == "mixed");
                let sys = run(ops, true, long_lived, live_limit, mode == "mixed");
                (yi, sys)
            } else {
                let sys = run(ops, true, long_lived, live_limit, mode == "mixed");
                let yi = run(ops, false, long_lived, live_limit, mode == "mixed");
                (yi, sys)
            };
            yi_ns.push(yi.0);
            sys_ns.push(sys.0);
            yi_peak = yi_peak.max(yi.1);
            sys_peak = sys_peak.max(sys.1);
        }
        for (label, alloc_str, ns, peak_delta) in [
            ("yimalloc", route, median(yi_ns), yi_peak),
            ("system", "system", median(sys_ns), sys_peak),
        ] {
            bench_line(
                "mixed",
                alloc_str,
                &[
                    ("mode", mode.into()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(ns)),
                    ("mops", fmt3(mops(ns))),
                    ("peak_rss_delta_bytes", peak_delta.to_string()),
                ],
            );
            rows.push(vec![
                label.into(),
                mode.into(),
                fmt3(ns),
                fmt3(mops(ns)),
                peak_delta.to_string(),
            ]);
        }
    }
    println!();
    println!("# ns/op (lower is better); peak RSS delta vs start of scenario");
    table(
        &["alloc", "mode", "ns/op", "Mops/s", "peak_rss_delta_B"],
        &rows,
    );
    println!(
        "# final RSS={} peak RSS={}",
        yimalloc::current_rss_bytes().unwrap_or(0),
        yimalloc::peak_rss_bytes()
    );
}

/// Run one scenario. In `long_lived` mode a bounded growing set of allocations
/// is retained until the end; `also_short` interleaves immediate frees.
fn run(
    ops: usize,
    system: bool,
    long_lived: bool,
    live_limit: usize,
    also_short: bool,
) -> (f64, i64) {
    let peak_start = yimalloc::peak_rss_bytes() as i64;
    let mut rng = Lcg::new(0x3d5f_1234_5678_9abc);
    let mut live: Vec<(*mut u8, usize)> = Vec::with_capacity(live_limit.min(ops));
    let start = std::time::Instant::now();
    for _ in 0..ops {
        let bucket = match rng.below(10) {
            0..=6 => 0,
            7..=8 => 1,
            _ => 2,
        };
        let size = size_for(bucket, &mut rng);
        let p = if system {
            // SAFETY: non-zero size, power-of-two align, freed in this function.
            unsafe { sys_alloc(size, ALIGN) }
        } else {
            // SAFETY: matching dealloc below; size <= 1 MiB (big path in lib).
            yimalloc::benchmark_alloc(size, ALIGN)
        };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: allocated block has at least `size` writable bytes.
        unsafe { std::ptr::write_bytes(p, 0x7e, size.min(64)) };

        if long_lived && live.len() < live_limit && (!also_short || rng.below(2) == 0) {
            live.push((p, size));
        } else {
            free_one(p, size, system);
        }
    }
    for &(p, size) in &live {
        free_one(p, size, system);
    }
    let elapsed = start.elapsed().as_secs_f64().max(1e-9);
    let peak_delta = yimalloc::peak_rss_bytes() as i64 - peak_start;
    (elapsed * 1_000_000_000.0 / ops as f64, peak_delta)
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
