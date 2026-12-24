//! `page` submodule.
#[allow(unused_imports)]
use super::*;

/// Immutable first 16 bytes of a page (written once before publication).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct PageHdr {
    pub(super) magic: u32,
    pub(super) class: u8,
    pub(super) _pad: [u8; 3],
    pub(super) data_off: u32,
    pub(super) stride: u32,
}

/// Mutable page metadata starting at byte offset 16 (strictly disjoint from
/// `PageHdr`), accessed exclusively under `CENTRAL[c].0`.
#[repr(C)]
pub(super) struct PageMeta {
    pub(super) in_use: u16,
    pub(super) capacity: u16,
    pub(super) in_avail: u8,
    pub(super) _pad2: [u8; 3],
    pub(super) bump: usize,
    pub(super) end: usize,
    pub(super) free_list: usize,
    pub(super) prev_avail: usize,
    pub(super) next_avail: usize,
}

#[repr(C)]
pub(super) struct PageFull {
    pub(super) hdr: PageHdr,
    pub(super) meta: PageMeta,
    #[cfg(feature = "hardening-light")]
    pub(super) alloc_bits: [core::sync::atomic::AtomicU64; 64],
}

const _: () = assert!(core::mem::size_of::<PageHdr>() == 16);
const _: () = assert!(core::mem::offset_of!(PageFull, meta) == 16);

pub(super) const META_SLOT_SHIFT: u32 = if cfg!(feature = "hardening-light") {
    10
} else {
    6
};
#[allow(dead_code)]
pub(super) const META_SLOT_BYTES: usize = 1 << META_SLOT_SHIFT;
const _: () = assert!(core::mem::size_of::<PageFull>() <= META_SLOT_BYTES);
const _: () = assert!(SLICES_PER_SEG * META_SLOT_BYTES <= PAGE_SIZE);

pub(super) const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

#[inline(always)]
pub(super) const fn page_full_addr(base: usize) -> usize {
    if os::uses_direct_vm() {
        let seg_base = base & !(SEG_SIZE - 1);
        let slice = (base >> PAGE_SHIFT) & (SLICES_PER_SEG - 1);
        seg_base + (slice << META_SLOT_SHIFT)
    } else {
        base
    }
}

#[inline(always)]
pub(super) const fn page_data_off(c: usize) -> usize {
    if os::uses_direct_vm() {
        0
    } else {
        align_up(core::mem::size_of::<PageFull>(), class_align(c))
    }
}

const _: () = {
    let mut c = 0;
    while c < SMALL_CLASSES {
        let off = page_data_off(c);
        assert!(os::uses_direct_vm() || off >= core::mem::size_of::<PageFull>());
        assert!(off % class_align(c) == 0);
        let cap = (PAGE_SIZE - off) / class_size(c);
        assert!(cap >= 1 && cap <= 4096);
        c += 1;
    }
};

// ---------------------------------------------------------------- raw links
