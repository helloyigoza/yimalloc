//! Windows fiber-local storage (FLS) backing for `Tcache` and `CURRENT_TC`.
//!
//! On `x86_64-pc-windows-gnu`, `std::thread_local!` uses `std::sys::thread_local::os`,
//! which boxes values on the global heap (`Box::new(os::Value<Tcache>)`). When
//! `yimalloc` is installed as `#[global_allocator]`, initializing `TC` inside
//! `GlobalAlloc::alloc` recurses infinitely into `Box::new` → `TC.with` → stack overflow.
//!
//! Using Win32 `FlsAlloc` / `FlsGetValue` / `FlsSetValue` with `os::vm_alloc_raw`
//! (`VirtualAlloc`) avoids both `std::thread_local!` and `GlobalAlloc` entirely,
//! while still running `thread_exit` and freeing the `Tcache` block on every thread exit.
//!
//! Known limitation: if a thread's very first allocation occurs *inside* a user
//! `thread_local!` destructor during `RtlProcessFlsData`, Windows may not invoke
//! a newly populated FLS slot's callback during that same teardown pass.

use super::{thread_exit, PolicyParams, ProfileHooks, Tcache};
use crate::os;
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, Ordering};

const FLS_OUT_OF_INDEXES: u32 = u32::MAX;

#[link(name = "kernel32")]
extern "system" {
    fn FlsAlloc(callback: Option<extern "system" fn(*mut c_void)>) -> u32;
    fn FlsFree(index: u32) -> i32;
    fn FlsGetValue(index: u32) -> *mut c_void;
    fn FlsSetValue(index: u32, data: *mut c_void) -> i32;
}

extern "system" fn on_fls_exit(raw: *mut c_void) {
    if raw.is_null() {
        return;
    }
    let tc = raw as *mut Tcache;
    thread_exit(tc);
    #[cfg(feature = "profile")]
    crate::profile::flush_current_thread_on_exit();
    // SAFETY: `raw` was allocated exclusively by `os::vm_alloc_raw(size_of::<Tcache>())`.
    unsafe { os::vm_free_raw(raw as *mut u8, core::mem::size_of::<Tcache>()) };
}

fn ensure_slot(slot: &AtomicU32, cb: Option<extern "system" fn(*mut c_void)>) -> Option<u32> {
    let cur = slot.load(Ordering::Acquire);
    if cur != FLS_OUT_OF_INDEXES {
        return Some(cur);
    }
    // SAFETY: `cb` is either `None` or our `extern "system"` exit handler.
    let fresh = unsafe { FlsAlloc(cb) };
    if fresh == FLS_OUT_OF_INDEXES {
        return None;
    }
    match slot.compare_exchange(
        FLS_OUT_OF_INDEXES,
        fresh,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => Some(fresh),
        Err(winner) => {
            // SAFETY: we own `fresh` and lost the initialization race.
            let _ = unsafe { FlsFree(fresh) };
            Some(winner)
        }
    }
}

/// Process-wide FLS slot storing the calling thread's active `*mut Tcache`.
pub(super) struct FlsCurrent {
    slot: AtomicU32,
}

impl FlsCurrent {
    pub(super) const fn new() -> Self {
        Self {
            slot: AtomicU32::new(FLS_OUT_OF_INDEXES),
        }
    }

    #[inline(always)]
    pub(super) fn get(&self) -> *mut Tcache {
        let idx = self.slot.load(Ordering::Acquire);
        if idx == FLS_OUT_OF_INDEXES {
            return core::ptr::null_mut();
        }
        // SAFETY: `idx` was allocated by `FlsAlloc` and lives for the process lifetime.
        unsafe { FlsGetValue(idx) as *mut Tcache }
    }

    #[inline(always)]
    pub(super) fn set(&self, ptr: *mut Tcache) {
        if let Some(idx) = ensure_slot(&self.slot, None) {
            // SAFETY: `idx` is a live FLS index; storing a raw pointer needs no destructor.
            let _ = unsafe { FlsSetValue(idx, ptr as *mut c_void) };
        }
    }
}

/// Process-wide FLS slot holding one profile's `VirtualAlloc`-backed `Tcache`.
pub(super) struct FlsTcacheSlot {
    slot: AtomicU32,
}

fn noop_arm_exit_guard(_t: *mut Tcache) -> bool {
    // `FlsAlloc(Some(on_fls_exit))` itself guarantees per-thread cleanup.
    true
}

impl FlsTcacheSlot {
    pub(super) const fn new() -> Self {
        Self {
            slot: AtomicU32::new(FLS_OUT_OF_INDEXES),
        }
    }

    /// Return this thread's existing `Tcache` without allocating (or null).
    #[inline(always)]
    pub(super) fn get(&self) -> *mut Tcache {
        let idx = self.slot.load(Ordering::Acquire);
        if idx == FLS_OUT_OF_INDEXES {
            return core::ptr::null_mut();
        }
        // SAFETY: `idx` is a live FLS index.
        unsafe { FlsGetValue(idx) as *mut Tcache }
    }

    /// Return this thread's `Tcache`, allocating it directly via `VirtualAlloc`
    /// on first use (never recurses into `GlobalAlloc`).
    #[inline(always)]
    pub(super) fn get_or_init(
        &self,
        params: &'static PolicyParams,
        hooks: &'static ProfileHooks,
    ) -> *mut Tcache {
        let idx = match ensure_slot(&self.slot, Some(on_fls_exit)) {
            Some(i) => i,
            None => return core::ptr::null_mut(),
        };
        // SAFETY: `idx` is a live FLS index.
        let existing = unsafe { FlsGetValue(idx) as *mut Tcache };
        if !existing.is_null() {
            return existing;
        }
        self.init_slow(idx, params, hooks)
    }

    #[cold]
    #[inline(never)]
    fn init_slow(
        &self,
        idx: u32,
        params: &'static PolicyParams,
        hooks: &'static ProfileHooks,
    ) -> *mut Tcache {
        let size = core::mem::size_of::<Tcache>();
        // SAFETY: `os::vm_alloc_raw` calls `VirtualAlloc` directly (no GlobalAlloc).
        let raw = unsafe { os::vm_alloc_raw(size) };
        if raw.is_null() {
            return core::ptr::null_mut();
        }
        let tc = raw as *mut Tcache;
        // SAFETY: `VirtualAlloc` returns page-aligned zeroed RW memory >= `size_of::<Tcache>()`.
        unsafe {
            tc.write(Tcache::new(params, hooks, noop_arm_exit_guard));
            if FlsSetValue(idx, raw as *mut c_void) == 0 {
                os::vm_free_raw(raw, size);
                return core::ptr::null_mut();
            }
        }
        tc
    }
}
