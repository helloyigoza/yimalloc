//! Realloc benchmark: geometric grow 64..65536 and shrink back, plus a
//! fragmented multi-live-block rotate scenario.
//!
//! Content fidelity: every realloc step writes `min(old, new)` bytes (not just
//! the first byte), so the copy/remap work a real caller pays is included in
//! the measurement. All ladder sizes are <= 64 KiB, therefore every step is a
//! full write; `write_policy` is printed in every row to make that explicit.
//! (A future >64 KiB ladder would switch to a bounded 1-in-64-byte sample; the
//! `FULL_WRITE_MAX` constant is the documented cut-over.)
//!
//! Fragmented scenario: `HOLD` live blocks of varied sizes stay allocated; each
//! timed op reallocs one rotating block grow/shrink across sizes while the
//! others stay live, then after the timed loop every block's contents are
//! verified byte-for-byte against its per-block pattern.
//!
//! Methodology: `WARMUP` discarded round per arm, `ROUNDS` measured rounds,
//! every round printed, median is the headline (`stat=median`).
//!
//! Uses std::alloc::System realloc as the baseline (and yimalloc's public
//! benchmark_alloc/realloc/dealloc pair for the yimalloc side).

mod common;

use common::{
    alloc_name, bench_line, fmt3, median_f64, scaled_ops, sys_alloc, sys_dealloc, table, Lcg,
    ROUNDS, WARMUP,
};

const DEFAULT_OPS: usize = 50_000;
const ALIGN: usize = 16;
const LADDER: [usize; 11] = [
    64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];
/// Sizes at or below this threshold get a full `min(old,new)`-byte write.
const FULL_WRITE_MAX: usize = 64 * 1024;
/// Above `FULL_WRITE_MAX` only every `SAMPLE_STRIDE`-th byte would be written
/// (documented sample rate; unused today because the ladder tops out at 64 KiB).
const SAMPLE_STRIDE: usize = 64;
/// Live blocks held in the fragmented rotate scenario.
const HOLD: usize = 32;

fn write_policy() -> &'static str {
    "full_min_old_new_bytes"
}

fn main() {
    let ops = scaled_ops(DEFAULT_OPS);
    let route = alloc_name();
    println!(
        "# suite=realloc alloc={route} ops={ops} warmup={WARMUP} rounds={ROUNDS} ladder=64..65536 hold={HOLD}"
    );
    println!(
        "# method: interleaved A/B rounds; every step writes all min(old,new) bytes (full write <= {FULL_WRITE_MAX} B);"
    );
    println!(
        "#         System uses std::alloc::realloc; yimalloc uses benchmark_realloc; median of {ROUNDS} measured rounds"
    );
    println!(
        "#         YIMALLOC_BENCH_OPS overrides the {DEFAULT_OPS} default identically for both allocators"
    );

    let grow = scenario("grow_shrink", ops);
    // Fragmented rotate does a full min(old,new) write per op, so it runs a
    // quarter of the ladder op count (printed as `ops=` on every row).
    let frag = scenario("fragmented_rotate", (ops / 4).max(1));

    println!();
    println!("# ns/op, median of {ROUNDS} rounds (lower is better); per-round values are in the BENCH| lines");
    let mut rows = Vec::new();
    for (pattern, res) in [("grow_shrink", &grow), ("fragmented_rotate", &frag)] {
        rows.push(vec![
            pattern.into(),
            fmt3(res.yi_med),
            fmt3(res.sys_med),
            fmt3(res.yi_med / res.sys_med),
            res.verified.to_string(),
        ]);
    }
    table(
        &["pattern", "yi_ns/op", "sys_ns/op", "ratio", "verified"],
        &rows,
    );

    // Also report per-step realloc cost for System (useful reference column).
    println!();
    println!("# System std::alloc::realloc step cost (reference; full min old/new byte writes)");
    let mut step_rows = Vec::new();
    for &size in &LADDER {
        let next = size * 2;
        let ns = sys_realloc_step(size, next, (ops / LADDER.len()).max(1) * ROUNDS);
        bench_line(
            "realloc",
            "system",
            &[
                ("size", size.to_string()),
                ("stage", "grow_step".into()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(ns)),
                ("write_policy", write_policy().into()),
            ],
        );
        step_rows.push(vec![size.to_string(), next.to_string(), fmt3(ns)]);
    }
    table(&["from_B", "to_B", "ns/op"], &step_rows);
}

struct Scenario {
    yi_med: f64,
    sys_med: f64,
    verified: bool,
}

/// Interleaved A/B rounds for one pattern: one discarded warmup round per arm,
/// then `ROUNDS` measured rounds per arm, alternating which goes first.
fn scenario(pattern: &str, ops: usize) -> Scenario {
    let mut yi_rounds: Vec<u64> = Vec::with_capacity(ROUNDS);
    let mut sys_rounds: Vec<u64> = Vec::with_capacity(ROUNDS);
    let mut verified = true;

    // Discarded warmup rounds (both arms, same workload).
    let _ = run_round(pattern, ops, false);
    let _ = run_round(pattern, ops, true);

    for round in 0..ROUNDS {
        let (yi, sys, ok) = if round % 2 == 0 {
            let (yi, ok_yi) = run_round(pattern, ops, false);
            let (sys, ok_sys) = run_round(pattern, ops, true);
            (yi, sys, ok_yi && ok_sys)
        } else {
            let (sys, ok_sys) = run_round(pattern, ops, true);
            let (yi, ok_yi) = run_round(pattern, ops, false);
            (yi, sys, ok_yi && ok_sys)
        };
        verified &= ok;
        yi_rounds.push(yi);
        sys_rounds.push(sys);
        for (alloc, elapsed) in [(alloc_name(), yi), ("system", sys)] {
            let ns_per_op = elapsed as f64 / ops.max(1) as f64;
            bench_line(
                "realloc",
                alloc,
                &[
                    ("pattern", pattern.into()),
                    ("round", (round + 1).to_string()),
                    ("ops", ops.to_string()),
                    ("metric", "ns_per_op".into()),
                    ("value", fmt3(ns_per_op)),
                    ("elapsed_ns", elapsed.to_string()),
                    ("write_policy", write_policy().into()),
                    ("verified", ok.to_string()),
                ],
            );
        }
    }

    let per_op = |rounds: &[u64]| -> Vec<f64> {
        rounds
            .iter()
            .map(|n| *n as f64 / ops.max(1) as f64)
            .collect()
    };
    let yi_med = median_f64(per_op(&yi_rounds));
    let sys_med = median_f64(per_op(&sys_rounds));
    for (alloc, ns) in [(alloc_name(), yi_med), ("system", sys_med)] {
        bench_line(
            "realloc",
            alloc,
            &[
                ("pattern", pattern.into()),
                ("ops", ops.to_string()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(ns)),
                ("median_ns_per_op", fmt3(ns)),
                ("write_policy", write_policy().into()),
                ("verified", verified.to_string()),
                ("stat", "median".into()),
            ],
        );
    }
    Scenario {
        yi_med,
        sys_med,
        verified,
    }
}

/// One measured round; returns `(elapsed_ns, verified)`. `verified` is only
/// meaningful for `fragmented_rotate` (contents checked after the timed loop).
fn run_round(pattern: &str, ops: usize, system: bool) -> (u64, bool) {
    match pattern {
        "grow_shrink" => (ladder_round_ns(ops, system), true),
        _ => fragmented_round_ns(ops, system),
    }
}

#[inline(never)]
unsafe fn sys_alloc_ni(size: usize, align: usize) -> *mut u8 {
    std::hint::black_box(unsafe {
        sys_alloc(std::hint::black_box(size), std::hint::black_box(align))
    })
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

#[inline(never)]
fn yi_alloc_ni(size: usize, align: usize) -> *mut u8 {
    yimalloc::benchmark_alloc(std::hint::black_box(size), std::hint::black_box(align))
}

#[inline(never)]
unsafe fn yi_realloc_ni(p: *mut u8, old: usize, align: usize, new: usize) -> *mut u8 {
    unsafe {
        yimalloc::benchmark_realloc(
            std::hint::black_box(p),
            std::hint::black_box(old),
            std::hint::black_box(align),
            std::hint::black_box(new),
        )
    }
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
unsafe fn sys_realloc_ni(p: *mut u8, old: usize, align: usize, new: usize) -> *mut u8 {
    let layout = std::alloc::Layout::from_size_align(old, align).unwrap();
    std::hint::black_box(unsafe {
        std::alloc::realloc(
            std::hint::black_box(p),
            std::hint::black_box(layout),
            std::hint::black_box(new),
        )
    })
}

/// Write `min(old, new)` bytes after a realloc-like step. Full write for sizes
/// <= `FULL_WRITE_MAX`; otherwise a documented 1-in-`SAMPLE_STRIDE` byte sample.
/// Forces an observable readback + `black_box` so LLVM cannot DCE away writes or
/// `std::alloc` calls as dead stores.
///
/// SAFETY: `p` must point to at least `new` writable bytes and the block must
/// have been valid for `old` bytes before the reallocation that produced it.
#[inline(never)]
unsafe fn write_after_realloc(p: *mut u8, old: usize, new: usize, byte: u8) {
    let p = std::hint::black_box(p);
    let n = old.min(new);
    debug_assert!(p as usize != 0);
    if n == 0 {
        return;
    }
    if n <= FULL_WRITE_MAX {
        // SAFETY: caller guarantees `new >= n` writable bytes at `p`.
        unsafe { std::ptr::write_bytes(p, byte, n) };
        let tail = unsafe { std::ptr::read_volatile(p.add(n - 1)) };
        std::hint::black_box(tail);
    } else {
        let mut off = 0usize;
        while off < n {
            // SAFETY: `off < n <= new`, still inside the allocation.
            unsafe { std::ptr::write_volatile(p.add(off), byte) };
            off += SAMPLE_STRIDE;
        }
    }
    std::hint::black_box(p);
}

/// One complete grow+shrink ladder timed with a single `Instant`; returns total
/// elapsed ns for `ops` ladder operations.
fn ladder_round_ns(ops: usize, system: bool) -> u64 {
    let start = std::time::Instant::now();
    for _ in 0..ops {
        let mut size = LADDER[0];
        // SAFETY: non-zero sizes, alignment 16; all pointers freed exactly once.
        let mut p = if system {
            unsafe { sys_alloc_ni(size, ALIGN) }
        } else {
            yi_alloc_ni(size, ALIGN)
        };
        assert!(!p.is_null(), "initial allocation failed");
        // SAFETY: fresh allocation has >= size writable bytes; initialize all of it.
        unsafe { write_after_realloc(p, size, size, 0x33) };
        for &next in &LADDER[1..] {
            let q = if system {
                // SAFETY: p from sys_alloc(size,16); new size non-zero.
                unsafe { sys_realloc_ni(p, size, ALIGN, next) }
            } else {
                // SAFETY: p came from benchmark_alloc(size,16), next > 0.
                let q = unsafe { yi_realloc_ni(p, size, ALIGN, next) };
                if q.is_null() {
                    std::process::abort();
                }
                q
            };
            assert!(!q.is_null(), "grow failed");
            // SAFETY: q has at least min(size,next) valid bytes copied by realloc.
            unsafe { write_after_realloc(q, size, next, 0x33) };
            p = q;
            size = next;
        }
        for &prev in LADDER[..LADDER.len() - 1].iter().rev() {
            let q = if system {
                // SAFETY: p from realloc with layout (size,16); new size non-zero.
                unsafe { sys_realloc_ni(p, size, ALIGN, prev) }
            } else {
                // SAFETY: p came from benchmark_alloc/realloc(size,16), prev > 0.
                let q = unsafe { yi_realloc_ni(p, size, ALIGN, prev) };
                if q.is_null() {
                    std::process::abort();
                }
                q
            };
            assert!(!q.is_null(), "shrink failed");
            // SAFETY: q is valid for prev bytes; min(size,prev) bytes preserved.
            unsafe { write_after_realloc(q, size, prev, 0x33) };
            p = q;
            size = prev;
        }
        if system {
            // SAFETY: p from sys_alloc/realloc with final layout (64,16).
            unsafe { sys_dealloc_ni(p, size, ALIGN) };
        } else {
            // SAFETY: p from benchmark_alloc(size,16).
            unsafe { yi_dealloc_ni(p, size, ALIGN) };
        }
    }
    start.elapsed().as_nanos().max(1) as u64
}

fn pattern_byte(index: usize) -> u8 {
    (index as u8).wrapping_mul(31).wrapping_add(7)
}

/// Fragmented multi-live-block scenario. Setup (allocate HOLD blocks, fill them
/// fully) and verification happen outside the timed region; the timed region
/// reallocs one rotating block per op while all others stay live.
///
/// Returns `(elapsed_ns, verified)`.
fn fragmented_round_ns(ops: usize, system: bool) -> (u64, bool) {
    let mut sizes: Vec<usize> = (0..HOLD).map(|i| LADDER[(i * 3) % LADDER.len()]).collect();
    let mut blocks: Vec<*mut u8> = Vec::with_capacity(HOLD);
    for (i, &size) in sizes.iter().enumerate() {
        let p = if system {
            // SAFETY: non-zero size, align 16; freed at the end of this function.
            unsafe { sys_alloc(size, ALIGN) }
        } else {
            yi_alloc_ni(size, ALIGN)
        };
        assert!(!p.is_null(), "fragmented prefill failed");
        // SAFETY: fresh allocation has >= size writable bytes.
        unsafe { std::ptr::write_bytes(p, pattern_byte(i), size) };
        blocks.push(p);
    }

    let mut rng = Lcg::new(0x7f4a_7c15_9e37_79b9);
    let start = std::time::Instant::now();
    for _ in 0..ops {
        let idx = rng.below(HOLD);
        let old = sizes[idx];
        // Alternate grow/shrink inside 64..=65536 so blocks cross size classes.
        let grow = old < 65536 && (old <= 64 || rng.below(2) == 0);
        let new = if grow {
            (old * 2).min(65536)
        } else {
            (old / 2).max(64)
        };
        let p = blocks[idx];
        let q = if system {
            // SAFETY: p valid for old bytes with align 16; new is non-zero.
            unsafe {
                std::alloc::realloc(
                    p,
                    std::alloc::Layout::from_size_align(old, ALIGN).unwrap(),
                    new,
                )
            }
        } else {
            // SAFETY: p from benchmark_alloc/realloc with old bytes; new > 0.
            let q = unsafe { yi_realloc_ni(p, old, ALIGN, new) };
            if q.is_null() {
                std::process::abort();
            }
            q
        };
        assert!(!q.is_null(), "fragmented realloc failed");
        // Write all min(old,new) bytes (the copy cost a caller actually pays),
        // then initialize the newly exposed tail of a grow so the end-of-round
        // byte-for-byte verification is exact for the whole block.
        // SAFETY: q is valid for `new` bytes.
        unsafe { write_after_realloc(q, old, new, pattern_byte(idx)) };
        if new > old {
            // SAFETY: q is valid for `new` bytes; tail starts at `old`.
            unsafe { std::ptr::write_bytes(q.add(old), pattern_byte(idx), new - old) };
        }
        blocks[idx] = q;
        sizes[idx] = new;
    }
    let elapsed_ns = start.elapsed().as_nanos().max(1) as u64;

    // Verify every live block byte-for-byte (outside the timed region).
    let mut verified = true;
    for (i, (&p, &size)) in blocks.iter().zip(sizes.iter()).enumerate() {
        let want = pattern_byte(i);
        // SAFETY: each block is live for exactly `size` bytes right now.
        let slice = unsafe { std::slice::from_raw_parts(p, size) };
        if slice.iter().any(|b| *b != want) {
            verified = false;
        }
    }

    for (p, size) in blocks.into_iter().zip(sizes) {
        if system {
            // SAFETY: pointer allocated in this function with (size, 16).
            unsafe { sys_dealloc(p, size, ALIGN) };
        } else {
            // SAFETY: pointer allocated/reallocated in this function; final size known.
            unsafe { yi_dealloc_ni(p, size, ALIGN) };
        }
    }
    (elapsed_ns, verified)
}

fn sys_realloc_step(old: usize, new: usize, ops: usize) -> f64 {
    let ops = ops.max(1);
    common::time_ops("sys_realloc_step", ops as u64, || {
        let layout = std::alloc::Layout::from_size_align(old, ALIGN).unwrap();
        // SAFETY: layout valid and non-zero; pointer freed immediately.
        let p = std::hint::black_box(unsafe { sys_alloc(old, ALIGN) });
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: p has at least `old` writable bytes; full write like a caller.
        unsafe { write_after_realloc(p, old, old, 0x11) };
        // SAFETY: p allocated with `layout`; new size non-zero.
        let q = std::hint::black_box(unsafe { std::alloc::realloc(p, layout, new) });
        assert!(!q.is_null(), "realloc failed");
        // SAFETY: q valid for `new` bytes; realloc kept min(old,new).
        unsafe { write_after_realloc(q, old, new, 0x22) };
        // SAFETY: q allocated with layout (new,16).
        unsafe { sys_dealloc(q, new, ALIGN) };
    })
}
