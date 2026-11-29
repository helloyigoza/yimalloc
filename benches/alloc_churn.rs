//! Single-thread alloc/free churn: 256 live slots, sizes 16..1024.
//! yimalloc vs System are interleaved round-by-round to control clock drift.
//!
//! `cargo bench --bench alloc_churn` (full) or `YIMALLOC_BENCH_OPS_SCALE=0.01
//! cargo bench --bench alloc_churn` (quick).

mod common;

use common::{
    alloc_name, bench_line, fmt3, median_f64, mops, scaled_ops, sys_alloc, sys_dealloc, table,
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
        let align = 16usize;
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

        let yi_med = median_f64(yi_rounds.clone());
        let sys_med = median_f64(sys_rounds.clone());
        bench_line(
            "alloc_churn",
            route,
            &[
                ("size", size.to_string()),
                ("align", align.to_string()),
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
                ("align", align.to_string()),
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
    println!(
        "# standard alignment (align = 16 B) ns/op (lower is better); ratio = yimalloc/system"
    );
    table(&headers, &rows);
    println!();

    // Dedicated over-aligned section (align > 16 hits classical natural alignment vs System posix_memalign).
    const OVER_ALIGNED: [(usize, usize); 3] = [(64, 64), (256, 256), (1024, 1024)];
    let mut oa_rows: Vec<Vec<String>> = Vec::new();
    for &(size, align) in &OVER_ALIGNED {
        let mut yi_rounds = Vec::new();
        let mut sys_rounds = Vec::new();
        for _ in 0..ROUNDS {
            yi_rounds.push(bench_round(size, align, ops, false));
            sys_rounds.push(bench_round(size, align, ops, true));
        }
        let yi_med = median_f64(yi_rounds);
        let sys_med = median_f64(sys_rounds);
        bench_line(
            "alloc_churn_aligned",
            route,
            &[
                ("size", size.to_string()),
                ("align", align.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(yi_med)),
                ("mops", fmt3(mops(yi_med))),
                ("stat", "median".into()),
            ],
        );
        bench_line(
            "alloc_churn_aligned",
            "system",
            &[
                ("size", size.to_string()),
                ("align", align.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(sys_med)),
                ("mops", fmt3(mops(sys_med))),
                ("stat", "median".into()),
            ],
        );
        oa_rows.push(vec![
            size.to_string(),
            align.to_string(),
            fmt3(yi_med),
            fmt3(mops(yi_med)),
            fmt3(sys_med),
            fmt3(mops(sys_med)),
        ]);
    }
    println!("# over-aligned churn (align = size, System routes via posix_memalign)");
    table(
        &[
            "size",
            "align",
            "yi_ns/op",
            "yi_Mops/s",
            "sys_ns/op",
            "sys_Mops/s",
        ],
        &oa_rows,
    );
}

#[inline(never)]
fn yi_alloc(size: usize, align: usize) -> *mut u8 {
    yimalloc::benchmark_alloc(std::hint::black_box(size), std::hint::black_box(align))
}

#[inline(never)]
unsafe fn yi_dealloc(p: *mut u8, size: usize, align: usize) {
    // SAFETY: forwarded caller contract.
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
    // SAFETY: forwarded caller contract.
    unsafe { sys_alloc(std::hint::black_box(size), std::hint::black_box(align)) }
}

#[inline(never)]
unsafe fn sys_dealloc_ni(p: *mut u8, size: usize, align: usize) {
    // SAFETY: forwarded caller contract.
    unsafe {
        sys_dealloc(
            std::hint::black_box(p),
            std::hint::black_box(size),
            std::hint::black_box(align),
        );
    }
}

/// One allocation/deallocation round cycling `LIVE` (256) live slots; returns ns/op.
/// `system` selects the std::alloc::System baseline instead of yimalloc's internal instance.
fn bench_round(size: usize, align: usize, ops: usize, system: bool) -> f64 {
    let mut slots: Vec<*mut u8> = Vec::with_capacity(LIVE);
    for _ in 0..LIVE {
        let p = if system {
            // SAFETY: non-zero size, power-of-two align, freed after timed loop.
            unsafe { sys_alloc_ni(size, align) }
        } else {
            yi_alloc(size, align)
        };
        assert!(!p.is_null(), "pre-fill allocation failed");
        // SAFETY: block has at least `size` writable bytes.
        unsafe { std::ptr::write_volatile(p, size as u8) };
        slots.push(p);
    }
    let mut idx = 0usize;
    let ns = if system {
        common::time_ops("system", ops as u64, || unsafe {
            let p = std::hint::black_box(sys_alloc_ni(size, align));
            assert!(!p.is_null(), "System allocation failed");
            std::ptr::write_volatile(p, size as u8);
            let old = slots[idx];
            slots[idx] = p;
            idx = (idx + 1) & (LIVE - 1);
            sys_dealloc_ni(old, size, align);
        })
    } else {
        common::time_ops("yimalloc", ops as u64, || unsafe {
            let p = std::hint::black_box(yi_alloc(size, align));
            assert!(!p.is_null(), "yimalloc allocation failed");
            std::ptr::write_volatile(p, size as u8);
            let old = slots[idx];
            slots[idx] = p;
            idx = (idx + 1) & (LIVE - 1);
            yi_dealloc(old, size, align);
        })
    };
    for p in slots {
        if system {
            // SAFETY: pointer allocated above with (size, align).
            unsafe { sys_dealloc_ni(p, size, align) };
        } else {
            // SAFETY: pointer allocated above with (size, align).
            unsafe { yi_dealloc(p, size, align) };
        }
    }
    ns
}
