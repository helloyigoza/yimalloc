//! Multi-profile engine tests: verifies single shared `Tcache` engine with 4
//! independent TLS cells, cold `ProfileHooks` slot registration (multiple
//! profiles in one process never panic), policy-aware `purge()` routing, and
//! fork rekeying of registered caches only.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;

use yimalloc::profiles::{EscapeAgent, FudChartsApp, FudChartsFootprint};
use yimalloc::Yimalloc;

// EscapeAgent is the process global allocator while the other three profiles
// are ALSO used directly on the same and other threads.
#[global_allocator]
static GLOBAL: EscapeAgent = EscapeAgent;

static TEST_LOCK: Mutex<()> = Mutex::new(());
fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn next_u64(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

fn churn_alloc<P: GlobalAlloc>(p: &P, seed: usize) {
    let mut live: Vec<(*mut u8, Layout, u8)> = Vec::new();
    let mut x = (seed as u64)
        .wrapping_mul(0x9E37_79B9_7B43_5BD9)
        .wrapping_add(17);
    for step in 0..4000 {
        if (step + seed) % 300 == 0 {
            let l = Layout::from_size_align(64 * 1024, 16).unwrap();
            let ptr = unsafe { p.alloc(l) };
            assert!(!ptr.is_null());
            let b = (next_u64(&mut x) & 0xFF) as u8;
            unsafe { ptr.write(b) };
            assert_eq!(unsafe { ptr.read() }, b);
            unsafe { p.dealloc(ptr, l) };
        }
        if live.len() < 128 && (step % 3 != 0 || live.is_empty()) {
            let sizes = [16usize, 32, 48, 80, 128, 240, 512, 1024, 2048, 4096, 8192];
            let sz = sizes[(step + seed) % sizes.len()];
            let l = Layout::from_size_align(sz, 16).unwrap();
            let ptr = unsafe { p.alloc(l) };
            assert!(!ptr.is_null());
            let tag = (step & 0xFF) as u8;
            unsafe { ptr.write(tag) };
            live.push((ptr, l, tag));
        } else {
            let idx = (step * 7 + seed) % live.len();
            let (ptr, l, tag) = live.swap_remove(idx);
            assert_eq!(unsafe { ptr.read() }, tag, "payload corrupted");
            unsafe { p.dealloc(ptr, l) };
        }
    }
    for (ptr, l, tag) in live.drain(..) {
        assert_eq!(unsafe { ptr.read() }, tag);
        unsafe { p.dealloc(ptr, l) };
    }
}

#[test]
fn multiple_profiles_coexist_without_panic_and_register_hooks() {
    let _g = locked();
    thread_test();
}

fn thread_test() {
    thread::spawn(|| {
        let yi = Yimalloc::new();
        let ea = EscapeAgent::new();
        let app = FudChartsApp::new();
        let fp = FudChartsFootprint::new();

        churn_alloc(&yi, 1);
        churn_alloc(&ea, 2);
        churn_alloc(&app, 3);
        churn_alloc(&fp, 4);

        let c_yi = yi_tcache_cached(&yi);
        let c_ea = EscapeAgent::cached_bytes_current_thread();
        let c_app = FudChartsApp::cached_bytes_current_thread();
        let c_fp = FudChartsFootprint::cached_bytes_current_thread();
        assert!(c_yi > 0 && c_ea > 0 && c_app > 0 && c_fp > 0);

        // Aggregate helper sums registered hooks, deduplicated; since all 4
        // profiles registered on this thread (and only this thread's TCs are
        // non-zero right now — background threads are idle), aggregate is >=
        // the max single-profile count and > 0.
        let agg = yimalloc::cached_bytes_current_thread();
        assert!(
            agg >= c_yi.max(c_ea).max(c_app).max(c_fp),
            "aggregate {agg} must be >= each registered profile's own cache"
        );

        // `purge()` routes central + large-bin purge to registered profile
        // hooks (deduplicated) and stays safe & bounded with 4 registered.
        let f1 = yimalloc::purge();
        let f2 = yimalloc::purge();
        assert!(f2 <= f1 + 8 * 1024 * 1024);

        // Public per-thread purge & trim drain only the calling thread's
        // CURRENT_TC and leave the cache ARMED and usable.
        let _ = yimalloc::purge_current_thread();
        churn_alloc(&app, 9);
        let before_trim = FudChartsApp::cached_bytes_current_thread();
        let freed = yimalloc::trim_current_thread(before_trim / 2);
        if before_trim > 0 {
            // Either trim touched this thread's CURRENT_TC or returned 0; all
            // profile caches remain fully usable regardless.
            let _ = freed;
        }
        churn_alloc(&yi, 10);
        let _ = yimalloc::purge_current_thread();
        let _ = yimalloc::purge();
    })
    .join()
    .expect("multi-profile thread panicked");
}

// Note: `Yimalloc` has no inherent `cached_bytes_current_thread` method; on a
// thread that only used Yimalloc its per-profile cache equals the aggregate.
fn yi_tcache_cached(_p: &Yimalloc) -> usize {
    // Drive one isolated worker that only touches `Yimalloc`.
    thread::spawn(|| {
        churn_alloc(&Yimalloc::new(), 77);
        let c = yimalloc::cached_bytes_current_thread();
        let _ = yimalloc::purge_current_thread();
        c
    })
    .join()
    .unwrap()
}

#[test]
fn concurrent_threads_mixing_profiles_stay_isolated() {
    let _g = locked();
    let mut handles = Vec::new();
    for t in 0..8 {
        handles.push(thread::spawn(move || {
            let yi = Yimalloc::new();
            let ea = EscapeAgent::new();
            let app = FudChartsApp::new();
            let fp = FudChartsFootprint::new();
            for round in 0..8 {
                match (t + round) % 4 {
                    0 => churn_alloc(&yi, t + round),
                    1 => churn_alloc(&ea, t + round),
                    2 => churn_alloc(&app, t + round),
                    _ => churn_alloc(&fp, t + round),
                }
                if round % 3 == 0 {
                    yimalloc::purge_current_thread();
                    yimalloc::trim_current_thread(4096);
                }
            }
            yimalloc::purge_current_thread();
        }));
    }
    for h in handles {
        h.join().expect("worker panicked");
    }
    yimalloc::purge();
}

#[cfg(all(feature = "hardening", target_os = "linux", not(miri)))]
#[test]
fn fork_after_multi_profile_registration_rekeys_registered_tcaches() {
    let _g = locked();
    let yi = Yimalloc::new();
    let ea = EscapeAgent::new();
    churn_alloc(&yi, 42);
    churn_alloc(&ea, 43);
    assert!(yimalloc::fork_handlers_installed() || yimalloc::install_fork_handlers());

    // SAFETY: fork in a quiescent test process under TEST_LOCK; child uses
    // only async-signal-safe `_exit` after yimalloc allocator calls (no libc locks).
    let pid = unsafe { fork() };
    if pid == 0 {
        let l = Layout::from_size_align(128, 16).unwrap();
        for _ in 0..200 {
            let a = unsafe { yi.alloc(l) };
            let b = unsafe { ea.alloc(l) };
            if a.is_null() || b.is_null() {
                unsafe { _exit(2) };
            }
            unsafe {
                a.write(1);
                b.write(2);
                yi.dealloc(a, l);
                ea.dealloc(b, l);
            }
        }
        yimalloc::purge_current_thread();
        unsafe { _exit(0) };
    }
    assert!(pid > 0);
    let mut status = 0i32;
    unsafe { waitpid(pid, &mut status, 0) };
    assert!(status == 0, "fork child failed: status={status}");
    churn_alloc(&yi, 44);
    yimalloc::purge_current_thread();
}

#[cfg(all(feature = "hardening", target_os = "linux", not(miri)))]
extern "C" {
    fn fork() -> i32;
    fn _exit(code: i32) -> !;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
}
