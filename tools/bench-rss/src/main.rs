//! 12T / 18T idle RSS & park simulation harness (Platform E).
//!
//! Modeled on the archived Platform A/B RSS harness
//! (`reports/2026-11-29/rss/harness-main.rs.txt`), with explicit stage reporting
//! and exact live-byte accounting (`NET_LIVE_BYTES`):
//!
//! Stages measured by the main thread:
//!   baseline_start          - before workers spawn
//!   post_burst              - all N workers finished burst allocations, blocked on barrier
//!   after_half_free         - workers freed half the working set + message trash, blocked on barrier
//!   after_thread_park_calls - workers called per-thread purge (feature `purge-current-thread`) and are PARKED & LIVE
//!   after_global_purge      - main called `yimalloc::purge()` 3x, workers still PARKED & LIVE
//!   after_join              - workers released, freed remaining live set, exited, and were joined
//!   after_final_purge       - main called `yimalloc::purge()` 3x after all workers exited
//!
//! Usage: `bench_rss [--threads 12|18] [--scale <f64>] [--target-live-mib <MiB>]`
//! Env knobs: `BENCH_RSS_THREADS`, `BENCH_RSS_SCALE`, `BENCH_RSS_LIVE_MIB`.

use std::alloc::{alloc, dealloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

static NET_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

// ---------------- Global allocator ----------------
#[cfg(feature = "alloc-mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(
    not(feature = "alloc-mimalloc"),
    any(feature = "alloc-escape-agent", feature = "alloc-lowrss-escape")
))]
#[global_allocator]
static GLOBAL: yimalloc::EscapeAgent = yimalloc::EscapeAgent;

#[cfg(all(
    not(feature = "alloc-mimalloc"),
    not(feature = "alloc-escape-agent"),
    not(feature = "alloc-lowrss-escape")
))]
#[global_allocator]
static GLOBAL: yimalloc::Yimalloc = yimalloc::Yimalloc;

fn impl_label() -> &'static str {
    if cfg!(feature = "alloc-mimalloc") {
        "mimalloc"
    } else if cfg!(feature = "alloc-lowrss-escape") {
        "lowrss_escape"
    } else if cfg!(feature = "alloc-escape-agent") {
        "EscapeAgent"
    } else {
        "yimalloc"
    }
}

struct Rng(u64);
impl Rng {
    #[inline]
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

#[allow(dead_code)] // `p` is used in Drop; field lint is conservative here
struct Blk {
    p: *mut u8,
    size: usize,
    align: usize,
}
unsafe impl Send for Blk {}

impl Drop for Blk {
    fn drop(&mut self) {
        unsafe {
            dealloc(self.p, Layout::from_size_align_unchecked(self.size, self.align));
        }
        NET_LIVE_BYTES.fetch_sub(self.size, Ordering::Relaxed);
    }
}

#[inline]
unsafe fn touch(p: *mut u8, len: usize) {
    let mut off = 0usize;
    while off < len {
        core::ptr::write_volatile(p.add(off), 0xA5);
        off += 4096;
    }
    if len > 0 {
        core::ptr::write_volatile(p.add(len - 1), 0x5A);
    }
}

#[inline]
fn alloc_blk(size: usize, align: usize) -> Blk {
    let layout = Layout::from_size_align(size, align).expect("bad layout");
    unsafe {
        let p = alloc(layout);
        if p.is_null() {
            eprintln!("FATAL oom size={size} align={align}");
            std::process::exit(2);
        }
        touch(p, size);
        NET_LIVE_BYTES.fetch_add(size, Ordering::Relaxed);
        Blk { p, size, align }
    }
}

fn half_free_compact(v: &mut Vec<Blk>) {
    let mut keep: Vec<Blk> = Vec::with_capacity((v.len() + 1) / 2);
    for (idx, b) in v.drain(..).enumerate() {
        if idx % 2 == 0 {
            keep.push(b);
        }
    }
    *v = keep;
}

#[derive(Default, Clone, Copy)]
struct ProcMem {
    vmrss_kib: u64,
    vmhwm_kib: u64,
    lazyfree_kib: u64,
    anon_kib: u64,
}

fn read_proc_mem() -> ProcMem {
    let mut m = ProcMem::default();
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            let mut it = line.split_whitespace();
            match (it.next(), it.next()) {
                (Some("VmRSS:"), Some(v)) => m.vmrss_kib = v.parse().unwrap_or(0),
                (Some("VmHWM:"), Some(v)) => m.vmhwm_kib = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    if let Ok(rollup) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in rollup.lines() {
            let mut it = line.split_whitespace();
            match (it.next(), it.next()) {
                (Some("LazyFree:"), Some(v)) => m.lazyfree_kib = v.parse().unwrap_or(0),
                (Some("Anonymous:"), Some(v)) => m.anon_kib = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    m
}

fn emit_stage(stage: &str, label: &str, threads: usize, m: ProcMem, baseline_kib: u64) {
    let live_kib = (NET_LIVE_BYTES.load(Ordering::Relaxed) / 1024) as i64;
    let rss_delta = m.vmrss_kib as i64 - baseline_kib as i64;
    let overhead_kib = rss_delta - live_kib;
    println!(
        "RSS|stage={stage}|impl={label}|threads={threads}|vmrss_kib={}|vmhwm_kib={}|lazyfree_kib={}|anon_kib={}|net_live_kib={live_kib}|rss_delta_vs_baseline_kib={rss_delta}|allocator_overhead_kib={overhead_kib}",
        m.vmrss_kib, m.vmhwm_kib, m.lazyfree_kib, m.anon_kib,
    );
}

#[cfg(feature = "purge-current-thread")]
fn per_thread_purge() {
    yimalloc::purge_current_thread();
}

#[cfg(not(feature = "purge-current-thread"))]
fn per_thread_purge() {
    // Intentionally a no-op until `yimalloc::purge_current_thread` lands and
    // root builds with `--features purge-current-thread`.
}

#[cfg(feature = "alloc-mimalloc")]
fn do_global_purge(_label: &str) -> usize {
    // `mi_collect(true)` is linked from libmimalloc-sys (already linked via MiMalloc).
    extern "C" {
        fn mi_collect(force: bool);
    }
    unsafe { mi_collect(true) };
    0 // mi_collect returns void; RSS delta measures reclaimed bytes directly.
}

#[cfg(not(feature = "alloc-mimalloc"))]
fn do_global_purge(_label: &str) -> usize {
    yimalloc::purge()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut threads: usize = std::env::var("BENCH_RSS_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(12);
    let mut scale: f64 = std::env::var("BENCH_RSS_SCALE")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(1.0)
        .max(0.02);
    let mut target_live_mib: Option<f64> = std::env::var("BENCH_RSS_LIVE_MIB")
        .ok()
        .and_then(|s| s.parse::<f64>().ok());

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--threads" if i + 1 < args.len() => {
                threads = args[i + 1].parse().unwrap_or(threads).max(1);
                i += 2;
            }
            "--scale" if i + 1 < args.len() => {
                scale = args[i + 1].parse().unwrap_or(scale).max(0.02);
                i += 2;
            }
            "--target-live-mib" if i + 1 < args.len() => {
                target_live_mib = args[i + 1].parse::<f64>().ok();
                i += 2;
            }
            _ => i += 1,
        }
    }

    // Default per-thread burst mix (Platform A/B comparable):
    //   20,000 small (64 B .. 2 KiB) + 2,000 medium (4 KiB .. 64 KiB) + queue trash.
    let (mut n_small, mut n_med, mut n_msg) = (
        (20_000.0 * scale) as usize,
        (2_000.0 * scale) as usize,
        (512.0 * scale) as usize,
    );
    if let Some(mib) = target_live_mib {
        // Avg small ~1088 B, avg med ~34816 B, queue msg ~2 KiB. Half kept live.
        let per_unit_bytes = 1088.0 + 34816.0 + 0.2 * 2048.0;
        let units_total = (mib * 1024.0 * 1024.0 * 2.0) / per_unit_bytes;
        let units_per_thread = (units_total / threads as f64).max(50.0);
        n_small = (units_per_thread * 0.95) as usize;
        n_med = (units_per_thread * 0.05) as usize;
        n_msg = (units_per_thread * 0.01) as usize;
    }

    let label = impl_label();
    let baseline_mem = read_proc_mem();
    let baseline_kib = baseline_mem.vmrss_kib;
    emit_stage("baseline_start", label, threads, baseline_mem, baseline_kib);

    let burst_done = Arc::new(Barrier::new(threads + 1));
    let half_free_go = Arc::new(Barrier::new(threads + 1));
    let half_free_done = Arc::new(Barrier::new(threads + 1));
    let park_go = Arc::new(Barrier::new(threads + 1));
    let parked_done = Arc::new(Barrier::new(threads + 1));
    let exit_barrier = Arc::new(Barrier::new(threads + 1));

    let mut handles = Vec::with_capacity(threads);
    for t in 0..threads {
        let b_burst = Arc::clone(&burst_done);
        let b_hfg = Arc::clone(&half_free_go);
        let b_hfd = Arc::clone(&half_free_done);
        let b_pg = Arc::clone(&park_go);
        let b_pk = Arc::clone(&parked_done);
        let b_exit = Arc::clone(&exit_barrier);
        let h = std::thread::Builder::new()
            .name(format!("w{t}"))
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64 ^ ((t as u64 + 1) * 0x2545_F491_4F6C_DD1D));
                let mut small: Vec<Blk> = Vec::with_capacity(n_small);
                for _ in 0..n_small {
                    let size = 64 + (rng.next() % 1985) as usize; // 64 B .. 2 KiB
                    small.push(alloc_blk(size, 16));
                }
                const MED: [usize; 8] = [4096, 8192, 12288, 16384, 24576, 32768, 49152, 65536];
                let mut medium: Vec<Blk> = Vec::with_capacity(n_med);
                for _ in 0..n_med {
                    let size = MED[(rng.next() as usize) % MED.len()];
                    medium.push(alloc_blk(size, 16));
                }
                // Per-thread queues of Vec<u8> messages (burst trash).
                let mut queue: Vec<Vec<u8>> = Vec::with_capacity(n_msg);
                for q in 0..n_msg {
                    let mlen = 128 + (q * 37 % 3900);
                    queue.push(vec![(q & 0xff) as u8; mlen]);
                }

                b_burst.wait(); // main measures post_burst
                b_hfg.wait(); // main releases half-free

                half_free_compact(&mut small);
                half_free_compact(&mut medium);
                drop(queue); // burst message trash freed

                b_hfd.wait(); // main measures after_half_free
                b_pg.wait(); // main releases to park

                per_thread_purge();
                b_pk.wait(); // signal per-thread purge complete; main measures after_thread_park_calls

                b_exit.wait(); // stay PARKED & LIVE until main releases us to exit
                drop(small);
                drop(medium);
            })
            .expect("spawn worker");
        handles.push(h);
    }

    burst_done.wait();
    let post_burst = read_proc_mem();
    emit_stage("post_burst", label, threads, post_burst, baseline_kib);
    half_free_go.wait();

    half_free_done.wait();
    let after_hf = read_proc_mem();
    emit_stage("after_half_free", label, threads, after_hf, baseline_kib);
    park_go.wait();

    parked_done.wait();
    let after_pt = read_proc_mem();
    emit_stage("after_thread_park_calls", label, threads, after_pt, baseline_kib);

    let mut parked_purge_bytes = 0usize;
    for _ in 0..3 {
        parked_purge_bytes += do_global_purge(label);
    }
    std::thread::sleep(Duration::from_millis(100));
    let after_gp = read_proc_mem();
    emit_stage("after_global_purge", label, threads, after_gp, baseline_kib);
    println!(
        "RSS_EXTRA|stage=after_global_purge|impl={label}|threads={threads}|purge_returned_bytes={parked_purge_bytes}"
    );

    let retained_at_park_kib = (NET_LIVE_BYTES.load(Ordering::Relaxed) / 1024) as i64;

    exit_barrier.wait();
    for h in handles {
        let _ = h.join();
    }
    std::thread::sleep(Duration::from_millis(100));
    let after_join = read_proc_mem();
    emit_stage("after_join", label, threads, after_join, baseline_kib);

    let mut final_purged = 0usize;
    for _ in 0..3 {
        final_purged += do_global_purge(label);
    }
    std::thread::sleep(Duration::from_millis(500));
    let final_mem = read_proc_mem();
    emit_stage("after_final_purge", label, threads, final_mem, baseline_kib);

    // `free_all` = fraction of burst-attributable RSS (peak - baseline) returned to OS
    // once all live blocks are freed and final purge runs.
    let peak_kib = post_burst.vmrss_kib.max(after_hf.vmhwm_kib);
    let burst_span = peak_kib.saturating_sub(baseline_kib).max(1) as f64;
    let free_all_pct = ((peak_kib.saturating_sub(final_mem.vmrss_kib)) as f64 / burst_span) * 100.0;

    let rss_delta_at_park_kib = after_gp.vmrss_kib as i64 - baseline_kib as i64;
    let overhead_at_gp_kib = rss_delta_at_park_kib - retained_at_park_kib;
    println!(
        "RSS_SUMMARY|impl={label}|threads={threads}|baseline_kib={baseline_kib}|peak_kib={peak_kib}|parked_rss_kib={}|final_kib={}|retained_live_kib={retained_at_park_kib}|rss_delta_at_park_kib={rss_delta_at_park_kib}|overhead_at_global_purge_kib={overhead_at_gp_kib}|free_all_pct={free_all_pct:.2}|final_purge_bytes={final_purged}",
        after_gp.vmrss_kib, final_mem.vmrss_kib,
    );
}

