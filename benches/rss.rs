//! Fragmentation / peak RSS harness. Reads VmRSS and VmHWM through
//! `yimalloc::{current_rss_bytes, peak_rss_bytes}` and reports live-bytes vs
//! RSS ratios across a fragmented workload, a long-lived small churn phase, and
//! a multi-threaded allocation phase.
//!
//! Metadata discipline: the `Vec<(ptr, size)>` bookkeeping storage used by the
//! measured phases is allocated AND fully faulted-in (`vec![...; n]`, not just
//! `with_capacity`) before the first allocation phase is reported, so the
//! harness's own vectors are not attributed to allocator RSS growth. Every
//! reported row carries the number of allocating threads (`threads=1` for the
//! single-threaded phases, `threads>=4` for `mt_allocate`).

mod common;

use common::{alloc_name, bench_line, fmt3, scaled_ops, sys_alloc, sys_dealloc, table, Lcg};

const DEFAULT_BLOCKS: usize = 100_000;
const MIN_SIZE: usize = 16;
const MAX_SIZE: usize = 4096;
const ALIGN: usize = 16;
/// Threads used by the multi-threaded RSS phase (spec requires >= 4).
const MT_THREADS: usize = 4;

fn use_system() -> bool {
    std::env::var("YIMALLOC_RSS_IMPL")
        .map(|v| v == "system")
        .unwrap_or(false)
}

/// Raw pointers are `!Send`; this newtype only exists so a thread can return
/// ownership of its allocation list to the main thread. Each pointer is
/// produced once and freed once (main thread, after the join).
struct SendPtr(*mut u8);
// SAFETY: the contained pointer is uniquely owned by the list's producer; the
// list is moved out of the thread exactly once and freed by the receiver.
unsafe impl Send for SendPtr {}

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

fn random_size(rng: &mut Lcg) -> usize {
    MIN_SIZE + rng.below((MAX_SIZE - MIN_SIZE) / ALIGN + 1) * ALIGN
}

fn main() {
    let system = use_system();
    let blocks = scaled_ops(DEFAULT_BLOCKS);
    let route = if system { "system" } else { alloc_name() };

    // Pre-fault all bookkeeping storage BEFORE the first RSS observation so the
    // harness vectors are part of the baseline, not of any phase's delta.
    // (`vec![...; n]` initializes every element, faulting the pages in.)
    let empty = (std::ptr::null_mut::<u8>(), 0usize);
    let mut ptrs: Vec<(*mut u8, usize)> = vec![empty; blocks];
    let mut kept: Vec<(*mut u8, usize)> = vec![empty; blocks];

    let rss0 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm0 = yimalloc::peak_rss_bytes();
    println!(
        "# suite=rss alloc={route} blocks={blocks} mt_threads={MT_THREADS} rss_start={rss0} hwm_start={hwm0}"
    );
    println!(
        "# method: VmRSS/VmHWM from /proc/self/status; LCG random sizes 16..4096; bookkeeping Vecs pre-faulted before phase 1; mt phase uses {MT_THREADS} allocating threads"
    );
    PHASE_ROWS.with(|rows| rows.borrow_mut().clear());
    HWM_BASE.with(|h| h.set(hwm0));

    let stats_start = yimalloc::heap_stats();
    let mut rng = Lcg::new(0x1234_dead_beef_5678);
    let mut live_bytes = 0usize;

    // Phase 1: allocate `blocks` blocks with random sizes.
    for slot in ptrs.iter_mut() {
        let size = random_size(&mut rng);
        // SAFETY: matching dealloc in later phases; size <= 4096.
        let p = unsafe { do_alloc(system, size, ALIGN) };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: block has at least `size` writable bytes; touch the first byte.
        unsafe { std::ptr::write_volatile(p, 0x77) };
        *slot = (p, size);
        live_bytes += size;
    }
    let rss1 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm1 = yimalloc::peak_rss_bytes();
    report_phase(route, "allocate", 1, live_bytes, rss1, hwm1);

    // Phase 2: free every other block, leaving large holes.
    let mut freed_bytes = 0usize;
    let mut kept_len = 0usize;
    for (i, &(p, size)) in ptrs.iter().enumerate() {
        if i % 2 == 0 {
            // SAFETY: pointer allocated in phase 1 with matching layout.
            unsafe { do_dealloc(system, p, size, ALIGN) };
            freed_bytes += size;
        } else {
            kept[kept_len] = (p, size);
            kept_len += 1;
        }
    }
    live_bytes -= freed_bytes;
    let rss2 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm2 = yimalloc::peak_rss_bytes();
    report_phase(route, "free_every_other", 1, live_bytes, rss2, hwm2);

    // Phase 3: allocate another half as many blocks, reusing freed holes.
    let extra = blocks / 2;
    for _ in 0..extra {
        let size = random_size(&mut rng);
        // SAFETY: matching dealloc in phase 4.
        let p = unsafe { do_alloc(system, size, ALIGN) };
        assert!(!p.is_null(), "allocation failed");
        // SAFETY: block has >= size writable bytes.
        unsafe { std::ptr::write_volatile(p, 0x88) };
        assert!(kept_len < kept.len(), "kept preallocation too small");
        kept[kept_len] = (p, size);
        kept_len += 1;
        live_bytes += size;
    }
    let rss3 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm3 = yimalloc::peak_rss_bytes();
    report_phase(route, "refill_holes", 1, live_bytes, rss3, hwm3);

    // Phase 4: free everything and release the bookkeeping vectors before
    // measuring RSS so their storage does not pin the top of the system heap.
    for &(p, size) in kept.iter().take(kept_len) {
        // SAFETY: pointers allocated in phases 1/3 with matching layouts.
        unsafe { do_dealloc(system, p, size, ALIGN) };
    }
    drop(kept);
    drop(ptrs);
    settle_if_configured();
    let rss4 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm4 = yimalloc::peak_rss_bytes();
    report_phase(route, "free_all", 1, 0, rss4, hwm4);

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
    report_phase(route, "small_live_churn", 1, live_count * small, rss5, hwm5);
    for p in live {
        // SAFETY: pointer allocated in phase 5.
        unsafe { do_dealloc(system, p, small, 16) };
    }
    settle_if_configured();
    let rss6 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm6 = yimalloc::peak_rss_bytes();
    report_phase(route, "small_churn_done", 1, 0, rss6, hwm6);

    // Phase 6: multi-threaded allocation (>= 4 threads). Each thread builds its
    // own random-size working set (16..4096 B) and keeps it live, so RSS growth
    // reflects concurrent per-thread heaps rather than one thread's cache.
    let per_thread_blocks = (blocks / 2 / MT_THREADS).max(1);
    let mut seeds = Vec::with_capacity(MT_THREADS);
    for _ in 0..MT_THREADS {
        seeds.push(rng.next_u64());
    }
    let mt_live: Vec<Vec<(SendPtr, usize)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(MT_THREADS);
        for &seed in &seeds {
            handles.push(scope.spawn(move || {
                let mut local_rng = Lcg::new(seed);
                let mut mine: Vec<(SendPtr, usize)> = Vec::with_capacity(per_thread_blocks);
                for _ in 0..per_thread_blocks {
                    let size = random_size(&mut local_rng);
                    // SAFETY: matching dealloc in phase 7 (main thread, same layout).
                    let p = unsafe { do_alloc(system, size, ALIGN) };
                    assert!(!p.is_null(), "mt allocation failed");
                    // SAFETY: block has >= size writable bytes.
                    unsafe { std::ptr::write_volatile(p, 0x99) };
                    mine.push((SendPtr(p), size));
                }
                mine
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("rss mt worker panicked"))
            .collect()
    });
    let mt_bytes: usize = mt_live
        .iter()
        .flat_map(|v| v.iter().map(|&(_, size)| size))
        .sum();
    let rss7 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm7 = yimalloc::peak_rss_bytes();
    report_phase(route, "mt_allocate", MT_THREADS, mt_bytes, rss7, hwm7);

    // Phase 7: free the multi-threaded set (deallocations from the main thread
    // exercise cross-thread frees) and report the reclaimed RSS.
    for blocks in &mt_live {
        for (p, size) in blocks {
            // SAFETY: pointers allocated in phase 6 with matching layouts.
            unsafe { do_dealloc(system, p.0, *size, ALIGN) };
        }
    }
    drop(mt_live);
    settle_if_configured();
    let rss8 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm8 = yimalloc::peak_rss_bytes();
    report_phase(route, "mt_free", MT_THREADS, 0, rss8, hwm8);

    // Phase 8: 4 KiB..16 KiB medium-small blowout (sensitive to page-header
    // alignment waste: inline 16 KiB header drops capacity from 4 to 3 per page).
    let blow_n = (blocks / 8).clamp(512, 8192);
    let mut blow: Vec<(*mut u8, usize)> = vec![(core::ptr::null_mut(), 0); blow_n];
    let mut blow_live = 0usize;
    for (idx, slot) in blow.iter_mut().enumerate() {
        let size = match idx & 3 {
            0 => 4096,
            1 => 8192,
            2 => 12288,
            _ => 16384,
        };
        // SAFETY: matching dealloc below.
        let p = unsafe { do_alloc(system, size, ALIGN) };
        assert!(!p.is_null(), "blowout allocation failed");
        let mut off = 0usize;
        while off < size {
            unsafe { std::ptr::write_volatile(p.add(off), 0xB5) };
            off += 4096;
        }
        *slot = (p, size);
        blow_live += size;
    }
    let rss9 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm9 = yimalloc::peak_rss_bytes();
    report_phase(route, "blowout_4k_16k", 1, blow_live, rss9, hwm9);

    for (p, size) in blow {
        unsafe { do_dealloc(system, p, size, ALIGN) };
    }
    if !system {
        let _ = yimalloc::purge();
    }
    settle_if_configured();
    let rss10 = yimalloc::current_rss_bytes().unwrap_or(0);
    let hwm10 = yimalloc::peak_rss_bytes();
    report_phase(route, "post_blowout_purge", 1, 0, rss10, hwm10);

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
            "threads",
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

fn report_phase(route: &str, name: &str, threads: usize, live: usize, rss: usize, hwm: usize) {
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
            ("threads", threads.to_string()),
            ("live_bytes", live.to_string()),
            ("rss_bytes", rss.to_string()),
            ("fragmentation_ratio", fmt3(ratio)),
            ("peak_rss_bytes", hwm.to_string()),
        ],
    );
    PHASE_ROWS.with(|rows| {
        rows.borrow_mut().push(vec![
            name.into(),
            threads.to_string(),
            live.to_string(),
            rss.to_string(),
            fmt3(ratio),
            hwm.to_string(),
            format!("{}", hwm.saturating_sub(HWM_BASE.with(|h| h.get()))),
        ]);
    });
}
