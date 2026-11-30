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

/// After a successful `install_fork_handlers()`, a plain child that allocates
/// and frees a pooled-size block (64 KiB) and a standalone mapping (2 MiB)
/// must exit 0 with no lock held across the fork.
#[test]
fn fork_child_allocates_64k_and_2m_after_explicit_install() {
    assert!(yimalloc::install_fork_handlers());

    // SAFETY: `fork()` is process-global; the child runs only allocator entry
    // points, `write_bytes`, and `_exit`, all safe in a post-fork single thread.
    let pid = unsafe { fork() };
    if pid == 0 {
        // 64 KiB hits the small/large pool boundary; 2 MiB is a standalone
        // mapping (`> 1 MiB`), so both VM backends are exercised in the child.
        let a = yimalloc::benchmark_alloc(64 << 10, 16);
        let b = yimalloc::benchmark_alloc(2 << 20, 16);
        let ok = !a.is_null() && !b.is_null();
        if ok {
            unsafe {
                core::ptr::write_bytes(a, 0x7A, 64 << 10);
                core::ptr::write_bytes(b, 0x7B, 2 << 20);
                yimalloc::benchmark_dealloc(a, 64 << 10, 16);
                yimalloc::benchmark_dealloc(b, 2 << 20, 16);
            }
        }
        unsafe { _exit(if ok { 0 } else { 13 }) };
    }
    assert!(pid > 0, "fork() failed");
    let mut status = 0i32;
    // SAFETY: `pid` is the child returned by `fork`.
    let waited = unsafe { waitpid(pid, &mut status, 0) };
    assert_eq!(waited, pid, "waitpid failed");
    assert_eq!(status & 0x7F, 0, "child did not exit normally");
    assert_eq!(
        (status >> 8) & 0xFF,
        0,
        "child failed to allocate/free 64 KiB or 2 MiB after fork"
    );
}

/// `fork_handlers_installed()` must agree with `install_fork_handlers()` and
/// never regress from true to false.
#[test]
fn installed_state_is_consistent_and_monotonic() {
    let before = yimalloc::fork_handlers_installed();
    assert!(
        yimalloc::install_fork_handlers(),
        "pthread_atfork registration must succeed on Linux"
    );
    assert!(
        yimalloc::fork_handlers_installed(),
        "installed() reported false right after a successful install"
    );
    // The state is monotonic (INSTALLED is terminal); re-installing must keep
    // it true, never flip back.
    for _ in 0..8 {
        assert!(yimalloc::install_fork_handlers());
        assert!(yimalloc::fork_handlers_installed());
    }
    if before {
        // The constructor or an earlier test already registered the handlers;
        // that must not have been undone by the repeated install calls.
        assert!(yimalloc::fork_handlers_installed());
    }
}

/// Concurrent `install_fork_handlers()`, multi-thread allocation, and `fork()`
/// must never deadlock or leave children unable to allocate.
#[test]
fn concurrent_install_alloc_and_fork_makes_progress() {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut workers = Vec::new();
    for t in 0..4usize {
        let stop = stop.clone();
        workers.push(std::thread::spawn(move || {
            let mut n = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = yimalloc::install_fork_handlers();
                let sz = 32 + ((t * 17 + n) % 8) * 128;
                let p = yimalloc::benchmark_alloc(sz, 16);
                if !p.is_null() {
                    unsafe { yimalloc::benchmark_dealloc(p, sz, 16) };
                }
                n += 1;
            }
        }));
    }
    for _ in 0..4 {
        let pid = unsafe { fork() };
        if pid == 0 {
            unsafe { _exit(child_workload()) };
        }
        assert!(pid > 0, "fork() failed");
        let mut status = 0i32;
        assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
        assert_eq!(status, 0, "fork child failed with status {status}");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for w in workers {
        w.join().unwrap();
    }
}

/// Parent thread populates `Tcache` (bins + spares) and `CENTRAL` lists before
/// calling `fork()`; under `--features hardening` the child must re-key every
/// inherited freelist link for its fresh cookie and continue reusing blocks cleanly.
#[test]
fn fork_child_reuses_parent_tcache_and_central_freelist_safely() {
    assert!(yimalloc::install_fork_handlers());
    let mut ptrs = Vec::new();
    for i in 0..320usize {
        let sz = match i & 3 {
            0 => 32,
            1 => 64,
            2 => 256,
            _ => 1024,
        };
        let p = yimalloc::benchmark_alloc(sz, 16);
        assert!(!p.is_null());
        unsafe { core::ptr::write_bytes(p, 0x3A, sz) };
        ptrs.push((p, sz));
    }
    for &(p, sz) in &ptrs {
        unsafe { yimalloc::benchmark_dealloc(p, sz, 16) };
    }
    let pid = unsafe { fork() };
    if pid == 0 {
        let mut child_ptrs = Vec::new();
        for i in 0..400usize {
            let sz = match i & 3 {
                0 => 32,
                1 => 64,
                2 => 256,
                _ => 1024,
            };
            let p = yimalloc::benchmark_alloc(sz, 16);
            if p.is_null() {
                unsafe { _exit(21) };
            }
            unsafe { core::ptr::write_bytes(p, 0x5E, sz) };
            child_ptrs.push((p, sz));
        }
        for (p, sz) in child_ptrs {
            unsafe { yimalloc::benchmark_dealloc(p, sz, 16) };
        }
        unsafe { _exit(0) };
    }
    assert!(pid > 0, "fork() failed");
    let mut status = 0i32;
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    assert_eq!(status, 0, "fork child failed with status {status}");
}
