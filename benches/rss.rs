//! Fragmentation / peak RSS harness. Reads VmRSS and VmHWM through
//! `yimalloc::{current_rss_bytes, peak_rss_bytes}` and reports live-bytes vs
//! RSS ratios across a fragmented workload and a long-lived small churn phase.

mod common;

use common::{alloc_name, bench_line, fmt3, scaled_ops, sys_alloc, sys_dealloc, table, Lcg};

const DEFAULT_BLOCKS: usize = 100_000;
const MIN_SIZE: usize = 16;
const MAX_SIZE: usize = 4096;
const ALIGN: usize = 16;

fn use_system() -> bool {
    std::env::var("YIMALLOC_RSS_IMPL")
        .map(|v| v == "system")
        .unwrap_or(false)
}

#[inline]
unsafe fn do_alloc(system: bool, size: usize, align: usize) -> *mut u8 {
    if system {
        unsafe { sys_alloc(size, align) }
    } else {
        yimalloc::benchmark_alloc(size, align)
    }
}

#[inline]
unsafe fn do_dealloc(system: bool, p: *mut u8, size: usize, align: usize) {
    if system {
        unsafe { sys_dealloc(p, size, align) }
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { yimalloc::benchmark_dealloc(p, size, align) };
    }
}

fn settle_if_configured() {
    if let Ok(ms) = std::env::var("YIMALLOC_RSS_SETTLE_MS") {
        if let Ok(ms) = ms.parse::<u64>() {
            if ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
        }
    }
}

fn main() {
    let system = use_system();
    let blocks = scaled_ops(DEFAULT_BLOCKS);
    let route = if system { "system" } else { alloc_name() };
    let rss0 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm0 = yimalloc::peak_rss_bytes();
    println!("# suite=rss alloc={route} blocks={blocks} rss_start={rss0} hwm_start={hwm0}");
    println!("# method: VmRSS/VmHWM from /proc/self/status; LCG random sizes 16..4096");
    PHASE_ROWS.with(|rows| rows.borrow_mut().clear());
    HWM_BASE.with(|h| h.set(hwm0));

    let stats_start = yimalloc::heap_stats();
    let mut rng = Lcg::new(0x1234_dead_beef_5678);
    let mut ptrs: Vec<(*mut u8, usize)> = Vec::with_capacity(blocks);
    let mut live_bytes = 0usize;

    // Phase 1: allocate `blocks` blocks with random sizes.
    for _ in 0..blocks {
        let size = MIN_SIZE + rng.below((MAX_SIZE - MIN_SIZE) / ALIGN + 1) * ALIGN;
        // SAFETY: matching dealloc in later phases; size <= 4096.
        let p = unsafe { do_alloc(system, size, ALIGN) };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: block has at least `size` writable bytes; touch the first byte.
        unsafe { std::ptr::write_volatile(p, 0x77) };
        ptrs.push((p, size));
        live_bytes += size;
    }
    let rss1 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm1 = yimalloc::peak_rss_bytes();
    report_phase(route, "allocate", live_bytes, rss1, hwm1);

    // Phase 2: free every other block, leaving large holes.
    let mut freed_bytes = 0usize;
    let mut kept = Vec::with_capacity(ptrs.len() / 2);
    for (i, (p, size)) in ptrs.into_iter().enumerate() {
        if i % 2 == 0 {
            // SAFETY: pointer allocated in phase 1 with matching layout.
            unsafe { do_dealloc(system, p, size, ALIGN) };
            freed_bytes += size;
        } else {
            kept.push((p, size));
        }
    }
    live_bytes -= freed_bytes;
    let rss2 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm2 = yimalloc::peak_rss_bytes();
    report_phase(route, "free_every_other", live_bytes, rss2, hwm2);

    // Phase 3: allocate another half as many blocks, reusing freed holes.
    let extra = blocks / 2;
    for _ in 0..extra {
        let size = MIN_SIZE + rng.below((MAX_SIZE - MIN_SIZE) / ALIGN + 1) * ALIGN;
        // SAFETY: matching dealloc in phase 4.
        let p = unsafe { do_alloc(system, size, ALIGN) };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: block has >= size writable bytes.
        unsafe { std::ptr::write_volatile(p, 0x88) };
        kept.push((p, size));
        live_bytes += size;
    }
    let rss3 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm3 = yimalloc::peak_rss_bytes();
    report_phase(route, "refill_holes", live_bytes, rss3, hwm3);

    // Phase 4: free everything and drop the pointer vector before measuring RSS
    // so the Vec buffer itself does not pin the top of the system brk heap.
    for (p, size) in kept.drain(..) {
        // SAFETY: pointers allocated in phases 1/3 with matching layouts.
        unsafe { do_dealloc(system, p, size, ALIGN) };
    }
    drop(kept);
    settle_if_configured();
    let rss4 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm4 = yimalloc::peak_rss_bytes();
    report_phase(route, "free_all", 0, rss4, hwm4);

    // Phase 5: long-lived small-object churn (stable live set) and peak RSS.
    let small = 64usize;
    let live_count = 32_768;
    let churn_ops = scaled_ops(200_000);
    let mut live: Vec<*mut u8> = Vec::with_capacity(live_count);
    for _ in 0..live_count {
        // SAFETY: matching dealloc below.
        let p = unsafe { do_alloc(system, small, 16) };
        assert!(!p.is_null(), "allocation failed");
        live.push(p);
    }
    for _ in 0..churn_ops {
        // SAFETY: matching dealloc immediately below.
        let p = unsafe { do_alloc(system, small, 16) };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: pointer allocated above.
        unsafe { do_dealloc(system, p, small, 16) };
    }
    let rss5 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm5 = yimalloc::peak_rss_bytes();
    report_phase(route, "small_live_churn", live_count * small, rss5, hwm5);
    for p in live {
        // SAFETY: pointer allocated in phase 5.
        unsafe { do_dealloc(system, p, small, 16) };
    }
    settle_if_configured();
    let rss6 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm6 = yimalloc::peak_rss_bytes();
    report_phase(route, "small_churn_done", 0, rss6, hwm6);

    let stats_end = yimalloc::heap_stats();
    println!(
        "# stats_start live_bytes={} live_allocs={}",
        stats_start.live_bytes, stats_start.live_allocations
    );
    println!(
        "# stats_end   live_bytes={} live_allocs={}",
        stats_end.live_bytes, stats_end.live_allocations
    );

    println!();
    println!("# fragmentation ratio = rss_bytes / live_bytes (>1 means retained memory);");
    println!(
        "# hwm_delta is VmHWM growth from the start of this binary (includes other test phases)."
    );
    table(
        &[
            "phase",
            "live_B",
            "rss_B",
            "rss/live",
            "VmHWM_B",
            "hwm_delta",
        ],
        &PHASE_ROWS.with(|rows| rows.borrow().clone()),
    );
}

thread_local! {
    static PHASE_ROWS: std::cell::RefCell<Vec<Vec<String>>> = const { std::cell::RefCell::new(Vec::new()) };
    static HWM_BASE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn report_phase(route: &str, name: &str, live: usize, rss: usize, hwm: usize) {
    let ratio = if live > 0 {
        rss as f64 / live as f64
    } else {
        f64::NAN
    };
    bench_line(
        "rss",
        route,
        &[
            ("phase", name.into()),
            ("live_bytes", live.to_string()),
            ("rss_bytes", rss.to_string()),
            ("fragmentation_ratio", fmt3(ratio)),
            ("peak_rss_bytes", hwm.to_string()),
        ],
    );
    PHASE_ROWS.with(|rows| {
        rows.borrow_mut().push(vec![
            name.into(),
            live.to_string(),
            rss.to_string(),
            fmt3(ratio),
            hwm.to_string(),
            format!("{}", hwm.saturating_sub(HWM_BASE.with(|h| h.get()))),
        ]);
    });
}
