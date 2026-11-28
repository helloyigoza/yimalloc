//! Large allocation/free churn: 64 KiB, 256 KiB, 1 MiB, 8 MiB.
//! yimalloc internal instance vs std::alloc::System, interleaved rounds.

mod common;

use common::{
    alloc_name, bench_line, fmt3, median, mops, scaled_ops, sys_alloc, sys_dealloc, table,
};

const SIZES: [usize; 4] = [64 * 1024, 256 * 1024, 1024 * 1024, 8 * 1024 * 1024];
const DEFAULT_OPS: usize = 20_000;
const ROUNDS: usize = 3;

fn main() {
    let ops = scaled_ops(DEFAULT_OPS);
    let route = alloc_name();
    println!("# suite=large alloc={route} ops={ops} rounds={ROUNDS}");
    println!(
        "# method: touch first byte of every block; interleaved A/B rounds, median of {ROUNDS}"
    );
    let mut rows = Vec::new();

    for &size in &SIZES {
        let mut yi_r = Vec::new();
        let mut sys_r = Vec::new();
        for round_idx in 0..ROUNDS {
            let yi = one_round(size, ops, false);
            let sys = one_round(size, ops, true);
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
        let yi = median(yi_r.clone());
        let sys = median(sys_r.clone());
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

    // Rotating multi-live-block workload exceeding LargeCache's 16-slot / 16 MiB cap.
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
    let mix_yi = median(mix_yi_r);
    let mix_sys = median(mix_sys_r);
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

fn one_round(size: usize, ops: usize, system: bool) -> f64 {
    common::time_ops("large", ops as u64, || {
        let p = if system {
            // SAFETY: valid layout, deallocated immediately below.
            unsafe { sys_alloc(size, 16) }
        } else {
            // SAFETY: matching dealloc below; 8 MiB uses the crate's big path.
            yimalloc::benchmark_alloc(size, 16)
        };
        assert!(!p.is_null(), "large allocation failed");
        // SAFETY: allocation has at least `size` writable bytes; first byte touched.
        unsafe { std::ptr::write_volatile(p, 0x11) };
        if system {
            // SAFETY: pointer from sys_alloc(size,16).
            unsafe { sys_dealloc(p, size, 16) };
        } else {
            // SAFETY: pointer from benchmark_alloc(size,16).
            unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
        }
    })
}

fn mixed_live_round(ops: usize, system: bool) -> f64 {
    const MIX_SIZES: [usize; 8] = [
        64 * 1024,
        128 * 1024,
        256 * 1024,
        512 * 1024,
        1024 * 1024,
        2 * 1024 * 1024,
        4 * 1024 * 1024,
        8 * 1024 * 1024,
    ];
    const LIVE: usize = 32;
    let mut slots: Vec<(*mut u8, usize)> = Vec::with_capacity(LIVE);
    for i in 0..LIVE {
        let size = MIX_SIZES[i % MIX_SIZES.len()];
        let p = if system {
            unsafe { sys_alloc(size, 16) }
        } else {
            yimalloc::benchmark_alloc(size, 16)
        };
        assert!(!p.is_null(), "large mixed pre-fill failed");
        unsafe { std::ptr::write_volatile(p, 0x22) };
        slots.push((p, size));
    }
    let mut idx = 0usize;
    let mut size_step = 0usize;
    let ns = common::time_ops("large_mixed_live", ops as u64, || {
        let new_size = MIX_SIZES[size_step % MIX_SIZES.len()];
        size_step += 1;
        let p = if system {
            unsafe { sys_alloc(new_size, 16) }
        } else {
            yimalloc::benchmark_alloc(new_size, 16)
        };
        assert!(!p.is_null(), "large mixed allocation failed");
        unsafe { std::ptr::write_volatile(p, 0x22) };
        let (old_p, old_size) = slots[idx];
        slots[idx] = (p, new_size);
        idx = (idx + 1) % LIVE;
        if system {
            unsafe { sys_dealloc(old_p, old_size, 16) };
        } else {
            // SAFETY: `old_p` came from `benchmark_alloc(old_size, 16)`.
            unsafe { yimalloc::benchmark_dealloc(old_p, old_size, 16) };
        }
    });
    for (p, size) in slots {
        if system {
            unsafe { sys_dealloc(p, size, 16) };
        } else {
            unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
        }
    }
    ns
}
