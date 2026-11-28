//! `fork()` safety: the allocator registers its own `pthread_atfork` handlers
//! from a process constructor, so a `#[global_allocator]` (or plain library)
//! user is covered without `LD_PRELOAD`. A child created while other threads
//! churn must be able to allocate and exit cleanly instead of deadlocking on a
//! lock that was held at `fork()` time.
//!
//! Gated to Linux outside Miri: `fork()` is not available on all targets and
//! Miri does not support it.

#![cfg(all(target_os = "linux", not(miri)))]

use std::time::{Duration, Instant};

extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(status: i32) -> !;
}

/// Child process body: exercise every allocator route, then exit.
///
/// Small blocks request `align > 16` on purpose: that routes them through
/// `classical` even when experimental routes are compiled in. The experiment
/// modules keep their own locks outside the `pthread_atfork` protocol, so a
/// child that allocated through them could inherit a lock held by a churning
/// parent thread and deadlock. The routes exercised here (classical pages,
/// over-aligned classes, big-object pools) are exactly the ones `prepare`
/// serializes.
fn child_workload() -> i32 {
    for round in 0..8u32 {
        // Small classical route (Tcache -> CENTRAL / page pool).
        let a = yimalloc::benchmark_alloc(64, 64);
        let b = yimalloc::benchmark_alloc(4096, 64);
        // Over-aligned route (still classical, higher class alignment).
        let c = yimalloc::benchmark_alloc(128, 256);
        // Big-object route (LargeBins / LargeSegmentPool / mmap).
        let d = yimalloc::benchmark_alloc(200_000, 16);
        if a.is_null() || b.is_null() || c.is_null() || d.is_null() {
            return 11;
        }
        unsafe {
            core::ptr::write_bytes(a, round as u8, 64);
            core::ptr::write_bytes(b, round as u8 | 0x80, 4096);
            core::ptr::write_bytes(c, 0x5C, 128);
            core::ptr::write_bytes(d, 0x3D, 200_000);
        }
        // Free in a shuffled order so pages/segments transition through the
        // reclaim paths (avail list, empty-page hysteresis, segment unmap).
        unsafe {
            yimalloc::benchmark_dealloc(b, 4096, 64);
            yimalloc::benchmark_dealloc(d, 200_000, 16);
            yimalloc::benchmark_dealloc(a, 64, 64);
            yimalloc::benchmark_dealloc(c, 128, 256);
        }
    }
    0
}

#[test]
fn install_fork_handlers_is_idempotent_and_succeeds_on_linux() {
    assert!(
        yimalloc::install_fork_handlers(),
        "pthread_atfork registration must succeed on Linux"
    );
    // Repeated calls must not register a second set of handlers (that would
    // acquire every ForkMutex twice in `prepare` and deadlock).
    for _ in 0..16 {
        assert!(yimalloc::install_fork_handlers());
    }
}

#[test]
fn fork_while_threads_churn_leaves_child_allocator_usable() {
    assert!(yimalloc::install_fork_handlers());

    // Background churn keeps the allocator's central locks, transfer rings and
    // page pools busy, which is exactly the state that deadlocks a fork child
    // when no atfork handlers are registered.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut churners = Vec::new();
    for tid in 0..4u32 {
        let stop = stop.clone();
        churners.push(std::thread::spawn(move || {
            let mut i = tid;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let size = 16 + ((i as usize) % 32) * 32;
                let p = yimalloc::benchmark_alloc(size, 16);
                if !p.is_null() {
                    unsafe { core::ptr::write_bytes(p, i as u8, size) };
                    unsafe { yimalloc::benchmark_dealloc(p, size, 16) };
                }
                let big = yimalloc::benchmark_alloc(70_000, 16);
                if !big.is_null() {
                    unsafe { yimalloc::benchmark_dealloc(big, 70_000, 16) };
                }
                i = i.wrapping_add(1);
            }
        }));
    }

    // Give the churners time to enter the allocator's slow paths.
    std::thread::sleep(Duration::from_millis(50));

    let mut failures = 0;
    for _ in 0..8 {
        // SAFETY: `fork()` is process-global; the child only runs allocator
        // entry points and `_exit`, both safe in a post-fork single thread.
        let pid = unsafe { fork() };
        if pid == 0 {
            let code = child_workload();
            unsafe { _exit(code) };
        }
        assert!(pid > 0, "fork() failed");
        let mut status = 0i32;
        // SAFETY: `pid` is the child returned by `fork`.
        let waited = unsafe { waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid, "waitpid failed");
        let exited = (status & 0x7F) == 0;
        let code = (status >> 8) & 0xFF;
        if !exited || code != 0 {
            failures += 1;
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in churners {
        h.join().expect("churn thread panicked");
    }

    assert_eq!(failures, 0, "a forked child failed to allocate and exit 0");
}

#[test]
fn fork_child_can_allocate_after_parent_allocates_in_other_threads() {
    // Narrower variant: parent allocations stay live across the fork; the child
    // must still be able to allocate and free without touching a held lock.
    assert!(yimalloc::install_fork_handlers());
    let live = yimalloc::benchmark_alloc(8192, 64);
    assert!(!live.is_null());

    let deadline = Instant::now() + Duration::from_millis(30);
    let churn = std::thread::spawn(move || {
        while Instant::now() < deadline {
            let p = yimalloc::benchmark_alloc(512, 16);
            if !p.is_null() {
                unsafe { yimalloc::benchmark_dealloc(p, 512, 16) };
            }
        }
    });

    let pid = unsafe { fork() };
    if pid == 0 {
        // align > 16 keeps this on the classical route even with experimental
        // features compiled in (see `child_workload` for why that matters).
        let a = yimalloc::benchmark_alloc(16, 64);
        let b = yimalloc::benchmark_alloc(1 << 20, 16);
        let ok = !a.is_null() && !b.is_null();
        if ok {
            unsafe {
                core::ptr::write_bytes(a, 0xAA, 16);
                core::ptr::write_bytes(b, 0xBB, 1 << 20);
                yimalloc::benchmark_dealloc(a, 16, 64);
                yimalloc::benchmark_dealloc(b, 1 << 20, 16);
            }
        }
        unsafe { _exit(if ok { 0 } else { 12 }) };
    }
    assert!(pid > 0);
    churn.join().expect("churn thread panicked");

    let mut status = 0i32;
    let waited = unsafe { waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid);
    assert_eq!((status & 0x7F), 0, "child did not exit normally");
    assert_eq!(
        (status >> 8) & 0xFF,
        0,
        "child failed to allocate after fork"
    );

    unsafe { yimalloc::benchmark_dealloc(live, 8192, 64) };
}
