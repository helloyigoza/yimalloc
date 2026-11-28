//! Independent microbench: pure alloc+free pair, no live-set bookkeeping.
//!
//! This measures `p = alloc(size, align); dealloc(p);` with a black-boxed
//! pointer and a tight loop. It is deliberately different from `alloc_churn`,
//! which cycles 256 live slots: together the two bracket the truth — `micro`
//! is the fairest possible comparison against System (zero live-set metadata),
//! while `alloc_churn` captures realistic cache-resident churn. A/B rounds are
//! interleaved in one binary to control clock drift; each (impl, size) reports
//! all three raw round values and their median.
//!
//! Usage: `cargo bench --bench micro`
//!        `YIMALLOC_MICRO_ITERS=5000000 cargo bench --bench micro`

// W2 is adding the `stats` feature; this bench must compile before that lands.
#![allow(unexpected_cfgs)]

mod common;

use common::{bench_line, fmt3, median};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::time::Instant;

const DEFAULT_ITERS: usize = 5_000_000;
const ROUNDS: usize = 3;
const SIZES: [usize; 3] = [16, 64, 1024];

fn iterations() -> usize {
    std::env::var("YIMALLOC_MICRO_ITERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_ITERS)
}

/// Time one unmeasured warmup pass plus `iters` measured pair operations.
fn measure<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    let warmup = (iters / 10).clamp(1, 100_000);
    for _ in 0..warmup {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed().as_secs_f64();
    if elapsed == 0.0 {
        0.0
    } else {
        elapsed * 1_000_000_000.0 / iters as f64
    }
}

fn main() {
    let iters = iterations();
    let route = if cfg!(feature = "x-freelist") {
        "x-freelist"
    } else if cfg!(feature = "x-transfer") {
        "x-transfer"
    } else if cfg!(feature = "x-slab") {
        "x-slab"
    } else if cfg!(feature = "x-arena") {
        "x-arena"
    } else if cfg!(feature = "x-bitmap") {
        "x-bitmap"
    } else {
        "classical"
    };
    // The stats counters are compile-time gated, so cfg!(feature = "stats")
    // reports the configuration that produced these numbers. This also keeps
    // this binary compilable while W2 is still landing `stats_enabled()`.
    let stats_on = cfg!(feature = "stats");
    println!("# suite=micro alloc={route} stats_enabled={stats_on} iters={iters} rounds={ROUNDS}");
    println!(
        "# method: black-boxed alloc+dealloc pair; zero live slots; A/B rounds alternating order"
    );

    let mut rows = Vec::new();
    for &size in &SIZES {
        let align = size;
        let layout = match Layout::from_size_align(size, align) {
            Ok(l) => l,
            Err(_) => continue,
        };
        let mut yi_raw = Vec::with_capacity(ROUNDS);
        let mut sys_raw = Vec::with_capacity(ROUNDS);

        for round in 0..ROUNDS {
            // Alternate order so drift does not systematically favour one side.
            let yi_first = round % 2 == 0;
            let run_yi = || {
                measure(iters, || {
                    // SAFETY: `benchmark_alloc` is a safe API; the pointer is
                    // black-boxed so the pair cannot be optimised away, and is
                    // freed exactly once with the matching size/align.
                    let p = black_box(yimalloc::benchmark_alloc(size, align));
                    assert!(!p.is_null(), "yimalloc micro allocation failed");
                    black_box(p);
                    yimalloc::benchmark_dealloc(p, size, align);
                })
            };
            let run_sys = || {
                measure(iters, || {
                    // SAFETY: layout is non-empty with power-of-two align;
                    // System.alloc is explicit (no global-allocator recursion),
                    // and the pointer is freed once with the same layout.
                    let p = black_box(unsafe { System.alloc(layout) });
                    assert!(!p.is_null(), "System micro allocation failed");
                    black_box(p);
                    unsafe { System.dealloc(p, layout) };
                })
            };

            let (yi, sys) = if yi_first {
                let yi = run_yi();
                let sys = run_sys();
                (yi, sys)
            } else {
                let sys = run_sys();
                let yi = run_yi();
                (yi, sys)
            };
            yi_raw.push(yi);
            sys_raw.push(sys);

            for (alloc, impl_name, value) in [(route, "yimalloc", yi), ("system", "system", sys)] {
                bench_line(
                    "micro",
                    alloc,
                    &[
                        ("size", size.to_string()),
                        ("align", align.to_string()),
                        ("metric", "ns_per_op".into()),
                        ("value", fmt3(value)),
                        ("round", (round + 1).to_string()),
                        ("impl", impl_name.into()),
                        ("stats_enabled", stats_on.to_string()),
                    ],
                );
            }
        }

        let yi_med = median(yi_raw.clone());
        let sys_med = median(sys_raw.clone());
        for (alloc, impl_name, value) in
            [(route, "yimalloc", yi_med), ("system", "system", sys_med)]
        {
            bench_line(
                "micro",
                alloc,
                &[
                    ("size", size.to_string()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(value)),
                    ("stat", "median".into()),
                    ("impl", impl_name.into()),
                    ("stats_enabled", stats_on.to_string()),
                ],
            );
        }
        rows.push(vec![
            size.to_string(),
            fmt3(yi_raw[0]),
            fmt3(yi_raw[1]),
            fmt3(yi_raw[2]),
            fmt3(yi_med),
            fmt3(sys_raw[0]),
            fmt3(sys_raw[1]),
            fmt3(sys_raw[2]),
            fmt3(sys_med),
        ]);
    }

    println!();
    println!("# ns/op per alloc+free pair (lower is better); raw rounds expose variance");
    common::table(
        &[
            "size", "yi_r1", "yi_r2", "yi_r3", "yi_med", "sys_r1", "sys_r2", "sys_r3", "sys_med",
        ],
        &rows,
    );
}
