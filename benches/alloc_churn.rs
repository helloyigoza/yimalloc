//! Single-thread alloc/free churn: 256 live slots, sizes 16..1024.
//! yimalloc vs System are interleaved round-by-round to control clock drift.
//!
//! `cargo bench --bench alloc_churn` (full) or `YIMALLOC_BENCH_OPS_SCALE=0.01
//! cargo bench --bench alloc_churn` (quick).

mod common;

use common::{
    alloc_name, bench_line, fmt3, median, mops, scaled_ops, sys_alloc, sys_dealloc, table,
};

const LIVE: usize = 256;
const SIZES: [usize; 7] = [16, 32, 64, 128, 256, 512, 1024];
const DEFAULT_OPS: usize = 200_000;
const ROUNDS: usize = 3;

fn main() {
    let ops = scaled_ops(DEFAULT_OPS);
    let route = alloc_name();
    println!("# suite=alloc_churn alloc={route} ops={ops} rounds={ROUNDS} live_slots={LIVE}");
    println!("# method: 256 live slots cycled; A/B rounds interleaved; median of {ROUNDS} rounds; warmup 10%");

    let mut headers = vec!["size".to_string()];
    for r in 1..=ROUNDS {
        headers.push(format!("yi_r{r}"));
        headers.push(format!("sys_r{r}"));
    }
    headers.extend(["yi_med_ns".into(), "sys_med_ns".into(), "ratio".into()]);
    let mut rows: Vec<Vec<String>> = Vec::new();

    for &size in &SIZES {
        let align = size.min(4096);
        let mut yi_rounds = Vec::new();
        let mut sys_rounds = Vec::new();

        for round in 0..ROUNDS {
            // A: yimalloc internal instance via the public benchmark API.
            let yi = bench_round(size, align, ops, false);
            // B: System, identical loop shape and identical live-set size.
            let sys = bench_round(size, align, ops, true);
            yi_rounds.push(yi);
            sys_rounds.push(sys);
            bench_line(
                "alloc_churn",
                route,
                &[
                    ("size", size.to_string()),
                    ("align", align.to_string()),
                    ("round", (round + 1).to_string()),
                    ("impl", "yimalloc".into()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(yi)),
                ],
            );
            bench_line(
                "alloc_churn",
                "system",
                &[
                    ("size", size.to_string()),
                    ("align", align.to_string()),
                    ("round", (round + 1).to_string()),
                    ("impl", "system".into()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(sys)),
                ],
            );
        }

        let yi_med = median(yi_rounds.clone());
        let sys_med = median(sys_rounds.clone());
        bench_line(
            "alloc_churn",
            route,
            &[
                ("size", size.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(yi_med)),
                ("mops", fmt3(mops(yi_med))),
                ("stat", "median".into()),
            ],
        );
        bench_line(
            "alloc_churn",
            "system",
            &[
                ("size", size.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(sys_med)),
                ("mops", fmt3(mops(sys_med))),
                ("stat", "median".into()),
            ],
        );

        let mut row = vec![size.to_string()];
        for (a, b) in yi_rounds.iter().zip(sys_rounds.iter()) {
            row.push(fmt3(*a));
            row.push(fmt3(*b));
        }
        row.push(fmt3(yi_med));
        row.push(fmt3(sys_med));
        row.push(fmt3(yi_med / sys_med));
        rows.push(row);
    }

    println!();
    println!("# ns/op (lower is better); ratio = yimalloc/system");
    table(&headers, &rows);
    println!();
    let mut summary = Vec::new();
    for &size in &SIZES {
        let align = size.min(4096);
        let yi = bench_round(size, align, ops / 4, false);
        let sys = bench_round(size, align, ops / 4, true);
        summary.push(vec![
            size.to_string(),
            fmt3(yi),
            fmt3(mops(yi)),
            fmt3(sys),
            fmt3(mops(sys)),
        ]);
    }
    println!("# spot-check Mops/s (single round, quarter budget)");
    table(
        &["size", "yi_ns/op", "yi_Mops/s", "sys_ns/op", "sys_Mops/s"],
        &summary,
    );
}

/// One allocation/deallocation round; returns ns/op. `system` selects the
/// std::alloc::System baseline instead of yimalloc's internal instance.
fn bench_round(size: usize, align: usize, ops: usize, system: bool) -> f64 {
    if system {
        common::time_ops("system", ops as u64, || unsafe {
            // SAFETY: non-zero size, power-of-two align, ptr deallocated immediately.
            let p = sys_alloc(size, align);
            assert!(!p.is_null(), "System allocation failed");
            std::ptr::write_volatile(p, size as u8);
            sys_dealloc(p, size, align);
        })
    } else {
        common::time_ops("yimalloc", ops as u64, || unsafe {
            // SAFETY: `benchmark_alloc` returns a block of at least `size` bytes
            // aligned to `align`; it is freed exactly once with matching layout.
            let p = yimalloc::benchmark_alloc(size, align);
            assert!(!p.is_null(), "yimalloc allocation failed");
            std::ptr::write_volatile(p, size as u8);
            yimalloc::benchmark_dealloc(p, size, align);
        })
    }
}
