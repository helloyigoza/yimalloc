//! Realloc benchmark: geometric grow 64..65536 and shrink back.
//! Uses std::alloc::System realloc as the baseline (and yimalloc's public
//! benchmark_alloc/dealloc pair for the yimalloc side — see note below).

mod common;

use common::{alloc_name, bench_line, fmt3, scaled_ops, sys_alloc, sys_dealloc, table};

const DEFAULT_OPS: usize = 50_000;
const ALIGN: usize = 16;
const LADDER: [usize; 11] = [
    64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];

fn main() {
    let ops = scaled_ops(DEFAULT_OPS);
    let route = alloc_name();
    println!("# suite=realloc alloc={route} ops={ops} ladder=64..65536");
    println!(
        "# method: full grow+shrink ladder per op; System uses std::alloc::realloc;"
    );
    println!("#         yimalloc uses benchmark_realloc (delegates to GlobalAlloc::realloc)");

    let mut rows = Vec::new();
    for (label, alloc_impl) in [("yimalloc", "yimalloc"), ("system", "system")] {
        let ns = ladder_ops(ops, alloc_impl == "system");
        bench_line(
            "realloc",
            if alloc_impl == "system" {
                "system"
            } else {
                route
            },
            &[
                ("pattern", "grow_shrink".into()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(ns)),
            ],
        );
        rows.push(vec![label.into(), fmt3(ns)]);
    }
    println!();
    println!("# ns/op for one complete grow+shrink ladder (lower is better)");
    table(&["alloc", "ns/op"], &rows);

    // Also report per-step realloc cost for System (useful reference column).
    let mut step_rows = Vec::new();
    for &size in &LADDER {
        let next = size * 2;
        let ns = sys_realloc_step(size, next, ops / LADDER.len());
        bench_line(
            "realloc",
            "system",
            &[
                ("size", size.to_string()),
                ("stage", "grow_step".into()),
                ("metric", "ns_per_op".into()),
                ("value", fmt3(ns)),
            ],
        );
        step_rows.push(vec![size.to_string(), next.to_string(), fmt3(ns)]);
    }
    println!();
    println!("# System std::alloc::realloc step cost (reference)");
    table(&["from_B", "to_B", "ns/op"], &step_rows);
}

fn ladder_ops(ops: usize, system: bool) -> f64 {
    common::time_ops("realloc_ladder", ops as u64, || {
        let mut size = LADDER[0];
        // SAFETY: non-zero sizes, alignment 16; all pointers freed exactly once.
        let mut p = if system {
            unsafe { sys_alloc(size, ALIGN) }
        } else {
            yimalloc::benchmark_alloc(size, ALIGN)
        };
        assert!(!p.is_null(), "initial allocation failed");
        for &next in &LADDER[1..] {
            let q = if system {
                // SAFETY: p from sys_alloc(size,16); new size non-zero.
                unsafe {
                    std::alloc::realloc(
                        p,
                        std::alloc::Layout::from_size_align(size, ALIGN).unwrap(),
                        next,
                    )
                }
            } else {
                // SAFETY: p came from benchmark_alloc(size,16), next > 0.
                let q = yimalloc::benchmark_realloc(p, size, ALIGN, next);
                if q.is_null() {
                    std::process::abort();
                }
                q
            };
            assert!(!q.is_null(), "grow failed");
            p = q;
            size = next;
            // SAFETY: p has at least `size` bytes.
            unsafe { std::ptr::write_volatile(p, 0x33) };
        }
        for &prev in LADDER[..LADDER.len() - 1].iter().rev() {
            let q = if system {
                // SAFETY: p from realloc with layout (size,16); new size non-zero.
                unsafe {
                    std::alloc::realloc(
                        p,
                        std::alloc::Layout::from_size_align(size, ALIGN).unwrap(),
                        prev,
                    )
                }
            } else {
                // SAFETY: p came from benchmark_alloc/realloc(size,16), prev > 0.
                let q = yimalloc::benchmark_realloc(p, size, ALIGN, prev);
                if q.is_null() {
                    std::process::abort();
                }
                q
            };
            assert!(!q.is_null(), "shrink failed");
            p = q;
            size = prev;
        }
        if system {
            // SAFETY: p from sys_alloc/realloc with final layout (64,16).
            unsafe { sys_dealloc(p, size, ALIGN) };
        } else {
            // SAFETY: p from benchmark_alloc(size,16).
            yimalloc::benchmark_dealloc(p, size, ALIGN);
        }
    })
}

fn sys_realloc_step(old: usize, new: usize, ops: usize) -> f64 {
    let ops = ops.max(1);
    common::time_ops("sys_realloc_step", ops as u64, || {
        let layout = std::alloc::Layout::from_size_align(old, ALIGN).unwrap();
        // SAFETY: layout valid and non-zero; pointer freed immediately.
        let p = unsafe { sys_alloc(old, ALIGN) };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: p allocated with `layout`; new size non-zero.
        let q = unsafe { std::alloc::realloc(p, layout, new) };
        assert!(!q.is_null(), "realloc failed");
        // SAFETY: q allocated with layout (new,16).
        unsafe { sys_dealloc(q, new, ALIGN) };
    })
}
