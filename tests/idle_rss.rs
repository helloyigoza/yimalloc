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
            let mut live: Vec<(*mut u8, usize)> = Vec::with_capacity(2048);
            for _ in 0..20_000usize {
                // 16..=4096 in 2048-block waves exercises real central spill (~4 MiB/thread).
                let size = 16 + (xorshift64(&mut rng) as usize % (4096 - 16 + 1));
                // SAFETY: internal instance; freed below.
                let p = yimalloc::benchmark_alloc(size, 16);
                assert!(!p.is_null(), "alloc({size}) failed");
                live.push((p, size));
                if live.len() == 2048 {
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
            // 100 large-object alloc/frees in 20-block waves (> TCACHE_LARGE_BUDGET)
            // so overflowed granules reach LARGE_POOL and become reclaimable by purge().
            let mut large_live = [core::ptr::null_mut::<u8>(); 20];
            for _ in 0..5 {
                for slot in &mut large_live {
                    // SAFETY: internal instance; freed immediately in the wave below.
                    let p = yimalloc::benchmark_alloc(64 * 1024, 16);
                    assert!(!p.is_null(), "64 KiB alloc failed");
                    *slot = p;
                }
                for slot in &mut large_live {
                    // SAFETY: matching free.
                    unsafe { yimalloc::benchmark_dealloc(*slot, 64 * 1024, 16) };
                    *slot = core::ptr::null_mut();
                }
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
    // 96 MiB while workers stay parked: bounded per-thread caches plus os pools.
    let bound = baseline + 96 * 1024;
    assert!(
        post_purge <= bound,
        "idle RSS {post_purge} KiB exceeds baseline {baseline} KiB + 96 MiB"
    );

    // Once all burst threads have exited (draining their TLS caches) and
    // purge() drains TRANSFER rings, central chains, loose lists, and empty
    // pages, residual RSS must collapse close to baseline.
    let mut exit_freed = 0usize;
    for _ in 0..3 {
        exit_freed += yimalloc::purge();
    }
    thread::sleep(Duration::from_millis(200));
    let post_exit_rss = vm_rss_kb().expect("VmRSS disappeared");
    println!(
        "VmRSS after exit+purge: {post_exit_rss} KiB (exit_purge={exit_freed} bytes, delta={} KiB)",
        post_exit_rss as isize - baseline as isize
    );
    let post_exit_bound = baseline + 8 * 1024;
    assert!(
        post_exit_rss <= post_exit_bound,
        "post-exit idle RSS {post_exit_rss} KiB exceeds baseline {baseline} KiB + 8 MiB"
    );
}
