//! Concurrent stress for the `x-bitmap` experiment.
//!
//! Eight or more threads hammer the dispatcher (`benchmark_alloc` /
//! `benchmark_dealloc`, i.e. the same sbk route as `GlobalAlloc`) with mixed
//! size classes for >= 2 s each, in rounds. Every thread owns its live set and
//! verifies:
//!
//! * no double allocation: a returned block is never already live in any
//!   thread's set (a global live registry is checked on every alloc), and the
//!   per-thread tag written into each block is intact on free;
//! * no leak of live blocks: after a final drain, the only blocks left in the
//!   registry are ones the test deliberately leaked - there are none, so every
//!   live set is empty;
//! * no panic (including no deadlock: rounds are bounded).
//!
//! Threads also exit with live pages in their shards, which exercises
//! `drain_thread_shards` / `park_page` / `pop_abandoned` against concurrent
//! allocation and cross-thread frees - the exact code path the state-machine
//! fix targets.
//!
//! Gated on the `x-bitmap` feature, mirroring the crate's other
//! feature-gated integration tests.

#![cfg(feature = "x-bitmap")]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use yimalloc::{benchmark_alloc, benchmark_dealloc};

const THREADS: usize = 8;
/// Each round runs for at least this long per thread.
const ROUND: Duration = Duration::from_secs(2);
const ROUNDS: usize = 2;

/// Sizes spanning the bitmap page's classes: tiny (many blocks per 64 KiB
/// page), medium, and the largest routed class (3 blocks per page).
const SIZES: [usize; 12] = [16, 24, 32, 64, 96, 128, 256, 512, 1024, 2048, 4096, 16384];

fn class_align(size: usize) -> usize {
    if size >= 16 {
        16
    } else {
        8
    }
}

/// Deterministic per-thread/round/tag byte pattern.
#[inline]
fn pat(tag: u64, off: usize) -> u8 {
    (tag as u8)
        .wrapping_mul(37)
        .wrapping_add((off as u8).wrapping_mul(11))
        .wrapping_add(1)
}

struct Shared {
    /// Every live block address, across all threads. Insert failure is a
    /// double allocation; removal failure is a free of a non-live block.
    live: Mutex<HashSet<usize>>,
    double_allocs: AtomicUsize,
    bad_frees: AtomicUsize,
    tag_mismatches: AtomicUsize,
    allocated: AtomicUsize,
    freed: AtomicUsize,
    stop: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Self {
            live: Mutex::new(HashSet::new()),
            double_allocs: AtomicUsize::new(0),
            bad_frees: AtomicUsize::new(0),
            tag_mismatches: AtomicUsize::new(0),
            allocated: AtomicUsize::new(0),
            freed: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        }
    }
}

#[derive(Clone, Copy)]
struct Live {
    ptr: usize,
    size: usize,
    tag: u64,
}

struct Lcg(u64);
impl Lcg {
    #[inline]
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    #[inline]
    fn below(&mut self, n: usize) -> usize {
        (self.next() >> 33) as usize % n
    }
}

fn worker(id: u64, sh: &Shared) {
    let mut rng = Lcg(0x9E37_79B9_7F4A_7C15 ^ (id.wrapping_mul(0x1000_0000_0000_0001)));
    let mut live: Vec<Live> = Vec::new();
    let mut tag = (id + 1) << 40;
    let mut round = 0usize;
    while round < ROUNDS {
        let deadline = Instant::now() + ROUND;
        // Keep a high but bounded working set so pages fill, shards churn and
        // thread exits actually park/link pages.
        while Instant::now() < deadline && !sh.stop.load(Ordering::Relaxed) {
            let do_alloc = rng.below(100) < 55 || live.is_empty();
            if do_alloc {
                let size = SIZES[rng.below(SIZES.len())];
                let align = class_align(size);
                // SAFETY: valid non-zero layout; freed with the same layout.
                let p = benchmark_alloc(size, align);
                if p.is_null() {
                    continue; // cap / fallback exhaustion: legal
                }
                tag += 1;
                // First 8 bytes hold the tag; the rest holds the pattern. The
                // tag is written after the payload so it is not overwritten.
                // SAFETY: block has `size` writable bytes (`size >= 16`).
                unsafe {
                    for off in 8..size {
                        p.add(off).write(pat(tag, off));
                    }
                    (p as *mut u64).write(tag);
                }
                let mut global = sh.live.lock().unwrap_or_else(|e| e.into_inner());
                if !global.insert(p as usize) {
                    sh.double_allocs.fetch_add(1, Ordering::Relaxed);
                }
                drop(global);
                sh.allocated.fetch_add(1, Ordering::Relaxed);
                live.push(Live {
                    ptr: p as usize,
                    size,
                    tag,
                });
            } else {
                let n = rng.below(live.len());
                let entry = live.swap_remove(n);
                let p = entry.ptr as *mut u8;
                // SAFETY: block is live and was filled by us.
                let seen_tag = unsafe { (p as *const u64).read() };
                if seen_tag != entry.tag {
                    sh.tag_mismatches.fetch_add(1, Ordering::Relaxed);
                }
                for off in 8..entry.size {
                    // SAFETY: same live block, `off < size`.
                    if unsafe { p.add(off).read() } != pat(entry.tag, off) {
                        sh.tag_mismatches.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                }
                let mut global = sh.live.lock().unwrap_or_else(|e| e.into_inner());
                if !global.remove(&entry.ptr) {
                    sh.bad_frees.fetch_add(1, Ordering::Relaxed);
                }
                drop(global);
                let align = class_align(entry.size);
                // SAFETY: `p` came from `benchmark_alloc(entry.size, align)`.
                unsafe { benchmark_dealloc(p, entry.size, align) };
                sh.freed.fetch_add(1, Ordering::Relaxed);
            }
        }
        round += 1;
        // Deliberately keep a few blocks live across rounds to simulate a mix
        // of long-lived objects, but bound the set so memory stays finite.
        while live.len() > 256 {
            let entry = live.swap_remove(0);
            sh.live
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&entry.ptr);
            let align = class_align(entry.size);
            // SAFETY: `entry.ptr` came from `benchmark_alloc` with this layout.
            unsafe { benchmark_dealloc(entry.ptr as *mut u8, entry.size, align) };
            sh.freed.fetch_add(1, Ordering::Relaxed);
        }
    }
    // Thread exits with live blocks and live shard pages: other workers'
    // frees must promote the parked pages, and the process must not leak
    // *live* user memory. Drain our own live set first so the final global
    // check can assert emptiness.
    //
    // Freeing from *this* thread right before TLS teardown is intentional: it
    // races `drain_thread_shards` against live `dealloc` calls in other
    // threads.
    for entry in live.drain(..) {
        let p = entry.ptr as *mut u8;
        // SAFETY: live block, written and validated above.
        let seen = unsafe { (p as *const u64).read() };
        if seen != entry.tag {
            sh.tag_mismatches.fetch_add(1, Ordering::Relaxed);
        }
        sh.live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&entry.ptr);
        let align = class_align(entry.size);
        // SAFETY: `p` came from `benchmark_alloc(entry.size, align)`.
        unsafe { benchmark_dealloc(p, entry.size, align) };
        sh.freed.fetch_add(1, Ordering::Relaxed);
    }
    // `Live` is plain data; the vector is empty by now.
    debug_assert!(live.is_empty());
}

#[test]
fn concurrent_alloc_free_abandon_pop_is_race_free() {
    let sh = Arc::new(Shared::new());
    let mut round = 0usize;
    while round < ROUNDS {
        // A fresh cohort per round: every cohort's exit drains shards and
        // parks/links pages while later cohorts allocate.
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let sh2 = Arc::clone(&sh);
        std::thread::scope(|scope| {
            for t in 0..THREADS {
                let sh3 = Arc::clone(&sh2);
                let b = Arc::clone(&barrier);
                scope.spawn(move || {
                    b.wait();
                    worker(t as u64, &sh3);
                });
            }
        });
        round += 1;
    }
    sh.stop.store(true, Ordering::Relaxed);

    assert_eq!(
        sh.double_allocs.load(Ordering::Relaxed),
        0,
        "same block handed out twice while still live"
    );
    assert_eq!(
        sh.bad_frees.load(Ordering::Relaxed),
        0,
        "freed a block that was not live"
    );
    assert_eq!(
        sh.tag_mismatches.load(Ordering::Relaxed),
        0,
        "live block payload corrupted (page reuse / double ownership)"
    );
    let remaining = sh.live.lock().unwrap_or_else(|e| e.into_inner()).len();
    assert_eq!(remaining, 0, "leaked live blocks after full drain");
    let allocated = sh.allocated.load(Ordering::Relaxed);
    let freed = sh.freed.load(Ordering::Relaxed);
    assert_eq!(allocated, freed, "alloc/free count mismatch");
    assert!(
        allocated > 0,
        "stress performed no allocations (test is not exercising the allocator)"
    );
    eprintln!(
        "bitmap_concurrency: {} threads x {} rounds, {allocated} allocs, {freed} frees, 0 errors",
        THREADS, ROUNDS
    );
}
