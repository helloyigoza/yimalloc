//! `policy` submodule.
#[allow(unused_imports)]
use super::*;

pub(crate) const PAGE_SIZE: usize = 64 * 1024;
pub(super) const PAGE_SHIFT: u32 = 16;
pub(super) const SEG_SIZE: usize = 2 * 1024 * 1024;
pub(super) const SLICES_PER_SEG: usize = SEG_SIZE / PAGE_SIZE;
pub(super) const MAGIC: u32 = 0x5949_4D50; // "YIMP"

/// Classes served here: indices `0..SMALL_CLASSES` cover 16 ..= 16384 bytes.
pub(crate) const SMALL_CLASSES: usize = crate::class::SMALL_CLASSES;
const _: () = assert!(class_size(SMALL_CLASSES - 1) == crate::BIG_MAX);
const _: () = assert!(class_align(SMALL_CLASSES - 1) < PAGE_SIZE);

/// Default-profile chain table kept at module scope for the structural
/// invariants/tests. Generic engine copies read `P::MAX_CHAINS` directly.
#[cfg(test)]
pub(super) static MAX_CHAINS: [usize; SMALL_CLASSES] = <crate::Yimalloc as AllocPolicy>::MAX_CHAINS;

const _: [(); 1] = [(); (SMALL_CLASSES <= 64) as usize];

/// Maximum active large-cache slots across all built-in profiles (16).
pub(super) const MAX_LARGE_SLOTS: usize = 16;

// Default (`Yimalloc`) Tcache constants; exact 0.2.1 values via the policy.
//
// `#[allow(dead_code)]`: the only non-test use is the `const _` assertion just
// below, which rustc 1.80's dead-code lint does not count as a use (newer rustc
// does), so the declared-MSRV build would otherwise emit a spurious warning.
#[allow(dead_code)]
pub(super) const LARGE_SLOTS: usize = <crate::Yimalloc as AllocPolicy>::LARGE_SLOTS;
#[cfg(test)]
pub(super) static CAPS: [u32; SMALL_CLASSES] = <crate::Yimalloc as AllocPolicy>::CAPS;
const _: () = assert!(LARGE_SLOTS <= MAX_LARGE_SLOTS);
const _: () = assert!(crate::profiles::EscapeAgent::SPEC.large_slots <= MAX_LARGE_SLOTS);
const _: () = assert!(crate::profiles::FudChartsApp::SPEC.large_slots <= MAX_LARGE_SLOTS);
const _: () = assert!(crate::profiles::FudChartsFootprint::SPEC.large_slots <= MAX_LARGE_SLOTS);

#[cfg(test)]
#[inline]
pub(super) fn batch(c: usize) -> usize {
    (CAPS[c] / 2) as usize
}

/// Per-class thread-cache batch from a profile's runtime `PolicyParams`.
#[inline]
pub(super) fn batch_p(params: &PolicyParams, c: usize) -> usize {
    (params.caps[c] / 2) as usize
}

/// Compile-time parameters and policy-specific OS callbacks for one profile.
///
/// Every slow-path engine function is non-generic and reads only `tc.params`,
/// so all profiles share a single copy of the Tcache slow-path machine code.
pub(crate) struct PolicyParams {
    pub(crate) caps: [u32; SMALL_CLASSES],
    pub(crate) max_chains: [usize; SMALL_CLASSES],
    pub(crate) bin_budget: usize,
    pub(crate) large_budget: usize,
    pub(crate) large_slots: usize,
    pub(crate) alloc_small_page: fn() -> *mut u8,
    pub(crate) free_small_page: unsafe fn(*mut u8),
    pub(crate) big_dealloc: unsafe fn(*mut u8, Layout),
}

/// Cold profile hooks registered in `PROFILE_HOOKS_SLOTS` on a thread's first
/// cache arm. Referenced only from each profile's `TC` initializer and cold
/// `TcacheEngine` implementation so unused profiles produce no code references.
#[repr(C)]
pub(crate) struct ProfileHooks {
    pub(crate) cached_bytes: fn() -> usize,
    pub(crate) fork_rekey: unsafe fn(usize, usize),
    pub(crate) purge_central: fn() -> usize,
    pub(crate) purge_large_bins: fn() -> usize,
}

pub(super) static PROFILE_HOOKS_SLOTS: [core::sync::atomic::AtomicUsize; 4] = [
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
];

pub(super) fn register_profile_hooks(h: &'static ProfileHooks) {
    use core::sync::atomic::Ordering::{Relaxed, Release};
    let target = h as *const ProfileHooks as usize;
    for slot in &PROFILE_HOOKS_SLOTS {
        let cur = slot.load(Relaxed);
        if cur == target {
            return;
        }
        if cur == 0 && slot.compare_exchange(0, target, Release, Relaxed).is_ok() {
            return;
        }
    }
}

/// Distinct registered profile hooks (deduplicated by pointer identity).
pub(super) fn for_each_registered_hook(mut f: impl FnMut(&'static ProfileHooks)) {
    let mut seen: [*const ProfileHooks; 4] = [core::ptr::null(); 4];
    let mut n = 0usize;
    for slot in &PROFILE_HOOKS_SLOTS {
        let raw = slot.load(core::sync::atomic::Ordering::Acquire);
        if raw == 0 {
            continue;
        }
        let p = raw as *const ProfileHooks;
        if seen[..n].contains(&p) {
            continue;
        }
        seen[n] = p;
        n += 1;
        // SAFETY: slots only ever store references to `&'static ProfileHooks`.
        f(unsafe { &*p });
    }
}

#[cfg(not(feature = "hardening-light"))]
pub(super) unsafe fn noop_fork_rekey(_old: usize, _new: usize) {}

/// Per-profile thread-cache engine hooks. Fast methods are implemented by a
/// ~25-line TLS-cell macro per profile and touch ONLY that profile's `TC`.
pub(crate) trait TcacheEngine: AllocPolicy {
    /// # Safety
    /// `c < SMALL_CLASSES` and is the class for `size`.
    unsafe fn tcache_alloc_small(size: usize, c: usize) -> *mut u8;
    /// # Safety
    /// `ptr` is a live classical block of class `c`.
    unsafe fn tcache_dealloc_small(ptr: *mut u8, size: usize, c: usize);
    fn tcache_large_pop(size: usize, align: usize) -> Option<*mut u8>;
    fn tcache_large_push(ptr: *mut u8, size: usize, align: usize) -> bool;
    fn tcache_cached_bytes_current_thread() -> usize;
}
