//! `LD_PRELOAD` / static-link C library exporting standard C allocator symbols
//! backed by `yimalloc`.
//!
//! The C++17 throwing aligned `operator new` overloads cannot raise a C++
//! `std::bad_alloc` across the Rust `extern "C"` boundary without depending on
//! libstdc++'s C++ runtime; on OOM (or an invalid alignment) they set `errno`
//! and abort, matching the rest of this preload shim's documented OOM policy.
//! `std::nothrow` variants return null instead. Unaligned `operator new` is
//! intentionally left to libstdc++ (see the export-surface notes below).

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

    /// 2 = installed. Cached for the cold maintenance path (`malloc_trim` and
    /// the constructor); ordinary allocation hot paths rely on yimalloc's
    /// allocation slow paths and map-lock entry points to install handlers.
    static ATFORK_STATE: AtomicU8 = AtomicU8::new(0);

    #[cold]
    #[inline(never)]
    fn ensure_atfork_slow() {
        if yimalloc::install_fork_handlers() {
            ATFORK_STATE.store(2, Ordering::Relaxed);
        }
    }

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
        ensure_atfork_slow();
    }

    #[used]
    #[link_section = ".init_array"]
    static PRELOAD_INIT_ATFORK: unsafe extern "C" fn() = {
        unsafe extern "C" fn init() {
            ensure_atfork_slow();
        }
        init
    };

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

// Export-surface policy notes:
//
// * `__libc_malloc` / `__libc_free` / `__libc_memalign` are intentionally NOT
//   exported. glibc's internal callers bypass interposition, and pairing an
//   interposed `__libc_free` with libc-internal allocations (or vice versa)
//   produces mismatched-free corruption that is far riskier than the benefit.
// * Unaligned C++ `operator new` / `operator new[]` are intentionally NOT exported.
//   Unexported operators resolve to libstdc++'s, which preserve `std::set_new_handler`
//   and `std::bad_alloc` and delegate through PLT `malloc` / `free`, while sized
//   `delete` (`_Zdl*`/`_Zda*`) and C++17 aligned `new`/`delete` (`*St11align_val_t*`)
//   are defined directly below.
// * `mallinfo2` / `mallopt` / `malloc_stats` are intentionally omitted: their
//   struct layout/ABI and semantics cannot be honoured faithfully, and faking
//   them is worse than leaving the libc versions in place.

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    let p = unsafe { cabi::yi_c_malloc(size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

// `free` can take `LARGE_MAP` / `LARGE_POOL` locks. The yimalloc slow paths
// that acquire them (`try_arm`, `big_alloc`, and `cabi` map operations) install
// the `pthread_atfork` handlers before locking; the preload constructor covers
// processes that never enter a slow path before calling `fork()`.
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
    let p = unsafe { cabi::yi_c_calloc(nmemb, size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn realloc(ptr: *mut c_void, new_size: usize) -> *mut c_void {
    let p = unsafe { cabi::yi_c_realloc(ptr.cast::<u8>(), new_size) };
    if p.is_null() && new_size != 0 {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn reallocarray(ptr: *mut c_void, nmemb: usize, size: usize) -> *mut c_void {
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
    unsafe { cabi::yi_c_posix_memalign(memptr.cast::<*mut u8>(), alignment, size) }
}

#[no_mangle]
pub unsafe extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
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
    let p = unsafe { cabi::yi_c_malloc_aligned(size, rounded) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn valloc(size: usize) -> *mut c_void {
    let p = unsafe { cabi::yi_c_valloc(size) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

#[no_mangle]
pub unsafe extern "C" fn pvalloc(size: usize) -> *mut c_void {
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

// ---------------------------------------------------------------------------
// C23 sized free + C++14/17 sized & destroying delete.
//
// All of these ignore any size/alignment argument: this allocator carries each
// allocation's size in `PageHdr` (small classes) or the 64-shard `AllocMap`
// (large/over-aligned), so a free needs no size hint.
// ---------------------------------------------------------------------------

/// C23 `free_sized(ptr, size)`.
#[no_mangle]
pub unsafe extern "C" fn free_sized(ptr: *mut c_void, size: usize) {
    unsafe { cabi::yi_c_free_sized(ptr.cast::<u8>(), size, 16) }
}

/// C23 `free_aligned_sized(ptr, alignment, size)`.
#[no_mangle]
pub unsafe extern "C" fn free_aligned_sized(ptr: *mut c_void, alignment: usize, size: usize) {
    if ptr.is_null() {
        return;
    }
    debug_assert!(alignment.is_power_of_two());
    unsafe { cabi::yi_c_free_aligned_sized(ptr.cast::<u8>(), alignment, size) }
}

/// C++ `operator delete(void*)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdlPv(ptr: *mut c_void) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

/// C++ `operator delete[](void*)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdaPv(ptr: *mut c_void) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

/// C++14 sized `operator delete(void*, size_t)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdlPvm(ptr: *mut c_void, size: usize) {
    unsafe { cabi::yi_c_free_sized(ptr.cast::<u8>(), size, 16) }
}

/// C++14 sized `operator delete[](void*, size_t)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdaPvm(ptr: *mut c_void, size: usize) {
    unsafe { cabi::yi_c_free_sized(ptr.cast::<u8>(), size, 16) }
}

/// True when `alignment` is a valid power-of-two C++17 `std::align_val_t`.
#[inline]
fn valid_aligned_new(alignment: usize) -> bool {
    alignment != 0 && alignment.is_power_of_two()
}

/// C++17 aligned `operator new(size_t, std::align_val_t)`.
///
/// OOM and invalid-alignment failures abort (see crate-level note).
#[no_mangle]
pub unsafe extern "C" fn _ZnwmSt11align_val_t(size: usize, alignment: usize) -> *mut c_void {
    if !valid_aligned_new(alignment) {
        unsafe { os_hooks::set_errno(EINVAL) };
        std::process::abort();
    }
    let p = unsafe { cabi::yi_c_malloc_aligned(size.max(1), alignment) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
        std::process::abort();
    }
    p.cast::<c_void>()
}

/// C++17 aligned `operator new[](size_t, std::align_val_t)`.
///
/// OOM and invalid-alignment failures abort (see crate-level note).
#[no_mangle]
pub unsafe extern "C" fn _ZnamSt11align_val_t(size: usize, alignment: usize) -> *mut c_void {
    if !valid_aligned_new(alignment) {
        unsafe { os_hooks::set_errno(EINVAL) };
        std::process::abort();
    }
    let p = unsafe { cabi::yi_c_malloc_aligned(size.max(1), alignment) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
        std::process::abort();
    }
    p.cast::<c_void>()
}

/// C++17 aligned `operator new(size_t, std::align_val_t, const std::nothrow_t&)`.
#[no_mangle]
pub unsafe extern "C" fn _ZnwmSt11align_val_tRKSt9nothrow_t(
    size: usize,
    alignment: usize,
    _nothrow: *const c_void,
) -> *mut c_void {
    if !valid_aligned_new(alignment) {
        unsafe { os_hooks::set_errno(EINVAL) };
        return core::ptr::null_mut();
    }
    let p = unsafe { cabi::yi_c_malloc_aligned(size.max(1), alignment) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

/// C++17 aligned `operator new[](size_t, std::align_val_t, const std::nothrow_t&)`.
#[no_mangle]
pub unsafe extern "C" fn _ZnamSt11align_val_tRKSt9nothrow_t(
    size: usize,
    alignment: usize,
    _nothrow: *const c_void,
) -> *mut c_void {
    if !valid_aligned_new(alignment) {
        unsafe { os_hooks::set_errno(EINVAL) };
        return core::ptr::null_mut();
    }
    let p = unsafe { cabi::yi_c_malloc_aligned(size.max(1), alignment) };
    if p.is_null() {
        unsafe { os_hooks::set_errno(ENOMEM) };
    }
    p.cast::<c_void>()
}

/// C++17 aligned `operator delete(void*, std::align_val_t)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdlPvSt11align_val_t(ptr: *mut c_void, _alignment: usize) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

/// C++17 aligned `operator delete[](void*, std::align_val_t)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdaPvSt11align_val_t(ptr: *mut c_void, _alignment: usize) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

/// C++17 sized+aligned `operator delete(void*, size_t, std::align_val_t)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdlPvmSt11align_val_t(ptr: *mut c_void, size: usize, alignment: usize) {
    unsafe { cabi::yi_c_free_aligned_sized(ptr.cast::<u8>(), alignment, size) }
}

/// C++17 sized+aligned `operator delete[](void*, size_t, std::align_val_t)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdaPvmSt11align_val_t(ptr: *mut c_void, size: usize, alignment: usize) {
    unsafe { cabi::yi_c_free_aligned_sized(ptr.cast::<u8>(), alignment, size) }
}

/// C++17 aligned nothrow `operator delete(void*, std::align_val_t, const std::nothrow_t&)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdlPvSt11align_val_tRKSt9nothrow_t(
    ptr: *mut c_void,
    _alignment: usize,
    _nothrow: *const c_void,
) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

/// C++17 aligned nothrow `operator delete[](void*, std::align_val_t, const std::nothrow_t&)`.
#[no_mangle]
pub unsafe extern "C" fn _ZdaPvSt11align_val_tRKSt9nothrow_t(
    ptr: *mut c_void,
    _alignment: usize,
    _nothrow: *const c_void,
) {
    unsafe { cabi::yi_c_free(ptr.cast::<u8>()) }
}

/// `malloc_trim(pad)`.
///
/// Drains the warm pools via [`yimalloc::purge`] and reports whether anything
/// was released, matching glibc's "1 if memory was actually released" contract.
#[no_mangle]
pub unsafe extern "C" fn malloc_trim(pad: usize) -> c_int {
    // `purge` takes pool/central locks, so the atfork handlers must exist.
    // This is a rare maintenance entrypoint; ordinary malloc/free rely on the
    // allocator's slow paths and constructor instead of a per-call branch.
    os_hooks::ensure_atfork();
    cabi::yi_c_malloc_trim(pad)
}
