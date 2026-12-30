//! Classical allocator: size-classed thread caches over 64 KiB pages.
//!
//! Small 64 KiB pages and large-object backing come from `crate::os` (direct
//! Linux `mmap` / `madvise` / `mremap` segment pools on `x86_64` and `aarch64`,
//! native Windows `VirtualAlloc` segments, falling back to `std::alloc::System`
//! elsewhere or under `system-backing`).
//!
//! * **Pages.** 64 KiB, 64 KiB-aligned. Under direct VM (`os::uses_direct_vm()`)
//!   metadata is out-of-line in slice 0 of each 2 MiB segment: `[PageFull; 32]`
//!   holds the immutable `PageHdr` (magic/class/data_off/stride) and mutable
//!   `PageMeta` (plus `alloc_bits` under `hardening`), selected by
//!   `page_full_addr(base)`. User 64 KiB slices therefore start their payload at
//!   offset 0 (`page_data_off(c) == 0`) with no header at the page base. On the
//!   `System`/fallback path the page base itself holds `PageHdr` plus
//!   `PageMeta`. Blocks are placed at `data_off = align_up(size_of::<PageFull>(),
//!   class_align(c))` on the fallback path or at `base + i * class_size(c)` on
//!   direct VM, so every block is aligned to the class's natural alignment on
//!   both 32-bit and 64-bit targets.
//! * **Thread cache.** Two-list per-class LIFO cache (`head` up to `batch(c)`,
//!   plus a small retained `spare` list for O(1) batch transfer/flush), plus
//!   an 8-slot large-block reuse cache (`<= 1 MiB`, disabled under `hardening`).
//!   Each bin starts disarmed and is lazily armed on slow paths, bounding total
//!   per-thread retention by the profile's `TCACHE_BIN_BUDGET` (`armed_bytes`)
//!   with zero overhead on the hot `alloc_small`/`dealloc_small` fast paths.
//!   `purge()` drains central structures and transfer rings but does not reach
//!   live per-thread caches; `purge_current_thread()` and
//!   `trim_current_thread(...)` drain or trim only the calling thread's cache.
//!   The alloc/free hit paths touch only thread-local memory: no atomics, no
//!   locks, no page-header load, no division, no budget updates.
//! * **Transfer & reclamation.** A 4-shard lock-free Vyukov bounded MPMC ring
//!   handles cross-thread batch handoff before falling back to `CENTRAL[c]`.
//!   Excess blocks return to their owning 64 KiB pages under `CENTRAL[c]`, and
//!   empty pages (`in_use == 0`, beyond one hysteresis page per class) are
//!   returned to `os::free_small_page` *after* releasing `CENTRAL[c]`.
//! * **Thread exit.** A TLS exit guard drains the thread cache and large-block
//!   cache when the thread exits; if TLS teardown is already past guard
//!   registration, the thread falls back to uncached mode (`DEAD`).
//! * **Fork hardening.** `atfork_child` resets transfer rings and re-keys every
//!   `CENTRAL` chain/loose/avail free list and every registered surviving tcache
//!   for a fresh per-child XOR cookie.

use crate::class::{class_align, class_size};
use crate::os;
use crate::profiles::AllocPolicy;
use crate::stats;
use crate::sync::{ForkMutex, ForkMutexGuard};
#[cfg(not(all(target_os = "windows", not(miri))))]
use core::cell::UnsafeCell;
use std::alloc::Layout;
#[cfg(not(all(target_os = "windows", not(miri))))]
use std::thread_local;

mod api;
mod arm;
mod bits;
mod central;
mod flush;
mod harden;
mod hot;
#[cfg(test)]
mod invariants;
mod page;
mod policy;
mod quarantine;
mod tcache;
mod transfer;
#[cfg(test)]
mod unit_tests;
#[cfg(all(target_os = "windows", not(miri)))]
mod win_tls;

#[allow(unused_imports)]
use api::*;
#[allow(unused_imports)]
use arm::*;
#[allow(unused_imports)]
use bits::*;
#[allow(unused_imports)]
use central::*;
#[allow(unused_imports)]
use flush::*;
#[allow(unused_imports)]
use harden::*;
#[allow(unused_imports)]
use hot::*;
#[allow(unused_imports)]
#[cfg(test)]
use invariants::*;
#[allow(unused_imports)]
use page::*;
#[allow(unused_imports)]
use policy::*;
#[allow(unused_imports)]
use quarantine::*;
#[allow(unused_imports)]
use tcache::*;
#[allow(unused_imports)]
use transfer::*;
#[allow(unused_imports)]
#[cfg(test)]
use unit_tests::*;

// Per-profile exit guards are defined inside `define_profile_tc!` so a thread
// that used multiple profiles drains every one of its profile caches on exit.

/// Generate ONLY the tiny per-profile `TC` TLS cell, its `ProfileHooks` vtable,
/// `PolicyParams` static, and the thin `TcacheEngine` wrapper that touches ONLY
/// that module's `TC`. All engine logic lives in the single set of functions above.
macro_rules! define_profile_tc {
    ($mod_name:ident, $policy:ty) => {
        pub(crate) mod $mod_name {
            use super::*;
            #[cfg(not(all(target_os = "windows", not(miri))))]
            use std::thread_local;

            // `const` (not `static`): referencing a `static` from the
            // `const {}` thread-local initializer below is `const_refs_to_static`
            // (stable only since Rust 1.83), while `&CONST` is promotable on the
            // declared MSRV 1.80. Each `&PARAMS`/`&HOOKS` use site gets one
            // promoted `'static` instance; `Tcache` stores the instance created
            // in its own initializer and hook registration re-uses `tc.hooks`,
            // so the pointer dedup in `PROFILE_HOOKS_SLOTS` stays consistent.
            pub(crate) const PARAMS: PolicyParams = PolicyParams {
                caps: <$policy as AllocPolicy>::CAPS,
                max_chains: <$policy as AllocPolicy>::MAX_CHAINS,
                bin_budget: <$policy as AllocPolicy>::TCACHE_BIN_BUDGET,
                large_budget: <$policy as AllocPolicy>::TCACHE_LARGE_BUDGET,
                large_slots: <$policy as AllocPolicy>::LARGE_SLOTS,
                alloc_small_page: os::alloc_small_page_for::<$policy>,
                free_small_page: os::free_small_page_for::<$policy>,
                big_dealloc: os::big_dealloc_for::<$policy>,
            };

            #[cfg(not(all(target_os = "windows", not(miri))))]
            mod exit_guard {
                use core::cell::Cell;
                use core::ptr::null_mut;

                struct Guard {
                    tc: Cell<*mut super::Tcache>,
                }
                impl Drop for Guard {
                    fn drop(&mut self) {
                        super::super::thread_exit(self.tc.get());
                        self.tc.set(null_mut());
                        #[cfg(feature = "profile")]
                        crate::profile::flush_current_thread_on_exit();
                    }
                }
                std::thread_local! {
                    static GUARD: Guard = const { Guard { tc: Cell::new(null_mut()) } };
                }
                pub(super) fn arm(t: *mut super::Tcache) -> bool {
                    GUARD.try_with(|g| g.tc.set(t)).is_ok()
                }
            }

            #[cfg(not(all(target_os = "windows", not(miri))))]
            thread_local! {
                static TC: UnsafeCell<Tcache> = const {
                    UnsafeCell::new(Tcache::new(&PARAMS, &HOOKS, exit_guard::arm))
                };
            }

            #[cfg(all(target_os = "windows", not(miri)))]
            static TC: win_tls::FlsTcacheSlot = win_tls::FlsTcacheSlot::new();

            #[cfg(not(all(target_os = "windows", not(miri))))]
            fn cached_bytes() -> usize {
                TC.try_with(cached_bytes_from_cell).unwrap_or(0)
            }

            #[cfg(all(target_os = "windows", not(miri)))]
            fn cached_bytes() -> usize {
                let t = TC.get();
                if t.is_null() {
                    0
                } else {
                    // SAFETY: `t` is this thread's live `VirtualAlloc`-backed `Tcache`.
                    cached_bytes_of(unsafe { &*t })
                }
            }

            #[cfg(all(
                feature = "hardening-light",
                not(all(target_os = "windows", not(miri)))
            ))]
            unsafe fn fork_rekey(old: usize, new: usize) {
                let _ = TC.try_with(|cell| {
                    // SAFETY: single-threaded fork child; rekey own Tcache.
                    let tc = unsafe { &mut *cell.get() };
                    for c in 0..SMALL_CLASSES {
                        unsafe { rekey_next_list(tc.bins[c].head, old, new) };
                        unsafe { rekey_next_list(tc.spares[c], old, new) };
                    }
                });
            }

            #[cfg(all(feature = "hardening-light", all(target_os = "windows", not(miri))))]
            unsafe fn fork_rekey(old: usize, new: usize) {
                let t = TC.get();
                if t.is_null() {
                    return;
                }
                let tc = unsafe { &mut *t };
                for c in 0..SMALL_CLASSES {
                    unsafe { rekey_next_list(tc.bins[c].head, old, new) };
                    unsafe { rekey_next_list(tc.spares[c], old, new) };
                }
            }

            fn hook_purge_central() -> usize {
                purge_central_for(&PARAMS)
            }

            fn hook_purge_large_bins() -> usize {
                os::purge_large_bins_for::<$policy>()
            }

            // `const` for the same MSRV-1.80 reason as `PARAMS` above. Identity
            // stays stable because the only `&HOOKS` is the single promotion in
            // the `TC` initializer, and `register_profile_hooks(tc.hooks)`
            // registers exactly that pointer.
            const HOOKS: ProfileHooks = ProfileHooks {
                cached_bytes,
                fork_rekey: {
                    #[cfg(feature = "hardening-light")]
                    {
                        fork_rekey
                    }
                    #[cfg(not(feature = "hardening-light"))]
                    {
                        noop_fork_rekey
                    }
                },
                purge_central: hook_purge_central,
                purge_large_bins: hook_purge_large_bins,
            };

            /// Borrow the thread's `TC` pointer without referencing the TLS
            /// static outside this module (keeps local-exec TLS addressing).
            #[cfg(not(all(target_os = "windows", not(miri))))]
            #[inline(always)]
            #[allow(dead_code)]
            pub(super) fn with_tc<R>(f: impl FnOnce(*mut Tcache) -> R) -> R {
                TC.with(|cell| f(cell.get()))
            }

            #[cfg(all(target_os = "windows", not(miri)))]
            #[inline(always)]
            #[allow(dead_code)]
            pub(super) fn with_tc<R>(f: impl FnOnce(*mut Tcache) -> R) -> R {
                f(TC.get_or_init(&PARAMS, &HOOKS))
            }

            pub(crate) fn cached_bytes_impl() -> usize {
                cached_bytes()
            }

            impl TcacheEngine for $policy {
                #[inline(always)]
                unsafe fn tcache_alloc_small(size: usize, c: usize) -> *mut u8 {
                    // SAFETY: `with_tc` returns this thread's own `Tcache` (or null on Windows OOM).
                    with_tc(|t| {
                        if t.is_null() {
                            core::ptr::null_mut()
                        } else {
                            unsafe { alloc_small_for(t, size, c) }
                        }
                    })
                }

                #[inline(always)]
                unsafe fn tcache_dealloc_small(ptr: *mut u8, size: usize, c: usize) {
                    // SAFETY: as above; `ptr` contract forwarded.
                    with_tc(|t| {
                        if !t.is_null() {
                            unsafe { dealloc_small_for(t, ptr, size, c) }
                        }
                    })
                }

                #[inline(always)]
                fn tcache_large_pop(size: usize, align: usize) -> Option<*mut u8> {
                    with_tc(|t| {
                        if t.is_null() {
                            None
                        } else {
                            // SAFETY: this thread's own `Tcache`.
                            unsafe { large_cache_pop_for(&mut *t, size, align) }
                        }
                    })
                }

                #[inline(always)]
                fn tcache_large_push(ptr: *mut u8, size: usize, align: usize) -> bool {
                    with_tc(|t| {
                        if t.is_null() {
                            false
                        } else {
                            large_cache_push_for(t, size, align, ptr)
                        }
                    })
                }

                fn tcache_cached_bytes_current_thread() -> usize {
                    cached_bytes_impl()
                }
            }
        }
    };
}

define_profile_tc!(yimalloc_tc, crate::Yimalloc);
define_profile_tc!(escape_agent_tc, crate::profiles::EscapeAgent);
define_profile_tc!(fud_charts_app_tc, crate::profiles::FudChartsApp);
define_profile_tc!(fud_charts_footprint_tc, crate::profiles::FudChartsFootprint);

// Original public surface.
pub(crate) use api::active_purge_large_bins;
pub(crate) use api::alloc_small;
pub(crate) use api::cached_bytes_current_thread;
#[cfg(test)]
pub(crate) use api::check_tcache_accounting;
pub(crate) use api::dealloc_small;
#[cfg(test)]
pub(crate) use api::large_cache_push;
pub(crate) use api::purge_central_active;
pub(crate) use arm::purge_current_thread_impl;
pub(crate) use arm::trim_current_thread_impl;
#[cfg(feature = "hardening-light")]
pub(crate) use bits::hardening_alloc_bit;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code, unused_imports))]
pub(crate) use central::atfork_child;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code, unused_imports))]
pub(crate) use central::atfork_parent;
#[cfg_attr(not(feature = "c-abi"), allow(dead_code, unused_imports))]
pub(crate) use central::atfork_prepare;
pub(crate) use central::lock;
pub(crate) use central::purge_central;
pub(crate) use central::purge_central_for;
#[cfg(feature = "hardening-light")]
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) use central::rekey_next_list;
pub(crate) use central::return_blocks_to_pages;
#[allow(dead_code)]
#[allow(unused_imports)]
pub(crate) use central::Central;
pub(crate) use harden::next_of;
pub(crate) use harden::set_next;
#[allow(unused_imports)]
pub(crate) use hot::hardening_mark_alloc;
pub(crate) use policy::PolicyParams;
pub(crate) use policy::ProfileHooks;
pub(crate) use policy::TcacheEngine;
pub(crate) use policy::PAGE_SIZE;
pub(crate) use policy::SMALL_CLASSES;
#[allow(dead_code)]
#[allow(unused_imports)]
pub(crate) use quarantine::alloc;
#[cfg(feature = "c-abi")]
pub(crate) use quarantine::cabi_small_info;
#[allow(dead_code)]
#[allow(unused_imports)]
pub(crate) use quarantine::dealloc;
#[cfg(any(debug_assertions, feature = "hardening-light"))]
pub(crate) use quarantine::debug_check;
#[cfg(test)]
pub(crate) use quarantine::test_page_count;
pub(crate) use transfer::refill_for;
pub(crate) use transfer::shard_hint;
