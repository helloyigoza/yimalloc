//! Idle-RSS regression: after a multi-thread burst settles, `purge()` must
//! return the working set to near the pre-burst baseline.

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

/// VmRSS in KiB from `/proc/self/status`, or `None` when unavailable.
fn vm_rss_kb() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb = rest.split_whitespace().next()?.parse::<usize>().ok()?;
            return Some(kb);
        }
    }
    None
}

fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

const THREADS: usize = 12;

#[test]
fn idle_rss_returns_near_baseline_after_purge() {
    // purge() deliberately has no experimental-backend hook (src/lib.rs), so it
    // legitimately returns 0 and releases nothing when one owns the allocator.
    if cfg!(any(
        feature = "x-slab",
        feature = "x-freelist",
        feature = "x-arena",
        feature = "x-bitmap"
    )) {
        println!("SKIP: experimental backend owns the allocator; purge() has no hook for it (see lib.rs purge docs)");
        return;
    }
    let Some(baseline) = vm_rss_kb() else {
        eprintln!("skipped: /proc/self/status unavailable");
        return;
    };

    let parked = Arc::new(Barrier::new(THREADS + 1));
    let release = Arc::new(Barrier::new(THREADS + 1));
    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let parked = Arc::clone(&parked);
        let release = Arc::clone(&release);
        handles.push(thread::spawn(move || {
            let mut rng = 0xDEAD_BEEF_CAFE_F00Du64 ^ (tid as u64 + 1);
            let mut live: Vec<(*mut u8, usize)> = Vec::with_capacity(512);
            for _ in 0..20_000usize {
                // 16..=1024 keeps the peak working set ~10 MiB/thread.
                let size = 16 + (xorshift64(&mut rng) as usize % (1024 - 16 + 1));
                // SAFETY: internal instance; freed below.
                let p = yimalloc::benchmark_alloc(size, 16);
                assert!(!p.is_null(), "alloc({size}) failed");
                live.push((p, size));
                if live.len() == 512 {
                    for (p, size) in live.drain(..) {
                        // SAFETY: pointer allocated above.
                        unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
                    }
                }
            }
            for (p, size) in live.drain(..) {
                // SAFETY: pointer allocated above.
                unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
            }
            // 100 large-object rounds, freed so their granules are reclaimable.
            for _ in 0..100 {
                // SAFETY: internal instance; freed immediately.
                let p = yimalloc::benchmark_alloc(64 * 1024, 16);
                assert!(!p.is_null(), "64 KiB alloc failed");
                // SAFETY: matching free.
                unsafe { yimalloc::benchmark_dealloc(p, 64 * 1024, 16) };
            }
            // Keep the thread alive with its (bounded) caches parked.
            parked.wait();
            release.wait();
        }));
    }

    // Wait until every worker has burst and freed, then measure.
    parked.wait();
    let after_burst = vm_rss_kb().expect("VmRSS disappeared");
    let mut freed = 0usize;
    for _ in 0..3 {
        freed += yimalloc::purge();
    }
    thread::sleep(Duration::from_secs(1));
    let post_purge = vm_rss_kb().expect("VmRSS disappeared");
    release.wait();
    for h in handles {
        h.join().expect("worker thread panicked");
    }

    println!("VmRSS baseline   : {baseline} KiB");
    println!("VmRSS after burst: {after_burst} KiB");
    println!("VmRSS post-purge : {post_purge} KiB (purge returned {freed} bytes)");

    assert!(freed > 0, "purge() released nothing after a large burst");
    // 96 MiB: per-thread bounded caches (12 * 512 KiB) plus os warm pools.
    let bound = baseline + 96 * 1024;
    assert!(
        post_purge <= bound,
        "idle RSS {post_purge} KiB exceeds baseline {baseline} KiB + 96 MiB"
    );
}
