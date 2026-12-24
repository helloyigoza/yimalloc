//! `vm` submodule.
#[allow(unused_imports)]
use super::*;

#[allow(dead_code)]
pub(crate) const fn uses_direct_vm() -> bool {
    true
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn vm_alloc_raw(bytes: usize) -> *mut u8 {
    // Kernel-page rounding: `vm_free_raw` munmaps with the same rounding,
    // so both must agree on a 16/64 KiB-page host.
    let ptr = unsafe { raw_mmap(align_up(bytes.max(1), page_size())) };
    // `c-abi` grows its `LARGE_MAP` with this mapping; keep THP from
    // inflating it (best-effort, same trade-off as pool segments).
    advise_nohugepage(ptr, align_up(bytes.max(1), page_size()));
    ptr
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn vm_free_raw(ptr: *mut u8, bytes: usize) {
    if !ptr.is_null() && bytes != 0 {
        unsafe { raw_munmap(ptr, align_up(bytes, page_size())) };
    }
}
