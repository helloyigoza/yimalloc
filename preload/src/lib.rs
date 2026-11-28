//! `LD_PRELOAD` / static-link C library exporting standard C allocator symbols
//! backed by `yimalloc`.

#![allow(clippy::missing_safety_doc)]

use core::ffi::{c_int, c_void};
use yimalloc::cabi;

const EINVAL: c_int = 22;
const ENOMEM: c_int = 12;

#[cfg(target_os = "linux")]
mod os_hooks {
    use super::c_int;
    use core::sync::atomic::{AtomicU8, Ordering};

    extern "C" {
        fn __errno_location() -> *mut c_int;
    }

    /// 2 = installed. Cached locally so the hot `malloc` path pays one relaxed
    /// load and a branch, not a cross-crate call.
    static ATFORK_STATE: AtomicU8 = AtomicU8::new(0);

    /// Idempotent: `yimalloc` registers the `pthread_atfork` handlers from a
    /// process constructor, and this call covers static `.a` links where the
    /// constructor's object file may be dropped by the linker. Registering the
    /// handlers twice would acquire every `ForkMutex` twice in `prepare` and
    /// deadlock, so this delegates to the crate's single registration point
    /// instead of calling `pthread_atfork` again.
    #[inline(always)]
    pub(super) fn ensure_atfork() {
        if ATFORK_STATE.load(Ordering::Relaxed) == 2 {
            return;
        }
        if yimalloc::install_fork_handlers() {
            ATFORK_STATE.store(2, Ordering::Relaxed);
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) unsafe fn set_errno(err: c_int) {
        let p = unsafe { __errno_location() };
        if !p.is_null() {
            unsafe { *p = err };
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod os_hooks {
    use super::c_int;

    #[inline(always)]
    pub(super) fn ensure_atfork() {}

    #[inline(always)]
    pub(super) unsafe fn set_errno(_err: c_int) {}
}

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_malloc(size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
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
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_calloc(nmemb, size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn realloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_realloc(ptr.cast::<u8>(), new_size) };
    if p.is_null() && new_size != 0 {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn reallocarray(
    ptr: *mut c_void,
    nmemb: usize,
    size: usize,
) -> *mut c_void {
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_reallocarray(ptr.cast::<u8>(), nmemb, size) };
    if p.is_null() && nmemb != 0 && size != 0 {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(
    memptr: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> c_int {
    os_hooks::ensure_atfork();
    unsafe { cabi::yi_c_posix_memalign(memptr.cast::<*mut u8>(), alignment, size) }
}

#[no_mangle]
pub unsafe extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    os_hooks::ensure_atfork();
    if !alignment.is_power_of_two() {
        unsafe { os_hooks::set_errno(EINVAL) };
        return core::ptr::null_mut();
    }
    let p = unsafe { cabi::yi_c_aligned_alloc(alignment, size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn memalign(alignment: usize, size: usize) -> *mut c_void {
    // glibc's `memalign` is more permissive than C11 `aligned_alloc`: a
    // non-power-of-two alignment is rounded up instead of rejected. Keep that
    // behavior so programs ported from glibc do not start seeing NULL.
    if alignment == 0 {
        unsafe { os_hooks::set_errno(EINVAL) };
        return core::ptr::null_mut();
    }
    let rounded = alignment.checked_next_power_of_two().unwrap_or(0);
    if rounded == 0 {
        unsafe { os_hooks::set_errno(EINVAL) };
        return core::ptr::null_mut();
    }
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_malloc_aligned(size, rounded) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn valloc(size: usize) -> *mut c_void {
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_valloc(size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn pvalloc(size: usize) -> *mut c_void {
    os_hooks::ensure_atfork();
    let p = unsafe { cabi::yi_c_pvalloc(size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn malloc_usable_size(ptr: *mut c_void) -> usize {
    unsafe { cabi::yi_c_malloc_usable_size(ptr.cast::<u8>()) }
}
