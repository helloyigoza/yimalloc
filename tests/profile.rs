#![cfg(feature = "profile")]

//! `profile` feature contract tests.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::{Mutex, MutexGuard, PoisonError};
use yimalloc::profile::{
    self, align_bucket, flush_profile_thread, heap_histogram, profile_enabled, reset_profile,
    size_bucket, snapshot_profile, HeapHistogram, PROFILE_ALIGN_BUCKETS, PROFILE_SIZE_BUCKETS,
};
use yimalloc::{benchmark_alloc, benchmark_dealloc, Yimalloc};

static TEST_LOCK: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn alloc_layout(size: usize, align: usize) -> Layout {
    Layout::from_size_align(size, align).unwrap()
}

#[test]
fn bucket_boundaries_are_clamped_and_panic_free() {
    assert!(profile_enabled());
    assert!(profile::profile_enabled());
    assert_eq!(PROFILE_SIZE_BUCKETS, 54);
    assert_eq!(PROFILE_ALIGN_BUCKETS, 6);
    assert_eq!(size_bucket(0), 0);
    assert_eq!(size_bucket(1), 0);
    assert_eq!(size_bucket(16), 0);
    assert_eq!(size_bucket(17), 1);
    assert_eq!(size_bucket(32), 1);
    assert_eq!(size_bucket(33), 2);
    assert_eq!(size_bucket(64), 3);
    assert_eq!(size_bucket(128), 7);
    assert_eq!(size_bucket(16384), 35);
    assert_eq!(size_bucket(65536), 43);
    // 10 log2 buckets above 64 KiB; >64 MiB clamps into the last bucket.
    assert_eq!(size_bucket(65537), 44);
    assert_eq!(size_bucket(128 * 1024), 44);
    assert_eq!(size_bucket(128 * 1024 + 1), 45);
    assert_eq!(size_bucket(64 * 1024 * 1024), 53);
    assert_eq!(size_bucket(64 * 1024 * 1024 + 1), 53);
    assert_eq!(size_bucket(usize::MAX), 53);
    for sz in [
        0usize,
        1,
        17,
        255,
        256,
        257,
        4096,
        16385,
        65535,
        65536,
        65537,
        1 << 20,
        8 << 20,
        64 << 20,
        usize::MAX,
    ] {
        assert!(size_bucket(sz) < PROFILE_SIZE_BUCKETS, "size {sz}");
    }

    assert_eq!(align_bucket(0), 0);
    assert_eq!(align_bucket(1), 0);
    assert_eq!(align_bucket(16), 0);
    assert_eq!(align_bucket(17), 1);
    assert_eq!(align_bucket(64), 1);
    assert_eq!(align_bucket(65), 2);
    assert_eq!(align_bucket(256), 2);
    assert_eq!(align_bucket(257), 3);
    assert_eq!(align_bucket(1024), 3);
    assert_eq!(align_bucket(1025), 4);
    assert_eq!(align_bucket(4096), 4);
    assert_eq!(align_bucket(4097), 5);
    assert_eq!(align_bucket(usize::MAX), 5);
    for a in [
        0usize,
        1,
        16,
        17,
        64,
        65,
        256,
        257,
        1024,
        1025,
        4096,
        4097,
        usize::MAX,
    ] {
        assert!(align_bucket(a) < PROFILE_ALIGN_BUCKETS, "align {a}");
    }
}

#[test]
fn alloc_dealloc_counts_bytes_and_align_buckets() {
    let _g = locked();
    reset_profile();
    assert_eq!(heap_histogram(), HeapHistogram::default());

    let p = benchmark_alloc(64, 16);
    assert!(!p.is_null());
    let b = size_bucket(64);
    let h = heap_histogram();
    assert_eq!(h.alloc_counts[b], 1);
    assert_eq!(h.alloc_bytes[b], 64);
    assert_eq!(h.align_counts[0], 1);
    assert_eq!(h.dealloc_counts[b], 0);

    unsafe { benchmark_dealloc(p, 64, 16) };
    let h = heap_histogram();
    assert_eq!(h.alloc_counts[b], 1);
    assert_eq!(h.dealloc_counts[b], 1);
    assert_eq!(h.dealloc_bytes[b], 64);
    assert_eq!(h.align_counts[0], 1, "align_counts is alloc-only");

    // Over-aligned request: size bucket follows requested size, alignment
    // bucket records the requested alignment (64 -> bucket 1).
    let q = benchmark_alloc(100, 64);
    assert!(!q.is_null());
    let h = heap_histogram();
    let qb = size_bucket(100);
    assert_eq!(qb, 6);
    assert_eq!(h.alloc_counts[qb], 1);
    assert_eq!(h.alloc_bytes[qb], 100);
    assert_eq!(h.align_counts[1], 1);
    unsafe { benchmark_dealloc(q, 100, 64) };
    let h = heap_histogram();
    assert_eq!(h.dealloc_counts[qb], 1);
    assert_eq!(h.dealloc_bytes[qb], 100);

    // Allocation failure increments alloc_fail_count without touching buckets.
    let fail = benchmark_alloc(1usize << 60, 16);
    assert!(fail.is_null());
    let h = heap_histogram();
    assert_eq!(h.alloc_fail_count, 1);
    assert_eq!(h.alloc_counts[qb], 1);
    reset_profile();
}

#[test]
fn alloc_zeroed_accounts_once_and_zeroes_reused_memory() {
    let _g = locked();
    reset_profile();
    let layout = alloc_layout(128, 16);
    let b = size_bucket(128);

    // Seed the thread cache with dirty bytes so the zeroed allocation must
    // actually clear them.
    let dirty = unsafe { Yimalloc.alloc(layout) };
    assert!(!dirty.is_null());
    unsafe { std::ptr::write_bytes(dirty, 0xA5, 128) };
    unsafe { Yimalloc.dealloc(dirty, layout) };

    let z = unsafe { Yimalloc.alloc_zeroed(layout) };
    assert!(!z.is_null());
    let bytes = unsafe { std::slice::from_raw_parts(z, 128) };
    assert!(
        bytes.iter().all(|&x| x == 0),
        "alloc_zeroed left stale bytes"
    );

    let h = heap_histogram();
    assert_eq!(h.alloc_counts[b], 2);
    assert_eq!(h.alloc_bytes[b], 256);
    assert_eq!(h.dealloc_counts[b], 1);
    assert_eq!(h.dealloc_bytes[b], 128);
    assert_eq!(h.align_counts[0], 2);
    assert_eq!(
        h.alloc_zeroed_count, 1,
        "alloc_zeroed must count exactly once"
    );
    assert_eq!(h.realloc_count, 0);
    assert_eq!(h.alloc_fail_count, 0);

    unsafe { Yimalloc.dealloc(z, layout) };
    assert_eq!(heap_histogram().dealloc_counts[b], 2);
    reset_profile();
}

#[test]
fn realloc_logical_transition_semantics() {
    let _g = locked();

    // 1) Same class, same size: only realloc_count increments.
    reset_profile();
    {
        let l = alloc_layout(64, 16);
        let p = unsafe { Yimalloc.alloc(l) };
        assert!(!p.is_null());
        let q = unsafe { Yimalloc.realloc(p, l, 64) };
        assert_eq!(q, p);
        let h = heap_histogram();
        let b = size_bucket(64);
        assert_eq!(h.alloc_counts[b], 1);
        assert_eq!(h.alloc_bytes[b], 64);
        assert_eq!(h.dealloc_counts[b], 0);
        assert_eq!(h.realloc_count, 1);
        assert_eq!(h.align_counts[0], 1);
        unsafe { Yimalloc.dealloc(q, l) };
        assert_eq!(heap_histogram().dealloc_counts[b], 1);
    }

    // 2) Same class, different requested size: logical dealloc(old)+alloc(new).
    reset_profile();
    {
        let old = alloc_layout(17, 16);
        let p = unsafe { Yimalloc.alloc(old) };
        assert!(!p.is_null());
        let q = unsafe { Yimalloc.realloc(p, old, 32) };
        assert_eq!(q, p);
        let h = heap_histogram();
        let b = size_bucket(17);
        assert_eq!(b, size_bucket(32));
        assert_eq!(b, 1);
        assert_eq!(h.realloc_count, 1);
        assert_eq!(h.alloc_counts[b], 2);
        assert_eq!(h.alloc_bytes[b], 17 + 32);
        assert_eq!(h.dealloc_counts[b], 1);
        assert_eq!(h.dealloc_bytes[b], 17);
        assert_eq!(h.align_counts[0], 2);
        let new_layout = alloc_layout(32, 16);
        unsafe { Yimalloc.dealloc(q, new_layout) };
    }

    // 3) Cross-class: old bucket dealloc + new bucket alloc.
    reset_profile();
    {
        let old = alloc_layout(64, 16);
        let p = unsafe { Yimalloc.alloc(old) };
        assert!(!p.is_null());
        unsafe { std::ptr::write_bytes(p, 0x5A, 64) };
        let q = unsafe { Yimalloc.realloc(p, old, 256) };
        assert!(!q.is_null());
        let head = unsafe { std::slice::from_raw_parts(q, 64) };
        assert!(head.iter().all(|&x| x == 0x5A));
        let h = heap_histogram();
        let old_b = size_bucket(64);
        let new_b = size_bucket(256);
        assert_ne!(old_b, new_b);
        assert_eq!(h.alloc_counts[old_b], 1);
        assert_eq!(h.dealloc_counts[old_b], 1);
        assert_eq!(h.dealloc_bytes[old_b], 64);
        assert_eq!(h.alloc_counts[new_b], 1);
        assert_eq!(h.alloc_bytes[new_b], 256);
        assert_eq!(h.dealloc_counts[new_b], 0);
        assert_eq!(h.realloc_count, 1);
        assert_eq!(h.align_counts[0], 2);
        let new_layout = alloc_layout(256, 16);
        unsafe { Yimalloc.dealloc(q, new_layout) };
    }

    // 4) Big -> big across log2 buckets.
    reset_profile();
    {
        let old = alloc_layout(128 * 1024, 16);
        let p = unsafe { Yimalloc.alloc(old) };
        assert!(!p.is_null());
        unsafe { std::ptr::write_bytes(p, 0x3C, 64) };
        let q = unsafe { Yimalloc.realloc(p, old, 256 * 1024) };
        assert!(!q.is_null());
        let head = unsafe { std::slice::from_raw_parts(q, 64) };
        assert!(head.iter().all(|&x| x == 0x3C));
        let h = heap_histogram();
        let old_b = size_bucket(128 * 1024);
        let new_b = size_bucket(256 * 1024);
        assert_eq!(old_b, 44);
        assert_eq!(new_b, 45);
        assert_eq!(h.alloc_counts[old_b], 1);
        assert_eq!(h.dealloc_counts[old_b], 1);
        assert_eq!(h.dealloc_bytes[old_b], (128 * 1024) as u64);
        assert_eq!(h.alloc_counts[new_b], 1);
        assert_eq!(h.alloc_bytes[new_b], (256 * 1024) as u64);
        assert_eq!(h.realloc_count, 1);
        let new_layout = alloc_layout(256 * 1024, 16);
        unsafe { Yimalloc.dealloc(q, new_layout) };
    }

    // 5) realloc(NULL, n): allocation accounting + realloc_count, no dealloc.
    reset_profile();
    {
        let layout = alloc_layout(64, 16);
        let p = unsafe { Yimalloc.realloc(std::ptr::null_mut(), layout, 48) };
        assert!(!p.is_null());
        let h = heap_histogram();
        let b = size_bucket(48);
        assert_eq!(h.alloc_counts[b], 1);
        assert_eq!(h.alloc_bytes[b], 48);
        assert_eq!(h.align_counts[0], 1);
        assert_eq!(h.realloc_count, 1);
        assert_eq!(h.dealloc_counts[b], 0);
        let alloced = alloc_layout(48, 16);
        unsafe { Yimalloc.dealloc(p, alloced) };
    }

    // 6) Failing realloc preserves the old allocation and its accounting.
    reset_profile();
    {
        let old = alloc_layout(64, 16);
        let p = unsafe { Yimalloc.alloc(old) };
        assert!(!p.is_null());
        unsafe { std::ptr::write_bytes(p, 0x11, 64) };
        let r = unsafe { Yimalloc.realloc(p, old, 1usize << 60) };
        assert!(r.is_null());
        let h = heap_histogram();
        let b = size_bucket(64);
        assert_eq!(h.alloc_counts[b], 1);
        assert_eq!(h.dealloc_counts[b], 0);
        assert_eq!(h.realloc_count, 0);
        assert_eq!(h.alloc_fail_count, 1);
        let bytes = unsafe { std::slice::from_raw_parts(p, 64) };
        assert!(bytes.iter().all(|&x| x == 0x11));
        unsafe { Yimalloc.dealloc(p, old) };
        assert_eq!(heap_histogram().dealloc_counts[b], 1);
    }
    reset_profile();
}

#[test]
fn cross_thread_alloc_free_accounting_and_exit_flush() {
    let _g = locked();
    reset_profile();

    // Allocate on the main thread and free that block on a worker thread:
    // dealloc is recorded on the freeing thread and committed on thread exit.
    let p = benchmark_alloc(128, 8);
    assert!(!p.is_null());
    let p_addr = p as usize;
    let main_hist = heap_histogram();
    assert_eq!(main_hist.alloc_counts[size_bucket(128)], 1);
    assert_eq!(main_hist.dealloc_counts[size_bucket(128)], 0);

    let worker = std::thread::spawn(move || {
        unsafe { benchmark_dealloc(p_addr as *mut u8, 128, 8) };
        let q = benchmark_alloc(64, 16);
        assert!(!q.is_null());
        unsafe { benchmark_dealloc(q, 64, 16) };
    });
    worker.join().unwrap();

    let snap = snapshot_profile();
    let h = snap.histogram;
    let b128 = size_bucket(128);
    let b64 = size_bucket(64);
    assert_eq!(h.alloc_counts[b128], 1);
    assert_eq!(h.dealloc_counts[b128], 1);
    assert_eq!(h.alloc_bytes[b128], 128);
    assert_eq!(h.dealloc_bytes[b128], 128);
    assert_eq!(h.alloc_counts[b64], 1);
    assert_eq!(h.dealloc_counts[b64], 1);
    assert_eq!(h.realloc_count, 0);
    assert!(
        snap.threads_committed >= 1,
        "thread-exit flush must commit the worker profile"
    );
    assert!(snap.peak_rss_bytes > 0);
    assert!(snap.rss_bytes.is_some());
    reset_profile();
}

#[test]
fn explicit_flush_merges_snapshot_and_reset_clears() {
    let _g = locked();
    reset_profile();

    let p = benchmark_alloc(96, 16);
    assert!(!p.is_null());
    let b = size_bucket(96);
    assert_eq!(heap_histogram().alloc_counts[b], 1);

    flush_profile_thread();
    let s1 = snapshot_profile();
    assert_eq!(s1.histogram.alloc_counts[b], 1);
    assert_eq!(s1.histogram.alloc_bytes[b], 96);
    assert_eq!(s1.threads_committed, 1);

    // Snapshot again without new activity: values must not double-count.
    let s2 = snapshot_profile();
    assert_eq!(s2.histogram.alloc_counts[b], 1);
    assert_eq!(s2.histogram.alloc_bytes[b], 96);

    // New local activity merges on top of the committed totals.
    let q = benchmark_alloc(96, 16);
    assert!(!q.is_null());
    let h = heap_histogram();
    assert_eq!(h.alloc_counts[b], 2);
    assert_eq!(h.alloc_bytes[b], 192);

    reset_profile();
    let s3 = snapshot_profile();
    assert_eq!(s3.histogram, HeapHistogram::default());
    assert_eq!(s3.threads_committed, 0);

    // Snapshot after reset still reports live diagnostics.
    let s4 = snapshot_profile();
    assert_eq!(s4.histogram, HeapHistogram::default());
    assert!(s4.peak_rss_bytes > 0);

    unsafe {
        benchmark_dealloc(p, 96, 16);
        benchmark_dealloc(q, 96, 16);
    }
    reset_profile();
}

#[test]
fn slow_counters_increment_at_slow_paths_and_purge() {
    let _g = locked();
    reset_profile();

    // Purge accounting first: exactly one call / byte total.
    let purged = yimalloc::purge();
    let h = heap_histogram();
    assert_eq!(h.slow.purge_calls, 1);
    assert_eq!(h.slow.purge_bytes, purged as u64);
    assert!(h.slow.purge_warm_calls >= 1);
    assert!(h.slow.purge_large_bin_calls >= 1);

    // Small alloc/free enough to overflow the thread cache and force slow
    // paths (arm, refill, central lock, flush, dealloc overflow).
    let mut ptrs = Vec::new();
    for _ in 0..1500 {
        let p = benchmark_alloc(64, 16);
        assert!(!p.is_null());
        ptrs.push(p);
    }
    for p in ptrs {
        unsafe { benchmark_dealloc(p, 64, 16) };
    }
    let h = heap_histogram();
    assert!(h.slow.try_arm > 0, "try_arm must fire on first slow path");
    assert!(h.slow.alloc_slow > 0, "alloc_slow must fire");
    assert!(h.slow.refill > 0, "refill must fire");
    assert!(h.slow.central_lock > 0, "central_lock must fire");
    assert!(h.slow.dealloc_overflow > 0, "dealloc_overflow must fire");
    assert!(h.slow.flush_slow > 0, "flush_slow must fire");
    assert!(h.slow.new_page > 0, "new_page must fire on fresh pages");

    // Thread exit drain + cached bytes + exit flush.
    let worker = std::thread::spawn(|| {
        let mut v = Vec::new();
        for _ in 0..200 {
            let p = benchmark_alloc(128, 16);
            assert!(!p.is_null());
            v.push(p);
        }
        for p in v {
            unsafe { benchmark_dealloc(p, 128, 16) };
        }
    });
    worker.join().unwrap();
    let snap = snapshot_profile();
    assert!(
        snap.histogram.slow.thread_exit_drains >= 1,
        "thread exit drain must be counted"
    );
    assert!(
        snap.histogram.slow.thread_exit_cached_bytes > 0,
        "thread exit should report the thread cache it drained"
    );

    // Large-object path touches large cache/bin/huge slow counters.
    let big = benchmark_alloc(64 * 1024, 16);
    assert!(!big.is_null());
    unsafe { benchmark_dealloc(big, 64 * 1024, 16) };
    let h = heap_histogram();
    assert!(h.slow.big_dealloc > 0 || h.slow.large_cache_push > 0);
    assert!(h.slow.large_cache_hit + h.slow.large_cache_miss > 0);

    reset_profile();
}

#[cfg(all(target_os = "linux", not(miri)))]
extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(status: i32) -> !;
}

#[cfg(all(target_os = "linux", not(miri)))]
fn child_profile_check() -> i32 {
    // The atfork child handler must have cleared committed totals + the
    // forking thread's local counters.
    let h = heap_histogram();
    if h != HeapHistogram::default() {
        return 31;
    }
    if snapshot_profile().threads_committed != 0 {
        return 32;
    }
    let p = benchmark_alloc(64, 16);
    if p.is_null() {
        return 33;
    }
    let b = size_bucket(64);
    let h = heap_histogram();
    if h.alloc_counts[b] != 1 || h.alloc_bytes[b] != 64 {
        return 34;
    }
    unsafe { benchmark_dealloc(p, 64, 16) };
    let h = heap_histogram();
    if h.dealloc_counts[b] != 1 {
        return 35;
    }
    0
}

#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn fork_child_resets_profile_and_parent_is_unaffected() {
    let _g = locked();
    assert!(yimalloc::install_fork_handlers());
    reset_profile();

    let p = benchmark_alloc(64, 16);
    assert!(!p.is_null());
    unsafe { benchmark_dealloc(p, 64, 16) };
    flush_profile_thread();

    let q = benchmark_alloc(128, 16);
    assert!(!q.is_null());

    let parent_before = heap_histogram();
    assert_eq!(parent_before.alloc_counts[size_bucket(64)], 1);
    assert_eq!(parent_before.alloc_counts[size_bucket(128)], 1);

    let pid = unsafe { fork() };
    if pid == 0 {
        let code = child_profile_check();
        unsafe { _exit(code) };
    }
    assert!(pid > 0, "fork failed");
    let mut status = 0i32;
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    assert_eq!(status & 0x7F, 0, "child terminated by signal: {status}");
    assert_eq!(
        (status >> 8) & 0xFF,
        0,
        "child profile check failed: code {}",
        (status >> 8) & 0xFF
    );

    let parent_after = heap_histogram();
    assert_eq!(
        parent_after, parent_before,
        "fork child must not alter the parent's profile state"
    );

    unsafe { benchmark_dealloc(q, 128, 16) };
    reset_profile();
}
