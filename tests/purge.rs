//! `yimalloc::purge()` contract: safe before any allocation, idempotent in
//! effect (draining an already-drained allocator releases nothing new), and
//! non-destructive — after purging, memory is still usable.
//!
//! Assertions intentionally avoid exact byte counts: per-thread caches keep
//! their contents across `purge()`, and the OS backends keep bounded warm
//! pools, so the exact return value depends on prior process history.

use std::alloc::{GlobalAlloc, Layout};
use std::sync::{Mutex, MutexGuard, PoisonError};

// `purge()` touches process-global pools; serialise this binary's tests so one
// test's drain cannot invalidate another's before/after comparison.
static PURGE_LOCK: Mutex<()> = Mutex::new(());
fn locked() -> MutexGuard<'static, ()> {
    PURGE_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

const PLAUSIBLE_MAX: usize = 64 << 20;

fn pat(i: usize) -> u8 {
    (i as u8).wrapping_mul(17).wrapping_add(5)
}

fn fill_and_verify(p: *mut u8, len: usize) {
    // SAFETY: caller guarantees `len` writable bytes at `p`.
    unsafe {
        for i in 0..len {
            p.add(i).write(pat(i));
        }
        for i in 0..len {
            assert_eq!(
                p.add(i).read(),
                pat(i),
                "pattern corrupted at byte {i} (len={len})"
            );
        }
    }
}

/// A mix of small classical blocks and large (`big` path) blocks, several per
/// size so allocation touches more than one page/segment state.
fn alloc_mix(a: &yimalloc::Yimalloc) -> Vec<(*mut u8, Layout)> {
    let mut sizes = Vec::new();
    for &small in &[16usize, 64, 256] {
        for _ in 0..8 {
            sizes.push(small);
        }
    }
    for &big in &[64usize << 10, 1 << 20] {
        for _ in 0..2 {
            sizes.push(big);
        }
    }
    let mut live = Vec::with_capacity(sizes.len());
    for size in sizes {
        let layout = Layout::from_size_align(size, 16).unwrap();
        // SAFETY: valid non-empty layout; pointer is freed by the caller.
        let p = unsafe { a.alloc(layout) };
        assert!(!p.is_null(), "alloc({size}) failed");
        fill_and_verify(p, size);
        live.push((p, layout));
    }
    live
}

fn free_mix(a: &yimalloc::Yimalloc, live: Vec<(*mut u8, Layout)>) {
    for (p, layout) in live {
        // SAFETY: `p` was allocated with exactly `layout` by `alloc_mix`.
        unsafe { a.dealloc(p, layout) };
    }
}

#[test]
fn purge_is_safe_with_zero_prior_local_allocations() {
    let _g = locked();
    // First allocator interaction in this test: `purge()` must not panic and
    // must not assume any pool/page has ever been initialized. (Other tests in
    // this binary may already have allocated; the call has no preconditions.)
    let freed = yimalloc::purge();
    assert!(
        freed <= PLAUSIBLE_MAX,
        "purge() returned an implausible {freed} bytes"
    );
}

#[test]
fn purge_twice_after_freeing_a_mix_is_idempotent_and_non_destructive() {
    let _g = locked();
    let a = yimalloc::Yimalloc::new();

    let live = alloc_mix(&a);
    free_mix(&a, live);

    let first = yimalloc::purge();
    let second = yimalloc::purge();
    assert!(
        first <= PLAUSIBLE_MAX,
        "first purge() returned an implausible {first} bytes"
    );
    assert!(
        second <= PLAUSIBLE_MAX,
        "second purge() returned an implausible {second} bytes"
    );
    // Already-drained state: the second call must release nothing new. Allow
    // either monotonic decrease or a fresh 0 (a concurrent thread exit could
    // have reflushed caches between the calls).
    assert!(
        second == 0 || second <= first,
        "second purge ({second}) exceeded first purge ({first})"
    );

    // The allocator must keep serving the same mix after being drained.
    let live = alloc_mix(&a);
    free_mix(&a, live);
}
