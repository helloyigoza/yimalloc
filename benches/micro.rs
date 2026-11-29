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

mod common;

use common::{bench_line, fmt3, median_f64};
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

#[inline(never)]
fn yi_alloc_ni(size: usize, align: usize) -> *mut u8 {
    yimalloc::benchmark_alloc(black_box(size), black_box(align))
}

#[inline(never)]
unsafe fn yi_dealloc_ni(p: *mut u8, size: usize, align: usize) {
    unsafe { yimalloc::benchmark_dealloc(black_box(p), black_box(size), black_box(align)) };
}

#[inline(never)]
unsafe fn sys_alloc_ni(layout: Layout) -> *mut u8 {
    unsafe { System.alloc(black_box(layout)) }
}

#[inline(never)]
unsafe fn sys_dealloc_ni(p: *mut u8, layout: Layout) {
    unsafe { System.dealloc(black_box(p), black_box(layout)) };
}

fn run_pair(
    suite: &str,
    route: &str,
    stats_on: bool,
    iters: usize,
    size: usize,
    align: usize,
) -> Vec<String> {
    let layout = Layout::from_size_align(size, align).expect("valid layout");
    let mut yi_raw = Vec::with_capacity(ROUNDS);
    let mut sys_raw = Vec::with_capacity(ROUNDS);

    for round in 0..ROUNDS {
        let yi_first = round % 2 == 0;
        let run_yi = || {
            measure(iters, || {
                let p = black_box(yi_alloc_ni(size, align));
                assert!(!p.is_null(), "yimalloc micro allocation failed");
                black_box(p);
                unsafe { yi_dealloc_ni(p, size, align) };
            })
        };
        let run_sys = || {
            measure(iters, || {
                let p = black_box(unsafe { sys_alloc_ni(layout) });
                assert!(!p.is_null(), "System micro allocation failed");
                black_box(p);
                unsafe { sys_dealloc_ni(p, layout) };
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
                suite,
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

    let yi_med = median_f64(yi_raw.clone());
    let sys_med = median_f64(sys_raw.clone());
    for (alloc, impl_name, value) in [(route, "yimalloc", yi_med), ("system", "system", sys_med)] {
        bench_line(
            suite,
            alloc,
            &[
                ("size", size.to_string()),
                ("align", align.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(value)),
                ("stat", "median".into()),
                ("impl", impl_name.into()),
                ("stats_enabled", stats_on.to_string()),
            ],
        );
    }
    vec![
        format!("{size}/{align}"),
        fmt3(yi_raw[0]),
        fmt3(yi_raw[1]),
        fmt3(yi_raw[2]),
        fmt3(yi_med),
        fmt3(sys_raw[0]),
        fmt3(sys_raw[1]),
        fmt3(sys_raw[2]),
        fmt3(sys_med),
    ]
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
    let stats_on = cfg!(feature = "stats");
    println!("# suite=micro alloc={route} stats_enabled={stats_on} iters={iters} rounds={ROUNDS}");
    println!(
        "# method: non-inlined black-boxed alloc+dealloc pair (align=16 standard); A/B alternating"
    );

    let mut rows = Vec::new();
    for &size in &SIZES {
        rows.push(run_pair("micro", route, stats_on, iters, size, 16));
    }
    let mut oa_rows = Vec::new();
    for &(size, align) in &[(64usize, 64usize), (1024, 1024)] {
        oa_rows.push(run_pair(
            "micro_aligned",
            route,
            stats_on,
            iters,
            size,
            align,
        ));
    }

    println!();
    println!("# standard align=16 ns/op per alloc+free pair (lower is better)");
    common::table(
        &[
            "size/align",
            "yi_r1",
            "yi_r2",
            "yi_r3",
            "yi_med",
            "sys_r1",
            "sys_r2",
            "sys_r3",
            "sys_med",
        ],
        &rows,
    );
    println!();
    println!("# over-aligned ns/op per alloc+free pair (System routes via posix_memalign)");
    common::table(
        &[
            "size/align",
            "yi_r1",
            "yi_r2",
            "yi_r3",
            "yi_med",
            "sys_r1",
            "sys_r2",
            "sys_r3",
            "sys_med",
        ],
        &oa_rows,
    );
}
