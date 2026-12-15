//! Shared, dependency-free benchmark harness for yimalloc.
//!
//! Design goals:
//! * no external crates (works offline forever, no criterion required);
//! * stable, machine-readable `BENCH|k=v|...` lines for W4/BENCHMARKS.md;
//! * identical timing path for yimalloc and the `std::alloc::System` baseline;
//! * one discarded warmup round plus 3 measured rounds, median as the headline
//!   value, with every measured sample printed so variance stays visible.
//!
//! `Vec`/`Box` are allowed here: these are benchmark binaries, not allocator internals.

#![allow(dead_code)] // each bench target uses a different subset of helpers

use std::alloc::{alloc, dealloc, Layout};
use std::time::Instant;

pub const WARMUP_FRACTION: f64 = 0.10;
pub const MIN_REPS: usize = 3;

/// Discarded warmup rounds used by [`measure_median`] call sites.
pub const WARMUP: usize = 1;
/// Measured rounds used by [`measure_median`] call sites; the median across
/// these rounds is the headline value in every `BENCH|` row.
pub const ROUNDS: usize = 3;

/// Optional smoke knob: `YIMALLOC_BENCH_OPS_SCALE=0.01 cargo bench --bench ...`
/// scales iteration counts down for fast compile/smoke checks. Full numbers must
/// be collected with the default scale (1.0).
pub fn ops_scale() -> f64 {
    match std::env::var("YIMALLOC_BENCH_OPS_SCALE") {
        Ok(s) => s.parse::<f64>().unwrap_or(1.0).max(0.000001),
        Err(_) => 1.0,
    }
}

/// `YIMALLOC_BENCH_OPS=N` overrides all per-bench operation counts (for quick
/// runs). The same override applies to yimalloc and to the System baseline in
/// every binary, so variants remain comparable.
pub fn ops_override() -> Option<usize> {
    std::env::var("YIMALLOC_BENCH_OPS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
}

pub fn scaled_ops(ops: usize) -> usize {
    if let Some(n) = ops_override() {
        return n;
    }
    ((ops as f64) * ops_scale()).round().max(1.0) as usize
}

/// Time `ops` invocations of `f`. Returns median ns/op over >= 3 repetitions.
/// The first 10% of iterations are unmeasured warmup.
pub fn time_ops<F: FnMut()>(label: &str, ops: u64, mut f: F) -> f64 {
    let _ = label; // kept in the signature for readable call sites
    let warmup = ((ops as f64) * WARMUP_FRACTION) as usize;
    for _ in 0..warmup {
        f();
    }
    let mut reps = [0.0f64; MIN_REPS];
    for rep in reps.iter_mut() {
        let start = Instant::now();
        for _ in 0..ops {
            f();
        }
        *rep = start.elapsed().as_secs_f64();
    }
    reps.sort_by(f64::total_cmp);
    let elapsed = reps[MIN_REPS / 2];
    if elapsed == 0.0 {
        0.0
    } else {
        elapsed * 1_000_000_000.0 / ops as f64
    }
}

/// Run `warmup` discarded rounds of `f`, then `rounds` measured rounds, and
/// return the measured values in measured order (each value is opaque, typically
/// elapsed nanoseconds for one round). The median of the returned slice is the
/// headline number; keeping raw order lets call sites print each round's value
/// so round-to-round variance stays visible.
pub fn measure_median<F: FnMut() -> u64>(warmup: usize, rounds: usize, mut f: F) -> Vec<u64> {
    for _ in 0..warmup {
        let _ = f();
    }
    let mut values = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        values.push(f());
    }
    values
}

/// Median of `values` as `u64`. Sorts a copy (input order is preserved).
/// Odd length returns the middle element; even length returns the mean of the
/// two middle elements rounded down (overflow-safe: halves are averaged first).
pub fn median(values: &[u64]) -> u64 {
    assert!(!values.is_empty(), "median of empty sample");
    let mut copy = values.to_vec();
    copy.sort_unstable();
    let mid = copy.len() / 2;
    if copy.len() % 2 == 1 {
        copy[mid]
    } else {
        let (a, b) = (copy[mid - 1], copy[mid]);
        a / 2 + b / 2 + (a % 2 + b % 2) / 2
    }
}

/// Median of floating-point samples (sorted copy, upper middle for even len).
pub fn median_f64(mut values: Vec<f64>) -> f64 {
    assert!(!values.is_empty(), "median of empty sample");
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// Aligned human-readable table (the BENCH| lines are the parseable source of truth).
pub fn table<S: AsRef<str>>(headers: &[S], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.as_ref().len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }
    let print_row = |cells: &[&str]| {
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                line.push_str(" | ");
            }
            line.push_str(&format!("{cell:<width$}", width = widths[i]));
        }
        println!("{line}");
    };
    let header_refs: Vec<&str> = headers.iter().map(AsRef::as_ref).collect();
    print_row(&header_refs);
    println!(
        "{}",
        widths
            .iter()
            .map(|w| "-".repeat(*w))
            .collect::<Vec<_>>()
            .join("-+-")
    );
    for row in rows {
        let refs: Vec<&str> = row.iter().map(String::as_str).collect();
        print_row(&refs);
    }
}

/// 1, 2, 4, 8 clamped to the machine's available parallelism (no duplicates).
pub fn threads_of_interest() -> Vec<usize> {
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let mut out = Vec::new();
    for n in [1, 2, 4, 8] {
        if n <= available && !out.contains(&n) {
            out.push(n);
        }
    }
    if out.is_empty() {
        out.push(1);
    }
    out
}

/// Per-operation latency samples in ns (u32 is enough for realistic runs).
#[derive(Default)]
pub struct LatencySampler {
    samples: Vec<u32>,
}

impl LatencySampler {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: Vec::with_capacity(capacity),
        }
    }

    pub fn push_ns(&mut self, ns: u64) {
        self.samples.push(ns.min(u32::MAX as u64) as u32);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn sorted(&self) -> Vec<u32> {
        let mut copy = self.samples.clone();
        copy.sort_unstable();
        copy
    }

    /// Nearest-rank percentile on a sorted sample (p in 0.0..=100.0).
    pub fn percentile_of(sorted: &[u32], p: f64) -> u32 {
        if sorted.is_empty() {
            return 0;
        }
        let p = p.clamp(0.0, 100.0);
        let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
        sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
    }

    pub fn max(&self) -> u32 {
        self.samples.iter().copied().max().unwrap_or(0)
    }

    /// p50, p99, p99.9, p99.99 in ns.
    pub fn percentiles(&self) -> [(f64, u32); 4] {
        let sorted = self.sorted();
        [
            (50.0, Self::percentile_of(&sorted, 50.0)),
            (99.0, Self::percentile_of(&sorted, 99.0)),
            (99.9, Self::percentile_of(&sorted, 99.9)),
            (99.99, Self::percentile_of(&sorted, 99.99)),
        ]
    }
}

/// System allocator baseline (identical layout rules to yimalloc call sites).
/// SAFETY: caller must pass a non-zero `size`, a power-of-two `align`, and must
/// not use the returned pointer after `sys_dealloc`.
pub unsafe fn sys_alloc(size: usize, align: usize) -> *mut u8 {
    let layout = Layout::from_size_align(size.max(1), align).expect("invalid System layout");
    // SAFETY: `layout` is non-empty and valid; caller upholds lifetime rules.
    unsafe { alloc(layout) }
}

/// SAFETY: `p` must come from `sys_alloc(size, align)` and be unused afterwards.
pub unsafe fn sys_dealloc(p: *mut u8, size: usize, align: usize) {
    let layout = Layout::from_size_align(size.max(1), align).expect("invalid System layout");
    if p.is_null() {
        return;
    }
    // SAFETY: layout matches the one used in `sys_alloc`; caller upholds rules.
    unsafe { dealloc(p, layout) }
}

/// Active yimalloc route under the features this bench binary was compiled with.
/// Precedence matches the crate contract: freelist > transfer > slab > arena > bitmap.
pub fn alloc_name() -> &'static str {
    #[cfg(feature = "hardening")]
    {
        "classical"
    }
    #[cfg(all(not(feature = "hardening"), feature = "x-freelist"))]
    {
        "x-freelist"
    }
    #[cfg(all(
        not(feature = "hardening"),
        not(feature = "x-freelist"),
        feature = "x-transfer"
    ))]
    {
        "x-transfer"
    }
    #[cfg(all(
        not(feature = "hardening"),
        not(feature = "x-freelist"),
        not(feature = "x-transfer"),
        feature = "x-slab"
    ))]
    {
        "x-slab"
    }
    #[cfg(all(
        not(feature = "hardening"),
        not(feature = "x-freelist"),
        not(feature = "x-transfer"),
        not(feature = "x-slab"),
        feature = "x-arena"
    ))]
    {
        "x-arena"
    }
    #[cfg(all(
        not(feature = "hardening"),
        not(feature = "x-freelist"),
        not(feature = "x-transfer"),
        not(feature = "x-slab"),
        not(feature = "x-arena"),
        feature = "x-bitmap"
    ))]
    {
        "x-bitmap"
    }
    #[cfg(all(
        not(feature = "hardening"),
        not(feature = "x-freelist"),
        not(feature = "x-transfer"),
        not(feature = "x-slab"),
        not(feature = "x-arena"),
        not(feature = "x-bitmap")
    ))]
    {
        "classical"
    }
}

/// `BENCH|suite=...|alloc=...|key=value|...` — one line per measurement.
pub fn bench_line(suite: &str, alloc: &str, fields: &[(&str, String)]) {
    print!("BENCH|suite={suite}|alloc={alloc}");
    for (key, value) in fields {
        print!("|{key}={value}");
    }
    println!();
}

pub fn fmt3(x: f64) -> String {
    format!("{x:.3}")
}

/// ns/op -> million operations per second.
pub fn mops(ns_per_op: f64) -> f64 {
    if ns_per_op > 0.0 {
        1000.0 / ns_per_op
    } else {
        f64::NAN
    }
}

/// Deterministic LCG for reproducible size mixes.
pub struct Lcg(u64);

impl Lcg {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}
