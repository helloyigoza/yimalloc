//! Geometric size-class table covering 16..=65536 bytes.
//!
//! Layout:
//! - Classes `0..8`: 16-byte steps from `16` to `128` (exact for tiny Rust types).
//! - Classes `8..36`: 4 subdivisions per power of two from `160` to `16384`
//!   (`SMALL_CLASSES = 36`, served by `classical` pages).
//! - Classes `36..44`: 4 subdivisions per power of two from `20480` to `65536`
//!   (coarse large/metadata classes).
//!
//! Every class boundary matches a branchless ALU calculation (`leading_zeros`,
//! shift, and mask), eliminating the 4 KiB `SIZE_TO_CLASS` L1 `.rodata` table
//! while keeping internal fragmentation <= 20% (~10% average) and letting all
//! 16..=8192 B bins stay armed simultaneously under `TCACHE_BIN_BUDGET`.

/// Small size classes served by `classical` (`16..=16384` B).
pub const SMALL_CLASSES: usize = 36;

/// Total size classes covering `16..=65536` B; indices fit in `u8`.
pub const NUM_CLASSES: usize = 44;

/// Sorted size-class table. Every class size is divisible by 16 and by its
/// natural power-of-two alignment so `class_for_layout` rounds directly.
const CLASS_SIZES: [u32; NUM_CLASSES] = [
    // 16..=128 (8 classes, step 16)
    16, 32, 48, 64, 80, 96, 112, 128, //
    // 160..=256 (step 32)
    160, 192, 224, 256, //
    // 320..=512 (step 64)
    320, 384, 448, 512, //
    // 640..=1024 (step 128)
    640, 768, 896, 1024, //
    // 1280..=2048 (step 256)
    1280, 1536, 1792, 2048, //
    // 2560..=4096 (step 512)
    2560, 3072, 3584, 4096, //
    // 5120..=8192 (step 1024)
    5120, 6144, 7168, 8192, //
    // 10240..=16384 (step 2048; end of SMALL_CLASSES)
    10240, 12288, 14336, 16384, //
    // 20480..=65536 (coarse large/metadata classes)
    20480, 24576, 28672, 32768, //
    40960, 49152, 57344, 65536,
];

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
#[inline]
pub fn size_class(size: usize) -> Option<u8> {
    if size == 0 || size > 65536 {
        return None;
    }
    Some(class_index(size) as u8)
}

#[repr(align(64))]
struct AlignedLut([u8; 256]);

const fn build_small_lut() -> AlignedLut {
    let mut table = [0u8; 256];
    let mut q = 0usize;
    let mut c = 0usize;
    while q < 256 {
        let max_bytes = (q + 1) << 4;
        while c + 1 < NUM_CLASSES && (CLASS_SIZES[c] as usize) < max_bytes {
            c += 1;
        }
        table[q] = c as u8;
        q += 1;
    }
    AlignedLut(table)
}

static SMALL_LUT: AlignedLut = build_small_lut();

/// Hot-path class lookup combining a 256-byte (4 cache-line) table for
/// `size <= 4096` with branchless ALU above 4096. Size 0 maps to class 0.
///
/// The caller guarantees `size <= 65536`.
#[inline(always)]
pub(crate) fn class_index(size: usize) -> usize {
    debug_assert!(size <= 65536);
    let x = size.saturating_sub(1);
    if x < 4096 {
        return SMALL_LUT.0[x >> 4] as usize;
    }
    // `4096 <= x <= 65535`: bit index `msb` lies in `12..=15`; step within that
    // power-of-two octave is `2^(msb - 2)`.
    let msb = (usize::BITS - 1 - x.leading_zeros()) as usize;
    let shift = msb - 2;
    ((msb - 7) << 2) + 8 + ((x >> shift) & 3)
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
/// is a multiple of 16 and classes above 128 form 4 steps per power of two, the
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

/// Per-class thread-cache block cap for a configurable per-class byte budget.
///
/// The default (`Yimalloc`) profile uses `cap_bytes_per_class = 10 * 1024`,
/// which reproduces the 0.2.1 `CAPS` table exactly. App-specific profiles
/// monomorphize this const fn with their own budget. Clamped to `4..=128`
/// blocks so every class keeps a usable batch (`batch(c) = CAPS[c] / 2 >= 2`).
pub(crate) const fn cap_of_with(c: usize, cap_bytes_per_class: usize) -> u32 {
    let mut n = cap_bytes_per_class / class_size(c);
    if n > 128 {
        n = 128;
    }
    if n < 4 {
        n = 4;
    }
    n as u32
}

/// Build the full per-class thread-cache cap table for a byte budget.
pub(crate) const fn build_caps_with(cap_bytes_per_class: usize) -> [u32; SMALL_CLASSES] {
    let mut caps = [0u32; SMALL_CLASSES];
    let mut c = 0;
    while c < SMALL_CLASSES {
        caps[c] = cap_of_with(c, cap_bytes_per_class);
        c += 1;
    }
    caps
}

/// Max direct `CENTRAL` chains for class `c`, derived from the profile's
/// per-class cap table. Kept identical to the 0.2.1 formula for the default
/// `10 KiB` cap.
pub(crate) const fn max_chains_of_with(c: usize, cap_bytes_per_class: usize) -> usize {
    let cap = cap_of_with(c, cap_bytes_per_class) as usize;
    let bytes_per_chain = (cap / 2) * class_size(c);
    let mut n = 65536 / bytes_per_chain;
    if n > 64 {
        n = 64;
    }
    if n < 4 {
        n = 4;
    }
    n
}

/// Build the full per-class `MAX_CHAINS` table for a byte budget.
pub(crate) const fn build_max_chains_with(cap_bytes_per_class: usize) -> [usize; SMALL_CLASSES] {
    let mut out = [0usize; SMALL_CLASSES];
    let mut c = 0;
    while c < SMALL_CLASSES {
        out[c] = max_chains_of_with(c, cap_bytes_per_class);
        c += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference implementation: linear scan. Proves `class_index` / `size_class`
    /// is exact for every input in 1..=65536.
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
        assert_eq!(SMALL_CLASSES, 36);
        assert_eq!(NUM_CLASSES, 44);
        assert_eq!(class_size(0), 16);
        assert_eq!(class_size(7), 128);
        assert_eq!(class_size(SMALL_CLASSES - 1), 16384);
        assert_eq!(class_size(NUM_CLASSES - 1), 65536);
        for i in 1..NUM_CLASSES {
            assert!(class_size(i) > class_size(i - 1), "class {i} not monotonic");
        }
        let linear: Vec<u32> = (1..=8u32).map(|i| i * 16).collect();
        assert_eq!(CLASS_SIZES[..8], linear[..]);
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
        assert_eq!(class_index(0), 0);
        assert_eq!(size_class(0), None);
        assert_eq!(size_class(65537), None);
    }

    #[test]
    fn size_class_boundaries() {
        assert_eq!(size_class(1), Some(0));
        assert_eq!(size_class(16), Some(0));
        assert_eq!(size_class(17), Some(1));
        assert_eq!(size_class(128), Some(7));
        assert_eq!(size_class(129), Some(8));
        assert_eq!(size_class(160), Some(8));
        assert_eq!(size_class(161), Some(9));
        assert_eq!(size_class(1024), Some(19));
        assert_eq!(size_class(1025), Some(20));
        assert_eq!(size_class(16384), Some((SMALL_CLASSES - 1) as u8));
        assert_eq!(size_class(65536), Some((NUM_CLASSES - 1) as u8));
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
        assert_eq!(class_align(20), 256); // 1280
        assert_eq!(class_align(SMALL_CLASSES - 1), 16384);
        for i in 0..NUM_CLASSES {
            let a = class_align(i);
            let cs = class_size(i);
            assert!(a.is_power_of_two() && a >= 16, "class {i}");
            assert_eq!(cs % a, 0, "class {i} size not a multiple of its alignment");
            assert_ne!(cs % (a * 2), 0, "class {i} alignment not maximal");
        }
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
