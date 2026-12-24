//! `bits` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
pub(super) const fn build_stride_recips() -> [u64; SMALL_CLASSES] {
    let mut out = [0u64; SMALL_CLASSES];
    let mut c = 0;
    while c < SMALL_CLASSES {
        let d = class_size(c) as u64;
        // Exact unsigned ceiling division `(2^32) / d` for `0 <= off < 65536`.
        out[c] = (1u64 << 32).div_ceil(d);
        c += 1;
    }
    out
}

#[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
pub(super) static STRIDE_RECIP: [u64; SMALL_CLASSES] = build_stride_recips();

#[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
#[inline(always)]
pub(super) fn stride_div(c: usize, off: usize) -> usize {
    debug_assert!(c < SMALL_CLASSES && off < PAGE_SIZE);
    ((off as u64).wrapping_mul(STRIDE_RECIP[c]) >> 32) as usize
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
pub(crate) unsafe fn hardening_alloc_bit(
    addr: usize,
    c: usize,
) -> (&'static core::sync::atomic::AtomicU64, u64) {
    let base = addr & !(PAGE_SIZE - 1);
    let full = page_full_addr(base);
    let hdr = unsafe { core::ptr::read(full as *const PageHdr) };
    debug_assert_eq!(usize::from(hdr.class), c);
    debug_assert_eq!(hdr.stride as usize, class_size(c));
    let idx = stride_div(c, addr - base - hdr.data_off as usize);
    let word_ptr = (full
        + core::mem::offset_of!(PageFull, alloc_bits)
        + (idx >> 6) * core::mem::size_of::<core::sync::atomic::AtomicU64>())
        as *const core::sync::atomic::AtomicU64;
    (unsafe { &*word_ptr }, 1u64 << (idx & 63))
}

#[cfg(feature = "hardening")]
#[cold]
#[inline(never)]
pub(super) fn poison_corruption_panic() -> ! {
    panic!("yimalloc hardening: write-after-free (poison corruption)");
}

/// Verify the `0xDF` payload poison with SSE2 16-byte lanes (unaligned-safe)
/// and a scalar tail; non-x86_64 (or Miri) falls back to the scalar loop.
#[cfg(feature = "hardening")]
#[inline(always)]
pub(super) unsafe fn check_uaf_poison(addr: usize, bsize: usize) {
    if bsize <= 16 {
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        use core::arch::x86_64::{
            __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
        };
        // SAFETY: caller guarantees `addr` is a valid block of `bsize` bytes;
        // every load stays within `[addr + 16, addr + bsize)` via unaligned loads.
        unsafe {
            let pat = _mm_set1_epi8(0xDFu8 as i8);
            let mut off = 16usize;
            let base = addr as *const u8;
            while off + 16 <= bsize {
                let v = _mm_loadu_si128(base.add(off) as *const __m128i);
                let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(v, pat));
                if mask != 0xFFFF {
                    poison_corruption_panic();
                }
                off += 16;
            }
            while off < bsize {
                if *base.add(off) != 0xDF {
                    poison_corruption_panic();
                }
                off += 1;
            }
        }
    }
    #[cfg(any(not(target_arch = "x86_64"), miri))]
    unsafe {
        check_uaf_poison_scalar(addr, bsize);
    }
}

#[cfg(all(feature = "hardening", any(not(target_arch = "x86_64"), miri)))]
#[inline(always)]
pub(super) unsafe fn check_uaf_poison_scalar(addr: usize, bsize: usize) {
    const POISON_WORD: u64 = 0xDFDF_DFDF_DFDF_DFDF;
    let mut diff = 0u64;
    let off0 = 16usize;
    let words = bsize.saturating_sub(off0) / 8;
    let ptr = (addr + off0) as *const u64;
    // SAFETY: caller guarantees `[addr, addr + bsize)` is readable; `words` u64s fit.
    let slice = unsafe { core::slice::from_raw_parts(ptr, words) };
    for &w in slice {
        diff |= w ^ POISON_WORD;
    }
    let mut off = off0 + words * 8;
    while off < bsize {
        diff |= u64::from(unsafe { *((addr + off) as *const u8) }) ^ 0xDF;
        off += 1;
    }
    if diff != 0 {
        poison_corruption_panic();
    }
}

/// Fill bytes `16..bsize` with `0xDF` poison using SSE2 on x86_64 (scalar on
/// other targets or under Miri).
#[cfg(feature = "hardening")]
#[inline(always)]
pub(super) unsafe fn fill_uaf_poison(addr: usize, bsize: usize) {
    if bsize <= 16 {
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        use core::arch::x86_64::{__m128i, _mm_set1_epi8, _mm_storeu_si128};
        // SAFETY: caller guarantees `[addr, addr + bsize)` is writable; all
        // stores stay inside `16..bsize` via unaligned 16B stores + byte tail.
        unsafe {
            let pat = _mm_set1_epi8(0xDFu8 as i8);
            let mut off = 16usize;
            let base = addr as *mut u8;
            while off + 16 <= bsize {
                _mm_storeu_si128(base.add(off) as *mut __m128i, pat);
                off += 16;
            }
            while off < bsize {
                *base.add(off) = 0xDF;
                off += 1;
            }
        }
    }
    #[cfg(any(not(target_arch = "x86_64"), miri))]
    unsafe {
        core::ptr::write_bytes((addr as *mut u8).add(16), 0xDF, bsize - 16)
    };
}
