//! Per-operation latency sampling.
//!
//! Two modes per size class:
//! * `hot`: allocate + touch + free a single 64 B / 1024 B block, which stays in
//!   the per-thread cache — the original measurement.
//! * `slow`/`refill`: cycle through many distinct blocks across a range of size
//!   classes, periodically freeing a burst so the per-thread cache drains and
//!   the next allocations have to refill from CENTRAL / the shared path. This is
//!   the latency a caller sees outside the Tcache-hot steady state.
//!
//! Timing caveat (printed with the results): each sample wraps one operation in
//! `Instant::now()`, so ~15-20 ns of clock overhead and ~10 ns timer
//! quantization are included; the floors in the table are harness artifacts, not
//! allocator costs. Percentiles are nearest-rank.
//!
//! Methodology: >= 1 warmup round per (size, mode, allocator) plus `WARMUP`
//! discarded rounds before sampling; `YIMALLOC_BENCH_OPS` scales the sample
//! count identically for yimalloc and System.

mod common;

use common::{
    alloc_name, bench_line, scaled_ops, sys_alloc, sys_dealloc, table, LatencySampler, Lcg, WARMUP,
};

const DEFAULT_SAMPLES: usize = 100_000;
const SIZES: [usize; 2] = [64, 1024];
/// Distinct blocks cycled in `slow`/`refill` mode per size class.
const REFILL_RING: usize = 512;
/// Free this many blocks together once per ring cycle to force refills.
const REFILL_DRAIN_BATCH: usize = 128;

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
    println!(
        "# suite=latency alloc={route} samples={samples} warmup={warmup} warmup_rounds={WARMUP} sizes=64,1024 modes=hot,slow"
    );
    println!(
        "# method: warmed per-op Instant around alloc+volatile-write+dealloc; includes ~15-20 ns Instant overhead and ~10 ns timer quantization (p50 floors are harness artifacts); nearest-rank percentiles"
    );
    println!(
        "# slow mode: {REFILL_RING}-block ring across 16 size classes, {REFILL_DRAIN_BATCH}-block drain bursts to force CENTRAL/refill paths"
    );
    let mut rows = Vec::new();

    for &size in &SIZES {
        for mode in ["hot", "slow"] {
            for (label, system) in [("yimalloc", false), ("system", true)] {
                // `WARMUP` discarded warmup rounds, each with a short per-op
                // pre-roll, then a final untimed pre-roll before sampling.
                for _ in 0..WARMUP.max(1) {
                    run_mode(size, mode, system, warmup);
                }

                let mut sampler = LatencySampler::new(samples);
                sample_mode(size, mode, system, samples, &mut sampler);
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
                            ("mode", mode.into()),
                            ("metric", metric_label.into()),
                            ("value_ns", ns.to_string()),
                            ("value_us", format!("{:.3}", *ns as f64 / 1000.0)),
                            ("samples", sampler.len().to_string()),
                        ],
                    );
                }
                bench_line(
                    "latency",
                    if system { "system" } else { route },
                    &[
                        ("size", size.to_string()),
                        ("mode", mode.into()),
                        ("metric", "max".into()),
                        ("value_ns", sampler.max().to_string()),
                        ("value_us", format!("{:.3}", sampler.max() as f64 / 1000.0)),
                        ("samples", sampler.len().to_string()),
                    ],
                );
                rows.push(vec![
                    size.to_string(),
                    mode.into(),
                    label.into(),
                    ps[0].1.to_string(),
                    ps[1].1.to_string(),
                    ps[2].1.to_string(),
                    ps[3].1.to_string(),
                    sampler.max().to_string(),
                ]);
            }
        }
    }
    println!();
    println!("# latency in ns (N=nearest-rank percentile, max = worst observed sample);");
    println!(
        "# includes ~15-20 ns Instant overhead + ~10 ns quantization — compare shapes, not floors"
    );
    table(
        &[
            "size_B", "mode", "alloc", "p50_ns", "p99_ns", "p999_ns", "p9999_ns", "max_ns",
        ],
        &rows,
    );
}

/// Untimed churn used for warmup: the same block-set shape as the measured mode.
fn run_mode(size: usize, mode: &str, system: bool, iters: usize) {
    if mode == "hot" {
        for _ in 0..iters {
            hot_iteration(size, system);
        }
    } else {
        let mut ring = RefillRing::new(size, system);
        for _ in 0..iters {
            ring.maybe_drain(system);
            ring.step(system);
        }
    }
}

fn hot_iteration(size: usize, system: bool) {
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
}

/// One measured sample per mode.
fn sample_mode(
    size: usize,
    mode: &str,
    system: bool,
    samples: usize,
    sampler: &mut LatencySampler,
) {
    if mode == "hot" {
        for _ in 0..samples {
            let start = std::time::Instant::now();
            hot_iteration(size, system);
            sampler.push_ns(start.elapsed().as_nanos() as u64);
        }
    } else {
        let mut ring = RefillRing::new(size, system);
        for _ in 0..samples {
            // Cache drain is setup, not the operation under test: untimed.
            ring.maybe_drain(system);
            let start = std::time::Instant::now();
            ring.step(system);
            sampler.push_ns(start.elapsed().as_nanos() as u64);
        }
    }
}

/// Many distinct live blocks across size classes; a rotating victim is freed and
/// replaced each step, and every full ring cycle drains a batch of blocks so the
/// allocator has to refill from CENTRAL instead of always hitting a hot Tcache.
struct RefillRing {
    blocks: Vec<(*mut u8, usize)>,
    cursor: usize,
    rng: Lcg,
    base_size: usize,
    steps: usize,
    /// Allocator selection, remembered so `Drop` frees through the matching API.
    system: bool,
}

impl RefillRing {
    fn new(base_size: usize, system: bool) -> Self {
        let mut rng = Lcg::new(0xc0ff_ee00_1234_5678 ^ base_size as u64);
        let mut blocks = Vec::with_capacity(REFILL_RING);
        for _ in 0..REFILL_RING {
            let size = ring_size(base_size, &mut rng);
            let p = alloc_block(size, system);
            // SAFETY: fresh block has >= size writable bytes.
            unsafe { std::ptr::write_volatile(p, 0x5a) };
            blocks.push((p, size));
        }
        Self {
            blocks,
            cursor: 0,
            rng,
            base_size,
            steps: 0,
            system,
        }
    }

    /// One measured unit of work: allocate a replacement block, free the
    /// victim, touch the new block. Exactly one alloc + one free.
    fn step(&mut self, system: bool) {
        let idx = self.cursor;
        self.cursor = (self.cursor + 1) % self.blocks.len();
        self.steps += 1;
        let (old_p, old_size) = self.blocks[idx];
        let size = ring_size(self.base_size, &mut self.rng);
        let p = alloc_block(size, system);
        // SAFETY: fresh block has >= size writable bytes.
        unsafe { std::ptr::write_volatile(p, 0x5a) };
        self.blocks[idx] = (p, size);
        free_block(old_p, old_size, system);
    }

    /// Untimed cache-drain: once per ring cycle, free a batch of blocks and
    /// immediately re-allocate them, so the following measured steps cannot all
    /// hit a hot Tcache and must refill from CENTRAL. Kept outside
    /// `Instant::now()` so the refill setup does not inflate a latency sample.
    fn maybe_drain(&mut self, system: bool) {
        if self.steps % REFILL_RING != 0 {
            return;
        }
        for slot in self
            .blocks
            .iter_mut()
            .skip(self.cursor)
            .take(REFILL_DRAIN_BATCH)
        {
            let (p, size) = *slot;
            free_block(p, size, system);
            let size = ring_size(self.base_size, &mut self.rng);
            let p = alloc_block(size, system);
            // SAFETY: fresh block has >= size writable bytes.
            unsafe { std::ptr::write_volatile(p, 0x5a) };
            *slot = (p, size);
        }
    }
}

impl Drop for RefillRing {
    fn drop(&mut self) {
        // SAFETY: every block is still live with its recorded size and was
        // allocated by the same `system` selection recorded at construction;
        // the ring is dropped after the measured loop, outside timed samples.
        for &(p, size) in &self.blocks {
            free_block(p, size, self.system);
        }
    }
}

/// Size mix for the refill ring: 16 size classes spanning 32 B..=16 KiB, biased
/// toward the base size so the hot class stays represented.
fn ring_size(base_size: usize, rng: &mut Lcg) -> usize {
    let class = 32usize << rng.below(10); // 32 ..= 16384
    if rng.below(2) == 0 {
        base_size
    } else {
        class
    }
}

fn alloc_block(size: usize, system: bool) -> *mut u8 {
    let p = if system {
        // SAFETY: non-zero size, power-of-two align; freed by the ring.
        unsafe { sys_alloc(size, 16) }
    } else {
        // SAFETY: matching dealloc in the ring; size <= 16384 (small path).
        yimalloc::benchmark_alloc(size, 16)
    };
    assert!(!p.is_null(), "allocation failed");
    p
}

fn free_block(p: *mut u8, size: usize, system: bool) {
    if system {
        // SAFETY: pointer came from sys_alloc(size,16).
        unsafe { sys_dealloc(p, size, 16) };
    } else {
        // SAFETY: pointer came from benchmark_alloc(size,16).
        unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
    }
}
