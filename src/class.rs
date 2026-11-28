//! Size-class table: 64 classes from 16..1024 step 16, then 24 coarse classes
//! up to 65536. Exactly 88 classes; indices fit in u8.
//!
//! [`size_class`] is O(1): a compile-time-built 4097-entry table indexed by
//! `(size + 15) >> 4` (index 0 = size 0, 1..=4096 = 16-byte buckets). Because
//! every class boundary is a multiple of 16, all sizes inside one bucket map to
//! the same class, so the lookup is exact.

const COARSE: [u32; 24] = [
    1280, 1536, 1792, 2048, 2560, 3072, 3584, 4096, 5120, 6144, 7168, 8192, 10240, 12288, 14336,
    16384, 20480, 24576, 28672, 32768, 40960, 49152, 57344, 65536,
];

pub const NUM_CLASSES: usize = 88;

/// Class capacities in bytes, ascending. `const` (not `static`) so the lookup
/// table can be built by a `const fn` at compile time.
const CLASS_SIZES: [u32; NUM_CLASSES] = [
    16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240, 256, 272, 288, 304, 320,
    336, 352, 368, 384, 400, 416, 432, 448, 464, 480, 496, 512, 528, 544, 560, 576, 592, 608, 624,
    640, 656, 672, 688, 704, 720, 736, 752, 768, 784, 800, 816, 832, 848, 864, 880, 896, 912, 928,
    944, 960, 976, 992, 1008, 1024, COARSE[0], COARSE[1], COARSE[2], COARSE[3], COARSE[4],
    COARSE[5], COARSE[6], COARSE[7], COARSE[8], COARSE[9], COARSE[10], COARSE[11], COARSE[12],
    COARSE[13], COARSE[14], COARSE[15], COARSE[16], COARSE[17], COARSE[18], COARSE[19], COARSE[20],
    COARSE[21], COARSE[22], COARSE[23],
];

/// Marker for buckets that hold no valid size class (size 0, or > 65536).
const SENTINEL: u8 = u8::MAX;

/// Build the O(1) size -> class table at compile time. `while` loops, mutable
/// locals and array indexing in `const fn` are stable since long before the
/// crate's 1.80 MSRV.
const fn build_size_to_class() -> [u8; 4097] {
    let mut table = [SENTINEL; 4097];
    let mut i = 0usize;
    let mut prev: usize = 0;
    while i < NUM_CLASSES {
        let cap = CLASS_SIZES[i] as usize;
        // Sizes in `prev + 1 ..= cap` all map to class `i`. Their buckets are
        // `(prev + 16) >> 4 ..= (cap + 15) >> 4` (a bucket is never split).
        let first = (prev + 16) >> 4;
        let last = (cap + 15) >> 4;
        let mut b = first;
        while b <= last {
            table[b] = i as u8;
            b += 1;
        }
        prev = cap;
        i += 1;
    }
    // Bucket 0 (size 0) maps to the smallest class so the internal hot path
    // needs no zero-size branch; the public `size_class(0)` still says None.
    table[0] = 0;
    table
}

static SIZE_TO_CLASS: [u8; 4097] = build_size_to_class();

/// Capacity of class `idx` in bytes; 0 for an out-of-range index.
#[inline]
pub const fn class_size(idx: usize) -> usize {
    if idx < NUM_CLASSES {
        CLASS_SIZES[idx] as usize
    } else {
        0
    }
}

/// Smallest class whose capacity is >= `size`; `None` for 0 or > 65536.
/// One table load (every bucket 1..=4096 is populated).
#[inline]
pub fn size_class(size: usize) -> Option<u8> {
    if size == 0 || size > 65536 {
        return None;
    }
    Some(SIZE_TO_CLASS[(size + 15) >> 4])
}

/// Hot-path class lookup without range checks. Size 0 maps to class 0.
///
/// The caller guarantees `size <= 65536`.
#[inline(always)]
pub(crate) fn class_index(size: usize) -> usize {
    debug_assert!(size <= 65536);
    // SAFETY: size <= 65536 => (size + 15) >> 4 <= 4096, the last table index.
    unsafe { *SIZE_TO_CLASS.get_unchecked((size + 15) >> 4) as usize }
}

/// Natural alignment of a class: the largest power of two dividing its size.
///
/// Classical pages place every block of class `idx` at an address that is a
/// multiple of this value, so any request whose alignment is at most
/// `class_align(idx)` can be served by that class. Examples: 48 -> 16,
/// 64 -> 64, 1280 -> 256, 12288 -> 4096. Out-of-range indices return 16.
#[inline]
pub const fn class_align(idx: usize) -> usize {
    let size = class_size(idx);
    if size == 0 {
        16
    } else {
        1usize << size.trailing_zeros()
    }
}

/// Size class that serves a request of `size` bytes aligned to `align`
/// (a power of two), or `None` when the request exceeds `max`.
///
/// The request is rounded up to `align` first. Because every class boundary
/// is a multiple of 16 and the classes form 4 steps per power of two, the
/// class containing `round_up(size, align)` always has a natural alignment of
/// at least `align` (proved exhaustively by `class_for_layout_alignment`).
#[inline(always)]
pub(crate) fn class_for_layout(size: usize, align: usize, max: usize) -> Option<usize> {
    let rounded = if align <= 16 {
        size
    } else {
        size.max(1).checked_add(align - 1)? & !(align - 1)
    };
    if rounded <= max {
        Some(class_index(rounded))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference implementation: the pre-fix linear scan. Used to prove the
    /// table is exactly equivalent for every input in 1..=65536.
    fn linear_size_class(size: usize) -> Option<u8> {
        if size == 0 || size > 65536 {
            return None;
        }
        let mut i = 0;
        while i < NUM_CLASSES {
            if (CLASS_SIZES[i] as usize) >= size {
                return Some(i as u8);
            }
            i += 1;
        }
        None
    }

    #[test]
    fn table_shape_and_monotonicity() {
        assert_eq!(CLASS_SIZES.len(), NUM_CLASSES);
        assert_eq!(NUM_CLASSES, 88);
        assert_eq!(class_size(0), 16);
        assert_eq!(class_size(63), 1024);
        assert_eq!(class_size(87), 65536);
        for i in 1..NUM_CLASSES {
            assert!(class_size(i) > class_size(i - 1), "class {i} not monotonic");
        }
        let linear: Vec<u32> = (1..=64u32).map(|i| i * 16).collect();
        assert_eq!(CLASS_SIZES[..64], linear[..]);
    }

    #[test]
    fn table_lookup_matches_linear_scan_exhaustively() {
        for size in 1..=65536usize {
            assert_eq!(
                size_class(size),
                linear_size_class(size),
                "size_class mismatch at size {size}"
            );
        }
        assert_eq!(size_class(0), None);
        assert_eq!(size_class(65537), None);
    }

    #[test]
    fn size_class_boundaries() {
        assert_eq!(size_class(1), Some(0));
        assert_eq!(size_class(16), Some(0));
        assert_eq!(size_class(17), Some(1));
        assert_eq!(size_class(1025), Some(64));
        assert_eq!(size_class(1280), Some(64));
        assert_eq!(size_class(1281), Some(65));
        assert_eq!(size_class(65536), Some(87));
        assert_eq!(size_class(65537), None);
        assert_eq!(size_class(usize::MAX), None);
    }

    #[test]
    fn class_invariants() {
        for i in 0..NUM_CLASSES {
            let cs = class_size(i);
            // Every class maps to itself and never undershoots its capacity.
            assert_eq!(size_class(cs), Some(i as u8));
            assert!(cs >= 16);
            if i > 0 {
                // `cs - 1` maps to class i or lower, and that class still fits.
                let mapped = size_class(cs - 1).expect("cs-1 is a valid size") as usize;
                assert!(mapped <= i);
                assert!(class_size(mapped) >= cs - 1);
            }
            // No size maps to a class smaller than the request.
            for probe in [cs.saturating_sub(15).max(1), cs] {
                let mapped = size_class(probe).expect("probe is a valid size") as usize;
                assert!(
                    class_size(mapped) >= probe,
                    "class {mapped} too small for {probe}"
                );
            }
        }
    }

    #[test]
    fn class_align_contract() {
        assert_eq!(class_align(0), 16);
        assert_eq!(class_align(2), 16); // 48
        assert_eq!(class_align(3), 64);
        assert_eq!(class_align(64), 256); // 1280
        assert_eq!(class_align(79), 16384);
        for i in 0..NUM_CLASSES {
            let a = class_align(i);
            let cs = class_size(i);
            assert!(a.is_power_of_two() && a >= 16, "class {i}");
            assert_eq!(cs % a, 0, "class {i} size not a multiple of its alignment");
            assert_ne!(cs % (a * 2), 0, "class {i} alignment not maximal");
        }
    }

    #[test]
    fn every_bucket_is_populated() {
        for b in 0..=4096usize {
            assert_ne!(SIZE_TO_CLASS[b], SENTINEL, "bucket {b} unpopulated");
        }
        assert_eq!(class_index(0), 0);
    }

    /// Exhaustive proof of the `class_for_layout` claim for every size up to
    /// 16 KiB and every power-of-two alignment up to 16 KiB: the chosen class
    /// fits the request and its natural alignment covers the requested one.
    #[test]
    fn class_for_layout_alignment() {
        let max = 16384;
        let mut align = 1usize;
        while align <= max {
            for size in 0..=max {
                if let Some(c) = class_for_layout(size, align, max) {
                    assert!(class_size(c) >= size, "size {size} align {align}");
                    assert!(
                        class_align(c) >= align,
                        "size {size} align {align} class {c}"
                    );
                } else {
                    assert!((size + align - 1) & !(align - 1) > max);
                }
            }
            align *= 2;
        }
    }
}
