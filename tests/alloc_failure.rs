//! Allocation-failure behavior: what the allocator does when the kernel says no.
//!
//! A general-purpose allocator must never abort, unwind, or corrupt live data
//! when an allocation fails. `GlobalAlloc` contracts return null; C `realloc`
//! must leave the original block untouched (ISO C / POSIX). These paths are
//! impossible to reach in a normal test run, so the test forks a child and
//! lowers `RLIMIT_AS` to make `mmap` fail deterministically, then verifies the
//! allocator's behavior and exits with a status code.
//!
//! Gated to Linux outside Miri: `fork()`/`setrlimit` are unavailable elsewhere.

#![cfg(all(target_os = "linux", not(miri)))]

use std::alloc::{GlobalAlloc, Layout};

extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn _exit(status: i32) -> !;
    fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
    fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    fn getpid() -> i32;
}

#[repr(C)]
struct Rlimit {
    cur: u64,
    max: u64,
}

const RLIMIT_AS: i32 = 9;

/// Lower the address-space limit to (current usage + `headroom`).
///
/// Returns false when the limit could not be tightened, in which case the child
/// exits with a distinct code and the parent reports a skip instead of a false
/// pass.
fn cap_address_space(headroom: u64) -> bool {
    // Read the existing soft limit; `RLIM_INFINITY` on Linux is u64::MAX.
    let mut rl = Rlimit { cur: 0, max: 0 };
    // SAFETY: `rl` is a valid, writable `rlimit` struct and RLIMIT_AS is a
    // valid resource constant.
    if unsafe { getrlimit(RLIMIT_AS, &mut rl) } != 0 {
        return false;
    }
    // Measure current VM usage from /proc/self/statm (pages).
    let statm = match std::fs::read_to_string("/proc/self/statm") {
        Ok(s) => s,
        Err(_) => return false,
    };
    // Field 1 is total program size in pages.
    let pages: u64 = match statm.split_whitespace().next().and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => return false,
    };
    let page_size = 4096u64;
    let current = pages.saturating_mul(page_size);
    let target = current.saturating_add(headroom).max(16 << 20);
    if rl.cur != u64::MAX && rl.cur <= target {
        return false; // already tighter than requested; nothing to prove
    }
    let new_limit = Rlimit {
        cur: target,
        max: rl.max,
    };
    // SAFETY: `new_limit` is a valid `rlimit` struct.
    unsafe { setrlimit(RLIMIT_AS, &new_limit) == 0 }
}

fn child_checks() -> i32 {
    const E_SKIP: i32 = 70;
    const E_HUGE_ALLOC_NOT_NULL: i32 = 71;
    const E_REALLOC_BROKE_CONTENTS: i32 = 72;
    const E_REALLOC_TOO_SMALL: i32 = 73;
    const E_ZEROED_NOT_NULL: i32 = 74;
    const E_RECOVER_FAILED: i32 = 75;

    if !cap_address_space(32 << 20) {
        return E_SKIP;
    }

    let inst = yimalloc::Yimalloc::new();

    // 1) A request far beyond the cap must return null, not abort.
    let huge = Layout::from_size_align(1u64 as usize * 1024 * 1024 * 1024 * 1024, 16).unwrap();
    // SAFETY: valid non-empty layout; we only read the returned pointer.
    if !unsafe { inst.alloc(huge) }.is_null() {
        return E_HUGE_ALLOC_NOT_NULL;
    }
    // Same for calloc/alloc_zeroed.
    // SAFETY: same layout contract.
    if !unsafe { inst.alloc_zeroed(huge) }.is_null() {
        return E_ZEROED_NOT_NULL;
    }

    // 2) A live block must survive a failing realloc with its bytes intact.
    let layout = Layout::from_size_align(4096, 16).unwrap();
    // SAFETY: valid non-empty layout.
    let p = unsafe { inst.alloc(layout) };
    if p.is_null() {
        return E_RECOVER_FAILED;
    }
    // SAFETY: `p` has 4096 writable bytes.
    unsafe {
        for i in 0..4096 {
            p.add(i).write((i as u8).wrapping_mul(29).wrapping_add(7));
        }
    }
    // SAFETY: `p` is live with `layout`; usize::MAX-4096 fails in layout math.
    let q = unsafe { inst.realloc(p, layout, usize::MAX - 4096) };
    if !q.is_null() {
        // A "success" here would be a bug: the size cannot be satisfied.
        return E_REALLOC_TOO_SMALL;
    }
    // SAFETY: `p` must still be live and unmodified after the failed realloc.
    unsafe {
        for i in 0..4096 {
            let want = (i as u8).wrapping_mul(29).wrapping_add(7);
            if p.add(i).read() != want {
                return E_REALLOC_BROKE_CONTENTS;
            }
        }
    }

    // 3) A realloc that needs a *movable* large block must also fail cleanly.
    let big_layout = Layout::from_size_align(8 << 20, 16).unwrap();
    // SAFETY: valid non-empty layout.
    let big = unsafe { inst.alloc(big_layout) };
    if !big.is_null() {
        // SAFETY: `big` has 8 MiB writable bytes.
        unsafe { std::ptr::write_bytes(big, 0x5C, 16) };
        // SAFETY: `big` is live with `big_layout`.
        let grown = unsafe { inst.realloc(big, big_layout, 1 << 40) };
        if !grown.is_null() {
            return E_REALLOC_TOO_SMALL;
        }
        // SAFETY: the original block must still be valid after the failure.
        if unsafe { big.read() } != 0x5C {
            return E_REALLOC_BROKE_CONTENTS;
        }
        // SAFETY: matches the original allocation.
        unsafe { inst.dealloc(big, big_layout) };
    }

    // 4) After the failures the allocator must still serve normal requests.
    // SAFETY: matching dealloc below.
    let r = unsafe { inst.alloc(layout) };
    if r.is_null() {
        return E_RECOVER_FAILED;
    }
    // SAFETY: `r` has 4096 writable bytes.
    unsafe { std::ptr::write_bytes(r, 0xA5, 4096) };
    // SAFETY: matches the allocation.
    unsafe { inst.dealloc(r, layout) };

    // SAFETY: matches the first allocation; must be freed exactly once.
    unsafe { inst.dealloc(p, layout) };
    0
}

/// Run `child_checks` in a forked child so the lowered `RLIMIT_AS` cannot affect
/// the test harness, then decode the exit status.
fn run_in_child() -> Result<(), String> {
    // SAFETY: `fork()` with no locks held by this test; the child only uses the
    // allocator and `_exit`.
    let pid = unsafe { fork() };
    if pid == 0 {
        let code = child_checks();
        unsafe { _exit(code) };
    }
    assert!(pid > 0, "fork() failed");
    let mut status = 0i32;
    // SAFETY: `pid` is the child we just forked.
    let waited = unsafe { waitpid(pid, &mut status, 0) };
    if waited != pid {
        return Err(format!("waitpid returned {waited}"));
    }
    let normal = (status & 0x7F) == 0;
    let code = (status >> 8) & 0xFF;
    if !normal {
        return Err(format!(
            "child died by signal {} (allocator aborted rather than returning null)",
            status & 0x7F
        ));
    }
    match code {
        0 => Ok(()),
        70 => Err("SKIP: could not lower RLIMIT_AS in the child".into()),
        71 => Err("huge alloc(1 TiB) returned non-null under RLIMIT_AS".into()),
        72 => Err("failed realloc corrupted the original block".into()),
        73 => Err("unsatisfiable realloc reported success".into()),
        74 => Err("huge alloc_zeroed(1 TiB) returned non-null under RLIMIT_AS".into()),
        75 => Err("allocator could not serve a normal request after OOM".into()),
        other => Err(format!("child exited with unexpected code {other}")),
    }
}

#[test]
fn oom_paths_return_null_and_preserve_live_blocks() {
    match run_in_child() {
        Ok(()) => {}
        Err(msg) if msg.starts_with("SKIP") => {
            // Do not fail the suite on a sandbox that forbids setrlimit.
            eprintln!("{msg}");
        }
        Err(msg) => panic!("{msg}"),
    }
}

#[test]
fn c_abi_oom_preserves_pointer_and_errno_contract() {
    #[cfg(not(feature = "c-abi"))]
    {
        eprintln!("skipped: --features c-abi not enabled");
    }
    #[cfg(feature = "c-abi")]
    {
        const E_SKIP: i32 = 70;
        // SAFETY: fork with only allocator calls in the child.
        let pid = unsafe { fork() };
        if pid == 0 {
            let mut code = 0;
            if !cap_address_space(32 << 20) {
                code = E_SKIP;
            } else {
                unsafe {
                    // `yi_c_realloc` must fail without freeing the original.
                    let p = yimalloc::cabi::yi_c_malloc(4096);
                    if p.is_null() {
                        code = 80;
                    } else {
                        for i in 0..4096 {
                            p.add(i).write((i as u8) ^ 0x3C);
                        }
                        // Allocate-before-free means the old pointer survives.
                        let q = yimalloc::cabi::yi_c_realloc(p, 1usize << 40);
                        if !q.is_null() {
                            code = 81;
                        } else {
                            let mut ok = true;
                            for i in 0..4096 {
                                if p.add(i).read() != ((i as u8) ^ 0x3C) {
                                    ok = false;
                                    break;
                                }
                            }
                            if !ok {
                                code = 82;
                            }
                        }
                        yimalloc::cabi::yi_c_free(p);
                    }
                }
            }
            unsafe { _exit(code) };
        }
        assert!(pid > 0);
        let mut status = 0i32;
        // SAFETY: `pid` is our child.
        let waited = unsafe { waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        assert_eq!((status & 0x7F), 0, "C-ABI child died by signal");
        match (status >> 8) & 0xFF {
            0 => {}
            70 => eprintln!("SKIP: could not lower RLIMIT_AS"),
            80 => panic!("yi_c_malloc failed under a generous cap"),
            81 => panic!("yi_c_realloc(1 TiB) reported success"),
            82 => panic!("failed yi_c_realloc corrupted the original block"),
            other => panic!("unexpected child code {other}"),
        }
    }
}

/// `getpid` is referenced to keep the extern block honest on platforms where
/// the linker is strict about unused declarations.
#[test]
fn process_sanity() {
    // SAFETY: `getpid` has no preconditions.
    assert!(unsafe { getpid() } > 0);
}

// DEFERRED: staged small-page OOM (allocator exhausts small-page backing but
// the kernel call succeeds on a later retry). Reproducing it needs deterministic
// fault injection into `os::alloc_small_page` / the page-refill path, which
// cannot be done through the public surface and would require either a seam
// (`#[cfg(test)]` failure counter inside `src/os.rs`) or an LD_PRELOAD-style
// interposition of `mmap`. Neither is available to a pure-Rust integration
// test without new dependencies or `libc`, so the current `RLIMIT_AS` child
// test above covers only the "kernel says no" variant.

fn oom_purge_child() -> i32 {
    const E_SKIP: i32 = 70;
    const E_PREFILL_FAILED: i32 = 81;
    const E_RECOVERED_ALLOC_FAILED: i32 = 83;

    if !cap_address_space(32 << 20) {
        return E_SKIP;
    }
    let inst = yimalloc::Yimalloc::new();
    // Fill LARGE_BINS_ARR across three per-bin buckets (8 MiB each, 24 MiB
    // total). Freeing puts the blocks into the global bins rather than
    // unmapping their pool segments, so this virtual address space remains
    // pinned until OOM recovery drains the bins.
    let mut live: Vec<(*mut u8, Layout)> = Vec::new();
    for &(size, count) in &[(64usize << 10, 128usize), (128 << 10, 64), (256 << 10, 32)] {
        let layout = Layout::from_size_align(size, 16).unwrap();
        for _ in 0..count {
            let p = unsafe { inst.alloc(layout) };
            if p.is_null() {
                return E_PREFILL_FAILED;
            }
            live.push((p, layout));
        }
    }
    for (p, layout) in live {
        unsafe { inst.dealloc(p, layout) };
    }

    // A 16 MiB standalone request cannot fit while the 24 MiB is pinned in
    // LARGE_BINS_ARR; purge_cached_va_on_oom must drain the bins and retry.
    let big_layout = Layout::from_size_align(16 << 20, 16).unwrap();
    let p = unsafe { inst.alloc(big_layout) };
    if p.is_null() {
        return E_RECOVERED_ALLOC_FAILED;
    }
    unsafe {
        core::ptr::write_bytes(p, 0x5A, 4096);
        inst.dealloc(p, big_layout);
    }
    0
}

#[test]
fn oom_recovery_drains_large_bins_and_completes_large_allocation() {
    if cfg!(feature = "hardening") {
        eprintln!("skipped: hardening routes large allocations to standalone mmap/munmap");
        return;
    }
    let pid = unsafe { fork() };
    if pid == 0 {
        let code = oom_purge_child();
        unsafe { _exit(code) };
    }
    assert!(pid > 0, "fork() failed");
    let mut status = 0i32;
    assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
    assert_eq!(status & 0x7F, 0, "child died by signal {}", status & 0x7F);
    let code = (status >> 8) & 0xFF;
    match code {
        0 => {}
        70 => eprintln!("SKIP: could not lower RLIMIT_AS in the child"),
        81 => panic!("prefill allocation failed before OOM phase"),
        83 => panic!("16 MiB allocation failed even after LARGE_BINS_ARR purge"),
        other => panic!("child exited with unexpected code {other}"),
    }
}
