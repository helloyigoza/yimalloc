//! Per-operation latency sampling: single-thread 64 B and 1024 B churn.
//! Collects >= 100_000 samples per size and reports p50/p99/p999/p9999/max
//! in ns and microseconds.

mod common;

use common::{alloc_name, bench_line, scaled_ops, sys_alloc, sys_dealloc, table, LatencySampler};

const DEFAULT_SAMPLES: usize = 100_000;
const SIZES: [usize; 2] = [64, 1024];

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

fn main() {
    let samples = scaled_ops(DEFAULT_SAMPLES);
    let warmup = (samples / 10).clamp(1, 10_000);
    let route = alloc_name();
    println!("# suite=latency alloc={route} samples={samples} warmup={warmup} sizes=64,1024");
    println!(
        "# method: warmed per-op Instant around alloc+volatile-write+dealloc (includes ~15-20 ns Instant overhead / 10 ns timer quantization); nearest-rank percentiles"
    );
    let mut rows = Vec::new();

    for &size in &SIZES {
        for (label, system) in [("yimalloc", false), ("system", true)] {
            for _ in 0..warmup {
                if system {
                    let p = unsafe { sys_alloc_ni(size, 16) };
                    assert!(!p.is_null(), "warmup allocation failed");
                    unsafe { std::ptr::write_volatile(p, 0x5a) };
                    unsafe { sys_dealloc_ni(p, size, 16) };
                } else {
                    let p = yi_alloc_ni(size, 16);
                    assert!(!p.is_null(), "warmup allocation failed");
                    unsafe { std::ptr::write_volatile(p, 0x5a) };
                    unsafe { yi_dealloc_ni(p, size, 16) };
                }
            }
            let mut sampler = LatencySampler::new(samples);
            for _ in 0..samples {
                let start = std::time::Instant::now();
                if system {
                    // SAFETY: valid non-zero layout; freed immediately below.
                    let p = unsafe { sys_alloc_ni(size, 16) };
                    assert!(!p.is_null(), "allocation failed");
                    // SAFETY: block has >= size writable bytes.
                    unsafe { std::ptr::write_volatile(p, 0x5a) };
                    // SAFETY: pointer from sys_alloc(size,16).
                    unsafe { sys_dealloc_ni(p, size, 16) };
                } else {
                    // SAFETY: matching dealloc below; size <= 65536.
                    let p = yi_alloc_ni(size, 16);
                    assert!(!p.is_null(), "allocation failed");
                    // SAFETY: block has >= size writable bytes.
                    unsafe { std::ptr::write_volatile(p, 0x5a) };
                    // SAFETY: pointer from benchmark_alloc(size,16).
                    unsafe { yi_dealloc_ni(p, size, 16) };
                }
                sampler.push_ns(start.elapsed().as_nanos() as u64);
            }
            let ps = sampler.percentiles();
            for (i, (_p, ns)) in ps.iter().enumerate() {
                let metric_label = match i {
                    0 => "p50",
                    1 => "p99",
                    2 => "p999",
                    _ => "p9999",
                };
                bench_line(
                    "latency",
                    if system { "system" } else { route },
                    &[
                        ("size", size.to_string()),
                        ("metric", metric_label.into()),
                        ("value_ns", ns.to_string()),
                        ("value_us", format!("{:.3}", *ns as f64 / 1000.0)),
                    ],
                );
            }
            bench_line(
                "latency",
                if system { "system" } else { route },
                &[
                    ("size", size.to_string()),
                    ("metric", "max".into()),
                    ("value_ns", sampler.max().to_string()),
                    ("value_us", format!("{:.3}", sampler.max() as f64 / 1000.0)),
                    ("samples", sampler.len().to_string()),
                ],
            );
            rows.push(vec![
                size.to_string(),
                label.into(),
                ps[0].1.to_string(),
                ps[1].1.to_string(),
                ps[2].1.to_string(),
                ps[3].1.to_string(),
                sampler.max().to_string(),
            ]);
        }
    }
    println!();
    println!("# latency in ns (N=nearest-rank percentile, max = worst observed sample)");
    table(
        &[
            "size_B", "alloc", "p50_ns", "p99_ns", "p999_ns", "p9999_ns", "max_ns",
        ],
        &rows,
    );
}
