//! Deterministic differential-style fuzzing against a shadow model.
//!
//! Compares `yimalloc`'s alloc / realloc / alloc_zeroed / dealloc results with
//! a shadow map that records every live block's address, layout, tag byte and
//! length. Deterministic LCG seeds keep failures reproducible; Miri runs a
//! shorter sequence.

use std::alloc::{GlobalAlloc, Layout};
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

struct Live {
    layout: Layout,
    tag: u8,
    filled: usize,
}

const ALIGNS: [usize; 7] = [1, 8, 16, 32, 64, 4096, 65536];

fn random_size(rng: &mut Lcg) -> usize {
    match rng.below(10) {
        0 => 0,
        1..=5 => 1 + rng.below(512),
        6..=7 => 1 + rng.below(16 * 1024),
        8 => 16 * 1024 + rng.below(48 * 1024),
        _ => 64 * 1024 + rng.below(64 * 1024),
    }
}

#[test]
fn deterministic_shadow_model_alloc_realloc_zeroed_dealloc() {
    let a = yimalloc::Yimalloc::new();
    let ops = if cfg!(miri) { 150 } else { 8_000 };
    let mut rng = Lcg::new(0xD1F4_5EED_2026_0021);
    let mut live: HashMap<usize, Live> = HashMap::new();

    for step in 0..ops {
        let action = rng.below(100);
        if action < 40 || live.is_empty() {
            let size = random_size(&mut rng);
            let align = ALIGNS[rng.below(ALIGNS.len())];
            let layout = Layout::from_size_align(size, align).unwrap();
            let p = if action % 5 == 0 {
                unsafe { a.alloc_zeroed(layout) }
            } else {
                unsafe { a.alloc(layout) }
            };
            assert!(
                !p.is_null(),
                "step {step}: alloc({size}, {align}) returned null"
            );
            assert_eq!(p as usize % align, 0, "step {step}: alignment violated");
            // Every live block must have a unique address.
            assert!(
                !live.contains_key(&(p as usize)),
                "step {step}: duplicate pointer"
            );
            let tag = ((rng.next() >> 24) as u8) | 1;
            if action % 5 == 0 {
                let bytes = unsafe { std::slice::from_raw_parts(p, size) };
                assert!(bytes.iter().all(|&b| b == 0), "step {step}: alloc_zeroed");
            }
            if size != 0 {
                unsafe { std::ptr::write_bytes(p, tag, size) };
            }
            live.insert(
                p as usize,
                Live {
                    layout,
                    tag,
                    filled: size,
                },
            );
        } else if action < 70 {
            // Realloc a random live block, grow or shrink, preserving prefix.
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let entry = live.remove(&key).expect("live key");
            let new_size = random_size(&mut rng);
            let layout = entry.layout;
            let ptr = key as *mut u8;
            let q = unsafe { a.realloc(ptr, layout, new_size) };
            assert!(!q.is_null(), "step {step}: realloc failed");
            assert_eq!(q as usize % layout.align(), 0);
            let keep = entry.filled.min(new_size);
            if keep != 0 {
                let bytes = unsafe { std::slice::from_raw_parts(q, keep) };
                assert!(
                    bytes.iter().all(|&b| b == entry.tag),
                    "step {step}: realloc lost prefix"
                );
            }
            if new_size > entry.filled {
                // Initialize the newly exposed suffix so later checks are exact.
                unsafe {
                    std::ptr::write_bytes(q.add(entry.filled), entry.tag, new_size - entry.filled);
                }
            } else if new_size != 0 {
                // Fill any prefix bytes that were not previously written after a
                // zero-size allocation normalized to one internal byte.
                unsafe { std::ptr::write_bytes(q, entry.tag, new_size) };
            }
            assert!(
                !live.contains_key(&(q as usize)),
                "step {step}: realloc alias"
            );
            live.insert(
                q as usize,
                Live {
                    layout: Layout::from_size_align(new_size, layout.align()).unwrap(),
                    tag: entry.tag,
                    filled: new_size,
                },
            );
        } else {
            // Deallocate a random block after checking its contents/tag.
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let entry = live.remove(&key).unwrap();
            let ptr = key as *mut u8;
            if entry.filled != 0 {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, entry.filled) };
                assert!(
                    bytes.iter().all(|&b| b == entry.tag),
                    "step {step}: corruption before free"
                );
            }
            unsafe { a.dealloc(ptr, entry.layout) };
        }
    }

    for (addr, entry) in live {
        let ptr = addr as *mut u8;
        if entry.filled != 0 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr, entry.filled) };
            assert!(bytes.iter().all(|&b| b == entry.tag));
        }
        unsafe { a.dealloc(ptr, entry.layout) };
    }
}

#[cfg(feature = "c-abi")]
#[test]
fn deterministic_c_abi_shadow_model() {
    use yimalloc::cabi::*;

    let ops = if cfg!(miri) { 120 } else { 4_000 };
    let mut rng = Lcg::new(0xCAB1_F422_2026_0021);
    let mut live: HashMap<usize, (usize, u8)> = HashMap::new();

    for step in 0..ops {
        let action = rng.below(100);
        if action < 45 || live.is_empty() {
            let size = random_size(&mut rng);
            let p = unsafe { yi_c_malloc(size) };
            assert!(!p.is_null(), "step {step}: yi_c_malloc({size}) null");
            assert_eq!(p as usize % 16, 0);
            assert!(!live.contains_key(&(p as usize)));
            let norm = size.max(1);
            assert!(unsafe { yi_c_malloc_usable_size(p) } >= norm);
            let tag = ((rng.next() >> 24) as u8) | 1;
            if size != 0 {
                unsafe { std::ptr::write_bytes(p, tag, size) };
            }
            live.insert(p as usize, (size, tag));
        } else if action < 72 {
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let (old_size, tag) = live.remove(&key).unwrap();
            let ptr = key as *mut u8;
            let new_size = if rng.below(8) == 0 {
                0
            } else {
                random_size(&mut rng)
            };
            let q = unsafe { yi_c_realloc(ptr, new_size) };
            if new_size == 0 {
                assert!(q.is_null(), "step {step}: realloc(_, 0) must return null");
                continue;
            }
            assert!(!q.is_null(), "step {step}: yi_c_realloc null");
            assert_eq!(q as usize % 16, 0);
            let keep = old_size.min(new_size);
            if keep != 0 {
                let bytes = unsafe { std::slice::from_raw_parts(q, keep) };
                assert!(bytes.iter().all(|&b| b == tag), "step {step}: prefix lost");
            }
            if new_size > keep {
                unsafe { std::ptr::write_bytes(q.add(keep), tag, new_size - keep) };
            }
            assert!(!live.contains_key(&(q as usize)));
            live.insert(q as usize, (new_size, tag));
        } else {
            let keys: Vec<usize> = live.keys().copied().collect();
            let key = keys[rng.below(keys.len())];
            let (size, tag) = live.remove(&key).unwrap();
            let ptr = key as *mut u8;
            if size != 0 {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
                assert!(bytes.iter().all(|&b| b == tag), "step {step}: corruption");
            }
            unsafe { yi_c_free(ptr) };
        }
    }
    for (addr, (size, tag)) in live {
        let ptr = addr as *mut u8;
        if size != 0 {
            let bytes = unsafe { std::slice::from_raw_parts(ptr, size) };
            assert!(bytes.iter().all(|&b| b == tag));
        }
        unsafe { yi_c_free(ptr) };
    }
}
