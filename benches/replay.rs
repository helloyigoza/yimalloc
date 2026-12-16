//! Deterministic replay workloads modelled on the two target app shapes.
//!
//! Suites (all deterministic LCG size/pattern sequences):
//! * `small_churn`  - 16..=256 B alloc/free churn over a 256-slot live set.
//! * `medium_churn` - 1 KiB..=64 KiB alloc/free churn over a 64-slot live set.
//! * `cross_thread` - producer allocates small/medium blocks, a worker thread
//!   verifies and frees them (cross-thread handoff).
//! * `snapshot_5m`  - 5 MiB buffer allocation, sampled page touch, and free
//!   with one previous buffer retained live (double-buffer snapshot churn).
//!
//! Runtime scaling: `YIMALLOC_REPLAY_SCALE` takes precedence; otherwise the
//! shared `YIMALLOC_BENCH_OPS_SCALE` knob applies. `YIMALLOC_BENCH_OPS`
//! overrides every workload's op count when set.
//!
//! Usage: `cargo bench --bench replay`
//!        `YIMALLOC_BENCH_OPS_SCALE=0.01 cargo bench --bench replay`

mod common;

use common::{alloc_name, bench_line, fmt3, mops, ops_override, ops_scale, table, Lcg};
use std::hint::black_box;
use std::sync::mpsc;
use std::time::Instant;

const SMALL_OPS: usize = 50_000;
const SMALL_LIVE: usize = 256;
const MEDIUM_OPS: usize = 20_000;
const MEDIUM_LIVE: usize = 64;
const CROSS_PAIRS: usize = 20_000;
const CROSS_CHUNK: usize = 32;
const SNAPSHOT_OPS: usize = 64;
const SNAPSHOT_BYTES: usize = 5 * 1024 * 1024;
const PAGE_STRIDE: usize = 4096;

fn scale_for(default_ops: usize) -> usize {
    if let Some(n) = ops_override() {
        return n;
    }
    let scale = match std::env::var("YIMALLOC_REPLAY_SCALE") {
        Ok(s) => s.parse::<f64>().unwrap_or(1.0).max(0.000001),
        Err(_) => ops_scale(),
    };
    ((default_ops as f64) * scale).round().max(1.0) as usize
}

struct Row {
    workload: &'static str,
    ops: usize,
    ns_per_op: f64,
    checksum: u64,
}

fn report(route: &str, row: &Row) -> Vec<String> {
    let ns = row.ns_per_op;
    bench_line(
        "replay",
        route,
        &[
            ("workload", row.workload.into()),
            ("ops", row.ops.to_string()),
            ("metric", "ns_per_op".into()),
            ("value", fmt3(ns)),
            ("mops", fmt3(mops(ns))),
            ("checksum", format!("{:016x}", row.checksum)),
            ("impl", "yimalloc".into()),
        ],
    );
    vec![
        row.workload.into(),
        row.ops.to_string(),
        fmt3(ns),
        fmt3(mops(ns)),
        format!("{:016x}", row.checksum),
    ]
}

fn small_churn(ops: usize) -> Row {
    let mut rng = Lcg::new(0x534D_414C_4C43_4855);
    let live_len = SMALL_LIVE.min(ops.max(1));
    let mut slots: Vec<Option<(usize, usize, u8)>> = vec![None; live_len];
    let mut checksum = 0u64;

    let start = Instant::now();
    for i in 0..ops {
        let idx = rng.below(live_len);
        if let Some((ptr, size, tag)) = slots[idx].take() {
            let first = unsafe { *(ptr as *const u8) };
            let last = unsafe { *((ptr + size - 1) as *const u8) };
            assert_eq!(first, tag, "small_churn first-byte corruption");
            assert_eq!(last, tag ^ 0x5A, "small_churn last-byte corruption");
            unsafe { yimalloc::benchmark_dealloc(ptr as *mut u8, size, 16) };
            checksum = checksum.rotate_left(5) ^ (size as u64) ^ (tag as u64);
        } else {
            let size = 16 + rng.below(16) * 16;
            let p = yimalloc::benchmark_alloc(black_box(size), 16);
            assert!(!p.is_null(), "small_churn alloc failed");
            let ptr = p as usize;
            let tag = ((i as u8) | 1) ^ (idx as u8);
            unsafe {
                *(ptr as *mut u8) = tag;
                *((ptr + size - 1) as *mut u8) = tag ^ 0x5A;
            }
            slots[idx] = Some((ptr, size, tag));
            checksum = checksum.rotate_left(7) ^ ((size as u64) << 8);
        }
    }
    for slot in slots.iter_mut() {
        if let Some((ptr, size, _tag)) = slot.take() {
            unsafe { yimalloc::benchmark_dealloc(ptr as *mut u8, size, 16) };
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    Row {
        workload: "small_churn",
        ops,
        ns_per_op: elapsed * 1e9 / ops as f64,
        checksum,
    }
}

fn medium_churn(ops: usize) -> Row {
    let mut rng = Lcg::new(0x4D45_4449_554D_4348);
    let live_len = MEDIUM_LIVE.min(ops.max(1));
    let mut slots: Vec<Option<(usize, usize, u8)>> = vec![None; live_len];
    let mut checksum = 0u64;

    let start = Instant::now();
    for i in 0..ops {
        let idx = rng.below(live_len);
        if let Some((ptr, size, tag)) = slots[idx].take() {
            let first = unsafe { *(ptr as *const u8) };
            let last = unsafe { *((ptr + size - 1) as *const u8) };
            assert_eq!(first, tag, "medium_churn first-byte corruption");
            assert_eq!(last, tag ^ 0xA5, "medium_churn last-byte corruption");
            unsafe { yimalloc::benchmark_dealloc(ptr as *mut u8, size, 16) };
            checksum = checksum.rotate_left(3) ^ (size as u64) ^ (tag as u64);
        } else {
            // 1 KiB ..= 64 KiB inclusive.
            let size = 1024 + rng.below(64 * 1024 - 1024 + 1);
            let p = yimalloc::benchmark_alloc(black_box(size), 16);
            assert!(!p.is_null(), "medium_churn alloc failed");
            let ptr = p as usize;
            let tag = ((i as u8) | 1).wrapping_mul(3) ^ (idx as u8);
            unsafe {
                *(ptr as *mut u8) = tag;
                *((ptr + size - 1) as *mut u8) = tag ^ 0xA5;
            }
            slots[idx] = Some((ptr, size, tag));
            checksum = checksum.rotate_left(11) ^ (size as u64);
        }
    }
    for slot in slots.iter_mut() {
        if let Some((ptr, size, _tag)) = slot.take() {
            unsafe { yimalloc::benchmark_dealloc(ptr as *mut u8, size, 16) };
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    Row {
        workload: "medium_churn",
        ops,
        ns_per_op: elapsed * 1e9 / ops as f64,
        checksum,
    }
}

fn cross_thread_handoff(pairs: usize) -> Row {
    let (tx, rx) = mpsc::channel::<Vec<(usize, usize, u8)>>();
    let (ack_tx, ack_rx) = mpsc::channel::<u64>();
    let worker = std::thread::spawn(move || {
        let mut checksum = 0u64;
        while let Ok(chunk) = rx.recv() {
            for (ptr, size, tag) in chunk {
                let first = unsafe { *(ptr as *const u8) };
                let last = unsafe { *((ptr + size - 1) as *const u8) };
                assert_eq!(first, tag, "cross_thread first-byte corruption");
                assert_eq!(last, tag ^ 0x3C, "cross_thread last-byte corruption");
                unsafe { yimalloc::benchmark_dealloc(ptr as *mut u8, size, 16) };
                checksum = checksum.rotate_left(5) ^ (size as u64) ^ (tag as u64);
            }
        }
        let _ = ack_tx.send(checksum);
    });

    let mut rng = Lcg::new(0x4352_4F53_5354_4852);
    let start = Instant::now();
    let mut sent = 0usize;
    while sent < pairs {
        let n = CROSS_CHUNK.min(pairs - sent);
        let mut chunk = Vec::with_capacity(n);
        for _ in 0..n {
            let size = 16 + rng.below(64) * 8; // 16..=520 B
            let p = yimalloc::benchmark_alloc(black_box(size), 16);
            assert!(!p.is_null(), "cross_thread alloc failed");
            let ptr = p as usize;
            let tag = ((sent as u8) | 1).wrapping_mul(5) ^ (size as u8);
            unsafe {
                *(ptr as *mut u8) = tag;
                *((ptr + size - 1) as *mut u8) = tag ^ 0x3C;
            }
            chunk.push((ptr, size, tag));
            sent += 1;
        }
        tx.send(chunk).expect("worker channel closed");
    }
    drop(tx);
    let checksum = ack_rx.recv().expect("worker did not finish");
    worker.join().expect("worker panicked");
    let elapsed = start.elapsed().as_secs_f64();
    Row {
        workload: "cross_thread",
        ops: pairs,
        ns_per_op: elapsed * 1e9 / pairs as f64,
        checksum,
    }
}

fn snapshot_5m(ops: usize) -> Row {
    let mut checksum = 0u64;
    let mut prev: Option<usize> = None;
    let size = SNAPSHOT_BYTES;

    let start = Instant::now();
    for i in 0..ops {
        let p = yimalloc::benchmark_alloc(black_box(size), 16);
        assert!(!p.is_null(), "snapshot_5m alloc failed");
        let ptr = p as usize;
        let fill = (i as u8).wrapping_mul(37).wrapping_add(1);
        let mut off = 0usize;
        while off < size {
            unsafe { *((ptr + off) as *mut u8) = fill };
            off += PAGE_STRIDE;
        }
        checksum = checksum.rotate_left(3) ^ (fill as u64) ^ (size as u64);
        if let Some(old) = prev.take() {
            unsafe { yimalloc::benchmark_dealloc(old as *mut u8, size, 16) };
        }
        prev = Some(ptr);
    }
    if let Some(old) = prev.take() {
        unsafe { yimalloc::benchmark_dealloc(old as *mut u8, size, 16) };
    }
    let elapsed = start.elapsed().as_secs_f64();
    Row {
        workload: "snapshot_5m",
        ops,
        ns_per_op: elapsed * 1e9 / ops as f64,
        checksum,
    }
}

fn main() {
    let route = alloc_name();
    let small_ops = scale_for(SMALL_OPS);
    let medium_ops = scale_for(MEDIUM_OPS);
    let cross_ops = scale_for(CROSS_PAIRS);
    let snapshot_ops = scale_for(SNAPSHOT_OPS);
    println!(
        "# suite=replay alloc={route} small_ops={small_ops} medium_ops={medium_ops} cross_ops={cross_ops} snapshot_ops={snapshot_ops}"
    );
    println!(
        "# method: deterministic LCG workloads; YIMALLOC_REPLAY_SCALE overrides YIMALLOC_BENCH_OPS_SCALE; YIMALLOC_BENCH_OPS overrides op counts"
    );

    let rows = [
        small_churn(small_ops),
        medium_churn(medium_ops),
        cross_thread_handoff(cross_ops),
        snapshot_5m(snapshot_ops),
    ];
    let mut table_rows = Vec::with_capacity(rows.len());
    for row in &rows {
        table_rows.push(report(route, row));
    }

    println!();
    println!(
        "# replay ns/op (lower is better); BENCH| lines above are the parseable source of truth"
    );
    table(
        &["workload", "ops", "ns/op", "mops", "checksum"],
        &table_rows,
    );
}
