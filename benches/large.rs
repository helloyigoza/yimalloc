//! Large allocation/free churn: 64 KiB, 256 KiB, 1 MiB, 8 MiB.
//! yimalloc internal instance vs std::alloc::System, interleaved rounds.

mod common;

use common::{
    alloc_name, bench_line, fmt3, median_f64, mops, scaled_ops, sys_alloc, sys_dealloc, table,
};

const SIZES: [usize; 4] = [64 * 1024, 256 * 1024, 1024 * 1024, 8 * 1024 * 1024];
const DEFAULT_OPS: usize = 20_000;
const ROUNDS: usize = 3;

fn main() {
    let ops = scaled_ops(DEFAULT_OPS);
    let route = alloc_name();
    println!("# suite=large alloc={route} ops={ops} rounds={ROUNDS}");
    println!(
        "# method: touch every 4 KiB page of every block; interleaved A/B rounds, median of {ROUNDS}"
    );
    let mut rows = Vec::new();

    for &size in &SIZES {
        let size_ops = if size >= 4 * 1024 * 1024 {
            ops.min(400)
        } else if size >= 1024 * 1024 {
            ops.min(10_000)
        } else {
            ops
        };
        let mut yi_r = Vec::new();
        let mut sys_r = Vec::new();
        for round_idx in 0..ROUNDS {
            let yi = one_round(size, size_ops, false);
            let sys = one_round(size, size_ops, true);
            yi_r.push(yi);
            sys_r.push(sys);
            bench_line(
                "large",
                route,
                &[
                    ("size", size.to_string()),
                    ("round", (round_idx + 1).to_string()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(yi)),
                ],
            );
            bench_line(
                "large",
                "system",
                &[
                    ("size", size.to_string()),
                    ("round", (round_idx + 1).to_string()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(sys)),
                ],
            );
        }
        let yi = median_f64(yi_r.clone());
        let sys = median_f64(sys_r.clone());
        bench_line(
            "large",
            route,
            &[
                ("size", size.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(yi)),
                ("mops", fmt3(mops(yi))),
                ("stat", "median".into()),
            ],
        );
        bench_line(
            "large",
            "system",
            &[
                ("size", size.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(sys)),
                ("mops", fmt3(mops(sys))),
                ("stat", "median".into()),
            ],
        );
        rows.push(vec![size.to_string(), fmt3(yi), fmt3(yi / sys), fmt3(sys)]);
    }

    // Rotating multi-live-block workload exceeding Tcache.large's 8-slot /
    // 1 MiB per-thread budget; cross-size requests exercise LARGE_BINS_ARR /
    // LargeSegmentPool (<=1 MiB) and HugeCache (1..8 MiB).
    let mut mix_yi_r = Vec::new();
    let mut mix_sys_r = Vec::new();
    let mix_ops = ops.min(4_000);
    for round_idx in 0..ROUNDS {
        let yi = mixed_live_round(mix_ops, false);
        let sys = mixed_live_round(mix_ops, true);
        mix_yi_r.push(yi);
        mix_sys_r.push(sys);
        bench_line(
            "large",
            route,
            &[
                ("pattern", "mixed_live_32".into()),
                ("round", (round_idx + 1).to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(yi)),
            ],
        );
        bench_line(
            "large",
            "system",
            &[
                ("pattern", "mixed_live_32".into()),
                ("round", (round_idx + 1).to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(sys)),
            ],
        );
    }
    let mix_yi = median_f64(mix_yi_r);
    let mix_sys = median_f64(mix_sys_r);
    bench_line(
        "large",
        route,
        &[
            ("pattern", "mixed_live_32".into()),
            ("metric", "ns_per_op".into()),
            ("value", fmt3(mix_yi)),
            ("mops", fmt3(mops(mix_yi))),
            ("stat", "median".into()),
        ],
    );
    bench_line(
        "large",
        "system",
        &[
            ("pattern", "mixed_live_32".into()),
            ("metric", "ns_per_op".into()),
            ("value", fmt3(mix_sys)),
            ("mops", fmt3(mops(mix_sys))),
            ("stat", "median".into()),
        ],
    );
    rows.push(vec![
        "mixed_live_32".into(),
        fmt3(mix_yi),
        fmt3(mix_yi / mix_sys),
        fmt3(mix_sys),
    ]);

    println!();
    println!("# ns/op (lower is better); ratio = yimalloc/system");
    table(&["size_B", "yi_ns/op", "ratio", "sys_ns/op"], &rows);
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

#[inline]
unsafe fn touch_pages(p: *mut u8, size: usize, val: u8) {
    let mut off = 0usize;
    while off < size {
        // SAFETY: `off < size`, inside the allocated block.
        unsafe { std::ptr::write_volatile(p.add(off), val) };
        off += 4096;
    }
    if size > 0 {
        unsafe { std::ptr::write_volatile(p.add(size - 1), val) };
    }
}

fn one_round(size: usize, ops: usize, system: bool) -> f64 {
    common::time_ops("large", ops as u64, || {
        let p = if system {
            // SAFETY: valid layout, deallocated immediately below.
            unsafe { sys_alloc_ni(size, 16) }
        } else {
            // SAFETY: matching dealloc below; > cached threshold bypasses Tcache.large.
            yi_alloc_ni(size, 16)
        };
        assert!(!p.is_null(), "large allocation failed");
        // SAFETY: allocation has at least `size` writable bytes; touch every 4 KiB page.
        unsafe { touch_pages(p, size, 0x11) };
        if system {
            // SAFETY: pointer from sys_alloc(size,16).
            unsafe { sys_dealloc_ni(p, size, 16) };
        } else {
            // SAFETY: pointer from benchmark_alloc(size,16).
            unsafe { yi_dealloc_ni(p, size, 16) };
        }
    })
}

fn mixed_live_round(ops: usize, system: bool) -> f64 {
    // 24 distinct sizes spanning 128 KiB..1600 KiB (~20.25 MiB across distinct sizes)
    // with decoupled slot-eviction vs size selection so requests exceed both Tcache.large
    // and lockstep FIFO hits, forcing real LargeBins/LargePool/mmap churn.
    const DISTINCT: usize = 24;
    const LIVE: usize = 32;
    let size_of_k = |k: usize| -> usize { (128 + (k % DISTINCT) * 64) * 1024 };

    let mut slots: Vec<(*mut u8, usize)> = Vec::with_capacity(LIVE);
    for i in 0..LIVE {
        let size = size_of_k((i * 5) % DISTINCT);
        let p = if system {
            unsafe { sys_alloc_ni(size, 16) }
        } else {
            yi_alloc_ni(size, 16)
        };
        assert!(!p.is_null(), "large mixed pre-fill failed");
        unsafe { touch_pages(p, size, 0x22) };
        slots.push((p, size));
    }
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let ns = common::time_ops("large_mixed_live", ops as u64, || {
        rng = rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let new_size = size_of_k((rng >> 32) as usize % DISTINCT);
        let slot_idx = (rng >> 16) as usize % LIVE;
        let p = if system {
            unsafe { sys_alloc_ni(new_size, 16) }
        } else {
            yi_alloc_ni(new_size, 16)
        };
        assert!(!p.is_null(), "large mixed allocation failed");
        unsafe { touch_pages(p, new_size, 0x22) };
        let (old_p, old_size) = slots[slot_idx];
        slots[slot_idx] = (p, new_size);
        if system {
            unsafe { sys_dealloc_ni(old_p, old_size, 16) };
        } else {
            // SAFETY: `old_p` came from `benchmark_alloc(old_size, 16)`.
            unsafe { yi_dealloc_ni(old_p, old_size, 16) };
        }
    });
    for (p, size) in slots {
        if system {
            unsafe { sys_dealloc_ni(p, size, 16) };
        } else {
            unsafe { yi_dealloc_ni(p, size, 16) };
        }
    }
    ns
}
