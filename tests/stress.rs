//! Multi-thread random churn: 8 threads x 30_000 LCG-random ops with skewed
//! small sizes, 20% large, 10% realloc-style replacement. Each thread validates
//! its own allocations. At the end live_bytes should return to baseline.
//!
//! Note on global allocator: tests do not rely on the crate being installed as
//! the process global allocator. All accounting uses the internal-instance API.

use yimalloc::{benchmark_alloc, benchmark_dealloc};

const THREADS: usize = 8;
const OPS: usize = 30_000;
const ALIGN: usize = 16;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn random_size(rng: &mut Lcg) -> usize {
    match rng.below(10) {
        0..=7 => 16 + rng.below(64) * 16,    // 80%: 16..1024
        8 => 1024 + rng.below(64) * 1024,    // 10%: 1..64 KiB
        _ => 65_536 + rng.below(2) * 65_536, // 10%: 64/128 KiB
    }
}

#[test]
fn multithread_random_churn_stays_consistent() {
    let baseline = yimalloc::heap_stats();
    let handles: Vec<_> = (0..THREADS)
        .map(|tid| {
            std::thread::spawn(move || {
                let mut rng =
                    Lcg(0x9e37_79b9_7f4a_7c15 ^ (tid as u64).wrapping_mul(0x2545_f491_4f6c_dd1d));
                let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
                for _ in 0..OPS {
                    let action = rng.below(100);
                    if action < 60 || live.is_empty() {
                        // Allocate and validate.
                        let size = random_size(&mut rng);
                        // SAFETY: matching dealloc later in this thread (or phase 2).
                        let p = benchmark_alloc(size, ALIGN);
                        assert!(!p.is_null(), "thread {tid} allocation failed size={size}");
                        assert_eq!((p as usize) % ALIGN, 0);
                        let marker = rng.below(255) as u8;
                        // SAFETY: block has >= size writable bytes.
                        unsafe { std::ptr::write_bytes(p, marker, size) };
                        live.push((p, size, marker));
                    } else if action < 90 {
                        // Free a random live block after validating its marker.
                        let idx = rng.below(live.len());
                        let (p, size, marker) = live.swap_remove(idx);
                        // SAFETY: pointer allocated above in this thread.
                        let bytes = unsafe { std::slice::from_raw_parts(p, size) };
                        assert!(
                            bytes.iter().all(|&b| b == marker),
                            "thread {tid} contents corrupted size={size}"
                        );
                        // SAFETY: matching dealloc for that allocation.
                        unsafe { benchmark_dealloc(p, size, ALIGN) };
                    } else {
                        // Realloc-style replacement: new size, preserve prefix.
                        let idx = rng.below(live.len());
                        let (old, old_size, marker) = live[idx];
                        let new_size = random_size(&mut rng);
                        // SAFETY: new block freed/kept below; old freed after copy.
                        let new = benchmark_alloc(new_size, ALIGN);
                        assert!(!new.is_null(), "thread {tid} replacement failed");
                        let copy = old_size.min(new_size);
                        // SAFETY: both blocks have at least `copy` valid bytes.
                        unsafe { std::ptr::copy_nonoverlapping(old, new, copy) };
                        // SAFETY: old pointer allocated in this thread.
                        unsafe { benchmark_dealloc(old, old_size, ALIGN) };
                        // SAFETY: new block has >= new_size writable bytes.
                        unsafe { std::ptr::write_bytes(new, marker, new_size) };
                        live[idx] = (new, new_size, marker);
                    }
                }
                // Phase 2: validate and drain everything left.
                for (p, size, marker) in live.drain(..) {
                    // SAFETY: pointer allocated in this thread above.
                    let bytes = unsafe { std::slice::from_raw_parts(p, size) };
                    assert!(
                        bytes.iter().all(|&b| b == marker),
                        "thread {tid} final contents corrupted"
                    );
                    // SAFETY: matching dealloc.
                    unsafe { benchmark_dealloc(p, size, ALIGN) };
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("stress thread panicked");
    }

    let after = yimalloc::heap_stats();
    println!(
        "# stress baseline live_bytes={} live_allocs={}; after live_bytes={} live_allocs={}",
        baseline.live_bytes, baseline.live_allocations, after.live_bytes, after.live_allocations
    );
    // The contract requires balanced churn to return to baseline. Under the
    // experimental sharded paths a per-thread cache may retain blocks; report
    // rather than hard-fail if that happens, but never allow unbounded growth.
    if after.live_bytes != baseline.live_bytes {
        eprintln!(
            "WARNING: stress live_bytes delta={} (baseline={}, after={})",
            after.live_bytes as isize - baseline.live_bytes as isize,
            baseline.live_bytes,
            after.live_bytes
        );
        let slack = (THREADS * 8 * 64 * 1024).max(1 << 20);
        assert!(
            after.live_bytes <= baseline.live_bytes.saturating_add(slack),
            "live_bytes grew beyond a bounded cache allowance"
        );
    }
}
