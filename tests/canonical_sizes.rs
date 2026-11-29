//! Canonical big-object layout contract, driven through the public allocator.
//!
//! Regression coverage for the old halved-layout bug: the big path used to
//! derive its internal (post-bucketing) layout from `size / 2`, so a request
//! could be backed by fewer bytes than asked for, and `realloc` / `dealloc`
//! could disagree about the mapping. The `os` layer now debug-asserts that the
//! internal layouts it receives are canonical, so in a debug profile any
//! non-canonical layout produced by the bucketing logic trips that assertion.
//! This file is the outside view: every canonical boundary is allocated,
//! written, zero-checked, grown, shrunk and freed with byte-level verification.
//!
//! Skipped under Miri: the byte-exact scans up to ~2 MiB make Miri runs
//! impractical, and the VM paths under test are `std::alloc::System` there.

#![cfg(not(miri))]

use std::alloc::{GlobalAlloc, Layout};
use yimalloc::Yimalloc;

const ALIGN: usize = 16;

/// Canonical sizes: `BIG_MAX + 1` (16385) through the large-pool cap (1 MiB),
/// plus one over-cap request. Each entry grows into the next canonical
/// boundary, and shrinks back to `size / 2`.
const CANONICAL: [(usize, usize); 12] = [
    (16_385, 20_480),
    (20_480, 24_576),
    (24_576, 32_768),
    (32_768, 40_960),
    (40_960, 49_152),
    (49_152, 65_536),
    (65_536, 131_072),
    (131_072, 262_144),
    (262_144, 524_288),
    (524_288, 1_048_576),
    // Pool cap: the next larger canonical boundary is itself over the cap.
    (1_048_576, 1_048_577),
    // Over the 1 MiB large-pool cap: standalone mapping; grow further.
    (1_048_577, 2_097_152),
];

/// Byte pattern that also shifts with the high offset bits, so a copy landing
/// a whole page (or 64 KiB) away is still detected: the pattern period exceeds
/// the largest block we check.
fn pat(i: usize, seed: u8) -> u8 {
    (i as u8)
        .wrapping_mul(31)
        .wrapping_add((i >> 8) as u8)
        .wrapping_add((i >> 16) as u8)
        .wrapping_add(seed)
}

fn fill(p: *mut u8, len: usize, seed: u8) {
    // SAFETY: caller guarantees `len` writable bytes at `p`.
    unsafe {
        for i in 0..len {
            p.add(i).write(pat(i, seed));
        }
    }
}

fn verify(p: *const u8, len: usize, seed: u8, tag: &str) {
    // SAFETY: caller guarantees `len` readable bytes previously filled with
    // `pat(_, seed)`.
    unsafe {
        for i in 0..len {
            assert_eq!(
                p.add(i).read(),
                pat(i, seed),
                "{tag}: byte {i} of {len} corrupted"
            );
        }
    }
}

#[test]
fn canonical_boundaries_round_trip_and_realloc_preserves_prefix() {
    let a = Yimalloc::new();
    for &(size, grow_to) in &CANONICAL {
        let layout = Layout::from_size_align(size, ALIGN).unwrap();
        // SAFETY: valid, non-empty layout; every pointer is reallocated or
        // deallocated with a matching layout below.
        let p = unsafe { a.alloc(layout) };
        assert!(!p.is_null(), "alloc({size}) returned null");
        assert_eq!((p as usize) % ALIGN, 0);
        let seed = (size as u8) | 1;
        fill(p, size, seed);
        verify(p, size, seed, "initial alloc");

        // `alloc_zeroed` through the same route must hand back all-zero bytes.
        // SAFETY: same valid layout; `z` is deallocated exactly once below.
        let z = unsafe { a.alloc_zeroed(layout) };
        assert!(!z.is_null(), "alloc_zeroed({size}) returned null");
        // SAFETY: `z` has `size` readable bytes.
        unsafe {
            let bytes = core::slice::from_raw_parts(z, size);
            if let Some(pos) = bytes.iter().position(|&b| b != 0) {
                panic!("alloc_zeroed({size}) returned non-zero byte at {pos}");
            }
        }
        // SAFETY: `z` came from `alloc_zeroed(layout)`.
        unsafe { a.dealloc(z, layout) };

        // Grow to the next canonical boundary: debug builds assert the internal
        // layout is canonical, and the prefix must survive unchanged.
        // SAFETY: `p` is live with `layout`; realloc copies the prefix.
        let q = unsafe { a.realloc(p, layout, grow_to) };
        assert!(!q.is_null(), "realloc({size} -> {grow_to}) returned null");
        assert_eq!((q as usize) % ALIGN, 0);
        verify(q, size, seed, "grow prefix");
        let q_layout = Layout::from_size_align(grow_to, ALIGN).unwrap();
        // Re-fill the whole grown block so the shrink check reads fresh bytes.
        fill(q, grow_to, seed);

        let down = (size / 2).max(ALIGN);
        assert!(down < size);
        // SAFETY: `q` is live with `q_layout`.
        let r = unsafe { a.realloc(q, q_layout, down) };
        assert!(!r.is_null(), "realloc({grow_to} -> {down}) returned null");
        assert_eq!((r as usize) % ALIGN, 0);
        verify(r, down, seed, "shrink prefix");
        // SAFETY: `r` was allocated by the shrink path with exactly this layout.
        unsafe { a.dealloc(r, Layout::from_size_align(down, ALIGN).unwrap()) };
    }
}

#[test]
fn mixed_live_blocks_keep_integrity_across_grow_shrink() {
    struct Live {
        p: *mut u8,
        size: usize,
        seed: u8,
    }

    let a = Yimalloc::new();
    const BLOCKS: usize = 32;
    let mut live: Vec<Live> = Vec::with_capacity(BLOCKS);
    for i in 0..BLOCKS {
        let size = CANONICAL[i % CANONICAL.len()].0;
        let layout = Layout::from_size_align(size, ALIGN).unwrap();
        // SAFETY: valid layout; pointer is tracked in `live` and freed at the
        // end of the test.
        let p = unsafe { a.alloc(layout) };
        assert!(!p.is_null(), "live block {i} alloc({size}) failed");
        let seed = (i as u8) | 1;
        fill(p, size, seed);
        live.push(Live { p, size, seed });
    }

    // Four rounds x 8 rotating blocks: grow on even rounds, shrink on odd ones.
    // Every realloc must preserve the surviving prefix byte-for-byte.
    for round in 0..4usize {
        for j in 0..8usize {
            let idx = (round * 8 + j) % live.len();
            let old = &live[idx];
            let grow = round % 2 == 0;
            let new_size = if grow {
                (old.size * 2).min(4 << 20)
            } else {
                (old.size / 2).max(ALIGN)
            };
            let old_layout = Layout::from_size_align(old.size, ALIGN).unwrap();
            // SAFETY: `old.p` is live with `old_layout`; realloc copies the prefix.
            let q = unsafe { a.realloc(old.p, old_layout, new_size) };
            assert!(
                !q.is_null(),
                "mixed realloc({} -> {new_size}) failed in round {round}",
                old.size
            );
            let keep = old.size.min(new_size);
            verify(q, keep, old.seed, "mixed realloc prefix");
            let new_seed = old.seed.wrapping_add(1) | 1;
            fill(q, new_size, new_seed);
            live[idx] = Live {
                p: q,
                size: new_size,
                seed: new_seed,
            };
        }
    }

    for (i, b) in live.iter().enumerate() {
        verify(b.p, b.size, b.seed, &format!("final live block {i}"));
    }
    for b in live {
        // SAFETY: `b.p` is live with exactly `b.size` bytes.
        unsafe { a.dealloc(b.p, Layout::from_size_align(b.size, ALIGN).unwrap()) };
    }
}
