//! Extended differential shadow-model fuzzing across all 4 profiles plus C-ABI.
//!
//! Only shadow-model content/size/alignment invariants are asserted — never
//! assumptions about which allocator owns an address or whether a pointer
//! changes address on realloc. Runs identically under default, `c-abi`, and
//! `hardening` builds, and with reduced operation counts under Miri.

use core::alloc::{GlobalAlloc, Layout};
use std::collections::HashMap;

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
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

const ALIGNS: [usize; 8] = [1, 8, 16, 32, 64, 256, 4096, 65536];

struct Live {
    layout: Layout,
    tag: u8,
    filled: usize,
}

fn pattern_byte(tag: u8, idx: usize) -> u8 {
    tag.wrapping_add((idx as u8).wrapping_mul(31))
        .rotate_left(1)
        ^ 0x3C
}

unsafe fn fill_block(ptr: *mut u8, len: usize, tag: u8) {
    for i in 0..len {
        // SAFETY: caller guarantees `ptr` valid for `len` bytes.
        unsafe { ptr.add(i).write(pattern_byte(tag, i)) };
    }
}

unsafe fn verify_block(ptr: *const u8, len: usize, tag: u8, ctx: &str) {
    for i in 0..len {
        // SAFETY: caller guarantees `ptr` valid for `len` bytes.
        let got = unsafe { ptr.add(i).read() };
        assert_eq!(got, pattern_byte(tag, i), "{ctx}: mismatch at byte {i}");
    }
}

/// Fill `len` bytes at `ptr` using **absolute** pattern indices starting at
/// `start`, so suffix fills stay consistent with [`verify_block`].
///
/// Only the `c-abi` shadow-model test performs suffix fills, so this helper is
/// compiled under the same cfg to stay dead-code-clean in feature-less builds.
#[cfg(feature = "c-abi")]
unsafe fn fill_block_at(ptr: *mut u8, start: usize, len: usize, tag: u8) {
    for i in 0..len {
        // SAFETY: caller guarantees `ptr` valid for `len` bytes.
        unsafe { ptr.add(i).write(pattern_byte(tag, start + i)) };
    }
}

fn random_size(rng: &mut Lcg) -> usize {
    match rng.below(20) {
        0 => 0,
        1..=9 => 1 + rng.below(512),
        10..=14 => 1 + rng.below(8192),
        15..=17 => 8192 + rng.below(16384),
        18 => 16384 + rng.below(32768),
        _ => 32768 + rng.below(32768),
    }
}

fn cross_class_size(rng: &mut Lcg, old_size: usize) -> usize {
    // Deliberately jump between distant size classes or cross the 16 KiB
    // small/big boundary in both directions.
    let candidates = [8, 33, 96, 512, 2048, 8192, 16384, 16385, 24576, 65536];
    let mut s = candidates[rng.below(candidates.len())];
    if s == old_size {
        s += 7;
    }
    s
}

fn purge_ops(rng: &mut Lcg) {
    match rng.below(3) {
        0 => {
            let _ = yimalloc::purge();
        }
        1 => {
            let _ = yimalloc::purge_current_thread();
        }
        _ => {
            let budget = [0, 4096, 64 * 1024, 1024 * 1024][rng.below(4)];
            let _ = yimalloc::trim_current_thread(budget);
        }
    }
}

fn verify_all_live(live: &HashMap<usize, Live>, step: usize, label: &str) {
    for (&addr, e) in live {
        // SAFETY: `addr` is a live shadow-model allocation of `e.layout`.
        unsafe { verify_block(addr as *const u8, e.filled, e.tag, label) };
        let _ = step;
    }
}

fn run_profile<P: GlobalAlloc>(alloc: P, seed: u64, label: &str) {
    let ops = if cfg!(miri) { 500 } else { 50_000 };
    let mut rng = Lcg::new(seed);
    let mut live: HashMap<usize, Live> = HashMap::new();

    for step in 0..ops {
        let action = rng.below(100);
        if action < 36 || live.is_empty() {
            if live.len() >= 192 {
                // Bound the live working set so full-set verification stays
                // cheap in unoptimized debug builds.
                let keys: Vec<usize> = live.keys().copied().collect();
                let k = keys[rng.below(keys.len())];
                let e = live.remove(&k).unwrap();
                // SAFETY: live pointer and matching layout.
                unsafe {
                    verify_block(k as *const u8, e.filled, e.tag, "evict-before-alloc");
                    alloc.dealloc(k as *mut u8, e.layout);
                }
            }
            let size = random_size(&mut rng);
            let align = ALIGNS[rng.below(ALIGNS.len())];
            let layout = Layout::from_size_align(size, align).unwrap();
            let zeroed = action % 3 == 0;
            // SAFETY: valid non-zero-align Layout; pointer checked below.
            let p = unsafe {
                if zeroed {
                    alloc.alloc_zeroed(layout)
                } else {
                    alloc.alloc(layout)
                }
            };
            assert!(
                !p.is_null(),
                "{label} step {step}: alloc({size}, {align}) null"
            );
            assert_eq!(p as usize % align, 0, "{label} step {step}: bad alignment");
            assert!(
                !live.contains_key(&(p as usize)),
                "{label} step {step}: duplicate address"
            );
            if zeroed {
                // SAFETY: freshly allocated `size` bytes.
                let s = unsafe { core::slice::from_raw_parts(p, size) };
                assert!(s.iter().all(|&b| b == 0), "{label} step {step}: not zeroed");
            }
            let tag = (rng.next() as u8) | 1;
            // SAFETY: `p` valid for `size` bytes (0 when size == 0).
            unsafe { fill_block(p, size, tag) };
            live.insert(
                p as usize,
                Live {
                    layout,
                    tag,
                    filled: size,
                },
            );
        } else if action < 74 {
            // Realloc: mix nearby-class tweaks and cross-class jumps.
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let e = live.remove(&key).unwrap();
            let new_size = if rng.below(2) == 0 {
                cross_class_size(&mut rng, e.filled)
            } else {
                // Small grow/shrink around current size (same-class hysteresis).
                let delta = rng.below(65) as isize - 32;
                (e.filled as isize + delta).max(0) as usize
            };
            // SAFETY: `key` is a live block allocated with `e.layout`.
            let q = unsafe { alloc.realloc(key as *mut u8, e.layout, new_size) };
            assert!(
                !q.is_null(),
                "{label} step {step}: realloc to {new_size} null"
            );
            assert_eq!(q as usize % e.layout.align(), 0);
            let keep = e.filled.min(new_size);
            // SAFETY: `q` valid for at least `new_size` bytes.
            unsafe { verify_block(q, keep, e.tag, "realloc prefix") };
            if keep < new_size {
                // SAFETY: fill the newly grown suffix before tracking it.
                unsafe {
                    for i in keep..new_size {
                        q.add(i).write(pattern_byte(e.tag, i));
                    }
                }
            }
            assert!(
                !live.contains_key(&(q as usize)),
                "{label} step {step}: realloc produced duplicate address"
            );
            live.insert(
                q as usize,
                Live {
                    layout: Layout::from_size_align(new_size, e.layout.align()).unwrap(),
                    tag: e.tag,
                    filled: new_size,
                },
            );
        } else if action < 96 {
            // Deallocate after verifying full content.
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let e = live.remove(&key).unwrap();
            // SAFETY: live pointer and matching layout.
            unsafe {
                verify_block(key as *const u8, e.filled, e.tag, "pre-dealloc");
                alloc.dealloc(key as *mut u8, e.layout);
            }
        } else {
            // Cache maintenance interleaved with live user allocations.
            purge_ops(&mut rng);
            // Verify purges never touched live user memory (sample one block
            // here; full live-set sweep runs periodically below).
            if let Some((&k, e)) = live.iter().next() {
                // SAFETY: live pointer and matching layout.
                unsafe { verify_block(k as *const u8, e.filled, e.tag, "after-purge") };
            }
        }

        if step % 2500 == 0 {
            verify_all_live(&live, step, "periodic");
        }
    }

    verify_all_live(&live, ops, "final-drain");
    for (addr, e) in live {
        // SAFETY: live pointer and matching layout.
        unsafe { alloc.dealloc(addr as *mut u8, e.layout) };
    }
}

#[test]
fn differential_extended_all_four_profiles() {
    let ops_note = if cfg!(miri) { 500 } else { 50_000 };
    eprintln!("running extended differential fuzz: {ops_note} ops per profile");
    run_profile(yimalloc::Yimalloc::new(), 0xE175_0001_1234_5678, "Yimalloc");
    run_profile(
        yimalloc::profiles::EscapeAgent::new(),
        0xE175_0002_2345_6789,
        "EscapeAgent",
    );
    run_profile(
        yimalloc::profiles::FudChartsApp::new(),
        0xE175_0003_3456_789A,
        "FudChartsApp",
    );
    run_profile(
        yimalloc::profiles::FudChartsFootprint::new(),
        0xE175_0004_4567_89AB,
        "FudChartsFootprint",
    );
}

#[cfg(feature = "c-abi")]
#[test]
fn differential_extended_c_abi_shadow_model() {
    use yimalloc::cabi::{
        yi_c_calloc, yi_c_free, yi_c_malloc, yi_c_malloc_usable_size, yi_c_realloc,
    };

    let ops = if cfg!(miri) { 500 } else { 50_000 };
    let mut rng = Lcg::new(0xCA81_E175_CAFE_BABE);
    let mut live: HashMap<usize, Live> = HashMap::new();

    for step in 0..ops {
        let action = rng.below(100);
        if action < 36 || live.is_empty() {
            if live.len() >= 192 {
                let keys: Vec<usize> = live.keys().copied().collect();
                let k = keys[rng.below(keys.len())];
                let e = live.remove(&k).unwrap();
                // SAFETY: live C-ABI pointer.
                unsafe {
                    verify_block(k as *const u8, e.filled, e.tag, "c-evict");
                    yi_c_free(k as *mut u8);
                }
            }
            let size = random_size(&mut rng);
            let use_calloc = action % 3 == 0;
            // SAFETY: plain C allocation entry points; size is bounded.
            let p = unsafe {
                if use_calloc {
                    yi_c_calloc(1, size)
                } else {
                    yi_c_malloc(size)
                }
            };
            assert!(
                !p.is_null(),
                "c-abi step {step}: malloc({size}) returned null"
            );
            assert_eq!(p as usize % 16, 0, "c-abi step {step}: align < 16");
            assert!(!live.contains_key(&(p as usize)));
            // SAFETY: live C-ABI pointer.
            let usable = unsafe { yi_c_malloc_usable_size(p) };
            assert!(usable >= size.max(1), "usable {usable} < {}", size.max(1));
            if use_calloc {
                // SAFETY: readable for `size` requested bytes.
                let s = unsafe { core::slice::from_raw_parts(p, size) };
                assert!(s.iter().all(|&b| b == 0), "calloc memory not zeroed");
            }
            let tag = (rng.next() as u8) | 1;
            // SAFETY: `p` valid for `size` bytes.
            unsafe { fill_block(p, size, tag) };
            live.insert(
                p as usize,
                Live {
                    layout: Layout::from_size_align(size, 16).unwrap(),
                    tag,
                    filled: size,
                },
            );
        } else if action < 76 {
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let e = live.remove(&key).unwrap();
            let new_size = match rng.below(4) {
                0 => 0,
                1 => cross_class_size(&mut rng, e.filled),
                _ => {
                    let delta = rng.below(97) as isize - 48;
                    (e.filled as isize + delta).max(1) as usize
                }
            };
            // SAFETY: live C-ABI pointer from `yi_c_malloc`/`yi_c_calloc`/`yi_c_realloc`.
            let q = unsafe { yi_c_realloc(key as *mut u8, new_size) };
            if new_size == 0 {
                // C semantics in yimalloc: `realloc(p, 0)` frees and returns null.
                assert!(q.is_null(), "c-abi step {step}: realloc(_, 0) non-null");
                continue;
            }
            assert!(
                !q.is_null(),
                "c-abi step {step}: realloc to {new_size} null"
            );
            assert_eq!(q as usize % 16, 0);
            // SAFETY: live `q` of at least `new_size` bytes.
            unsafe {
                let usable = yi_c_malloc_usable_size(q);
                assert!(usable >= new_size);
                verify_block(q, e.filled.min(new_size), e.tag, "c-realloc prefix");
                if new_size > e.filled {
                    for i in e.filled..new_size {
                        q.add(i).write(pattern_byte(e.tag, i));
                    }
                }
            }
            assert!(!live.contains_key(&(q as usize)));
            live.insert(
                q as usize,
                Live {
                    layout: Layout::from_size_align(new_size, 16).unwrap(),
                    tag: e.tag,
                    filled: new_size,
                },
            );
        } else if action < 96 {
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let e = live.remove(&key).unwrap();
            // SAFETY: live C-ABI pointer.
            unsafe {
                verify_block(key as *const u8, e.filled, e.tag, "c-free precheck");
                yi_c_free(key as *mut u8);
            }
            // Also exercise free(NULL) occasionally.
            if rng.below(16) == 0 {
                // SAFETY: `yi_c_free` accepts null.
                unsafe { yi_c_free(core::ptr::null_mut()) };
            }
        } else {
            purge_ops(&mut rng);
        }

        if step % 2500 == 0 {
            verify_all_live(&live, step, "c-periodic");
        }
    }

    // Targeted small shrink hysteresis + cross-class realloc chain, tracking
    // the exact surviving byte count at each step.
    // SAFETY: allocated and freed within this block with matching C-ABI calls.
    unsafe {
        let mut p = yi_c_malloc(1024);
        assert!(!p.is_null());
        fill_block(p, 1024, 0x42);
        let mut live_len = 1024usize;
        for new_size in [
            1016usize, 1000, 960, 512, 480, 128, 16, 33, 2048, 32768, 16384, 64,
        ] {
            let q = yi_c_realloc(p, new_size);
            assert!(!q.is_null());
            verify_block(q, live_len.min(new_size), 0x42, "hysteresis-chain");
            live_len = live_len.min(new_size);
            if new_size > live_len {
                fill_block_at(q.add(live_len), live_len, new_size - live_len, 0x42);
            }
            live_len = new_size;
            p = q;
        }
        yi_c_free(p);
    }

    verify_all_live(&live, ops, "c-final-drain");
    for (addr, _) in live {
        // SAFETY: live C-ABI pointer.
        unsafe { yi_c_free(addr as *mut u8) };
    }
}
