//! `LD_PRELOAD` shared library exporting standard C allocator symbols backed by `yimalloc`.

#![allow(clippy::missing_safety_doc)]

use core::ffi::{c_int, c_void};
use yimalloc::cabi;

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_malloc(size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn free(ptr: *mut c_void) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

#[no_mangle]
pub unsafe extern "C" fn cfree(ptr: *mut c_void) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

#[no_mangle]
pub unsafe extern "C" fn calloc(nmemb: usize, size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_calloc(nmemb, size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn realloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_realloc(ptr.cast::<u8>(), new_size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn reallocarray(
    ptr: *mut c_void,
    nmemb: usize,
    size: usize,
) -> *mut c_void {
    unsafe { cabi::yi_c_reallocarray(ptr.cast::<u8>(), nmemb, size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(
    memptr: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    unsafe { cabi::yi_c_posix_memalign(memptr.cast::<*mut u8>(), alignment, size) }
}

#[no_mangle]
pub unsafe extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_aligned_alloc(alignment, size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn memalign(alignment: usize, size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_aligned_alloc(alignment, size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn valloc(size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_valloc(size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn pvalloc(size: usize) -> *mut c_void {
    unsafe { cabi::yi_c_pvalloc(size).cast::<c_void>() }
}

#[no_mangle]
pub unsafe extern "C" fn malloc_usable_size(ptr: *mut c_void) -> usize {
    unsafe { cabi::yi_c_malloc_usable_size(ptr.cast::<u8>()) }
}
