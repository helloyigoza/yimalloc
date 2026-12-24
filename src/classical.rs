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
use core::cell::UnsafeCell;
use std::alloc::Layout;
use std::thread_local;

pub(crate) const PAGE_SIZE: usize = 64 * 1024;
const PAGE_SHIFT: u32 = 16;
const SEG_SIZE: usize = 2 * 1024 * 1024;
const SLICES_PER_SEG: usize = SEG_SIZE / PAGE_SIZE;
const MAGIC: u32 = 0x5949_4D50; // "YIMP"

/// Classes served here: indices `0..SMALL_CLASSES` cover 16 ..= 16384 bytes.
pub(crate) const SMALL_CLASSES: usize = crate::class::SMALL_CLASSES;
const _: () = assert!(class_size(SMALL_CLASSES - 1) == crate::BIG_MAX);
const _: () = assert!(class_align(SMALL_CLASSES - 1) < PAGE_SIZE);

/// Default-profile chain table kept at module scope for the structural
/// invariants/tests. Generic engine copies read `P::MAX_CHAINS` directly.
#[cfg(test)]
static MAX_CHAINS: [usize; SMALL_CLASSES] = <crate::Yimalloc as AllocPolicy>::MAX_CHAINS;

const _: [(); 1] = [(); (SMALL_CLASSES <= 64) as usize];

/// Maximum active large-cache slots across all built-in profiles (16).
const MAX_LARGE_SLOTS: usize = 16;

// Default (`Yimalloc`) Tcache constants; exact 0.2.1 values via the policy.
//
// `#[allow(dead_code)]`: the only non-test use is the `const _` assertion just
// below, which rustc 1.80's dead-code lint does not count as a use (newer rustc
// does), so the declared-MSRV build would otherwise emit a spurious warning.
#[allow(dead_code)]
const LARGE_SLOTS: usize = <crate::Yimalloc as AllocPolicy>::LARGE_SLOTS;
#[cfg(test)]
static CAPS: [u32; SMALL_CLASSES] = <crate::Yimalloc as AllocPolicy>::CAPS;
const _: () = assert!(LARGE_SLOTS <= MAX_LARGE_SLOTS);
const _: () = assert!(crate::profiles::EscapeAgent::SPEC.large_slots <= MAX_LARGE_SLOTS);
const _: () = assert!(crate::profiles::FudChartsApp::SPEC.large_slots <= MAX_LARGE_SLOTS);
const _: () = assert!(crate::profiles::FudChartsFootprint::SPEC.large_slots <= MAX_LARGE_SLOTS);

#[cfg(test)]
#[inline]
fn batch(c: usize) -> usize {
    (CAPS[c] / 2) as usize
}

/// Per-class thread-cache batch from a profile's runtime `PolicyParams`.
#[inline]
fn batch_p(params: &PolicyParams, c: usize) -> usize {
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

static PROFILE_HOOKS_SLOTS: [core::sync::atomic::AtomicUsize; 4] = [
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
    core::sync::atomic::AtomicUsize::new(0),
];

fn register_profile_hooks(h: &'static ProfileHooks) {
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
fn for_each_registered_hook(mut f: impl FnMut(&'static ProfileHooks)) {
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
unsafe fn noop_fork_rekey(_old: usize, _new: usize) {}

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

/// Immutable first 16 bytes of a page (written once before publication).
#[repr(C)]
#[derive(Clone, Copy)]
struct PageHdr {
    magic: u32,
    class: u8,
    _pad: [u8; 3],
    data_off: u32,
    stride: u32,
}

/// Mutable page metadata starting at byte offset 16 (strictly disjoint from
/// `PageHdr`), accessed exclusively under `CENTRAL[c].0`.
#[repr(C)]
struct PageMeta {
    in_use: u16,
    capacity: u16,
    in_avail: u8,
    _pad2: [u8; 3],
    bump: usize,
    end: usize,
    free_list: usize,
    prev_avail: usize,
    next_avail: usize,
}

#[repr(C)]
struct PageFull {
    hdr: PageHdr,
    meta: PageMeta,
    #[cfg(feature = "hardening-light")]
    alloc_bits: [core::sync::atomic::AtomicU64; 64],
}

const _: () = assert!(core::mem::size_of::<PageHdr>() == 16);
const _: () = assert!(core::mem::offset_of!(PageFull, meta) == 16);

const META_SLOT_SHIFT: u32 = if cfg!(feature = "hardening-light") {
    10
} else {
    6
};
#[allow(dead_code)]
const META_SLOT_BYTES: usize = 1 << META_SLOT_SHIFT;
const _: () = assert!(core::mem::size_of::<PageFull>() <= META_SLOT_BYTES);
const _: () = assert!(SLICES_PER_SEG * META_SLOT_BYTES <= PAGE_SIZE);

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

#[inline(always)]
const fn page_full_addr(base: usize) -> usize {
    if os::uses_direct_vm() {
        let seg_base = base & !(SEG_SIZE - 1);
        let slice = (base >> PAGE_SHIFT) & (SLICES_PER_SEG - 1);
        seg_base + (slice << META_SLOT_SHIFT)
    } else {
        base
    }
}

#[inline(always)]
const fn page_data_off(c: usize) -> usize {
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

#[cfg(feature = "hardening-light")]
static HARDENING_COOKIE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "hardening-light")]
#[cold]
fn compute_hardening_cookie() -> usize {
    let stack_probe = 0usize;
    // Kernel CSPRNG entropy when available (Linux direct-VM builds). Without it
    // (non-Linux, Miri, `system-backing`, pre-3.17 kernels, seccomp-filtered
    // getrandom) fall back to address mixing, which is weaker but still
    // process-specific.
    let seed = crate::os::random_seed().unwrap_or(0) as usize;
    #[cfg(target_pointer_width = "64")]
    {
        let s = seed
            ^ (&stack_probe as *const usize as usize)
            ^ (&CENTRAL as *const _ as usize)
            ^ 0x9E37_79B9_7F4A_7C15usize;
        let mut z = (s ^ (s >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9usize);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EBusize);
        (z ^ (z >> 31)) | 0xA5A5_0001_0001_0001usize
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let s = seed
            ^ (&stack_probe as *const usize as usize)
            ^ (&CENTRAL as *const _ as usize)
            ^ 0x9E37_79B9usize;
        let mut z = (s ^ (s >> 16)).wrapping_mul(0x85EB_CA6Busize);
        z = (z ^ (z >> 13)).wrapping_mul(0xC2B2_AE35usize);
        (z ^ (z >> 16)) | 0xA5A5_0001usize
    }
}

#[cfg(feature = "hardening-light")]
#[cold]
fn init_hardening_cookie() -> usize {
    let cookie = compute_hardening_cookie();
    match HARDENING_COOKIE.compare_exchange(
        0,
        cookie,
        core::sync::atomic::Ordering::Release,
        core::sync::atomic::Ordering::Acquire,
    ) {
        Ok(_) => cookie,
        Err(existing) => existing,
    }
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
fn hardening_cookie() -> usize {
    let c = HARDENING_COOKIE.load(core::sync::atomic::Ordering::Acquire);
    if c != 0 {
        c
    } else {
        init_hardening_cookie()
    }
}

/// Salt selecting the transfer-chain link domain in [`mix_mask_with`].
#[cfg(feature = "hardening-light")]
#[cfg(target_pointer_width = "64")]
const CHAIN_SALT: usize = 0x9E37_79B9_7F4A_7C15;
#[cfg(feature = "hardening-light")]
#[cfg(not(target_pointer_width = "64"))]
const CHAIN_SALT: usize = 0x9E37_79B9;

/// Two-round SplitMix64 (64-bit) / Murmur3 finalizer (32-bit) link-mask mixer
/// keyed by `cookie`, with `salt` separating word-0 `next` and word-1 `chain`
/// link domains. Keeps low bit `1` and bits `1..3 = 0` so valid 16-aligned
/// links never encode to `0` and preserve the low-nibble tamper check.
#[cfg(feature = "hardening-light")]
#[inline(always)]
fn mix_mask_with(block: usize, salt: usize, cookie: usize) -> usize {
    let mut z = (block >> 4) ^ cookie ^ salt;
    #[cfg(target_pointer_width = "64")]
    {
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9usize);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EBusize);
        z ^= z >> 31;
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        z = (z ^ (z >> 16)).wrapping_mul(0x85EB_CA6Busize);
        z = (z ^ (z >> 13)).wrapping_mul(0xC2B2_AE35usize);
        z ^= z >> 16;
    }
    (z & !0xF) | 1
}

/// One link-mask mixer; `salt` separates the `next` word-0 and `chain` word-1
/// link domains.
#[cfg(feature = "hardening-light")]
#[inline(always)]
fn mix_mask(block: usize, salt: usize) -> usize {
    mix_mask_with(block, salt, hardening_cookie())
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
fn next_mask(block: usize) -> usize {
    mix_mask(block, 0)
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
fn chain_mask(block: usize) -> usize {
    mix_mask(block, CHAIN_SALT)
}

#[inline(always)]
pub(crate) unsafe fn next_of(block: usize) -> usize {
    // SAFETY: caller guarantees `block` is a free block (>= 16 bytes, 16-aligned).
    let raw = unsafe { *(block as *const usize) };
    #[cfg(feature = "hardening-light")]
    {
        if raw == 0 {
            return 0;
        }
        let decoded = raw ^ next_mask(block);
        assert_eq!(
            decoded & 0xF,
            0,
            "yimalloc hardening: corrupted or tampered freelist link"
        );
        decoded
    }
    #[cfg(not(feature = "hardening-light"))]
    {
        raw
    }
}

#[inline(always)]
pub(crate) unsafe fn set_next(block: usize, next: usize) {
    #[cfg(feature = "hardening-light")]
    let stored = if next == 0 {
        0
    } else {
        debug_assert_eq!(next & 0xF, 0);
        next ^ next_mask(block)
    };
    #[cfg(not(feature = "hardening-light"))]
    let stored = next;
    // SAFETY: as for `next_of`; the block is owned by the caller.
    unsafe { *(block as *mut usize) = stored }
}

#[inline(always)]
unsafe fn chain_link(block: usize) -> usize {
    // SAFETY: every class is >= 16 bytes, so word 1 is inside the block.
    let raw = unsafe { *((block + core::mem::size_of::<usize>()) as *const usize) };
    #[cfg(feature = "hardening-light")]
    {
        if raw == 0 {
            return 0;
        }
        let decoded = raw ^ chain_mask(block);
        assert_eq!(
            decoded & 0xF,
            0,
            "yimalloc hardening: corrupted or tampered chain link"
        );
        decoded
    }
    #[cfg(not(feature = "hardening-light"))]
    {
        raw
    }
}

#[inline(always)]
unsafe fn set_chain_link(block: usize, next: usize) {
    #[cfg(feature = "hardening-light")]
    let stored = if next == 0 {
        0
    } else {
        debug_assert_eq!(next & 0xF, 0);
        next ^ chain_mask(block)
    };
    #[cfg(not(feature = "hardening-light"))]
    let stored = next;
    // SAFETY: as for `chain_link`.
    unsafe { *((block + core::mem::size_of::<usize>()) as *mut usize) = stored }
}

pub(crate) fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
    #[cfg(feature = "profile")]
    crate::profile::note_central_lock();
    m.lock()
}

#[cfg(test)]
static PAGES_CARVED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

// ------------------------------------------------------------ central lists

#[allow(dead_code)]
pub(crate) struct Central {
    /// Stack of full chains (each `batch(c)` blocks), linked through word 1.
    chains: usize,
    num_chains: usize,
    /// Loose free blocks linked through word 0.
    loose: usize,
    /// Doubly-linked list of pages with free blocks (`free_list != 0` or `bump < end`).
    avail_head: usize,
    /// Single empty page retained per class for hysteresis.
    empty_page: usize,
}

#[repr(align(64))]
struct Slot(ForkMutex<Central>);

#[allow(clippy::declare_interior_mutable_const)]
const SLOT_INIT: Slot = Slot(ForkMutex::new(Central {
    chains: 0,
    num_chains: 0,
    loose: 0,
    avail_head: 0,
    empty_page: 0,
}));

static CENTRAL: [Slot; SMALL_CLASSES] = [SLOT_INIT; SMALL_CLASSES];

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_prepare() {
    // Deliberately NO `quar_flush_to_pages()` here: this hook runs in the
    // PARENT inside `fork()`, so flushing would lock `CENTRAL[c]` and bump the
    // parent's observable `central_lock` profile counter — `fork()` must not
    // alter the parent's profile state (tests/profile.rs
    // `fork_child_resets_profile_and_parent_is_unaffected`). The child's
    // inherited ring is drained by `atfork_child` *after* the fork-child lock
    // reset, which is the async-signal-safe position (see `quar_flush_to_pages`
    // docs), so no blocks are leaked and none are double-returned.
    for slot in &CENTRAL {
        // SAFETY: fixed ascending class order for fork serialization.
        unsafe { slot.0.lock_raw() };
    }
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_parent() {
    for slot in CENTRAL.iter().rev() {
        // SAFETY: balanced reverse unlock after `atfork_prepare`.
        unsafe { slot.0.unlock_raw() };
    }
}

#[cfg(feature = "hardening-light")]
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn rekey_next_list(mut node: usize, old_cookie: usize, new_cookie: usize) {
    while node != 0 {
        // SAFETY: `node` is a valid free block on an exclusive list during fork/test.
        let raw = unsafe { *(node as *const usize) };
        if raw == 0 {
            break;
        }
        let next = raw ^ mix_mask_with(node, 0, old_cookie);
        debug_assert_eq!(next & 0xF, 0);
        // SAFETY: update word 0 with mask derived from `new_cookie`.
        unsafe { *(node as *mut usize) = next ^ mix_mask_with(node, 0, new_cookie) };
        node = next;
    }
}

#[cfg(feature = "hardening-light")]
#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
unsafe fn reseed_hardening_cookie_after_fork() {
    use core::sync::atomic::Ordering::{Acquire, Release};
    let old = HARDENING_COOKIE.load(Acquire);
    let mut new = compute_hardening_cookie();
    if new == old {
        new ^= 0x5555_AAAA_5555_AAAAusize;
        #[cfg(target_pointer_width = "64")]
        {
            new |= 0xA5A5_0001_0001_0001usize;
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            new |= 0xA5A5_0001usize;
        }
    }
    if old == 0 {
        HARDENING_COOKIE.store(new, Release);
        return;
    }
    let word_sz = core::mem::size_of::<usize>();
    for slot in &CENTRAL {
        let central = lock(&slot.0);
        unsafe { rekey_next_list(central.loose, old, new) };
        let mut ch = central.chains;
        while ch != 0 {
            // SAFETY: chain head stores word-1 chain link.
            let raw_ch = unsafe { *((ch + word_sz) as *const usize) };
            let next_ch = if raw_ch == 0 {
                0
            } else {
                raw_ch ^ mix_mask_with(ch, CHAIN_SALT, old)
            };
            let stored = if next_ch == 0 {
                0
            } else {
                next_ch ^ mix_mask_with(ch, CHAIN_SALT, new)
            };
            // SAFETY: re-encode chain link under `new`.
            unsafe { *((ch + word_sz) as *mut usize) = stored };
            unsafe { rekey_next_list(ch, old, new) };
            ch = next_ch;
        }
        let mut page = central.avail_head;
        while page != 0 {
            // SAFETY: active page in `avail_head`.
            let pm = unsafe { &*meta_ptr(page) };
            unsafe { rekey_next_list(pm.free_list, old, new) };
            page = pm.next_avail;
        }
        if central.empty_page != 0 {
            // SAFETY: retained empty page; its free list is normally empty, but
            // re-keying defensively keeps the invariant total.
            let pm = unsafe { &*meta_ptr(central.empty_page) };
            unsafe { rekey_next_list(pm.free_list, old, new) };
        }
    }
    HARDENING_COOKIE.store(new, Release);
    unsafe { fork_rekey_all_tcaches(old, new) };
}

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_child() {
    for slot in CENTRAL.iter().rev() {
        // SAFETY: resets lock word in single-threaded fork child.
        unsafe { slot.0.unlock_fork_child() };
    }
    reset_transfer_shards();
    quar_flush_to_pages();
    #[cfg(feature = "hardening-light")]
    unsafe {
        reseed_hardening_cookie_after_fork();
    }
}

/// Reclaim published chains from and reinitialise every transfer ring after `fork()`.
///
/// A producer preempted between its `tail` CAS and the `seq` publication leaves
/// an unpublished slot whose `seq != pos + 1` (bounded by one chain per shard).
/// Every slot in `head..tail` that completed `seq == pos + 1` holds a valid
/// chain that has not yet been consumed; in the single-threaded fork child we
/// return those published chains to `CENTRAL[c]` so their pages are not leaked.
fn reset_transfer_shards() {
    use core::sync::atomic::Ordering::Relaxed;
    for (c, class) in TRANSFER.iter().enumerate() {
        let mut reclaimed = 0usize;
        for shard in class.iter() {
            let head_pos = shard.head.0.load(Relaxed);
            let tail_pos = shard.tail.0.load(Relaxed);
            let mut pos = head_pos;
            let mut steps = 0usize;
            while pos != tail_pos && steps < TRANSFER_RING_CAP {
                let slot = &shard.slots[ring_slot_idx(pos)];
                if slot.seq.load(Relaxed) == pos.wrapping_add(1) {
                    let chain = slot.val.load(Relaxed);
                    if chain != 0 {
                        // SAFETY: published unconsumed `batch(c)` chain; word 1 links list.
                        unsafe { set_chain_link(chain, reclaimed) };
                        reclaimed = chain;
                    }
                }
                pos = pos.wrapping_add(1);
                steps += 1;
            }
            shard.head.0.store(0, Relaxed);
            shard.tail.0.store(0, Relaxed);
            for (j, slot) in shard.slots.iter().enumerate() {
                slot.val.store(0, Relaxed);
                slot.seq.store(ring_slot_idx(j), Relaxed);
            }
        }
        if reclaimed != 0 {
            let mut unmap = 0usize;
            {
                let mut central = lock(&CENTRAL[c].0);
                let mut cur = reclaimed;
                while cur != 0 {
                    // SAFETY: read word 1 before returning blocks linked via word 0.
                    let next = unsafe { chain_link(cur) };
                    unsafe { return_blocks_to_pages(&mut central, cur, c, &mut unmap) };
                    cur = next;
                }
            }
            unsafe { unmap_pages(unmap) };
        }
    }
}

/// Pointer to the mutable metadata immediately following `PageHdr`.
#[inline]
unsafe fn meta_ptr(base: usize) -> *mut PageMeta {
    (page_full_addr(base) + core::mem::size_of::<PageHdr>()) as *mut PageMeta
}

unsafe fn avail_push(central: &mut Central, base: usize) {
    let p = unsafe { &mut *meta_ptr(base) };
    if p.in_avail != 0 {
        return;
    }
    let old = central.avail_head;
    p.prev_avail = 0;
    p.next_avail = old;
    p.in_avail = 1;
    if old != 0 {
        unsafe { (*meta_ptr(old)).prev_avail = base };
    }
    central.avail_head = base;
}

unsafe fn avail_remove(central: &mut Central, base: usize) {
    let p = unsafe { &mut *meta_ptr(base) };
    if p.in_avail == 0 {
        return;
    }
    let prev = p.prev_avail;
    let next = p.next_avail;
    if prev != 0 {
        unsafe { (*meta_ptr(prev)).next_avail = next };
    } else {
        central.avail_head = next;
    }
    if next != 0 {
        unsafe { (*meta_ptr(next)).prev_avail = prev };
    }
    p.prev_avail = 0;
    p.next_avail = 0;
    p.in_avail = 0;
}

/// Allocate and initialize a fresh 64 KiB page for class `c` (caller holds `CENTRAL[c]`).
fn new_page_for(params: &PolicyParams, c: usize) -> Option<usize> {
    // SAFETY: returns a 64 KiB-aligned page base from `os::alloc_small_page_for`.
    let base_ptr = (params.alloc_small_page)();
    if base_ptr.is_null() {
        return None;
    }
    #[cfg(feature = "profile")]
    crate::profile::note_new_page();
    let base = base_ptr as usize;
    let stride = class_size(c);
    let data_off = page_data_off(c);
    let capacity = (PAGE_SIZE - data_off) / stride;
    debug_assert!(capacity >= 1);
    // SAFETY: fresh, exclusive, 64 KiB-aligned page.
    unsafe {
        core::ptr::write(
            page_full_addr(base) as *mut PageFull,
            PageFull {
                hdr: PageHdr {
                    magic: MAGIC,
                    class: c as u8,
                    _pad: [0; 3],
                    data_off: data_off as u32,
                    stride: stride as u32,
                },
                meta: PageMeta {
                    in_use: 0,
                    capacity: capacity as u16,
                    in_avail: 0,
                    _pad2: [0; 3],
                    bump: base + data_off,
                    end: base + data_off + capacity * stride,
                    free_list: 0,
                    prev_avail: 0,
                    next_avail: 0,
                },
                #[cfg(feature = "hardening-light")]
                alloc_bits: [const { core::sync::atomic::AtomicU64::new(0) }; 64],
            },
        );
    }
    #[cfg(test)]
    PAGES_CARVED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    Some(base)
}

#[cfg(test)]
fn new_page(c: usize) -> Option<usize> {
    new_page_for(&yimalloc_tc::PARAMS, c)
}

unsafe fn reset_page_empty(base: usize) {
    let full = page_full_addr(base);
    let hdr = unsafe { core::ptr::read(full as *const PageHdr) };
    let p = unsafe { &mut *meta_ptr(base) };
    p.in_use = 0;
    p.bump = base + hdr.data_off as usize;
    p.free_list = 0;
    #[cfg(feature = "hardening-light")]
    {
        let bits = unsafe {
            &*((full + core::mem::offset_of!(PageFull, alloc_bits))
                as *const [core::sync::atomic::AtomicU64; 64])
        };
        debug_assert!(
            bits.iter()
                .all(|w| w.load(core::sync::atomic::Ordering::Relaxed) == 0),
            "classical hardening: recycled empty page retains alloc_bits"
        );
        for w in bits {
            w.store(0, core::sync::atomic::Ordering::Release);
        }
        let _ = bits;
    }
}

/// Return a list of blocks (word-0 linked, 0-terminated) to their owning pages.
/// Caller holds `CENTRAL[c]` lock. Any excess empty pages are prepended to
/// `unmap_head` (linked via `PageMeta::next_avail`) so the caller can unmap
/// them via [`unmap_pages`] *after* releasing `CENTRAL[c]`.
pub(crate) unsafe fn return_blocks_to_pages(
    central: &mut Central,
    mut head: usize,
    c: usize,
    unmap_head: &mut usize,
) {
    let _ = c;

    while head != 0 {
        let block = head;
        head = unsafe { next_of(block) };
        let base = block & !(PAGE_SIZE - 1);
        #[cfg(any(debug_assertions, feature = "hardening-light"))]
        {
            let hdr = unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) };
            assert_eq!(
                hdr.magic, MAGIC,
                "classical return_blocks_to_pages: bad page magic"
            );
            assert_eq!(
                usize::from(hdr.class),
                c,
                "classical return_blocks_to_pages: class mismatch"
            );
        }
        let (in_use, in_avail) = {
            let p = unsafe { &mut *meta_ptr(base) };
            unsafe { set_next(block, p.free_list) };
            p.free_list = block;
            p.in_use -= 1;
            (p.in_use, p.in_avail)
        };

        if in_use == 0 {
            unsafe { avail_remove(central, base) };
            if central.empty_page == 0 {
                unsafe { reset_page_empty(base) };
                central.empty_page = base;
            } else {
                unsafe { (*meta_ptr(base)).next_avail = *unmap_head };
                *unmap_head = base;
            }
        } else if in_avail == 0 {
            unsafe { avail_push(central, base) };
        }
    }
}

/// Unmap empty pages collected by `return_blocks_to_pages` without holding `CENTRAL[c]`,
/// returning the total number of bytes unmapped (`PAGE_SIZE` per page).
#[cold]
#[inline(never)]
unsafe fn unmap_pages_count_for(params: &PolicyParams, mut head: usize) -> usize {
    let mut freed = 0usize;
    while head != 0 {
        #[cfg(feature = "profile")]
        crate::profile::note_page_unmap();
        // SAFETY: `head` is an empty page (`in_use == 0`) exclusively queued here.
        let next = unsafe { (*meta_ptr(head)).next_avail };
        // SAFETY: `in_use == 0`, unlinked from `avail_head` and `empty_page`.
        unsafe {
            core::ptr::addr_of_mut!((*(page_full_addr(head) as *mut PageHdr)).magic).write(0);
            (params.free_small_page)(head as *mut u8);
        }
        freed += PAGE_SIZE;
        head = next;
    }
    freed
}

/// Unmap empty pages collected by `return_blocks_to_pages` without holding `CENTRAL[c]`.
#[cold]
#[inline(never)]
unsafe fn unmap_pages_for(params: &PolicyParams, head: usize) {
    let _ = unsafe { unmap_pages_count_for(params, head) };
}

unsafe fn unmap_pages(head: usize) {
    unsafe { unmap_pages_for(&yimalloc_tc::PARAMS, head) }
}

/// Release every reclaimable page back to the OS (`TRANSFER` shards, `central.chains`,
/// `central.loose`, and `central.empty_page`); returns bytes freed.
///
/// Lock-free `TRANSFER` shards are drained first (bounded by ring capacity per
/// shard so concurrent producers cannot starve `purge()`), then `CENTRAL[c]` locks
/// are visited one at a time in ascending class order (`atfork_prepare` order).
/// Emptied pages are queued under `CENTRAL[c]` and unmapped after releasing the lock.
pub(crate) fn purge_central_for(params: &PolicyParams) -> usize {
    quar_flush_to_pages();
    let mut freed = 0usize;
    for c in 0..SMALL_CLASSES {
        let mut ring_chains = 0usize;
        for shard in &TRANSFER[c] {
            for _ in 0..TRANSFER_RING_CAP {
                let Some(chain) = transfer_pop_shard(shard) else {
                    break;
                };
                // SAFETY: `chain` is a detached `batch(c)` list; linking chains via
                // word 1 leaves word 0 intact for `return_blocks_to_pages`.
                unsafe { set_chain_link(chain, ring_chains) };
                ring_chains = chain;
            }
        }

        let mut unmap = 0usize;
        {
            let mut central = lock(&CENTRAL[c].0);
            while central.chains != 0 {
                let chain = central.chains;
                // SAFETY: `chain` is a central chain list head.
                central.chains = unsafe { chain_link(chain) };
                central.num_chains -= 1;
                unsafe { return_blocks_to_pages(&mut central, chain, c, &mut unmap) };
            }
            let loose = central.loose;
            central.loose = 0;
            if loose != 0 {
                unsafe { return_blocks_to_pages(&mut central, loose, c, &mut unmap) };
            }
            let mut cur = ring_chains;
            while cur != 0 {
                // SAFETY: read word 1 before returning the blocks in word 0.
                let next = unsafe { chain_link(cur) };
                unsafe { return_blocks_to_pages(&mut central, cur, c, &mut unmap) };
                cur = next;
            }
            // Clear `empty_page` LAST so we collect both any pre-existing empty
            // page and the first page emptied by `return_blocks_to_pages` above.
            let page = central.empty_page;
            central.empty_page = 0;
            if page != 0 {
                // SAFETY: retained empty page (`in_use == 0`), unlinked from `avail_head`.
                unsafe { (*meta_ptr(page)).next_avail = unmap };
                unmap = page;
            }
        }
        freed += unsafe { unmap_pages_count_for(params, unmap) };
    }
    freed
}

pub(crate) fn purge_central() -> usize {
    purge_central_for(&yimalloc_tc::PARAMS)
}

const TRANSFER_SHARDS: usize = 4;
const MAX_SHARD_CHAINS: usize = 8;
const TRANSFER_RING_CAP: usize = 16;

#[repr(C)]
struct TransferRingSlot {
    seq: core::sync::atomic::AtomicUsize,
    val: core::sync::atomic::AtomicUsize,
}

#[repr(align(64))]
struct PaddedPos(core::sync::atomic::AtomicUsize);

#[repr(align(64))]
struct TransferShard {
    head: PaddedPos,
    tail: PaddedPos,
    slots: [TransferRingSlot; TRANSFER_RING_CAP],
}

#[inline(always)]
const fn ring_slot_idx(pos: usize) -> usize {
    // Swap low/high 2-bit nibbles within `0..16` (involution bijection) so
    // consecutive sequence indices land on distinct 64-byte cache lines.
    ((pos & 3) << 2) | ((pos & 12) >> 2)
}

const fn make_transfer_shard() -> TransferShard {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO_SLOT: TransferRingSlot = TransferRingSlot {
        seq: core::sync::atomic::AtomicUsize::new(0),
        val: core::sync::atomic::AtomicUsize::new(0),
    };
    let mut slots = [ZERO_SLOT; TRANSFER_RING_CAP];
    let mut j = 0;
    while j < TRANSFER_RING_CAP {
        slots[j] = TransferRingSlot {
            seq: core::sync::atomic::AtomicUsize::new(ring_slot_idx(j)),
            val: core::sync::atomic::AtomicUsize::new(0),
        };
        j += 1;
    }
    TransferShard {
        head: PaddedPos(core::sync::atomic::AtomicUsize::new(0)),
        tail: PaddedPos(core::sync::atomic::AtomicUsize::new(0)),
        slots,
    }
}

#[allow(clippy::declare_interior_mutable_const)]
const TRANSFER_INIT: TransferShard = make_transfer_shard();
#[allow(clippy::declare_interior_mutable_const)]
const TRANSFER_CLASS_INIT: [TransferShard; TRANSFER_SHARDS] = [TRANSFER_INIT; TRANSFER_SHARDS];

static TRANSFER: [[TransferShard; TRANSFER_SHARDS]; SMALL_CLASSES] =
    [TRANSFER_CLASS_INIT; SMALL_CLASSES];

static NEXT_SHARD_HINT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[inline]
pub(crate) fn shard_hint(shard: &mut u8) -> usize {
    let h = *shard;
    if h != u8::MAX {
        h as usize
    } else {
        let assigned = NEXT_SHARD_HINT.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            & (TRANSFER_SHARDS - 1);
        *shard = assigned as u8;
        assigned
    }
}

#[inline]
fn transfer_pop_shard(shard: &TransferShard) -> Option<usize> {
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let mut spins = 0u32;
    loop {
        let pos = shard.head.0.load(Relaxed);
        // SAFETY: `ring_slot_idx(pos) < TRANSFER_RING_CAP`.
        let slot = unsafe { shard.slots.get_unchecked(ring_slot_idx(pos)) };
        let seq = slot.seq.load(Acquire);
        let dif = (seq as isize).wrapping_sub((pos.wrapping_add(1)) as isize);
        match dif.cmp(&0) {
            core::cmp::Ordering::Equal => {
                if shard
                    .head
                    .0
                    .compare_exchange(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                    .is_ok()
                {
                    let h = slot.val.load(Relaxed);
                    slot.seq.store(pos.wrapping_add(TRANSFER_RING_CAP), Release);
                    return Some(h);
                }
            }
            core::cmp::Ordering::Less => return None, // shard empty
            core::cmp::Ordering::Greater => {}
        }
        spins += 1;
        if spins >= 16 {
            return None;
        }
        core::hint::spin_loop();
    }
}

/// Lock-free pop of one full `batch(c)` chain from a Vyukov MPMC transfer shard.
#[inline]
fn transfer_pop(c: usize, hint: usize) -> Option<usize> {
    #[cfg(feature = "profile")]
    crate::profile::note_transfer_pop();
    let shards = &TRANSFER[c];
    for step in 0..TRANSFER_SHARDS {
        let shard = &shards[(hint + step) & (TRANSFER_SHARDS - 1)];
        if let Some(h) = transfer_pop_shard(shard) {
            return Some(h);
        }
    }
    None
}

/// Lock-free push of one full `batch(c)` chain into a non-full transfer shard.
#[inline]
fn transfer_push_for(params: &PolicyParams, c: usize, hint: usize, chain: usize) -> bool {
    #[cfg(feature = "profile")]
    crate::profile::note_transfer_push();
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let shards = &TRANSFER[c];
    let limit = (params.max_chains[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS) as isize;
    for step in 0..TRANSFER_SHARDS {
        let shard = &shards[(hint + step) & (TRANSFER_SHARDS - 1)];
        let mut spins = 0u32;
        loop {
            let pos = shard.tail.0.load(Relaxed);
            let head = shard.head.0.load(Relaxed);
            if (pos.wrapping_sub(head) as isize) >= limit {
                break;
            }
            // SAFETY: `ring_slot_idx(pos) < TRANSFER_RING_CAP`.
            let slot = unsafe { shard.slots.get_unchecked(ring_slot_idx(pos)) };
            let seq = slot.seq.load(Acquire);
            let dif = (seq as isize).wrapping_sub(pos as isize);
            match dif.cmp(&0) {
                core::cmp::Ordering::Equal => {
                    if shard
                        .tail
                        .0
                        .compare_exchange(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                        .is_ok()
                    {
                        slot.val.store(chain, Relaxed);
                        slot.seq.store(pos.wrapping_add(1), Release);
                        return true;
                    }
                }
                core::cmp::Ordering::Less => break, // shard physically full
                core::cmp::Ordering::Greater => {}
            }
            spins += 1;
            if spins >= 16 {
                break;
            }
            core::hint::spin_loop();
        }
    }
    false
}

/// Fetch up to `want` blocks of class `c` as a 0-terminated list.
pub(crate) fn refill_for(params: &PolicyParams, c: usize, want: usize) -> (usize, usize) {
    #[cfg(feature = "profile")]
    crate::profile::note_refill();
    let stride = class_size(c);
    let batch_c = batch_p(params, c);
    let mut central = lock(&CENTRAL[c].0);

    // 1) A whole chain: O(1).
    if want == batch_c && central.chains != 0 {
        let h = central.chains;
        // SAFETY: chain heads are free blocks of this class.
        central.chains = unsafe { chain_link(h) };
        central.num_chains -= 1;
        return (h, want);
    }

    // 2) Loose blocks.
    let mut head = 0usize;
    let mut tail = 0usize;
    let mut n = 0usize;
    if central.loose != 0 {
        head = central.loose;
        tail = head;
        n = 1;
        // SAFETY: loose nodes are free blocks linked through word 0.
        unsafe {
            while n < want {
                let nx = next_of(tail);
                if nx == 0 {
                    break;
                }
                tail = nx;
                n += 1;
            }
            central.loose = next_of(tail);
            set_next(tail, 0);
        }
        if n == want {
            return (head, n);
        }
    }

    // 3) Split a chain (only for partial requests: the DEAD path's `want == 1`).
    //
    // `refill` is only called with `want == batch(c)` or `want == 1` (DEAD).
    // For `want == batch(c)` this block is unreachable: step 1 already returned
    // when `chains != 0`, and `CENTRAL[c]` is held throughout, so no producer
    // can push a chain between step 1 and here. For `want == 1`, step 2 returns
    // whenever `loose != 0`, so `n == 0`, `tail == 0` and `need == 1` here.
    // Consequently the `for 1..need` loop body never runs and the `tail != 0`
    // branch below is dead; both are kept because they are the obviously
    // correct general form of the split.
    if central.chains != 0 {
        let h = central.chains;
        let need = want - n;
        debug_assert!((1..=batch_c).contains(&need), "refill: bad split length");
        // SAFETY: a chain holds `batch(c) >= need` linked free blocks.
        unsafe {
            central.chains = chain_link(h);
            central.num_chains -= 1;
            let mut last = h;
            for _ in 1..need {
                last = next_of(last);
            }
            central.loose = next_of(last);
            set_next(last, 0);
            if tail != 0 {
                set_next(tail, h);
            } else {
                head = h;
            }
        }
        return (head, want);
    }

    // 4) Take blocks from available pages (free_list first, then bump region).
    while n < want {
        if central.avail_head == 0 {
            let page = if central.empty_page != 0 {
                let p = central.empty_page;
                central.empty_page = 0;
                p
            } else {
                match new_page_for(params, c) {
                    Some(p) => p,
                    None => return (head, n),
                }
            };
            unsafe { avail_push(&mut central, page) };
        }

        let base = central.avail_head;
        let p = unsafe { &mut *meta_ptr(base) };

        // 4a) Drain page's own free_list.
        while n < want && p.free_list != 0 {
            let b = p.free_list;
            p.free_list = unsafe { next_of(b) };
            p.in_use += 1;
            unsafe { set_next(b, head) };
            head = b;
            n += 1;
        }

        // 4b) Carve from bump region in reverse so blocks pop in ascending order.
        if n < want && p.bump < p.end {
            let k = (want - n).min((p.end - p.bump) / stride);
            let start = p.bump;
            p.bump += k * stride;
            p.in_use += k as u16;
            for i in (0..k).rev() {
                let b = start + i * stride;
                #[cfg(feature = "hardening")]
                if stride > 16 {
                    // SAFETY: newly carved block of `stride` bytes (`b` is unshared until returned).
                    unsafe { core::ptr::write_bytes((b as *mut u8).add(16), 0xDF, stride - 16) };
                }
                unsafe { set_next(b, head) };
                head = b;
            }
            n += k;
        }

        if p.free_list == 0 && p.bump == p.end {
            unsafe { avail_remove(&mut central, base) };
        }
    }

    (head, n)
}

/// Push a detached chain back to lock-free `TRANSFER[c]`, `central.chains`, or
/// owning pages under profile `P`.
fn flush_chain_to_backend_for(
    params: &PolicyParams,
    c: usize,
    chain: usize,
    blocks: usize,
    hint: usize,
) {
    let b = batch_p(params, c);
    if blocks == b && transfer_push_for(params, c, hint, chain) {
        return;
    }
    let mut unmap = 0usize;
    {
        let mut central = lock(&CENTRAL[c].0);
        if blocks == b && central.num_chains < params.max_chains[c].min(2) {
            // SAFETY: `chain` is a full `batch(c)` chain we own.
            unsafe { set_chain_link(chain, central.chains) };
            central.chains = chain;
            central.num_chains += 1;
        } else {
            // SAFETY: return blocks directly to owning 64 KiB pages.
            unsafe { return_blocks_to_pages(&mut central, chain, c, &mut unmap) };
        }
    }
    unsafe { unmap_pages_for(params, unmap) };
}

// ------------------------------------------------------------- thread cache

#[derive(Clone, Copy)]
struct Bin {
    head: usize,
    /// Remaining push slots before calling `flush_slow` (`0` when `FRESH`, disarmed, or `DEAD`).
    space: u32,
    /// Monotonic slow-path tick when this bin was last touched (`0` = disarmed).
    epoch: u32,
}

#[derive(Clone, Copy)]
struct LargeSlot {
    ptr: usize,
    size: usize,
    align: usize,
}

impl LargeSlot {
    const EMPTY: Self = Self {
        ptr: 0,
        size: 0,
        align: 0,
    };
}

const FRESH: u8 = 0;
const ARMED: u8 = 1;
const DEAD: u8 = 2;

struct Tcache {
    bins: [Bin; SMALL_CLASSES],
    spares: [usize; SMALL_CLASSES],
    large: [LargeSlot; MAX_LARGE_SLOTS],
    large_bytes: usize,
    /// Conservative upper bound over armed bins (`epoch != 0`) and populated
    /// `spares` of `batch(c) * class_size(c)`, updated only on slow paths.
    armed_bytes: usize,
    /// Bit `c` set iff `bin.epoch != 0` (only mutated on slow paths).
    armed_mask: u64,
    /// Bit `c` set iff `spares[c] != 0`.
    spare_mask: u64,
    /// Bit `i` set iff `large[i].ptr != 0` (for `i < large_slots`).
    large_mask: u64,
    large_slots: usize,
    params: &'static PolicyParams,
    hooks: &'static ProfileHooks,
    large_cursor: usize,
    epoch_clock: u32,
    state: u8,
    shard: u8,
    hooks_registered: bool,
    arm_exit_guard: fn(*mut Tcache) -> bool,
}

impl Tcache {
    pub(crate) const fn new(
        params: &'static PolicyParams,
        hooks: &'static ProfileHooks,
        arm_exit_guard: fn(*mut Tcache) -> bool,
    ) -> Self {
        Self {
            bins: [Bin {
                head: 0,
                space: 0,
                epoch: 0,
            }; SMALL_CLASSES],
            spares: [0; SMALL_CLASSES],
            large: [LargeSlot::EMPTY; MAX_LARGE_SLOTS],
            large_bytes: 0,
            armed_bytes: 0,
            armed_mask: 0,
            spare_mask: 0,
            large_mask: 0,
            large_slots: params.large_slots,
            params,
            hooks,
            large_cursor: 0,
            epoch_clock: 0,
            state: FRESH,
            shard: u8::MAX,
            hooks_registered: false,
            arm_exit_guard,
        }
    }
}

// Points at the calling thread's active tcache (whichever profile armed it).
// Cleared on thread exit; `Cell<*mut Tcache>` has no destructor, so teardown
// ordering never panics. Accessed only on cold paths and public purge/trim.
thread_local! {
    static CURRENT_TC: core::cell::Cell<*mut Tcache> = const {
        core::cell::Cell::new(core::ptr::null_mut())
    };
}

#[inline]
fn next_epoch(tc: &mut Tcache) -> u32 {
    let e = tc.epoch_clock.wrapping_add(1);
    let e = if e == 0 { 1 } else { e };
    tc.epoch_clock = e;
    e
}

/// Exact bytes retained in a non-FRESH/non-DEAD `Tcache` (same metric as
/// `cached_bytes_current_thread`).
fn cached_bytes_of(tc: &Tcache) -> usize {
    if tc.state == FRESH || tc.state == DEAD {
        return 0;
    }
    let mut bytes = tc.large_bytes;
    for c in 0..SMALL_CLASSES {
        let b = batch_p(tc.params, c);
        let bin = &tc.bins[c];
        let mut blocks = if bin.epoch != 0 {
            b.saturating_sub(bin.space as usize)
        } else {
            0
        };
        if tc.spares[c] != 0 {
            blocks += b;
        }
        if blocks != 0 {
            bytes += blocks * class_size(c);
        }
    }
    bytes
}

/// Panic-free per-cache snapshot used by `ProfileHooks::cached_bytes` and
/// `<P as TcacheEngine>::tcache_cached_bytes_current_thread()`.
fn cached_bytes_from_cell(cell: &UnsafeCell<Tcache>) -> usize {
    // SAFETY: reads the calling thread's own cache state only.
    cached_bytes_of(unsafe { &*cell.get() })
}

/// Number of blocks in a 0-terminated free chain.
///
/// # Safety
/// `head` is 0 or the head of a chain of free blocks of one class.
#[cfg(test)]
unsafe fn chain_blocks(mut head: usize) -> usize {
    let mut n = 0usize;
    while head != 0 {
        n += 1;
        // SAFETY: caller guarantees a well-formed free chain.
        head = unsafe { next_of(head) };
    }
    n
}

/// Try popping an exact-layout large block from `tc` using `large_mask`.
#[inline(always)]
fn large_cache_pop_for(tc: &mut Tcache, size: usize, align: usize) -> Option<*mut u8> {
    if cfg!(feature = "hardening-light") {
        #[cfg(feature = "profile")]
        crate::profile::note_large_cache_miss();
        return None;
    }
    let mut m = tc.large_mask;
    while m != 0 {
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        if i >= tc.large_slots {
            break;
        }
        let slot = &mut tc.large[i];
        if slot.ptr != 0 && slot.size == size && slot.align == align {
            let p = slot.ptr as *mut u8;
            tc.large_bytes -= size;
            *slot = LargeSlot::EMPTY;
            tc.large_mask &= !(1u64 << i);
            #[cfg(feature = "profile")]
            crate::profile::note_large_cache_hit();
            return Some(p);
        }
    }
    #[cfg(feature = "profile")]
    crate::profile::note_large_cache_miss();
    None
}

/// Cold slow-path eviction for `large_cache_push` so the fast hit path avoids
/// allocating or zeroing a stack eviction buffer.
#[cold]
#[inline(never)]
fn large_cache_evict_and_push(t: *mut Tcache, ptr: *mut u8, size: usize, align: usize) -> bool {
    let mut evicted = [LargeSlot::EMPTY; MAX_LARGE_SLOTS];
    let mut n_evicted = 0usize;
    let stored = {
        let tc = unsafe { &mut *t };
        let free_mask = !tc.large_mask & ((1u64 << tc.large_slots) - 1);
        let mut empty_idx = if free_mask != 0 {
            Some(free_mask.trailing_zeros() as usize)
        } else {
            None
        };
        for _ in 0..tc.large_slots {
            let idx = tc.large_cursor % tc.large_slots;
            tc.large_cursor = tc.large_cursor.wrapping_add(1);
            let slot = tc.large[idx];
            if slot.ptr != 0 {
                tc.large[idx] = LargeSlot::EMPTY;
                tc.large_mask &= !(1u64 << idx);
                tc.large_bytes -= slot.size;
                evicted[n_evicted] = slot;
                n_evicted += 1;
                if empty_idx.is_none() {
                    empty_idx = Some(idx);
                }
                if tc.large_bytes + size <= tc.params.large_budget {
                    break;
                }
            }
        }
        if tc.large_bytes + size <= tc.params.large_budget {
            if let Some(i) = empty_idx {
                tc.large[i] = LargeSlot {
                    ptr: ptr as usize,
                    size,
                    align,
                };
                tc.large_mask |= 1u64 << i;
                tc.large_bytes += size;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    let params = unsafe { (*t).params };
    for slot in &evicted[..n_evicted] {
        if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
            // SAFETY: slot holds a live `os::big_alloc` allocation with this layout.
            unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
        }
    }
    stored
}

/// Try caching a freed large block; returns `true` if retained, `false` if caller must free.
#[inline(always)]
fn large_cache_push_for(t: *mut Tcache, size: usize, align: usize, ptr: *mut u8) -> bool {
    #[cfg(feature = "profile")]
    crate::profile::note_large_cache_push();
    if cfg!(feature = "hardening-light") || size > unsafe { (*t).params.large_budget } {
        return false;
    }
    if unsafe { (*t).state } == FRESH {
        unsafe { try_arm(t, (*t).arm_exit_guard) };
    }
    let tc = unsafe { &mut *t };
    if tc.state == DEAD {
        return false;
    }
    if tc.large_bytes + size <= tc.params.large_budget {
        let free_mask = !tc.large_mask & ((1u64 << tc.large_slots) - 1);
        if free_mask != 0 {
            let i = free_mask.trailing_zeros() as usize;
            tc.large[i] = LargeSlot {
                ptr: ptr as usize,
                size,
                align,
            };
            tc.large_mask |= 1u64 << i;
            tc.large_bytes += size;
            return true;
        }
    }
    large_cache_evict_and_push(t, ptr, size, align)
}

#[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
const fn build_stride_recips() -> [u64; SMALL_CLASSES] {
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
static STRIDE_RECIP: [u64; SMALL_CLASSES] = build_stride_recips();

#[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
#[inline(always)]
fn stride_div(c: usize, off: usize) -> usize {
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
fn poison_corruption_panic() -> ! {
    panic!("yimalloc hardening: write-after-free (poison corruption)");
}

/// Verify the `0xDF` payload poison with SSE2 16-byte lanes (unaligned-safe)
/// and a scalar tail; non-x86_64 (or Miri) falls back to the scalar loop.
#[cfg(feature = "hardening")]
#[inline(always)]
unsafe fn check_uaf_poison(addr: usize, bsize: usize) {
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
unsafe fn check_uaf_poison_scalar(addr: usize, bsize: usize) {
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
unsafe fn fill_uaf_poison(addr: usize, bsize: usize) {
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

#[inline(always)]
pub(crate) unsafe fn hardening_mark_alloc(addr: usize, c: usize) {
    #[cfg(feature = "hardening-light")]
    {
        let (word, bit) = unsafe { hardening_alloc_bit(addr, c) };
        let old = word.fetch_or(bit, core::sync::atomic::Ordering::Acquire);
        assert_eq!(
            old & bit,
            0,
            "yimalloc hardening: corrupted or aliased block allocation"
        );
    }
    #[cfg(feature = "hardening")]
    {
        let bsize = class_size(c);
        if bsize > 16 {
            unsafe { check_uaf_poison(addr, bsize) };
        }
    }
    #[cfg(not(feature = "hardening-light"))]
    {
        let _ = (addr, c);
    }
}

/// Allocate one block of class `c` from this thread's tcache at `t`.
///
/// # Safety
/// `t` is this thread's live `Tcache` cell and `c < SMALL_CLASSES`.
#[inline(always)]
unsafe fn alloc_small_for(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    debug_assert!(c < SMALL_CLASSES);
    // SAFETY: `t` is this thread's cache; no other reference to it is live.
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    let head = bin.head;
    if head != 0 {
        // SAFETY: cached blocks are free and store their successor in word 0.
        bin.head = unsafe { next_of(head) };
        bin.space += 1;
        unsafe { hardening_mark_alloc(head, c) };
        stats::note_alloc(size);
        return head as *mut u8;
    }
    // SAFETY: same preconditions.
    unsafe { alloc_slow(t, size, c) }
}

/// Free a block of class `c` into this thread's tcache at `t`.
///
/// # Safety
/// `ptr` is a live block of class `c` produced by this module and `t` is this
/// thread's live `Tcache` cell.
#[inline(always)]
unsafe fn dealloc_small_for(t: *mut Tcache, ptr: *mut u8, size: usize, c: usize) {
    debug_assert!(c < SMALL_CLASSES);
    #[cfg(any(debug_assertions, feature = "hardening-light"))]
    debug_check(ptr, c);
    #[cfg(feature = "hardening-light")]
    unsafe {
        let (word, bit) = hardening_alloc_bit(ptr as usize, c);
        let old = word.fetch_and(!bit, core::sync::atomic::Ordering::Release);
        assert_ne!(old & bit, 0, "yimalloc hardening: double-free");
    }
    #[cfg(feature = "hardening")]
    unsafe {
        let bsize = class_size(c);
        if bsize > 16 {
            fill_uaf_poison(ptr as usize, bsize);
        }
    }
    // SAFETY: `t` is this thread's cache.
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    // Debug-only best-effort double-free detection (see pre-unification notes).
    #[cfg(all(debug_assertions, not(feature = "hardening-light")))]
    {
        let mut node = bin.head;
        let mut steps = 0usize;
        let cap = tc.params.caps[c] as usize;
        while node != 0 && steps <= cap {
            assert_ne!(
                node, ptr as usize,
                "classical double free (block already on this thread's free list)"
            );
            // SAFETY: cached blocks are free blocks linked through word 0.
            node = unsafe { next_of(node) };
            steps += 1;
        }
    }
    // Stats are accounted exactly once at API free time, BEFORE quarantine defer.
    stats::note_dealloc(size);
    #[cfg(feature = "hardening-quarantine")]
    {
        let _ = (&bin, size);
        let stride = class_size(c);
        if quarantine_defer(ptr, stride, c) {
            // Quarantined payload must stay pure `0xDF` (word 0 not overwritten).
            return;
        }
        // SAFETY: `t` is this thread's cache and `ptr` was not deferred.
        unsafe { push_bin_free_no_stats(t, ptr, c) }
    }
    #[cfg(not(feature = "hardening-quarantine"))]
    {
        let _ = size;
        // SAFETY: the block is being freed; word 0 becomes our intrusive link.
        unsafe { set_next(ptr as usize, bin.head) };
        bin.head = ptr as usize;
        let (next_space, underflow) = bin.space.overflowing_sub(1);
        bin.space = next_space;
        if underflow {
            #[cfg(feature = "profile")]
            crate::profile::note_dealloc_overflow();
            unsafe { flush_slow(t, c) };
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn alloc_slow(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    let p = unsafe { alloc_slow_inner(t, size, c) };
    if unsafe { (*t).armed_bytes } > unsafe { (*t).params.bin_budget } {
        unsafe { flush_coldest(t, c) };
    }
    p
}

#[cold]
#[inline(never)]
unsafe fn alloc_slow_inner(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    #[cfg(feature = "profile")]
    crate::profile::note_alloc_slow();
    if unsafe { (*t).state } == FRESH {
        unsafe { try_arm(t, (*t).arm_exit_guard) };
    }
    let tc = unsafe { &mut *t };
    let params = tc.params;
    let b = batch_p(params, c);
    let cap_bytes = b * class_size(c);
    let bit = 1u64 << c;
    let spare = tc.spares[c];
    if spare != 0 {
        tc.spares[c] = 0;
        tc.spare_mask &= !bit;
        let epoch = next_epoch(tc);
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        if bin.epoch != 0 {
            // Spare batch moved into the already-armed bin slot, freeing one
            // `batch(c)` unit of reserved budget.
            tc.armed_bytes -= cap_bytes;
        }
        // SAFETY: `spare` is a non-empty `batch(c)` list of free blocks.
        tc.bins[c].head = unsafe { next_of(spare) };
        tc.bins[c].space = 1;
        tc.bins[c].epoch = epoch;
        tc.armed_mask |= bit;
        unsafe { hardening_mark_alloc(spare, c) };
        stats::note_alloc(size);
        return spare as *mut u8;
    }
    let want = if tc.state == DEAD { 1 } else { b };
    debug_assert!(want == 1 || want == b);
    if want == b {
        let hint = shard_hint(&mut tc.shard);
        if let Some(h) = transfer_pop(c, hint) {
            let epoch = next_epoch(tc);
            if tc.bins[c].epoch == 0 {
                tc.armed_bytes += cap_bytes;
            }
            let bin = &mut tc.bins[c];
            debug_assert!(bin.head == 0);
            // SAFETY: every chain in TRANSFER holds `batch(c) >= 2` blocks; O(1).
            bin.head = unsafe { next_of(h) };
            bin.space = 1;
            bin.epoch = epoch;
            tc.armed_mask |= bit;
            unsafe { hardening_mark_alloc(h, c) };
            stats::note_alloc(size);
            return h as *mut u8;
        }
    }
    let (head, n) = refill_for(params, c, want);
    if head == 0 {
        return core::ptr::null_mut();
    }
    if tc.state == DEAD {
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        bin.head = unsafe { next_of(head) };
        bin.space = 0;
        bin.epoch = 0;
        tc.armed_mask &= !bit;
    } else {
        let epoch = next_epoch(tc);
        if tc.bins[c].epoch == 0 {
            tc.armed_bytes += cap_bytes;
        }
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        bin.head = unsafe { next_of(head) };
        bin.space = (b - (n - 1)) as u32;
        bin.epoch = epoch;
        tc.armed_mask |= bit;
    }
    unsafe { hardening_mark_alloc(head, c) };
    stats::note_alloc(size);
    head as *mut u8
}

/// Push a detached chain back to lock-free `TRANSFER[c]`, `central.chains`, or owning pages.
fn flush_chain_to_backend(tc: &mut Tcache, c: usize, chain: usize, blocks: usize) {
    let hint = shard_hint(&mut tc.shard);
    flush_chain_to_backend_for(tc.params, c, chain, blocks, hint);
}

#[cold]
#[inline(never)]
unsafe fn flush_slow(t: *mut Tcache, c: usize) {
    #[cfg(feature = "profile")]
    crate::profile::note_flush_slow();
    if unsafe { (*t).state } == FRESH {
        // Detach the pending freed block before `try_arm`: `exit_guard::arm()`
        // may trigger re-entrant allocations/frees (e.g. glibc pthread_key /
        // `__cxa_thread_atexit_impl` calling `calloc(1, 32)` on the same class).
        let bin = unsafe { (*t).bins.get_unchecked_mut(c) };
        let pending = bin.head;
        bin.head = 0;
        bin.space = 0;
        bin.epoch = 0;
        unsafe { (*t).armed_mask &= !(1u64 << c) };
        unsafe { try_arm(t, (*t).arm_exit_guard) };
        let tc = unsafe { &mut *t };
        if tc.state == ARMED {
            if pending != 0 {
                let b = batch_p(tc.params, c);
                let epoch = next_epoch(tc);
                let bin = &mut tc.bins[c];
                debug_assert!(bin.head == 0 && bin.epoch == 0);
                // SAFETY: `pending` is the lone freed block for this freshly armed bin.
                unsafe { set_next(pending, 0) };
                bin.head = pending;
                bin.space = (b - 1) as u32;
                bin.epoch = epoch;
                tc.armed_mask |= 1u64 << c;
                tc.armed_bytes += b * class_size(c);
                if tc.armed_bytes > tc.params.bin_budget {
                    unsafe { flush_coldest(t, c) };
                }
            }
            return;
        } else {
            if pending != 0 {
                unsafe { set_next(pending, 0) };
                let mut unmap = 0usize;
                {
                    let mut central = lock(&CENTRAL[c].0);
                    unsafe { return_blocks_to_pages(&mut central, pending, c, &mut unmap) };
                }
                unsafe { unmap_pages_for(tc.params, unmap) };
            }
            drain_bin_to_pages(tc, c);
            return;
        }
    }
    let tc = unsafe { &mut *t };
    if tc.state == DEAD {
        drain_bin_to_pages(tc, c);
        return;
    }
    if tc.bins[c].space != u32::MAX {
        return;
    }
    let b = batch_p(tc.params, c);
    let cap_bytes = b * class_size(c);
    let bit = 1u64 << c;
    // Lazily arm a previously disarmed bin on its first free underflow.
    if tc.bins[c].epoch == 0 {
        let epoch = next_epoch(tc);
        let bin = &mut tc.bins[c];
        debug_assert!(unsafe { next_of(bin.head) } == 0);
        bin.space = (b - 1) as u32;
        bin.epoch = epoch;
        tc.armed_mask |= bit;
        tc.armed_bytes += cap_bytes;
        if tc.armed_bytes > tc.params.bin_budget {
            unsafe { flush_coldest(t, c) };
        }
        return;
    }

    let epoch = next_epoch(tc);
    let bin = &mut tc.bins[c];
    // O(1) split: keep the newly freed `bin.head` and detach the `b`-block tail.
    let keep_head = bin.head;
    let chain = unsafe { next_of(keep_head) };
    unsafe { set_next(keep_head, 0) };
    bin.head = keep_head;
    bin.space = (b - 1) as u32;
    bin.epoch = epoch;
    tc.armed_mask |= bit;

    if tc.spares[c] == 0 {
        if tc.armed_bytes + cap_bytes <= tc.params.bin_budget {
            tc.spares[c] = chain;
            tc.spare_mask |= bit;
            tc.armed_bytes += cap_bytes;
        } else {
            flush_chain_to_backend(tc, c, chain, b);
        }
        return;
    }
    // Retain the fresher `chain` in `spares[c]` and flush the colder batch.
    let to_flush = tc.spares[c];
    tc.spares[c] = chain;
    flush_chain_to_backend(tc, c, to_flush, b);
    if tc.armed_bytes > tc.params.bin_budget {
        unsafe { flush_coldest(t, c) };
    }
}

/// Move every cached block of class `c` back to its owning page (disarms class `c`).
fn drain_bin_to_pages(tc: &mut Tcache, c: usize) {
    let head = tc.bins[c].head;
    let spare = tc.spares[c];
    let was_armed = tc.bins[c].epoch != 0;
    tc.bins[c].head = 0;
    tc.bins[c].space = 0;
    tc.bins[c].epoch = 0;
    tc.spares[c] = 0;
    let bit = 1u64 << c;
    tc.armed_mask &= !bit;
    tc.spare_mask &= !bit;
    if tc.state != DEAD {
        let cap = batch_p(tc.params, c) * class_size(c);
        if was_armed {
            tc.armed_bytes -= cap;
        }
        if spare != 0 {
            tc.armed_bytes -= cap;
        }
    }
    if head == 0 && spare == 0 {
        return;
    }
    let params = tc.params;
    let mut unmap = 0usize;
    {
        let mut central = lock(&CENTRAL[c].0);
        if head != 0 {
            unsafe { return_blocks_to_pages(&mut central, head, c, &mut unmap) };
        }
        if spare != 0 {
            unsafe { return_blocks_to_pages(&mut central, spare, c, &mut unmap) };
        }
    }
    unsafe { unmap_pages_for(params, unmap) };
}

/// Slow-path budget enforcement: evict cold caches (excluding `skip_class`) in
/// O(candidates) arithmetic via `spare_mask` / `armed_mask` until
/// `armed_bytes <= bin_budget`:
/// 1. Coldest `spares[c]` (full `batch(c)` chains -> lock-free `TRANSFER`),
/// 2. Coldest empty armed bins (zero locks — disarm so subsequent frees hit `flush_slow`),
/// 3. Coldest populated bins (flushed to backend & disarmed).
///
/// # Safety
/// `t` is this thread's cache. Must not be called with `CENTRAL` locks held.
#[cold]
#[inline(never)]
unsafe fn flush_coldest(t: *mut Tcache, skip_class: usize) {
    #[cfg(feature = "profile")]
    crate::profile::note_flush_coldest();
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        // FRESH/DEAD threads stay bounded through `flush_slow`'s drain paths.
        return;
    }
    while tc.armed_bytes > tc.params.bin_budget {
        let clock = tc.epoch_clock;
        let mut best_spare = usize::MAX;
        let mut best_spare_age = 0u32;
        let mut best_empty = usize::MAX;
        let mut best_empty_age = 0u32;
        let mut best_bin = usize::MAX;
        let mut best_bin_age = 0u32;

        let mut sm = tc.spare_mask;
        while sm != 0 {
            let c = sm.trailing_zeros() as usize;
            sm &= sm - 1;
            if c == skip_class || c >= SMALL_CLASSES || tc.spares[c] == 0 {
                continue;
            }
            let epoch = tc.bins[c].epoch;
            let age = if epoch == 0 {
                u32::MAX
            } else {
                clock.wrapping_sub(epoch)
            };
            if best_spare == usize::MAX || age >= best_spare_age {
                best_spare = c;
                best_spare_age = age;
            }
        }

        let mut am = tc.armed_mask;
        while am != 0 {
            let c = am.trailing_zeros() as usize;
            am &= am - 1;
            if c == skip_class || c >= SMALL_CLASSES {
                continue;
            }
            let bin = &tc.bins[c];
            let epoch = bin.epoch;
            if epoch == 0 {
                continue;
            }
            let age = clock.wrapping_sub(epoch);
            if bin.head == 0 {
                if best_empty == usize::MAX || age >= best_empty_age {
                    best_empty = c;
                    best_empty_age = age;
                }
            } else if best_bin == usize::MAX || age >= best_bin_age {
                best_bin = c;
                best_bin_age = age;
            }
        }

        if best_spare != usize::MAX {
            let c = best_spare;
            let b = batch_p(tc.params, c);
            let chain = tc.spares[c];
            tc.spares[c] = 0;
            tc.spare_mask &= !(1u64 << c);
            tc.armed_bytes -= b * class_size(c);
            flush_chain_to_backend(tc, c, chain, b);
        } else if best_empty != usize::MAX {
            let c = best_empty;
            tc.bins[c].space = 0;
            tc.bins[c].epoch = 0;
            tc.armed_mask &= !(1u64 << c);
            tc.armed_bytes -= batch_p(tc.params, c) * class_size(c);
        } else if best_bin != usize::MAX {
            let c = best_bin;
            let b = batch_p(tc.params, c);
            let head = tc.bins[c].head;
            let blocks = b - tc.bins[c].space as usize;
            tc.bins[c].head = 0;
            tc.bins[c].space = 0;
            tc.bins[c].epoch = 0;
            tc.armed_mask &= !(1u64 << c);
            tc.armed_bytes -= b * class_size(c);
            flush_chain_to_backend(tc, c, head, blocks);
        } else {
            break;
        }
    }
}

/// Verify `spare_mask`, `armed_mask`, and `large_mask` match the arrays.
#[cfg(any(test, debug_assertions))]
fn assert_mask_invariants(tc: &Tcache) {
    let mut sm = 0u64;
    let mut am = 0u64;
    for c in 0..SMALL_CLASSES {
        if tc.spares[c] != 0 {
            sm |= 1u64 << c;
        }
        if tc.bins[c].epoch != 0 {
            am |= 1u64 << c;
        }
    }
    let mut lm = 0u64;
    for (i, slot) in tc.large[..tc.large_slots].iter().enumerate() {
        if slot.ptr != 0 {
            lm |= 1u64 << i;
        }
    }
    assert_eq!(tc.spare_mask, sm, "spare_mask mismatch");
    assert_eq!(tc.armed_mask, am, "armed_mask mismatch");
    assert_eq!(tc.large_mask, lm, "large_mask mismatch");
    assert!(!tc.large[tc.large_slots..].iter().any(|s| s.ptr != 0));
}

/// Arm `tcache` before forming any `&mut Tcache` reference.
///
/// Marks `state = DEAD` first so any re-entrant allocation during TLS destructor
/// registration runs uncached without re-entering `try_arm` or aliasing `&mut Tcache`.
unsafe fn try_arm(t: *mut Tcache, arm_exit_guard: fn(*mut Tcache) -> bool) {
    #[cfg(feature = "profile")]
    crate::profile::note_try_arm();
    // Mark DEAD first: `pthread_atfork` may allocate internally, and that
    // re-entrant allocation must run uncached instead of re-entering here.
    unsafe { (*t).state = DEAD };
    crate::fork_support::maybe_install();
    if arm_exit_guard(t) {
        let tc = unsafe { &mut *t };
        for (c, bin) in tc.bins.iter().enumerate() {
            debug_assert_eq!(
                bin.head, 0,
                "classical try_arm: bin {c} not empty in FRESH state"
            );
            debug_assert_eq!(
                bin.space, 0,
                "classical try_arm: bin {c} space in FRESH state"
            );
            debug_assert_eq!(
                bin.epoch, 0,
                "classical try_arm: bin {c} armed in FRESH state"
            );
        }
        tc.armed_bytes = 0;
        tc.armed_mask = 0;
        tc.spare_mask = 0;
        tc.large_mask = 0;
        tc.epoch_clock = 0;
        tc.state = ARMED;
        if !tc.hooks_registered {
            register_profile_hooks(tc.hooks);
            tc.hooks_registered = true;
        }
        // Publish on this thread only (cold FRESH -> ARMED transition).
        let _ = CURRENT_TC.try_with(|cur| cur.set(t));
    }
}

/// Drain small & large caches of `t` (keeping `state` unchanged) and return
/// the cached bytes that were released. Used by `purge_current_thread()`.
///
/// # Safety
/// `t` is a valid thread-local `Tcache` pointer for the calling thread.
unsafe fn tcache_purge(t: *mut Tcache) -> usize {
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        return 0;
    }
    let before = cached_bytes_of(tc);
    for c in 0..SMALL_CLASSES {
        drain_bin_to_pages(tc, c);
    }
    let params = tc.params;
    let mut freed_large = [LargeSlot::EMPTY; MAX_LARGE_SLOTS];
    let mut n_large = 0usize;
    for i in 0..tc.large_slots {
        let slot = tc.large[i];
        if slot.ptr != 0 {
            freed_large[n_large] = slot;
            n_large += 1;
            tc.large[i] = LargeSlot::EMPTY;
        }
    }
    tc.large_mask = 0;
    tc.large_bytes = 0;
    tc.armed_bytes = 0;
    tc.armed_mask = 0;
    tc.spare_mask = 0;
    for slot in &freed_large[..n_large] {
        if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
            // SAFETY: slot holds a live `os::big_alloc` allocation with this layout.
            unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
        }
    }
    debug_assert!(tc.state == ARMED);
    #[cfg(any(test, debug_assertions))]
    assert_mask_invariants(tc);
    before
}

/// Reduce `cached_bytes_of(tc)` to `<= max_bytes` (or as close as possible by
/// emptying every non-empty cache class/slot) without setting `state = DEAD`.
/// Returns the bytes released. Evicts large slots first (round-robin), then
/// coldest non-empty classes (oldest `bin.epoch` first). Bounded to at most
/// `large_slots + SMALL_CLASSES` evictions, each strictly shrinking cached bytes.
///
/// # Safety
/// `t` is a valid thread-local `Tcache` pointer for the calling thread.
unsafe fn tcache_trim(t: *mut Tcache, max_bytes: usize) -> usize {
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        return 0;
    }
    let before = cached_bytes_of(tc);
    if before <= max_bytes {
        return 0;
    }
    let params = tc.params;
    let mut guard_steps = 0usize;
    let max_steps = tc.large_slots + SMALL_CLASSES * 2 + 4;
    while cached_bytes_of(tc) > max_bytes && guard_steps < max_steps {
        guard_steps += 1;
        if tc.large_mask != 0 {
            let idx = tc.large_cursor % tc.large_slots;
            tc.large_cursor = tc.large_cursor.wrapping_add(1);
            let slot = tc.large[idx];
            if slot.ptr != 0 {
                tc.large[idx] = LargeSlot::EMPTY;
                tc.large_mask &= !(1u64 << idx);
                tc.large_bytes -= slot.size;
                if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                    // SAFETY: slot holds a live `os::big_alloc` allocation.
                    unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
                }
                continue;
            }
            // Stale mask bits are never expected, but fall through to bins.
        }
        let clock = tc.epoch_clock;
        let mut best_c = usize::MAX;
        let mut best_age = 0u32;
        for c in 0..SMALL_CLASSES {
            let has_blocks = tc.spares[c] != 0 || (tc.bins[c].epoch != 0 && tc.bins[c].head != 0);
            if !has_blocks {
                continue;
            }
            let epoch = tc.bins[c].epoch;
            let age = if epoch == 0 {
                u32::MAX
            } else {
                clock.wrapping_sub(epoch)
            };
            if best_c == usize::MAX || age > best_age {
                best_c = c;
                best_age = age;
            }
        }
        if best_c != usize::MAX {
            drain_bin_to_pages(tc, best_c);
        } else {
            break;
        }
    }
    let freed_total = before.saturating_sub(cached_bytes_of(tc));
    #[cfg(any(test, debug_assertions))]
    assert_mask_invariants(tc);
    freed_total
}

/// Public-facing crate hooks for `lib.rs`.
pub(crate) unsafe fn purge_current_thread_impl() -> usize {
    quar_flush_to_pages();
    CURRENT_TC
        .try_with(|c| {
            let p = c.get();
            if p.is_null() {
                0
            } else {
                // SAFETY: `CURRENT_TC` is only set to this thread's live `Tcache`.
                unsafe { tcache_purge(p) }
            }
        })
        .unwrap_or(0)
}

pub(crate) unsafe fn trim_current_thread_impl(max_bytes: usize) -> usize {
    CURRENT_TC
        .try_with(|c| {
            let p = c.get();
            if p.is_null() {
                0
            } else {
                // SAFETY: as above; `Cell` access is re-entrancy safe.
                unsafe { tcache_trim(p, max_bytes) }
            }
        })
        .unwrap_or(0)
}

/// Called by the exit guard: drain small & large caches and run uncached from now on.
fn thread_exit(t: *mut Tcache) {
    quar_flush_to_pages();
    if t.is_null() {
        return;
    }
    #[cfg(feature = "profile")]
    {
        let tc = unsafe { &*t };
        let cached_bytes = tc.armed_bytes.saturating_add(tc.large_bytes);
        crate::profile::note_thread_exit_drains();
        crate::profile::note_thread_exit_cached_bytes(cached_bytes);
    }
    let (large, params) = {
        let tc = unsafe { &mut *t };
        tc.state = DEAD;
        for c in 0..SMALL_CLASSES {
            drain_bin_to_pages(tc, c);
        }
        tc.armed_bytes = 0;
        tc.armed_mask = 0;
        tc.spare_mask = 0;
        let saved = tc.large;
        tc.large = [LargeSlot::EMPTY; MAX_LARGE_SLOTS];
        tc.large_mask = 0;
        tc.large_bytes = 0;
        (saved, tc.params)
    };
    for slot in large {
        if slot.ptr != 0 {
            if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                // SAFETY: slot holds a live allocation from this policy's `big_alloc`.
                unsafe { (params.big_dealloc)(slot.ptr as *mut u8, l) };
            }
        }
    }
    // Clear `CURRENT_TC` only if it still points at the exiting cache.
    let _ = CURRENT_TC.try_with(|cur| {
        if cur.get() == t {
            cur.set(core::ptr::null_mut());
        }
    });
}

// Per-profile exit guards are defined inside `define_profile_tc!` so a thread
// that used multiple profiles drains every one of its profile caches on exit.

/// Generate ONLY the tiny per-profile `TC` TLS cell, its `ProfileHooks` vtable,
/// `PolicyParams` static, and the thin `TcacheEngine` wrapper that touches ONLY
/// that module's `TC`. All engine logic lives in the single set of functions above.
macro_rules! define_profile_tc {
    ($mod_name:ident, $policy:ty) => {
        pub(crate) mod $mod_name {
            use super::*;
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

            thread_local! {
                static TC: UnsafeCell<Tcache> = const {
                    UnsafeCell::new(Tcache::new(&PARAMS, &HOOKS, exit_guard::arm))
                };
            }

            fn cached_bytes() -> usize {
                TC.try_with(cached_bytes_from_cell).unwrap_or(0)
            }

            #[cfg(feature = "hardening-light")]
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
            #[inline(always)]
            #[allow(dead_code)]
            pub(super) fn with_tc<R>(f: impl FnOnce(*mut Tcache) -> R) -> R {
                TC.with(|cell| f(cell.get()))
            }

            pub(crate) fn cached_bytes_impl() -> usize {
                cached_bytes()
            }

            impl TcacheEngine for $policy {
                #[inline(always)]
                unsafe fn tcache_alloc_small(size: usize, c: usize) -> *mut u8 {
                    // SAFETY: `TC.with` returns this thread's own `TC` cell.
                    TC.with(|cell| unsafe { alloc_small_for(cell.get(), size, c) })
                }

                #[inline(always)]
                unsafe fn tcache_dealloc_small(ptr: *mut u8, size: usize, c: usize) {
                    // SAFETY: as above; `ptr` contract forwarded.
                    TC.with(|cell| unsafe { dealloc_small_for(cell.get(), ptr, size, c) })
                }

                #[inline(always)]
                fn tcache_large_pop(size: usize, align: usize) -> Option<*mut u8> {
                    TC.with(|cell| {
                        // SAFETY: this thread's own `Tcache`.
                        unsafe { large_cache_pop_for(&mut *cell.get(), size, align) }
                    })
                }

                #[inline(always)]
                fn tcache_large_push(ptr: *mut u8, size: usize, align: usize) -> bool {
                    TC.with(|cell| large_cache_push_for(cell.get(), size, align, ptr))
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

/// Default-profile module-level fast wrappers used by `c-abi` and unit tests.
#[inline(always)]
pub(crate) unsafe fn alloc_small(size: usize, c: usize) -> *mut u8 {
    yimalloc_tc::with_tc(|t| unsafe { alloc_small_for(t, size, c) })
}

#[inline(always)]
pub(crate) unsafe fn dealloc_small(ptr: *mut u8, size: usize, c: usize) {
    yimalloc_tc::with_tc(|t| unsafe { dealloc_small_for(t, ptr, size, c) })
}

#[cfg(test)]
pub(crate) fn large_cache_push(ptr: *mut u8, size: usize, align: usize) -> bool {
    yimalloc_tc::with_tc(|t| large_cache_push_for(t, size, align, ptr))
}

#[cfg(test)]
pub(crate) fn check_tcache_accounting() {
    yimalloc_tc::with_tc(|t| {
        // SAFETY: current thread's cache; single-threaded test use.
        let tc = unsafe { &*t };
        assert!(tc.state == ARMED, "accounting check on a non-ARMED tcache");
        assert_mask_invariants(tc);
        let mut expected_armed = 0usize;
        for c in 0..SMALL_CLASSES {
            let b = batch(c);
            let bin = &tc.bins[c];
            if bin.epoch == 0 {
                assert_eq!(bin.head, 0, "disarmed bin {c} has non-empty head");
                assert_eq!(bin.space, 0, "disarmed bin {c} has non-zero space");
            } else {
                assert!((bin.space as usize) <= b);
                let actual = unsafe { chain_blocks(bin.head) };
                assert_eq!(actual, b - bin.space as usize);
                expected_armed += b * class_size(c);
            }
            if tc.spares[c] != 0 {
                let spare_n = unsafe { chain_blocks(tc.spares[c]) };
                assert_eq!(spare_n, b);
                expected_armed += b * class_size(c);
            }
        }
        assert_eq!(expected_armed, tc.armed_bytes);
        let mut large_bytes = 0usize;
        for slot in &tc.large[..tc.large_slots] {
            large_bytes += slot.size;
        }
        assert_eq!(large_bytes, tc.large_bytes);
    });
}

/// Bytes retained in the calling thread's registered profile caches. Iterates
/// only cold-registered hook slots so unused profiles' `TC` is never referenced.
pub(crate) fn cached_bytes_current_thread() -> usize {
    let mut bytes = 0usize;
    for_each_registered_hook(|h| {
        bytes = bytes.saturating_add((h.cached_bytes)());
    });
    bytes
}

/// `purge()` central stage routed to registered profile policies (or default
/// `Yimalloc` when no profile cache has been armed yet).
pub(crate) fn purge_central_active() -> usize {
    let mut freed = 0usize;
    let mut any = false;
    for_each_registered_hook(|h| {
        any = true;
        freed = freed.saturating_add((h.purge_central)());
    });
    if !any {
        freed = purge_central();
    }
    freed
}

/// Active-policy `purge_large_bins` used by `purge()` and the OOM reclaim path.
/// Calls registered profile hooks (or default `Yimalloc` when none registered).
pub(crate) fn active_purge_large_bins() -> usize {
    let mut freed = 0usize;
    let mut any = false;
    for_each_registered_hook(|h| {
        any = true;
        freed = freed.saturating_add((h.purge_large_bins)());
    });
    if !any {
        freed = os::purge_large_bins_for::<crate::Yimalloc>();
    }
    freed
}

#[cfg(feature = "hardening-light")]
unsafe fn fork_rekey_all_tcaches(old: usize, new: usize) {
    for_each_registered_hook(|h| {
        // SAFETY: single-threaded fork child; rekeys only registered profiles' TCs.
        unsafe { (h.fork_rekey)(old, new) };
    });
}

/// Normal tcache bin insertion WITHOUT stats accounting (used when a free
/// block is not retained by quarantine after `stats::note_dealloc` already ran).
#[cfg(feature = "hardening-quarantine")]
#[inline(always)]
unsafe fn push_bin_free_no_stats(t: *mut Tcache, ptr: *mut u8, c: usize) {
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    unsafe { set_next(ptr as usize, bin.head) };
    bin.head = ptr as usize;
    let (next_space, underflow) = bin.space.overflowing_sub(1);
    bin.space = next_space;
    if underflow {
        #[cfg(feature = "profile")]
        crate::profile::note_dealloc_overflow();
        unsafe { flush_slow(t, c) };
    }
}

// ------------------------------------------- Per-thread FIFO quarantine ring
#[cfg(feature = "hardening-quarantine")]
const QUAR_CAP: usize = 512;
#[cfg(feature = "hardening-quarantine")]
const QUAR_BYTE_BUDGET: usize = 128 * 1024;
#[cfg(feature = "hardening-quarantine")]
const QUAR_MAX_STRIDE: usize = 2048;

#[cfg(feature = "hardening-quarantine")]
#[derive(Clone, Copy)]
struct QuarEntry {
    ptr: usize,
    stride: usize,
    c: usize,
}

#[cfg(feature = "hardening-quarantine")]
struct QuarRing {
    slots: [QuarEntry; QUAR_CAP],
    head: usize,
    len: usize,
    bytes: usize,
    seq: usize,
}

#[cfg(feature = "hardening-quarantine")]
impl QuarRing {
    const fn new() -> Self {
        Self {
            slots: [QuarEntry {
                ptr: 0,
                stride: 0,
                c: 0,
            }; QUAR_CAP],
            head: 0,
            len: 0,
            bytes: 0,
            seq: 0,
        }
    }
}

#[cfg(feature = "hardening-quarantine")]
std::thread_local! {
    static QUAR_TLS: core::cell::UnsafeCell<QuarRing> = const {
        core::cell::UnsafeCell::new(QuarRing::new())
    };
}

/// Push an already bitmap-cleared, already poisoned free block into the
/// thread-local quarantine ring. Returns `true` if retained. Does NOT touch
/// `bin.head`, `bin.space`, `armed_bytes`, or stats.
#[cfg(feature = "hardening-quarantine")]
#[inline(always)]
fn quar_push(ptr: usize, stride: usize, c: usize) -> bool {
    if stride > QUAR_MAX_STRIDE {
        return false;
    }
    QUAR_TLS
        .try_with(|cell| {
            // SAFETY: thread-local ring accessed only on this thread; borrow
            // scope ends before any subsequent allocator operation.
            let q = unsafe { &mut *cell.get() };
            if q.len >= QUAR_CAP || q.bytes + stride > QUAR_BYTE_BUDGET {
                return false;
            }
            let idx = (q.head + q.len) % QUAR_CAP;
            q.slots[idx] = QuarEntry { ptr, stride, c };
            q.len += 1;
            q.bytes += stride;
            true
        })
        .unwrap_or(false)
}

/// Pop the oldest quarantined entry (FIFO), detaching it from the ring first.
#[cfg(feature = "hardening-quarantine")]
fn quar_pop() -> Option<QuarEntry> {
    QUAR_TLS
        .try_with(|cell| {
            // SAFETY: thread-local ring on its owning thread.
            let q = unsafe { &mut *cell.get() };
            if q.len == 0 {
                return None;
            }
            let e = q.slots[q.head];
            q.slots[q.head] = QuarEntry {
                ptr: 0,
                stride: 0,
                c: 0,
            };
            q.head = (q.head + 1) % QUAR_CAP;
            q.len -= 1;
            q.bytes -= e.stride;
            Some(e)
        })
        .ok()
        .flatten()
}

/// Return a detached quarantined block to its owning page under `CENTRAL[c]`,
/// verifying poison first (panics on UAF write during quarantine eviction).
#[cfg(feature = "hardening-quarantine")]
fn quar_return_checked(e: QuarEntry) {
    unsafe { check_uaf_poison(e.ptr, e.stride) };
    let mut unmap = 0usize;
    {
        let mut central = lock(&CENTRAL[e.c].0);
        // SAFETY: `e.ptr` is a live free block owned by quarantine on class `e.c`.
        unsafe {
            set_next(e.ptr, 0);
            return_blocks_to_pages(&mut central, e.ptr, e.c, &mut unmap);
        }
    }
    unsafe { unmap_pages(unmap) };
}

#[cfg(feature = "hardening-quarantine")]
fn quar_evict_one_to_pages() {
    if let Some(e) = quar_pop() {
        quar_return_checked(e);
    }
}

#[cfg(feature = "hardening-quarantine")]
#[inline]
unsafe fn quarantine_defer(ptr: *mut u8, stride: usize, c: usize) -> bool {
    if stride > QUAR_MAX_STRIDE {
        return false;
    }
    // Advance seq once per small free and sample 1 of every 4 frees into
    // quarantine (seq 0 included).
    let sampled = QUAR_TLS
        .try_with(|cell| {
            let q = unsafe { &mut *cell.get() };
            let s = q.seq;
            q.seq = q.seq.wrapping_add(1);
            (s & 3) == 0
        })
        .unwrap_or(false);
    if !sampled {
        return false;
    }
    if quar_push(ptr as usize, stride, c) {
        return true;
    }
    quar_evict_one_to_pages();
    quar_push(ptr as usize, stride, c)
}

/// Flush all quarantined blocks of this thread back to their owning pages
/// WITHOUT a poison check (safe during thread exit, purge, and post-fork).
/// Locks `CENTRAL[c]` one at a time, so callers in `atfork_*` MUST call this
/// either before acquiring `CENTRAL` locks or after fork-child lock resets.
#[cfg(feature = "hardening-quarantine")]
fn quar_flush_to_pages() {
    while let Some(e) = quar_pop() {
        let mut unmap = 0usize;
        {
            let mut central = lock(&CENTRAL[e.c].0);
            unsafe {
                set_next(e.ptr, 0);
                return_blocks_to_pages(&mut central, e.ptr, e.c, &mut unmap);
            }
        }
        unsafe { unmap_pages(unmap) };
    }
}

#[cfg(not(feature = "hardening-quarantine"))]
#[inline(always)]
fn quar_flush_to_pages() {}

#[cfg(any(debug_assertions, feature = "hardening-light"))]
pub(crate) fn debug_check(ptr: *mut u8, c: usize) {
    let addr = ptr as usize;
    let base = addr & !(PAGE_SIZE - 1);
    // SAFETY: a classical block lies in a page whose immutable header lives at
    // `page_full_addr(base)` (out-of-line slice 0 or inline base); copied out.
    let hdr = unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) };
    assert_eq!(hdr.magic, MAGIC, "classical dealloc of a foreign pointer");
    assert_eq!(
        usize::from(hdr.class),
        c,
        "classical dealloc with wrong class"
    );
    let (off, stride) = (hdr.data_off as usize, hdr.stride as usize);
    assert!(
        addr >= base + off,
        "classical dealloc of a misaligned pointer"
    );
    let rel = addr - base - off;
    assert_eq!(
        stride_div(c, rel) * stride,
        rel,
        "classical dealloc of a misaligned pointer"
    );
}

/// Fast immutable header lookup for `c-abi` `free` / `realloc` / `malloc_usable_size`.
///
/// # Safety
/// Caller must have confirmed via `os::seg_bitmap_contains_small_page(ptr as usize)`
/// that `ptr` falls inside an active small-page 2 MiB segment.
#[cfg(feature = "c-abi")]
#[inline(always)]
pub(crate) unsafe fn cabi_small_info(ptr: *mut u8) -> Option<(usize, usize, usize)> {
    let addr = ptr as usize;
    if os::uses_direct_vm() && (addr & (SEG_SIZE - 1)) < PAGE_SIZE {
        return None;
    }
    let base = addr & !(PAGE_SIZE - 1);
    // SAFETY: `PageHdr` is immutable for the page lifetime.
    let hdr = unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) };
    if hdr.magic != MAGIC {
        return None;
    }
    let c = usize::from(hdr.class);
    if c >= SMALL_CLASSES {
        return None;
    }
    let stride = hdr.stride as usize;
    let data_off = hdr.data_off as usize;
    if stride != class_size(c) || data_off != page_data_off(c) {
        return None;
    }
    // Validate that `ptr` is the exact start of a block, not an interior
    // pointer. `STRIDE_RECIP` makes this a multiply+shift, cheap even on the
    // C-ABI free/realloc hot paths.
    if addr < base + data_off {
        return None;
    }
    let rel = addr - base - data_off;
    if stride_div(c, rel) * stride != rel {
        return None;
    }
    Some((stride, class_align(c), c))
}

// ------------------------------------------------- layout-based entry points

/// Allocate for `layout` in class `idx` (used by experiment fallbacks/tests).
///
/// # Safety
/// `idx` must be the class `class_for_layout` picks for `layout`.
#[allow(dead_code)]
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    debug_assert!(class_align(usize::from(idx)) >= layout.align());
    // SAFETY: forwarded contract.
    unsafe { alloc_small(layout.size(), usize::from(idx)) }
}

/// Free a classical block given its layout (used by experiment forwarding).
///
/// # Safety
/// `ptr` is a live classical block allocated for `layout`.
#[allow(dead_code)]
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    match crate::class::class_for_layout(layout.size(), layout.align(), crate::BIG_MAX) {
        // SAFETY: same class as at allocation time.
        Some(c) => unsafe { dealloc_small(ptr, layout.size(), c) },
        None => debug_assert!(false, "classical dealloc of a big layout"),
    }
}

#[cfg(test)]
pub(crate) fn test_page_count() -> usize {
    PAGES_CARVED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Test-only structural auditor for the classical allocator's internal state.
///
/// Black-box tests can only observe that a program does not crash. These checks
/// walk the allocator's own metadata and assert the accounting identities that
/// the design depends on, so a corruption that happens to stay inside mapped
/// memory (e.g. a leaked block, a broken chain length, a page counted twice)
/// still fails the test.
#[cfg(test)]
mod invariants {
    use super::*;

    /// Number of blocks on a page's own free list.
    ///
    /// # Safety
    /// `base` must be a live page of class `c` and the caller must hold
    /// `CENTRAL[c]`.
    unsafe fn page_free_blocks(base: usize, stride: usize, capacity: usize) -> usize {
        let p = unsafe { &*meta_ptr(base) };
        let data_off =
            unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) }.data_off as usize;
        let mut n = 0usize;
        let mut cur = p.free_list;
        while cur != 0 {
            assert!(
                // The first block of a page sits exactly at `base + data_off`.
                cur >= base + data_off && cur < base + PAGE_SIZE,
                "classical invariant: free-list block {cur:#x} outside page {base:#x}"
            );
            assert_eq!(
                (cur - base - data_off) % stride,
                0,
                "classical invariant: free-list block misaligned to stride"
            );
            n += 1;
            assert!(
                n <= capacity,
                "classical invariant: free list longer than capacity (cycle)"
            );
            // SAFETY: blocks on the free list are free blocks of this class.
            cur = unsafe { next_of(cur) };
        }
        n
    }

    /// Absolute node cap for the loose-list walk, independent of class.
    const LOOSE_WALK_ABS_CAP: usize = 4096;

    /// Bounded structural walk of `central.loose`.
    ///
    /// A legitimate loose list is always the remainder of one `batch(c)` chain
    /// (it is only ever produced by `refill` steps 2 and 3), so its length is
    /// `< batch(c)`. `4 * batch(c) + 64` is generous slack for that contract;
    /// the absolute cap keeps the walk cheap for the largest classes. Hitting
    /// the cap therefore means a cycle or an over-long list, not a bug in the
    /// bound.
    ///
    /// # Safety
    /// Caller must hold `CENTRAL[c]`.
    unsafe fn check_loose(
        central: &Central,
        c: usize,
        stride: usize,
        data_off: usize,
        capacity: usize,
    ) {
        let cap = (4 * batch(c) + 64).min(LOOSE_WALK_ABS_CAP);
        let mut cur = central.loose;
        let mut nodes = 0usize;
        while cur != 0 {
            nodes += 1;
            assert!(
                nodes <= cap,
                "classical invariant: class {c} loose list exceeds {cap} nodes (cycle?)"
            );
            let base = cur & !(PAGE_SIZE - 1);
            let hdr = unsafe { core::ptr::read(page_full_addr(base) as *const PageHdr) };
            assert_eq!(
                hdr.magic, MAGIC,
                "classical invariant: loose block {cur:#x} has bad page magic"
            );
            assert_eq!(
                usize::from(hdr.class),
                c,
                "classical invariant: loose block {cur:#x} belongs to another class"
            );
            assert_eq!(
                hdr.stride as usize, stride,
                "classical invariant: loose block page stride != class size"
            );
            assert_eq!(
                hdr.data_off as usize, data_off,
                "classical invariant: loose block page data_off != page_data_off(c)"
            );
            let start = base + data_off;
            let end = start + capacity * stride;
            assert!(
                (start..end).contains(&cur),
                "classical invariant: loose block {cur:#x} outside its page body"
            );
            assert_eq!(
                (cur - start) % stride,
                0,
                "classical invariant: loose block {cur:#x} misaligned to stride"
            );
            // SAFETY: loose nodes are free blocks linked through word 0.
            cur = unsafe { next_of(cur) };
        }
    }

    /// Audit the `TRANSFER_SHARDS` lock-free rings of class `c`.
    ///
    /// Unlike `CENTRAL`, the shards are mutated without a lock, so this check
    /// is only meaningful as a snapshot and must tolerate a concurrent
    /// allocator. `slot.val` is deliberately not inspected: while `seq` shows
    /// the slot as empty, a stale non-zero `val` is legal (the next producer
    /// overwrites it before publishing). The real per-slot invariant is pure
    /// `seq`: a slot always holds a position whose slot index is its own,
    /// either as the next writable position (`seq`) or as the published one
    /// (`seq - 1`, the value written by a producer at `seq - 1`).
    fn check_transfer(c: usize) {
        use core::sync::atomic::Ordering::Acquire;
        let shard_cap = (MAX_CHAINS[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS) as isize;
        for (i, shard) in TRANSFER[c].iter().enumerate() {
            // Consistent snapshot: read `head`, then `tail`, then `head` again.
            // `head` only grows (a pop completes only after a publish), so equal
            // head reads mean no pop completed in between and `tail - head` is
            // the exact occupancy at the instant of the `tail` load. That value
            // is always in `0..=shard_cap`: a producer only advances `tail`
            // while its own `tail - head` read is below the cap, and `head` was
            // unchanged across the window.
            let mut snapshot = None;
            for _ in 0..16 {
                let h1 = shard.head.0.load(Acquire);
                let t = shard.tail.0.load(Acquire);
                let h2 = shard.head.0.load(Acquire);
                if h1 == h2 {
                    snapshot = Some(t.wrapping_sub(h1) as isize);
                    break;
                }
                core::hint::spin_loop();
            }
            let Some(occupancy) = snapshot else {
                panic!("classical invariant: class {c} transfer shard {i} head kept moving");
            };
            assert!(
                (0..=shard_cap).contains(&occupancy),
                "classical invariant: class {c} transfer shard {i} occupancy \
                 {occupancy} outside 0..={shard_cap} (ring over-filled)"
            );
            for (j, slot) in shard.slots.iter().enumerate() {
                let seq = slot.seq.load(Acquire);
                assert!(
                    ring_slot_idx(seq) == j || ring_slot_idx(seq.wrapping_sub(1)) == j,
                    "classical invariant: class {c} shard {i} slot {j} \
                     holds seq {seq} for a different slot"
                );
            }
        }
    }

    /// Audit one class: chain stack, chain lengths, loose list, TRANSFER
    /// shards, doubly-linked avail list, per-page accounting, and the retained
    /// empty page.
    pub(super) fn check_class(c: usize) {
        let central = lock(&CENTRAL[c].0);
        let stride = class_size(c);
        let data_off = page_data_off(c);
        let capacity = (PAGE_SIZE - data_off) / stride;
        assert!((1..=4096).contains(&capacity));

        // --- chain stack: every chain must hold exactly batch(c) blocks.
        //
        // Two distinct link fields are involved and mixing them up silently
        // breaks the audit: word 0 (`next_of`) links blocks *within* one chain,
        // while word 1 (`chain_link`) links the chain *stack* together.
        let mut chains_walked = 0usize;
        let mut chain_head = central.chains;
        while chain_head != 0 {
            let mut n = 0usize;
            let mut cur = chain_head;
            while cur != 0 {
                n += 1;
                assert!(
                    n <= batch(c),
                    "classical invariant: chain longer than batch(c) (cycle?)"
                );
                // SAFETY: within a chain, blocks are linked through word 0.
                cur = unsafe { next_of(cur) };
            }
            assert_eq!(
                n,
                batch(c),
                "classical invariant: class {c} chain holds {n} blocks, expected {}",
                batch(c)
            );
            chains_walked += 1;
            assert!(
                chains_walked <= MAX_CHAINS[c],
                "classical invariant: chain stack longer than MAX_CHAINS (cycle)"
            );
            // SAFETY: `central.chains` is a stack of chains linked through word 1.
            chain_head = unsafe { chain_link(chain_head) };
        }
        assert_eq!(
            chains_walked, central.num_chains,
            "classical invariant: class {c} num_chains={} but walked {chains_walked}",
            central.num_chains
        );

        // --- loose list: reachable, same-class, in-page, stride-aligned, acyclic.
        //
        // `Central::loose` is produced by `refill` step 3 (the tail of a split
        // chain, so at most `batch(c) - 1` nodes) and drained by step 2; the
        // walk is defensive so a future producer cannot go unnoticed.
        // SAFETY: holding `CENTRAL[c]`; loose nodes are free blocks of class c.
        unsafe { check_loose(&central, c, stride, data_off, capacity) };

        // --- TRANSFER rings: occupancy bound and per-slot seq placement.
        check_transfer(c);

        // --- avail list: doubly linked, every page fully accounted for.
        let mut prev = 0usize;
        let mut cur = central.avail_head;
        let mut seen = 0usize;
        while cur != 0 {
            let hdr = unsafe { core::ptr::read(page_full_addr(cur) as *const PageHdr) };
            assert_eq!(hdr.magic, MAGIC, "classical invariant: avail page magic");
            assert_eq!(
                usize::from(hdr.class),
                c,
                "classical invariant: avail page class mismatch"
            );
            assert_eq!(
                hdr.stride as usize, stride,
                "classical invariant: page stride != class size"
            );
            assert_eq!(
                hdr.data_off as usize, data_off,
                "classical invariant: page data_off != page_data_off(c)"
            );
            let p = unsafe { &*meta_ptr(cur) };
            assert_eq!(p.in_avail, 1, "classical invariant: avail page not flagged");
            assert_eq!(
                p.prev_avail, prev,
                "classical invariant: avail back-link mismatch"
            );
            assert_eq!(
                p.capacity as usize, capacity,
                "classical invariant: page capacity mismatch"
            );
            assert!(
                p.in_use as usize <= capacity,
                "classical invariant: in_use exceeds capacity"
            );
            assert!(p.bump <= p.end, "classical invariant: bump past end");
            assert_eq!(
                (p.end - p.bump) % stride,
                0,
                "classical invariant: bump region not stride-aligned"
            );
            let bump_blocks = (p.end - p.bump) / stride;
            // SAFETY: `cur` is a live page whose metadata we hold the lock for.
            let free_blocks = unsafe { page_free_blocks(cur, stride, capacity) };
            assert_eq!(
                p.in_use as usize + bump_blocks + free_blocks,
                capacity,
                "classical invariant: class {c} page {cur:#x} \
                 in_use={} + bump={bump_blocks} + free={free_blocks} != capacity={capacity}",
                p.in_use
            );
            prev = cur;
            cur = p.next_avail;
            seen += 1;
            assert!(
                seen < 1_000_000,
                "classical invariant: avail list cycle at class {c}"
            );
        }

        // --- retained empty page: must be empty and off the avail list.
        if central.empty_page != 0 {
            let p = unsafe { &*meta_ptr(central.empty_page) };
            assert_eq!(
                p.in_use, 0,
                "classical invariant: empty_page still has live blocks"
            );
            assert_eq!(
                p.in_avail, 0,
                "classical invariant: empty_page is also on the avail list"
            );
        }
    }

    /// Audit every small class.
    pub(super) fn check_all() {
        for c in 0..SMALL_CLASSES {
            check_class(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Mutex as TestMutex, MutexGuard, PoisonError};

    pub(crate) static TEST_LOCK: TestMutex<()> = TestMutex::new(());
    fn locked() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn caps_and_batches_are_consistent() {
        for (c, &cap) in CAPS.iter().enumerate() {
            assert!((4..=128).contains(&cap));
            assert!(batch(c) >= 2 && batch(c) < cap as usize);
        }
    }

    #[test]
    fn profile_large_slot_params_and_shared_tcache_layout() {
        assert_eq!(LARGE_SLOTS, 8);
        assert_eq!(yimalloc_tc::PARAMS.large_slots, 8);
        assert_eq!(escape_agent_tc::PARAMS.large_slots, 4);
        assert_eq!(fud_charts_app_tc::PARAMS.large_slots, 12);
        assert_eq!(fud_charts_footprint_tc::PARAMS.large_slots, 16);
        // All profiles share one `Tcache` type and one set of PolicyParams fields.
        assert_eq!(yimalloc_tc::PARAMS.caps, CAPS);
        assert_ne!(
            escape_agent_tc::PARAMS.bin_budget,
            yimalloc_tc::PARAMS.bin_budget
        );
    }

    #[test]
    fn tcache_cached_bytes_matches_bins_and_spares() {
        let _guard = locked();
        let sizes = [16usize, 48, 128, 1024, 8192];
        let mut live = Vec::new();
        for &size in &sizes {
            let c = crate::class::class_index(size);
            for _ in 0..64 {
                // SAFETY: internal instance; freed below.
                let p = unsafe { alloc_small(size, c) };
                assert!(!p.is_null());
                live.push((p, size, c));
            }
        }
        for (p, size, c) in live {
            // SAFETY: pointer was allocated above with class `c`.
            unsafe { dealloc_small(p, size, c) };
        }
        check_tcache_accounting();
        assert!(
            cached_bytes_current_thread() > 0,
            "expected cached bytes after freeing a size mix"
        );
    }

    /// Value used to derive test block addresses: 16-byte-aligned locals with
    /// a stable relative layout (every classical block is 16-byte aligned).
    #[cfg(feature = "hardening-light")]
    fn test_blocks() -> Vec<usize> {
        let local = [0u8; 512];
        let base = local.as_ptr() as usize & !0xF;
        (0..16).map(|i| base + i * 16).collect()
    }

    /// `next_mask` and `chain_mask` must be domain separated on every block.
    #[cfg(feature = "hardening-light")]
    #[test]
    fn link_masks_separate_next_and_chain_domains() {
        for block in test_blocks() {
            assert_ne!(
                next_mask(block),
                chain_mask(block),
                "collapsed link masks at block {block:#x}"
            );
            // Distinct addresses (16 bytes apart) must also differ: the old
            // mask cleared the only bit that `^ 0x10` could affect.
            assert_ne!(
                next_mask(block),
                next_mask(block + 16),
                "next_mask not address sensitive at {block:#x}"
            );
            assert_ne!(
                chain_mask(block),
                chain_mask(block + 16),
                "chain_mask not address sensitive at {block:#x}"
            );
        }
    }

    /// Encode/decode must round-trip in both link domains and keep `0`
    /// reserved for list termination.
    #[cfg(feature = "hardening-light")]
    #[test]
    fn link_mask_round_trip_and_null_sentinel() {
        let blocks = test_blocks();
        for &block in &blocks {
            for &next in &blocks {
                // Low nibble of a valid block pointer is zero (16-alignment).
                assert_eq!(next & 0xF, 0);
                let stored_next = next ^ next_mask(block);
                let stored_chain = next ^ chain_mask(block);
                // The mask is invertible via XOR, so decoding recovers `next`
                // and the decoded low nibble is 16-alignment-clean.
                assert_eq!(stored_next ^ next_mask(block), next);
                assert_eq!(stored_chain ^ chain_mask(block), next);
                assert_eq!((stored_next ^ next_mask(block)) & 0xF, 0);
                assert_eq!((stored_chain ^ chain_mask(block)) & 0xF, 0);
                // A non-null 16-aligned value must never encode to `0`.
                assert_ne!(stored_next, 0, "next link encoded to the null sentinel");
                assert_ne!(stored_chain, 0, "chain link encoded to the null sentinel");
            }
        }
        // Non-zero masks are what makes the sentinel unique: an encoded word
        // of 0 is then exactly the "end of list" marker.
        for block in test_blocks() {
            assert_ne!(next_mask(block), 0);
            assert_ne!(chain_mask(block), 0);
        }
    }

    /// The auditor must pass on a freshly initialised allocator.
    #[test]
    fn invariants_hold_on_clean_state() {
        let _g = locked();
        crate::classical::invariants::check_all();
    }

    /// Every per-page accounting identity must survive a full alloc/free cycle
    /// across every class, including the transitions through CENTRAL, the
    /// retained empty page and the unmap path.
    #[test]
    fn invariants_hold_through_alloc_free_cycles() {
        let _g = locked();
        for idx in 0..SMALL_CLASSES {
            let size = class_size(idx);
            let layout = Layout::from_size_align(size, 16).unwrap();
            let mut live = Vec::new();
            // More than one page per class so `avail_head` has several entries.
            let capacity = (PAGE_SIZE - page_data_off(idx)) / size;
            for _ in 0..(capacity * 2 + 3) {
                // SAFETY: `idx` serves this layout.
                let p = unsafe { super::alloc(layout, idx as u8) };
                assert!(!p.is_null(), "alloc failed class {idx}");
                live.push(p);
            }
            // Live blocks must be reflected as in_use, not free.
            crate::classical::invariants::check_class(idx);
            for p in live {
                // SAFETY: allocated above with this layout.
                unsafe { super::dealloc(p, layout) };
            }
            // Everything returned: accounting must still be exact.
            crate::classical::invariants::check_class(idx);
        }
        crate::classical::invariants::check_all();
    }

    /// Returns that overflow the thread cache (forcing `flush_slow`, chain
    /// pushes into CENTRAL, and page reclamation) must keep every invariant.
    #[test]
    fn invariants_hold_through_overflow_and_reclaim() {
        let _g = locked();
        let idx = 3usize; // 64 B
        let size = class_size(idx);
        let layout = Layout::from_size_align(size, 16).unwrap();
        // Far more than `CAPS[c]` so the bin overflows repeatedly.
        let cap = CAPS[idx] as usize;
        for _ in 0..8 {
            let mut live = Vec::new();
            for _ in 0..(cap * 3) {
                // SAFETY: matching dealloc below.
                let p = unsafe { super::alloc(layout, idx as u8) };
                assert!(!p.is_null());
                live.push(p);
            }
            for p in live.drain(..) {
                // SAFETY: allocated above.
                unsafe { super::dealloc(p, layout) };
            }
        }
        crate::classical::invariants::check_class(idx);
        crate::classical::invariants::check_all();
    }

    /// Transfer-ring handoff between threads must leave pages fully accounted.
    #[test]
    fn invariants_hold_after_cross_thread_transfer() {
        let _g = locked();
        let idx = 5usize; // 96 B
        let size = class_size(idx);
        let layout = Layout::from_size_align(size, 16).unwrap();
        let mut addrs = Vec::new();
        for _ in 0..400 {
            // SAFETY: matching dealloc on the other thread.
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null());
            addrs.push(p as usize);
        }
        std::thread::scope(|s| {
            s.spawn(move || {
                for a in addrs {
                    // SAFETY: allocated above with this layout.
                    unsafe { super::dealloc(a as *mut u8, layout) };
                }
            });
        });
        // The freeing thread's cache is drained on exit; whatever is left must
        // still satisfy the identities.
        crate::classical::invariants::check_class(idx);
        crate::classical::invariants::check_all();
    }

    /// Cross-thread frees that overflow the freeing thread's cache push whole
    /// chains into the lock-free TRANSFER rings. Once both threads are joined
    /// the rings are quiescent, so the auditor's ring checks must pass with
    /// non-empty shards (i.e. the ring path is really exercised).
    #[test]
    fn transfer_rings_pass_auditor_when_populated() {
        let _g = locked();
        let idx = 5usize; // 96 B: several chains fit in the 4 shards
        let size = class_size(idx);
        let layout = Layout::from_size_align(size, 16).unwrap();
        // Drain chains parked by earlier tests so this test's ring accounting
        // is deterministic (the unit-test binary never installs yimalloc as
        // the global allocator, so no other thread touches these rings while
        // `TEST_LOCK` is held).
        // SAFETY: `transfer_pop` returns a 0-terminated `batch(c)` chain.
        while let Some(chain) = transfer_pop(idx, 0) {
            let mut unmap = 0usize;
            {
                let mut central = lock(&CENTRAL[idx].0);
                // SAFETY: chain blocks are free blocks of class `idx`.
                unsafe { return_blocks_to_pages(&mut central, chain, idx, &mut unmap) };
            }
            // SAFETY: pages queued by `return_blocks_to_pages` are empty.
            unsafe { unmap_pages(unmap) };
        }
        let parked = || -> isize {
            let mut n = 0isize;
            for shard in &TRANSFER[idx] {
                let h = shard.head.0.load(core::sync::atomic::Ordering::Acquire);
                let t = shard.tail.0.load(core::sync::atomic::Ordering::Acquire);
                n += t.wrapping_sub(h) as isize;
            }
            n
        };
        assert_eq!(parked(), 0, "test setup: transfer rings not drained");

        let count = batch(idx) * 5;
        let mut addrs = Vec::new();
        for _ in 0..count {
            // SAFETY: matching dealloc on the other thread.
            let p = unsafe { super::alloc(layout, idx as u8) };
            assert!(!p.is_null());
            addrs.push(p as usize);
        }
        std::thread::scope(|s| {
            s.spawn(move || {
                for a in addrs {
                    // SAFETY: allocated above with this layout.
                    unsafe { super::dealloc(a as *mut u8, layout) };
                }
            });
        });
        assert!(
            parked() > 0,
            "test setup: freeing thread never parked a chain in TRANSFER"
        );
        crate::classical::invariants::check_class(idx);
        crate::classical::invariants::check_all();
    }

    /// The auditor must reject a 2-node cycle spliced into `central.loose`,
    /// and the splice must be exactly reversible afterwards.
    #[test]
    fn loose_list_cycle_is_detected_and_reversible() {
        let _g = locked();
        let idx = 0usize; // 16 B: smallest walk cap (4 * batch + 64)
        let size = class_size(idx);
        let layout = Layout::from_size_align(size, 16).unwrap();
        // SAFETY: matching dealloc at the end of the test.
        let a = unsafe { super::alloc(layout, idx as u8) } as usize;
        // SAFETY: as above.
        let b = unsafe { super::alloc(layout, idx as u8) } as usize;
        assert!(a != 0 && b != 0 && a != b);
        let saved_loose = unsafe {
            let mut central = lock(&CENTRAL[idx].0);
            let saved = central.loose;
            // SAFETY: `a`/`b` are free-block-shaped (16-aligned) and owned by
            // this test; `central.loose` is protected by the lock.
            set_next(a, b);
            set_next(b, a);
            central.loose = a;
            saved
        };
        let caught = std::panic::catch_unwind(|| {
            crate::classical::invariants::check_class(idx);
        });
        assert!(caught.is_err(), "auditor missed a loose-list cycle");
        // Restore exactly: the auditor does not mutate, so `loose` is still `a`.
        unsafe {
            let mut central = lock(&CENTRAL[idx].0);
            if central.loose == a {
                central.loose = saved_loose;
            }
            set_next(a, 0);
            set_next(b, 0);
        }
        // The restored state must be clean again.
        crate::classical::invariants::check_class(idx);
        // SAFETY: both blocks were allocated above and are off any list now.
        unsafe {
            super::dealloc(a as *mut u8, layout);
            super::dealloc(b as *mut u8, layout);
        }
        crate::classical::invariants::check_class(idx);
    }

    /// `purge_central` must return the retained `empty_page` of every class to
    /// the OS, report exactly `PAGE_SIZE` per page, and be idempotent.
    #[test]
    fn purge_central_releases_only_retained_empty_pages() {
        let _g = locked();
        // Clear any pages retained by earlier tests so the byte accounting of
        // the next call is exactly one page.
        let _ = super::purge_central();
        for (c, slot) in CENTRAL.iter().enumerate() {
            let central = lock(&slot.0);
            assert_eq!(
                central.empty_page, 0,
                "purge left an empty page in class {c}"
            );
        }
        // Install a retained empty page exactly as `return_blocks_to_pages`
        // does for the last block of a page: reset, then store in `empty_page`.
        let idx = 3usize; // 64 B
        let layout = Layout::from_size_align(class_size(idx), 16).unwrap();
        // A live allocation of the same class must survive the purge. Take it
        // first: `empty_page` is clear for every class at this point, so this
        // cannot consume the page installed below.
        // SAFETY: `idx` serves this layout; matching dealloc below.
        let live = unsafe { super::alloc(layout, idx as u8) };
        assert!(!live.is_null());
        // That allocation can arm the thread cache and push a re-entrant
        // scratch block through `flush_slow`, which may retain a page on some
        // other class. Count those pages so the byte assertion stays exact.
        let others_retained: usize = (0..SMALL_CLASSES)
            .filter(|&c| c != idx)
            .filter(|&c| lock(&CENTRAL[c].0).empty_page != 0)
            .count();
        let base = new_page(idx).expect("OS page allocation failed");
        {
            let mut central = lock(&CENTRAL[idx].0);
            // SAFETY: `base` is a fresh, exclusively owned page of this class.
            unsafe { reset_page_empty(base) };
            central.empty_page = base;
        }

        assert_eq!(
            super::purge_central(),
            (others_retained + 1) * PAGE_SIZE,
            "purge must report one 64 KiB page per retained empty page"
        );
        assert_eq!(
            lock(&CENTRAL[idx].0).empty_page,
            0,
            "emptied page not cleared"
        );
        for (c, slot) in CENTRAL.iter().enumerate() {
            assert_eq!(lock(&slot.0).empty_page, 0, "class {c} not purged");
        }
        // Idempotent: nothing left to release.
        assert_eq!(super::purge_central(), 0);
        // Accounting and the allocator still work after the unmap.
        crate::classical::invariants::check_class(idx);
        // SAFETY: `live` was allocated above with this layout.
        unsafe { super::dealloc(live, layout) };
        crate::classical::invariants::check_all();
    }

    /// Regression for the purge-ordering defect: `purge()` must drain the
    /// central caches BEFORE advising the OS warm pools, so a page released by
    /// `purge_central` is advised by the `purge_warm_pools` stage of the SAME
    /// call instead of staying resident until the next `purge()`.
    ///
    /// Setup makes the retained-dirty path deterministic: a planted empty page
    /// (exactly what `return_blocks_to_pages` leaves behind) shares its 2 MiB
    /// segment with a second, still-allocated slice, so `os::free_small_page`
    /// cannot take its full-segment-unmap branch and must mark the slice warm
    /// dirty. The contract is then observable without reaching into `os`:
    ///
    /// * correct order: stage 3 advises that slice in the same call, so an
    ///   immediately following `purge()` releases nothing (`second == 0`);
    /// * old order: the slice is deposited after the advice, so the second
    ///   call releases at least one 64 KiB slice.
    ///
    /// The test is direct-VM only: the `System` backend has no warm pools.
    #[test]
    fn purge_settles_in_one_call_ordering_regression() {
        let _g = locked();
        if !crate::os::uses_direct_vm() {
            eprintln!("skipping: no warm pools on the System-backed path");
            return;
        }
        const SEG_MASK: usize = 2 * 1024 * 1024 - 1;
        // Settle every pool and central cache first.
        let _ = crate::purge();
        let c = 7usize; // 128 B class

        // 1) Take two slices from the pool. The second allocation is served
        //    from the pool's `avail_hint` (the just-activated segment), so the
        //    pair shares a segment deterministically: the segment cannot be
        //    emptied by freeing either one alone.
        let page = new_page(c).expect("OS page allocation failed");
        let seg = page & !SEG_MASK;
        let live = crate::os::alloc_small_page();
        assert!(!live.is_null(), "second slice allocation failed");
        assert_eq!(
            (live as usize) & !SEG_MASK,
            seg,
            "test setup: second slice did not land in the planted page's segment"
        );
        assert_ne!(
            live as usize & !(PAGE_SIZE - 1),
            page,
            "test setup: same slice twice"
        );
        // 2) Plant an empty page exactly as `return_blocks_to_pages` does.
        {
            let mut central = lock(&CENTRAL[c].0);
            assert_eq!(
                central.empty_page, 0,
                "test setup: empty_page already retained"
            );
            // SAFETY: fresh, exclusively owned page of this class.
            unsafe { reset_page_empty(page) };
            central.empty_page = page;
        }
        // 3) One purge must reclaim both the unmapped page and the warm slice
        //    it becomes; a second purge has nothing left to do.
        let first = crate::purge();
        assert!(
            first >= PAGE_SIZE,
            "purge() reported {first} bytes, expected at least the planted page"
        );
        let second = crate::purge();
        assert_eq!(
            second, 0,
            "purge() did not settle in one call: {second} bytes were only released by the \
             next call, i.e. a page freed by purge_central landed in the warm pool after \
             the advice stage ran (purge_central must run before purge_warm_pools)"
        );
        // Cleanup: release the extra slice; whatever retention policy the pool
        // applies afterwards is not under test.
        // SAFETY: `live` is an unused slice obtained from `alloc_small_page`.
        unsafe { crate::os::free_small_page(live) };
        let _ = crate::purge();
    }

    /// A2 regression: `purge()` must release the global large-bin cache
    /// (`LARGE_BINS_ARR`), not just the segment pools. Freed 64 KiB blocks
    /// overflow this thread's 8-slot large cache (8 blocks retained there by
    /// design) and land in the global bins; without the `purge_large_bins`
    /// stage they would stay resident forever. Direct-VM only.
    // Hardening routes large blocks to standalone mmap/munmap, so the global
    // large-bin cache is never populated (same reason this test skips on the
    // System-backed path).
    #[cfg(not(feature = "hardening"))]
    #[test]
    fn purge_releases_global_large_bins() {
        let _g = locked();
        if !crate::os::uses_direct_vm() {
            eprintln!("skipping: no large bins on the System-backed path");
            return;
        }
        // Settle first so the measurement below is attributable.
        let _ = crate::purge();
        const BLOCK: usize = 64 * 1024;
        const N: usize = 16; // 8 fill the TLS slots, the rest must reach the bins
        let mut ptrs = Vec::with_capacity(N);
        for _ in 0..N {
            let p = crate::benchmark_alloc(BLOCK, 16);
            assert!(!p.is_null(), "large allocation failed");
            ptrs.push(p);
        }
        for p in ptrs {
            // SAFETY: paired with `benchmark_alloc(BLOCK, 16)` above.
            unsafe { crate::benchmark_dealloc(p, BLOCK, 16) };
        }
        // The evicted blocks sit in `LARGE_BINS_ARR`; one purge must get
        // them back to the OS (bin release + same-call warm-pool advice).
        let first = crate::purge();
        assert!(
            first >= (N - 8) * BLOCK,
            "purge() returned {first} bytes: the {N} freed 64 KiB blocks were not \
             released (expected at least {} from the large-bin stage)",
            (N - 8) * BLOCK
        );
        // The allocator keeps working afterwards and the bins stay drained of
        // this test's blocks.
        let p = crate::benchmark_alloc(BLOCK, 16);
        assert!(!p.is_null());
        // SAFETY: paired with the allocation just above.
        unsafe { crate::benchmark_dealloc(p, BLOCK, 16) };
        let _ = crate::purge();
        crate::classical::invariants::check_all();
    }

    #[test]
    fn round_trip_every_small_class_and_natural_alignment() {
        let _g = locked();
        for idx in 0..SMALL_CLASSES {
            let size = class_size(idx);
            let nat = class_align(idx);
            let mut align = 1;
            while align <= nat {
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: idx serves this layout; matching dealloc below.
                let p = unsafe { super::alloc(layout, idx as u8) };
                assert!(!p.is_null(), "alloc idx={idx} align={align}");
                assert_eq!((p as usize) % nat, 0, "idx={idx} not naturally aligned");
                // SAFETY: block has >= size writable bytes.
                unsafe { std::ptr::write_bytes(p, 0x5a, size) };
                // SAFETY: pointer allocated above with this layout.
                unsafe { super::dealloc(p, layout) };
                align *= 2;
            }
        }
    }

    #[test]
    fn cross_thread_free_while_owner_keeps_allocating() {
        let _g = locked();
        let layout = Layout::from_size_align(48, 16).unwrap();
        let c = crate::class::size_class(48).unwrap();
        let mut addrs = Vec::new();
        for _ in 0..300 {
            // SAFETY: matching dealloc in the spawned thread.
            let p = unsafe { super::alloc(layout, c) };
            assert!(!p.is_null());
            addrs.push(p as usize);
        }
        std::thread::scope(|s| {
            s.spawn(move || {
                for a in addrs {
                    // SAFETY: allocated above with this layout.
                    unsafe { super::dealloc(a as *mut u8, layout) };
                }
            });
            s.spawn(move || {
                let mut mine = Vec::new();
                for i in 0..3000u64 {
                    // SAFETY: matching dealloc below.
                    let p = unsafe { super::alloc(layout, c) };
                    assert!(!p.is_null());
                    // SAFETY: 48 writable bytes; tag beyond the link words.
                    unsafe { (p.add(16) as *mut u64).write(i) };
                    mine.push((p as usize, i));
                }
                for (a, i) in mine {
                    // SAFETY: tag written above.
                    assert_eq!(unsafe { ((a + 16) as *const u64).read() }, i);
                    // SAFETY: allocated above.
                    unsafe { super::dealloc(a as *mut u8, layout) };
                }
            });
        });
    }

    #[test]
    fn churn_with_overlap_detection() {
        let _g = locked();
        let mut rng = Lcg(0x636c_6173_73ad_1234);
        let mut live: Vec<(*mut u8, Layout, u64)> = Vec::new();
        let mut addresses: HashSet<usize> = HashSet::new();
        let mut tag = 1u64;
        let ops = if cfg!(miri) { 2_000 } else { 20_000 };
        for _ in 0..ops {
            if rng.below(100) < 55 || live.is_empty() {
                let idx = rng.below(SMALL_CLASSES);
                let size = class_size(idx);
                let layout = Layout::from_size_align(size, 16).unwrap();
                // SAFETY: matching dealloc during this test.
                let p = unsafe { super::alloc(layout, idx as u8) };
                assert!(!p.is_null());
                assert!(addresses.insert(p as usize), "overlapping block");
                let t = tag;
                tag += 1;
                // SAFETY: block >= 16 bytes; tag at offset 8.
                unsafe { core::ptr::write(p.add(8) as *mut u64, t) };
                live.push((p, layout, t));
            } else {
                let pos = rng.below(live.len());
                let (p, layout, t) = live.swap_remove(pos);
                // SAFETY: block allocated above.
                let read = unsafe { core::ptr::read(p.add(8) as *const u64) };
                assert_eq!(read, t, "tag corruption");
                assert!(addresses.remove(&(p as usize)));
                // SAFETY: matching dealloc.
                unsafe { super::dealloc(p, layout) };
            }
        }
        for (p, layout, _) in live.drain(..) {
            // SAFETY: matching dealloc.
            unsafe { super::dealloc(p, layout) };
        }
    }

    // Under `hardening-quarantine`, 1-in-4 sampled frees are deliberately held
    // out of tcache/pages, so page-reuse timing differs by design (covered by
    // `tests/quarantine.rs` and the RSS tests).
    #[cfg(not(feature = "hardening-quarantine"))]
    #[test]
    fn warm_churn_reuses_pages() {
        let _g = locked();
        let layout = Layout::from_size_align(128, 16).unwrap();
        let warm = unsafe { super::alloc(layout, 7) };
        unsafe { super::dealloc(warm, layout) };
        let pages = test_page_count();
        for _ in 0..10_000 {
            // SAFETY: balanced alloc/dealloc.
            let p = unsafe { super::alloc(layout, 7) };
            assert!(!p.is_null());
            unsafe { super::dealloc(p, layout) };
        }
        assert_eq!(test_page_count(), pages, "new page after warm churn");
    }

    /// Thread churn must not leak thread caches (exit guard across platforms).
    #[test]
    fn exited_threads_return_their_caches() {
        let _g = locked();
        let layout = Layout::from_size_align(256, 16).unwrap();
        let c = crate::class::size_class(256).unwrap();
        let run = || {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                for _ in 0..100 {
                    // SAFETY: matching dealloc below.
                    v.push(unsafe { super::alloc(layout, c) } as usize);
                }
                for p in v {
                    // SAFETY: allocated above.
                    unsafe { super::dealloc(p as *mut u8, layout) };
                }
            })
            .join()
            .unwrap();
        };
        run();
        let pages = test_page_count();
        let rounds = if cfg!(miri) { 16 } else { 300 };
        for _ in 0..rounds {
            run();
        }
        assert!(test_page_count() <= pages + 2, "thread caches leaked");
    }

    /// Touch user TLS dropper *before* arming classical so LIFO TLS teardown
    /// drops GUARD first (setting `DEAD`) and then DROPPER allocates/frees uncached.
    #[test]
    fn tls_teardown_after_guard_drop_runs_uncached_without_leak() {
        let _g = locked();
        struct LateDropper;
        impl Drop for LateDropper {
            fn drop(&mut self) {
                let layout = Layout::from_size_align(128, 16).unwrap();
                let c = crate::class::size_class(128).unwrap();
                let tc = yimalloc_tc::with_tc(|t| unsafe { &*t });
                assert_eq!(tc.state, DEAD, "GUARD must drop before LateDropper");
                let p = unsafe { super::alloc(layout, c) };
                assert!(!p.is_null());
                unsafe { std::ptr::write_bytes(p, 0x5c, 128) };
                unsafe { super::dealloc(p, layout) };
                assert_eq!(tc.bins[usize::from(c)].head, 0);
            }
        }
        thread_local! {
            static LATE_DROPPER: LateDropper = const { LateDropper };
        }
        let run = || {
            std::thread::spawn(|| {
                LATE_DROPPER.with(|_| {});
                let layout = Layout::from_size_align(128, 16).unwrap();
                let c = crate::class::size_class(128).unwrap();
                let p = unsafe { super::alloc(layout, c) };
                assert!(!p.is_null());
                unsafe { super::dealloc(p, layout) };
            })
            .join()
            .unwrap();
        };
        run();
        let pages = test_page_count();
        let rounds = if cfg!(miri) { 12 } else { 100 };
        for _ in 0..rounds {
            run();
        }
        assert!(test_page_count() <= pages + 1, "DEAD-path teardown leaked");
    }

    /// Very first classical allocation occurs inside a user TLS destructor.
    #[test]
    fn first_alloc_inside_tls_teardown_is_safe_and_does_not_leak() {
        let _g = locked();
        struct FirstAllocInDrop;
        impl Drop for FirstAllocInDrop {
            fn drop(&mut self) {
                let layout = Layout::from_size_align(256, 16).unwrap();
                let c = crate::class::size_class(256).unwrap();
                let p = unsafe { super::alloc(layout, c) };
                assert!(!p.is_null());
                unsafe { std::ptr::write_bytes(p, 0x33, 256) };
                unsafe { super::dealloc(p, layout) };
                // Also exercise large cache push during TLS teardown.
                let big_layout = Layout::from_size_align(64 * 1024, 16).unwrap();
                let big = unsafe { os::big_alloc(big_layout) };
                assert!(!big.is_null());
                if !large_cache_push(big, big_layout.size(), big_layout.align()) {
                    unsafe { os::big_dealloc(big, big_layout) };
                }
            }
        }
        thread_local! {
            static FIRST_DROPPER: FirstAllocInDrop = const { FirstAllocInDrop };
        }
        let run = || {
            std::thread::spawn(|| {
                FIRST_DROPPER.with(|_| {});
            })
            .join()
            .unwrap();
        };
        run();
        let pages = test_page_count();
        let rounds = if cfg!(miri) { 12 } else { 100 };
        for _ in 0..rounds {
            run();
        }
        assert!(
            test_page_count() <= pages + 1,
            "TLS-dtor first alloc leaked"
        );
    }

    #[cfg(any(debug_assertions, feature = "hardening-light"))]
    #[test]
    fn masks_match_arrays_through_churn_purge_trim_and_flush_coldest() {
        let _g = locked();
        // Default Yimalloc on this thread's `TC`.
        let yi = yimalloc_tc::with_tc(|t| t);
        let _ = unsafe { tcache_purge(yi) };
        for round in 0..200 {
            let mut live: Vec<(*mut u8, usize, usize)> = Vec::new();
            for i in 0..600usize {
                let c = (i * 7 + round * 13) % SMALL_CLASSES;
                let sz = class_size(c);
                // SAFETY: `c` is a valid class.
                let p = unsafe { alloc_small(sz, c) };
                assert!(!p.is_null());
                live.push((p, sz, c));
                if i % 11 == 0 {
                    // SAFETY: block allocated above with matching class.
                    unsafe { dealloc_small(p, sz, c) };
                    let _ = live.pop();
                }
                assert_mask_invariants(unsafe { &*yi });
            }
            for (p, sz, c) in live {
                // SAFETY: paired with alloc_small above.
                unsafe { dealloc_small(p, sz, c) };
            }
            assert_mask_invariants(unsafe { &*yi });
            let before = cached_bytes_of(unsafe { &*yi });
            if round % 3 == 0 {
                let released = unsafe { tcache_purge(yi) };
                assert_eq!(released, before);
                assert_eq!(cached_bytes_of(unsafe { &*yi }), 0);
                assert_eq!(unsafe { (*yi).state }, ARMED);
                assert_mask_invariants(unsafe { &*yi });
            } else if round % 3 == 1 {
                let target = before / 3;
                let freed = unsafe { tcache_trim(yi, target) };
                assert_eq!(freed, before - cached_bytes_of(unsafe { &*yi }));
                assert!(cached_bytes_of(unsafe { &*yi }) <= target);
                assert_eq!(unsafe { (*yi).state }, ARMED);
                assert_mask_invariants(unsafe { &*yi });
            } else {
                // Force budget enforcement via coldest flush directly.
                unsafe { flush_coldest(yi, usize::MAX) };
                assert_mask_invariants(unsafe { &*yi });
            }
        }
        // Large slot churn + purge (TLS large cache is disabled under hardening-light).
        if !cfg!(feature = "hardening-light") {
            for _ in 0..40 {
                let l = Layout::from_size_align(32 * 1024, 16).unwrap();
                // SAFETY: direct os big allocation pushed/freed in large cache.
                let p = unsafe { os::big_alloc_for::<crate::Yimalloc>(l) };
                assert!(!p.is_null());
                assert!(yimalloc_tc::with_tc(|t| large_cache_push_for(
                    t,
                    32 * 1024,
                    16,
                    p
                )));
                assert_mask_invariants(unsafe { &*yi });
            }
            assert!(cached_bytes_of(unsafe { &*yi }) > 0);
            assert_mask_invariants(unsafe { &*yi });
            let released = unsafe { tcache_purge(yi) };
            assert!(released > 0);
            assert_eq!(unsafe { (*yi).large_mask }, 0);
            assert_eq!(unsafe { (*yi).large_bytes }, 0);
        }
        assert_mask_invariants(unsafe { &*yi });
    }

    #[test]
    fn current_tc_tracks_last_armed_profile_and_never_panics() {
        std::thread::spawn(|| {
            // Startup residue could arm Yimalloc; drain and check fresh spawn
            // that only touches FudChartsFootprint.
            let fp_tc = escape_agent_tc::with_tc(|t| t);
            let _ = unsafe { tcache_purge(fp_tc) };
            // Touch EscapeAgent TC on this thread so `CURRENT_TC` becomes its TC.
            let p = unsafe {
                <crate::profiles::EscapeAgent as TcacheEngine>::tcache_alloc_small(
                    512,
                    crate::class::class_index(512),
                )
            };
            assert!(!p.is_null());
            unsafe {
                <crate::profiles::EscapeAgent as TcacheEngine>::tcache_dealloc_small(
                    p,
                    512,
                    crate::class::class_index(512),
                )
            };
            let cur = CURRENT_TC.with(|c| c.get());
            assert_eq!(cur, fp_tc);
            assert!(!cur.is_null());
            let c = crate::class::class_index(512);
            assert_eq!(
                cached_bytes_of(unsafe { &*cur }),
                <crate::profiles::EscapeAgent as TcacheEngine>::tcache_cached_bytes_current_thread(
                )
            );
            let released = unsafe { purge_current_thread_impl() };
            assert!(released > 0);
            assert_eq!(
                <crate::profiles::EscapeAgent as TcacheEngine>::tcache_cached_bytes_current_thread(
                ),
                0
            );
            // EscapeAgent's TC stays ARMED; its bins are disarmed cleanly.
            assert_eq!(unsafe { (*cur).state }, ARMED);
            assert_mask_invariants(unsafe { &*cur });
            let _ = c;
        })
        .join()
        .unwrap();
    }

    // `stride_div`/`STRIDE_RECIP`/`build_stride_recips` only exist under this
    // predicate (see their definitions), so the exhaustive cross-check must be
    // gated identically — otherwise release/bench builds (debug_assertions OFF,
    // no features) fail to compile this test target with E0425.
    #[cfg(any(debug_assertions, feature = "hardening-light", feature = "c-abi"))]
    #[test]
    fn stride_recip_matches_division_exhaustively() {
        let step = if cfg!(miri) { 131 } else { 1 };
        for c in 0..SMALL_CLASSES {
            let stride = class_size(c);
            let max_off = PAGE_SIZE - page_data_off(c);
            for off in (0..max_off).step_by(step) {
                let got = stride_div(c, off);
                assert_eq!(
                    got,
                    off / stride,
                    "stride_div mismatch for class {c} (stride {stride}) at off {off}"
                );
            }
        }
    }

    #[cfg(feature = "hardening-light")]
    #[test]
    fn rekey_hardening_cookie_preserves_freelist_decoding() {
        #[repr(align(16))]
        struct AlignedBuf([u8; 512]);
        let mut nodes = [0usize; 8];
        let mut buf = AlignedBuf([0u8; 512]);
        let base = buf.0.as_mut_ptr() as usize;
        let old_cookie = 0x1234_5678_9ABC_DEF1usize;
        let new_cookie = 0xFEDC_BA98_7654_3211usize;
        for (i, slot) in nodes.iter_mut().enumerate() {
            *slot = base + i * 32;
        }
        unsafe {
            for (i, &node) in nodes.iter().enumerate() {
                let next = if i + 1 < nodes.len() { nodes[i + 1] } else { 0 };
                let stored = if next == 0 {
                    0
                } else {
                    next ^ mix_mask_with(node, 0, old_cookie)
                };
                *(node as *mut usize) = stored;
            }
            rekey_next_list(nodes[0], old_cookie, new_cookie);
            let mut cur = nodes[0];
            for &node in &nodes {
                assert_eq!(cur, node);
                let raw = *(cur as *const usize);
                cur = if raw == 0 {
                    0
                } else {
                    raw ^ mix_mask_with(cur, 0, new_cookie)
                };
            }
            assert_eq!(cur, 0);
        }
    }
}
