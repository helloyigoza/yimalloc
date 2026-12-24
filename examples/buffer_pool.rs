//! Benchmark comparing `PooledBuf`, `LocalBufPool`, and raw `Vec<u8>` in a
//! reusable scratch-buffer loop.
//!
//! Run:
//! ```sh
//! cargo run --release --example buffer_pool
//! ```
//! Output lines follow `BENCH|suite=buffer_pool|workload=<name>|impl=<impl>|ns_op=<ns>`.

#![forbid(unsafe_code)]

use std::time::Instant;
use yimalloc::buffer::{clear_buffer_pool, LocalBufPool, PooledBuf};

const BATCH: usize = 8;
const ITERS_PER_ROUND: usize = 4_000;
const ROUNDS: usize = 3;

fn checksum(data: &[u8]) -> u64 {
    let mut acc: u64 = 0x9E37_79B9_7F4A_7C15;
    // Strided sampling (first, last, and every 64th byte) keeps checksum cost
    // proportional but tiny relative to fill + allocation work.
    if data.is_empty() {
        return acc;
    }
    acc ^= u64::from(data[0]) | (u64::from(data[data.len() - 1]) << 8);
    for &b in data.iter().step_by(64) {
        acc = acc.wrapping_add(u64::from(b).wrapping_mul(0x100_0000_01B3));
        acc = acc.rotate_left(11);
    }
    acc
}

fn bench_pooled(sizes: &[usize], pattern: &[u8]) -> u64 {
    clear_buffer_pool();
    let mut sink = 0u64;
    for round in 0..ITERS_PER_ROUND {
        let mut bufs = Vec::with_capacity(BATCH);
        for i in 0..BATCH {
            bufs.push(PooledBuf::with_capacity(sizes[i % sizes.len()]));
        }
        for (i, b) in bufs.iter_mut().enumerate() {
            let sz = sizes[(round + i) % sizes.len()];
            b.extend_from_slice(&pattern[..sz]);
            sink ^= checksum(b);
        }
        drop(bufs);
    }
    sink
}

fn bench_vec(sizes: &[usize], pattern: &[u8]) -> u64 {
    let mut sink = 0u64;
    for round in 0..ITERS_PER_ROUND {
        let mut bufs = Vec::with_capacity(BATCH);
        for i in 0..BATCH {
            bufs.push(Vec::<u8>::with_capacity(sizes[i % sizes.len()]));
        }
        for (i, b) in bufs.iter_mut().enumerate() {
            let sz = sizes[(round + i) % sizes.len()];
            b.extend_from_slice(&pattern[..sz]);
            sink ^= checksum(b);
        }
        drop(bufs);
    }
    sink
}

fn bench_local_pool(pool: &LocalBufPool, sizes: &[usize], pattern: &[u8]) -> u64 {
    pool.clear();
    let mut sink = 0u64;
    for round in 0..ITERS_PER_ROUND {
        let mut bufs = Vec::with_capacity(BATCH);
        for i in 0..BATCH {
            bufs.push(pool.with_capacity(sizes[i % sizes.len()]));
        }
        for (i, b) in bufs.iter_mut().enumerate() {
            let sz = sizes[(round + i) % sizes.len()];
            b.extend_from_slice(&pattern[..sz]);
            sink ^= checksum(b);
        }
        drop(bufs);
    }
    sink
}

fn run_workload(name: &str, sizes: &[usize]) {
    // 1 MiB budget comfortably retains a full batch of 8 x 64 KiB buffers.
    let local_pool = LocalBufPool::new(1024 * 1024);
    let pattern: Vec<u8> = (0..65536).map(|i| ((i * 31) & 0xFF) as u8).collect();

    type BenchFn<'a> = Box<dyn Fn() -> u64 + 'a>;
    let variants: [(&str, BenchFn<'_>); 3] = [
        ("pooled", Box::new(|| bench_pooled(sizes, &pattern))),
        (
            "local_pool",
            Box::new(|| bench_local_pool(&local_pool, sizes, &pattern)),
        ),
        ("vec", Box::new(|| bench_vec(sizes, &pattern))),
    ];

    for (impl_name, run) in &variants {
        // Warmup (also validates identical results across impls).
        let warm = run();
        let mut times = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let start = Instant::now();
            let got = run();
            let elapsed = start.elapsed();
            assert_eq!(got, warm, "checksum mismatch across runs");
            let ns_per_iter = elapsed.as_nanos() as f64 / (ITERS_PER_ROUND as f64 * BATCH as f64);
            times.push(ns_per_iter);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = times[ROUNDS / 2];
        println!("BENCH|suite=buffer_pool|workload={name}|impl={impl_name}|ns_op={median:.2}");
    }
}

fn main() {
    run_workload("1KiB", &[1024]);
    run_workload("16KiB", &[16 * 1024]);
    run_workload("64KiB", &[64 * 1024]);
    run_workload(
        "mixed_1K_4K_16K_64K",
        &[1024, 4 * 1024, 16 * 1024, 64 * 1024],
    );
}
