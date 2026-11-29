//! Classical allocator: size-classed thread caches over 64 KiB pages.
//!
//! Small 64 KiB pages and large-object backing come from `crate::os` (direct
//! Linux `mmap` / `madvise` / `mremap` segment pools on `x86_64` and `aarch64`,
//! falling back to `std::alloc::System` elsewhere or under `system-backing`).
//!
//! * **Pages.** 64 KiB, 64 KiB-aligned. Bytes `0..16` at the page base hold an
//!   immutable header (`PageHdr`) written before publication; bytes `16..` hold
//!   central-only mutable metadata (`PageMeta`) protected by `CENTRAL[c]` (no
//!   `&mut` to the immutable header ever exists). Blocks start at
//!   `data_off = align_up(size_of::<PageFull>(), class_align(c))` and are
//!   `class_size(c)` apart, so every block is aligned to the class's natural
//!   alignment on both 32-bit and 64-bit targets.
//! * **Thread cache.** Two-list per-class LIFO cache (`head` up to `batch(c)`,
//!   plus a small retained `spare` list for O(1) batch transfer/flush), plus
//!   an 8-slot large-block reuse cache (`<= 256 KiB`, disabled under
//!   `hardening`). A per-thread byte budget (`TCACHE_BIN_BUDGET`, enforced on
//!   the dealloc/refill slow paths only) bounds the bins+spares retention of a live
//!   thread; `purge()` still cannot reach per-thread state.
//!   The alloc/free hit paths touch only thread-local memory: no atomics, no
//!   locks, no page-header load, no division.
//! * **Transfer & reclamation.** A 4-shard lock-free Vyukov bounded MPMC ring
//!   handles cross-thread batch handoff before falling back to `CENTRAL[c]`.
//!   Excess blocks return to their owning 64 KiB pages under `CENTRAL[c]`, and
//!   empty pages (`in_use == 0`, beyond one hysteresis page per class) are
//!   returned to `os::free_small_page` *after* releasing `CENTRAL[c]`.
//! * **Thread exit.** A TLS exit guard drains the thread cache and large-block
//!   cache when the thread exits; if TLS teardown is already past guard
//!   registration, the thread falls back to uncached mode (`DEAD`).

use crate::class::{class_align, class_size};
use crate::os;
use crate::stats;
use crate::sync::{ForkMutex, ForkMutexGuard};
use core::cell::UnsafeCell;
use std::alloc::Layout;
use std::thread_local;

pub(crate) const PAGE_SIZE: usize = 64 * 1024;
const MAGIC: u32 = 0x5949_4D50; // "YIMP"

/// Classes served here: indices `0..SMALL_CLASSES` cover 16 ..= 16384 bytes.
pub(crate) const SMALL_CLASSES: usize = 80;
const _: () = assert!(class_size(SMALL_CLASSES - 1) == crate::BIG_MAX);
const _: () = assert!(class_align(SMALL_CLASSES - 1) < PAGE_SIZE);

/// Max chains kept directly on `central.chains` for O(1) multi-thread handoff:
/// ~64 KiB of blocks per class (clamped to 4..=64 chains) so producer-consumer
/// bursts stay O(1) while idle memory stays tightly bounded for page reclaim.
const fn max_chains_of(c: usize) -> usize {
    let bytes_per_chain = (cap_of(c) as usize / 2) * class_size(c);
    let mut n = 65536 / bytes_per_chain;
    if n > 64 {
        n = 64;
    }
    if n < 4 {
        n = 4;
    }
    n
}

const fn build_max_chains() -> [usize; SMALL_CLASSES] {
    let mut out = [0usize; SMALL_CLASSES];
    let mut c = 0;
    while c < SMALL_CLASSES {
        out[c] = max_chains_of(c);
        c += 1;
    }
    out
}

static MAX_CHAINS: [usize; SMALL_CLASSES] = build_max_chains();

/// Per-thread large-block cache parameters.
///
/// `TCACHE_LARGE_BUDGET` is a hard per-thread retention cap: a free whose size
/// does not fit under it is handed to `os::big_dealloc` instead of being cached,
/// so live threads cannot accumulate megabytes of large-object garbage. It is
/// deliberately far below the historical 4 MiB: the budget exists to bound idle
/// RSS, not to maximise reuse hit rate.
const LARGE_SLOTS: usize = 8;
const TCACHE_LARGE_BUDGET: usize = 256 * 1024;

/// Total per-thread byte budget for cached small blocks (`bins` + `spares`).
///
/// Enforced on the slow paths only (see [`flush_coldest`]); the hot
/// alloc/free path only maintains [`Tcache::cached_bytes`] with one add/sub.
const TCACHE_BIN_BUDGET: usize = 256 * 1024;

/// Per-class thread-cache cap: ~16 KiB of blocks, clamped to 4..=128 blocks.
const fn cap_of(c: usize) -> u32 {
    let mut n = 16384 / class_size(c);
    if n > 128 {
        n = 128;
    }
    if n < 4 {
        n = 4;
    }
    n as u32
}

const fn build_caps() -> [u32; SMALL_CLASSES] {
    let mut caps = [0u32; SMALL_CLASSES];
    let mut c = 0;
    while c < SMALL_CLASSES {
        caps[c] = cap_of(c);
        c += 1;
    }
    caps
}

static CAPS: [u32; SMALL_CLASSES] = build_caps();

#[inline]
fn batch(c: usize) -> usize {
    (CAPS[c] / 2) as usize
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
    #[cfg(feature = "hardening")]
    alloc_bits: [core::sync::atomic::AtomicU64; 64],
}

const _: () = assert!(core::mem::size_of::<PageHdr>() == 16);
const _: () = assert!(core::mem::offset_of!(PageFull, meta) == 16);

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

const fn page_data_off(c: usize) -> usize {
    align_up(core::mem::size_of::<PageFull>(), class_align(c))
}

const _: () = {
    let mut c = 0;
    while c < SMALL_CLASSES {
        let off = page_data_off(c);
        assert!(off >= core::mem::size_of::<PageFull>());
        assert!(off % class_align(c) == 0);
        let cap = (PAGE_SIZE - off) / class_size(c);
        assert!(cap >= 1 && cap <= 4096);
        c += 1;
    }
};

// ---------------------------------------------------------------- raw links

#[cfg(feature = "hardening")]
static HARDENING_COOKIE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "hardening")]
#[cold]
fn init_hardening_cookie() -> usize {
    let stack_probe = 0usize;
    // Kernel CSPRNG entropy when available (Linux direct-VM builds). Without it
    // (non-Linux, Miri, `system-backing`, pre-3.17 kernels, seccomp-filtered
    // getrandom) fall back to address mixing, which is weaker but still
    // process-specific.
    let seed = crate::os::random_seed().unwrap_or(0) as usize;
    #[cfg(target_pointer_width = "64")]
    let cookie = {
        let s = seed
            ^ (&stack_probe as *const usize as usize)
            ^ (&CENTRAL as *const _ as usize)
            ^ 0x9E37_79B9_7F4A_7C15usize;
        let mut z = s.wrapping_mul(0xBF58_476D_1CE4_E5B9usize);
        z = (z ^ (z >> 30)).wrapping_mul(0x94D0_49BB_1331_11EBusize);
        (z ^ (z >> 31)) | 0xA5A5_0001_0001_0001usize
    };
    #[cfg(not(target_pointer_width = "64"))]
    let cookie = {
        let s = seed
            ^ (&stack_probe as *const usize as usize)
            ^ (&CENTRAL as *const _ as usize)
            ^ 0x9E37_79B9usize;
        let mut z = s.wrapping_mul(0x85EB_CA6Busize);
        z = (z ^ (z >> 13)).wrapping_mul(0xC2B2_AE35usize);
        (z ^ (z >> 16)) | 0xA5A5_0001usize
    };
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

#[cfg(feature = "hardening")]
#[inline(always)]
fn hardening_cookie() -> usize {
    let c = HARDENING_COOKIE.load(core::sync::atomic::Ordering::Acquire);
    if c != 0 {
        c
    } else {
        init_hardening_cookie()
    }
}

/// Odd multiplier used by [`mix_mask`]: invertible modulo the word width, so
/// `(next ^ mask) ^ mask == next` always holds. 32-bit targets use the
/// analogous 32-bit constants from the cookie mixer above.
#[cfg(feature = "hardening")]
#[cfg(target_pointer_width = "64")]
const MIX_MUL: usize = 0xBF58_476D_1CE4_E5B9;
#[cfg(feature = "hardening")]
#[cfg(not(target_pointer_width = "64"))]
const MIX_MUL: usize = 0x85EB_CA6B;

/// Salt selecting the transfer-chain link domain in [`mix_mask`].
#[cfg(feature = "hardening")]
#[cfg(target_pointer_width = "64")]
const CHAIN_SALT: usize = 0x9E37_79B9_7F4A_7C15;
#[cfg(feature = "hardening")]
#[cfg(not(target_pointer_width = "64"))]
const CHAIN_SALT: usize = 0x9E37_79B9;

/// One link-mask mixer; `salt` separates the `next` word-0 and `chain` word-1
/// link domains.
#[cfg(feature = "hardening")]
#[inline(always)]
fn mix_mask(block: usize, salt: usize) -> usize {
    // Blocks are always 16-byte aligned ((next & 0xF) == 0), so the mask is the
    // only carrier of low-nibble entropy in an encoded link. The odd
    // multiplier is invertible modulo the word width, so `set`/`get` round-trip;
    // forcing low bit 1 makes the mask non-zero and guarantees
    // `(next ^ mask) != 0` for every valid 16-byte-aligned `next` (its low bit
    // is 0, the mask's is 1), keeping `0` unambiguously reserved for list
    // termination.
    //
    // The two link domains use different salts, so the same block/value pair
    // encodes to different words in word 0 (`next_mask`) and word 1
    // (`chain_mask`). The previous `block ^ 0x10` trick collapsed both domains
    // onto one mask: `^ 0x10` only flips block bit 4, `>> 4` maps that to mask
    // bit 0, and `& !0xF` then cleared it.
    //
    // Domain separation is provable, not just statistical: equal masks would
    // need `((x ^ s1) * K) & !0xF == ((x ^ s2) * K) & !0xF`, hence
    // `(x ^ s1) * K == (x ^ s2) * K (mod 16)`, and since `K` is odd (invertible
    // mod 16) the XOR argument would have to satisfy `x ^ s1 == x ^ s2
    // (mod 16)`, i.e. `s1 == s2 (mod 16)`. The next salt is 0 while the chain
    // salt is 5 mod 16 (64-bit) / 9 mod 16 (32-bit), so the masks always differ.
    //
    // Address sensitivity: `b` and `b + 16` shift to `u` and `u + 1`, which
    // differ in low bits, so the products differ; they collide only if the
    // products agree in every bit >= 4. The low nibble of `v * K` is a bijection
    // of `v mod 16`, so this additionally requires `u ^ (u + 1) == 0 (mod 16)`,
    // i.e. `u == 15 (mod 16)`. For every other block the two masks differ
    // outright; the `u == 15 (mod 16)` case is covered by the unit tests below
    // rather than by a universal proof.
    //
    // Note: block bits 0..3 cannot influence the mask (`>> 4` drops them), but
    // bits 4..7 do influence it through the multiply.
    ((((block >> 4) ^ hardening_cookie() ^ salt).wrapping_mul(MIX_MUL)) & !0xF) | 1
}

#[cfg(feature = "hardening")]
#[inline(always)]
fn next_mask(block: usize) -> usize {
    mix_mask(block, 0)
}

#[cfg(feature = "hardening")]
#[inline(always)]
fn chain_mask(block: usize) -> usize {
    mix_mask(block, CHAIN_SALT)
}

#[inline(always)]
unsafe fn next_of(block: usize) -> usize {
    // SAFETY: caller guarantees `block` is a free block (>= 16 bytes, 16-aligned).
    let raw = unsafe { *(block as *const usize) };
    #[cfg(feature = "hardening")]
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
    #[cfg(not(feature = "hardening"))]
    {
        raw
    }
}

#[inline(always)]
unsafe fn set_next(block: usize, next: usize) {
    #[cfg(feature = "hardening")]
    let stored = if next == 0 {
        0
    } else {
        debug_assert_eq!(next & 0xF, 0);
        next ^ next_mask(block)
    };
    #[cfg(not(feature = "hardening"))]
    let stored = next;
    // SAFETY: as for `next_of`; the block is owned by the caller.
    unsafe { *(block as *mut usize) = stored }
}

#[inline(always)]
unsafe fn chain_link(block: usize) -> usize {
    // SAFETY: every class is >= 16 bytes, so word 1 is inside the block.
    let raw = unsafe { *((block + core::mem::size_of::<usize>()) as *const usize) };
    #[cfg(feature = "hardening")]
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
    #[cfg(not(feature = "hardening"))]
    {
        raw
    }
}

#[inline(always)]
unsafe fn set_chain_link(block: usize, next: usize) {
    #[cfg(feature = "hardening")]
    let stored = if next == 0 {
        0
    } else {
        debug_assert_eq!(next & 0xF, 0);
        next ^ chain_mask(block)
    };
    #[cfg(not(feature = "hardening"))]
    let stored = next;
    // SAFETY: as for `chain_link`.
    unsafe { *((block + core::mem::size_of::<usize>()) as *mut usize) = stored }
}

fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
    m.lock()
}

#[cfg(test)]
static PAGES_CARVED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

// ------------------------------------------------------------ central lists

struct Central {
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

#[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
pub(crate) unsafe fn atfork_child() {
    for slot in CENTRAL.iter().rev() {
        // SAFETY: resets lock word in single-threaded fork child.
        unsafe { slot.0.unlock_fork_child() };
    }
    reset_transfer_shards();
}

/// Reinitialise every transfer ring after `fork()`.
///
/// A producer preempted between its `tail` CAS and the `seq` publication leaves
/// a slot that no consumer will ever accept: the shard stays permanently
/// "empty" or "full" and the chains queued in it are unreachable. The child
/// owns the whole address space and no other thread exists, so rebuilding the
/// ring is race-free. Chains stranded in the ring are abandoned (bounded by one
/// chain per shard) but the shard itself becomes usable again.
fn reset_transfer_shards() {
    use core::sync::atomic::Ordering::Relaxed;
    for class in TRANSFER.iter() {
        for shard in class.iter() {
            shard.head.0.store(0, Relaxed);
            shard.tail.0.store(0, Relaxed);
            for (j, slot) in shard.slots.iter().enumerate() {
                slot.val.store(0, Relaxed);
                slot.seq.store(ring_slot_idx(j), Relaxed);
            }
        }
    }
}

/// Pointer to the mutable metadata at offset 16 (disjoint from `PageHdr` 0..16).
#[inline]
unsafe fn meta_ptr(base: usize) -> *mut PageMeta {
    (base + core::mem::size_of::<PageHdr>()) as *mut PageMeta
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
fn new_page(c: usize) -> Option<usize> {
    // SAFETY: returns a 64 KiB-aligned page base from `os::alloc_small_page`.
    let base_ptr = os::alloc_small_page();
    if base_ptr.is_null() {
        return None;
    }
    let base = base_ptr as usize;
    let stride = class_size(c);
    let data_off = page_data_off(c);
    let capacity = (PAGE_SIZE - data_off) / stride;
    debug_assert!(capacity >= 1);
    // SAFETY: fresh, exclusive, 64 KiB-aligned page.
    unsafe {
        core::ptr::write(
            base as *mut PageFull,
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
                #[cfg(feature = "hardening")]
                alloc_bits: [const { core::sync::atomic::AtomicU64::new(0) }; 64],
            },
        );
    }
    #[cfg(test)]
    PAGES_CARVED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    Some(base)
}

unsafe fn reset_page_empty(base: usize) {
    let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
    let p = unsafe { &mut *meta_ptr(base) };
    p.in_use = 0;
    p.bump = base + hdr.data_off as usize;
    p.free_list = 0;
}

/// Return a list of blocks (word-0 linked, 0-terminated) to their owning pages.
/// Caller holds `CENTRAL[c]` lock. Any excess empty pages are prepended to
/// `unmap_head` (linked via `PageMeta::next_avail`) so the caller can unmap
/// them via [`unmap_pages`] *after* releasing `CENTRAL[c]`.
unsafe fn return_blocks_to_pages(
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
        #[cfg(any(debug_assertions, feature = "hardening"))]
        {
            let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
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

/// Unmap empty pages collected by `return_blocks_to_pages` without holding `CENTRAL[c]`.
#[cold]
#[inline(never)]
unsafe fn unmap_pages(mut head: usize) {
    while head != 0 {
        // SAFETY: `head` is an empty page (`in_use == 0`) exclusively queued here.
        let next = unsafe { (*meta_ptr(head)).next_avail };
        // SAFETY: `in_use == 0`, unlinked from `avail_head` and `empty_page`.
        unsafe {
            core::ptr::addr_of_mut!((*(head as *mut PageHdr)).magic).write(0);
            os::free_small_page(head as *mut u8);
        }
        head = next;
    }
}

/// Release every retained `empty_page` back to the OS; returns bytes released.
///
/// Only `Central::empty_page` is drained. Those pages were reset by
/// [`reset_page_empty`] (so `in_use == 0`, `free_list == 0`, bump region empty)
/// and are referenced by no other structure: they are not on `avail_head`
/// (`in_avail == 0`), not in `central.chains` / `central.loose`, and never
/// reachable from a `TRANSFER` ring or a thread cache. They can therefore be
/// unmapped while other threads keep allocating. TRANSFER rings, central chains,
/// loose lists and per-thread caches are deliberately left untouched.
///
/// Classes are visited in ascending order (the same order `atfork_prepare`
/// takes them) and at most one `CENTRAL` lock is held at a time; the unmap runs
/// after the lock is released.
pub(crate) fn purge_central() -> usize {
    let mut freed = 0usize;
    for c in 0..SMALL_CLASSES {
        let page = {
            let mut central = lock(&CENTRAL[c].0);
            let page = central.empty_page;
            central.empty_page = 0;
            page
        };
        if page != 0 {
            // SAFETY: retained empty page, in_use == 0, linked into no other
            // structure; the sentinel magic write makes any stale block
            // reference fail its header check instead of touching poisoned VM.
            unsafe {
                core::ptr::addr_of_mut!((*(page as *mut PageHdr)).magic).write(0);
                os::free_small_page(page as *mut u8);
            }
            freed += PAGE_SIZE;
        }
    }
    freed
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
fn shard_hint(tc: &mut Tcache) -> usize {
    let h = tc.shard;
    if h != u8::MAX {
        h as usize
    } else {
        let assigned = NEXT_SHARD_HINT.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            & (TRANSFER_SHARDS - 1);
        tc.shard = assigned as u8;
        assigned
    }
}

/// Lock-free pop of one full `batch(c)` chain from a Vyukov MPMC transfer shard.
#[inline]
fn transfer_pop(c: usize, hint: usize) -> Option<usize> {
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let shards = &TRANSFER[c];
    for step in 0..TRANSFER_SHARDS {
        let shard = &shards[(hint + step) & (TRANSFER_SHARDS - 1)];
        let mut spins = 0u32;
        loop {
            let pos = shard.head.0.load(Relaxed);
            // SAFETY: `ring_slot_idx(pos) < TRANSFER_RING_CAP`.
            let slot = unsafe { shard.slots.get_unchecked(ring_slot_idx(pos)) };
            let seq = slot.seq.load(Acquire);
            let dif = (seq as isize).wrapping_sub((pos.wrapping_add(1)) as isize);
            if dif == 0 {
                if shard
                    .head
                    .0
                    .compare_exchange_weak(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                    .is_ok()
                {
                    let h = slot.val.load(Relaxed);
                    slot.seq.store(pos.wrapping_add(TRANSFER_RING_CAP), Release);
                    return Some(h);
                }
            } else if dif < 0 {
                break; // shard empty
            }
            spins += 1;
            if spins >= 4 {
                break;
            }
            core::hint::spin_loop();
        }
    }
    None
}

/// Lock-free push of one full `batch(c)` chain into a non-full transfer shard.
#[inline]
fn transfer_push(c: usize, hint: usize, chain: usize) -> bool {
    use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};
    let shards = &TRANSFER[c];
    let limit = (MAX_CHAINS[c] / TRANSFER_SHARDS).clamp(1, MAX_SHARD_CHAINS) as isize;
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
            if dif == 0 {
                if shard
                    .tail
                    .0
                    .compare_exchange_weak(pos, pos.wrapping_add(1), Relaxed, Relaxed)
                    .is_ok()
                {
                    slot.val.store(chain, Relaxed);
                    slot.seq.store(pos.wrapping_add(1), Release);
                    return true;
                }
            } else if dif < 0 {
                break; // shard physically full
            }
            spins += 1;
            if spins >= 4 {
                break;
            }
            core::hint::spin_loop();
        }
    }
    false
}

/// Fetch up to `want` blocks of class `c` as a 0-terminated list.
fn refill(c: usize, want: usize) -> (usize, usize) {
    let stride = class_size(c);
    let mut central = lock(&CENTRAL[c].0);

    // 1) A whole chain: O(1).
    if want == batch(c) && central.chains != 0 {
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
        debug_assert!((1..=batch(c)).contains(&need), "refill: bad split length");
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
                match new_page(c) {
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

// ------------------------------------------------------------- thread cache

#[derive(Clone, Copy)]
struct Bin {
    head: usize,
    /// Remaining push slots before calling `flush_slow` (`0` when `FRESH` or `DEAD`).
    space: u32,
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
    large: [LargeSlot; LARGE_SLOTS],
    large_bytes: usize,
    /// Σ over classes of `(blocks in bins[c] + blocks in spares[c]) * class_size(c)`.
    cached_bytes: usize,
    large_cursor: usize,
    state: u8,
    shard: u8,
}

thread_local! {
    static TC: UnsafeCell<Tcache> = const {
        UnsafeCell::new(Tcache {
            bins: [Bin { head: 0, space: 0 }; SMALL_CLASSES],
            spares: [0; SMALL_CLASSES],
            large: [LargeSlot::EMPTY; LARGE_SLOTS],
            large_bytes: 0,
            cached_bytes: 0,
            large_cursor: 0,
            state: FRESH,
            shard: u8::MAX,
        })
    };
}

#[inline(always)]
fn tcache() -> *mut Tcache {
    TC.with(UnsafeCell::get)
}

/// Bytes currently retained in this thread's classical caches (small bins +
/// spares + large-block slots); 0 when the cache is FRESH or DEAD. Panic-free
/// during TLS teardown (`try_with`).
pub(crate) fn cached_bytes_current_thread() -> usize {
    TC.try_with(|cell| {
        // SAFETY: reads this thread's own cache state only.
        let tc = unsafe { &*cell.get() };
        if tc.state == FRESH || tc.state == DEAD {
            0
        } else {
            tc.cached_bytes + tc.large_bytes
        }
    })
    .unwrap_or(0)
}

/// Number of blocks in a 0-terminated free chain.
///
/// # Safety
/// `head` is 0 or the head of a chain of free blocks of one class.
unsafe fn chain_blocks(mut head: usize) -> usize {
    let mut n = 0usize;
    while head != 0 {
        n += 1;
        // SAFETY: caller guarantees a well-formed free chain.
        head = unsafe { next_of(head) };
    }
    n
}

/// Account `blocks` newly cached blocks of class `c`.
#[inline(always)]
fn cache_add(tc: &mut Tcache, c: usize, blocks: usize) {
    if blocks != 0 {
        tc.cached_bytes += blocks * class_size(c);
    }
}

/// Account `blocks` blocks leaving the cache of class `c`.
///
/// # Safety
/// Caller must have removed exactly `blocks` blocks of class `c` from
/// `bins[c]`/`spares[c]`, so the counter cannot underflow.
#[inline(always)]
unsafe fn cache_sub(tc: &mut Tcache, c: usize, blocks: usize) {
    if blocks != 0 {
        let bytes = blocks * class_size(c);
        debug_assert!(
            tc.cached_bytes >= bytes,
            "tcache accounting underflow (class {c}, {blocks} blocks)"
        );
        tc.cached_bytes -= bytes;
    }
}

/// Try popping an exact-layout large block from this thread's large cache.
#[inline(always)]
pub(crate) fn large_cache_pop(size: usize, align: usize) -> Option<*mut u8> {
    if cfg!(feature = "hardening") {
        return None;
    }
    let tc = unsafe { &mut *tcache() };
    for slot in &mut tc.large {
        if slot.ptr != 0 && slot.size == size && slot.align == align {
            let p = slot.ptr as *mut u8;
            tc.large_bytes -= size;
            *slot = LargeSlot::EMPTY;
            return Some(p);
        }
    }
    None
}

/// Cold slow-path eviction for `large_cache_push` so the fast hit path avoids
/// allocating or zeroing a stack eviction buffer.
#[cold]
#[inline(never)]
fn large_cache_evict_and_push(t: *mut Tcache, ptr: *mut u8, size: usize, align: usize) -> bool {
    let mut evicted = [LargeSlot::EMPTY; LARGE_SLOTS];
    let mut n_evicted = 0usize;
    let stored = {
        let tc = unsafe { &mut *t };
        let mut empty_idx = None;
        for (i, slot) in tc.large.iter().enumerate() {
            if slot.ptr == 0 {
                empty_idx = Some(i);
                break;
            }
        }
        for _ in 0..LARGE_SLOTS {
            let idx = tc.large_cursor % LARGE_SLOTS;
            tc.large_cursor = tc.large_cursor.wrapping_add(1);
            let slot = tc.large[idx];
            if slot.ptr != 0 {
                tc.large[idx] = LargeSlot::EMPTY;
                tc.large_bytes -= slot.size;
                evicted[n_evicted] = slot;
                n_evicted += 1;
                if empty_idx.is_none() {
                    empty_idx = Some(idx);
                }
                if tc.large_bytes + size <= TCACHE_LARGE_BUDGET {
                    break;
                }
            }
        }
        if tc.large_bytes + size <= TCACHE_LARGE_BUDGET {
            if let Some(i) = empty_idx {
                tc.large[i] = LargeSlot {
                    ptr: ptr as usize,
                    size,
                    align,
                };
                tc.large_bytes += size;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    for slot in &evicted[..n_evicted] {
        if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
            // SAFETY: slot holds a live `os::big_alloc` allocation with this layout.
            unsafe { os::big_dealloc(slot.ptr as *mut u8, l) };
        }
    }
    stored
}

/// Try caching a freed large block; returns `true` if retained, `false` if caller must free.
#[inline(always)]
pub(crate) fn large_cache_push(ptr: *mut u8, size: usize, align: usize) -> bool {
    if cfg!(feature = "hardening") || size > TCACHE_LARGE_BUDGET {
        return false;
    }
    let t = tcache();
    if unsafe { (*t).state } == FRESH {
        unsafe { try_arm(t) };
    }
    let tc = unsafe { &mut *t };
    if tc.state == DEAD {
        return false;
    }
    if tc.large_bytes + size <= TCACHE_LARGE_BUDGET {
        for slot in &mut tc.large {
            if slot.ptr == 0 {
                *slot = LargeSlot {
                    ptr: ptr as usize,
                    size,
                    align,
                };
                tc.large_bytes += size;
                return true;
            }
        }
    }
    large_cache_evict_and_push(t, ptr, size, align)
}

#[cfg(feature = "hardening")]
#[inline(always)]
unsafe fn hardening_alloc_bit(
    addr: usize,
    c: usize,
) -> (&'static core::sync::atomic::AtomicU64, u64) {
    let base = addr & !(PAGE_SIZE - 1);
    let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
    debug_assert_eq!(usize::from(hdr.class), c);
    let idx = (addr - base - hdr.data_off as usize) / hdr.stride as usize;
    let word_ptr = (base
        + core::mem::offset_of!(PageFull, alloc_bits)
        + (idx >> 6) * core::mem::size_of::<core::sync::atomic::AtomicU64>())
        as *const core::sync::atomic::AtomicU64;
    (unsafe { &*word_ptr }, 1u64 << (idx & 63))
}

#[inline(always)]
unsafe fn hardening_mark_alloc(addr: usize, c: usize) {
    #[cfg(feature = "hardening")]
    {
        let (word, bit) = unsafe { hardening_alloc_bit(addr, c) };
        let old = word.fetch_or(bit, core::sync::atomic::Ordering::Acquire);
        assert_eq!(
            old & bit,
            0,
            "yimalloc hardening: corrupted or aliased block allocation"
        );
    }
    #[cfg(not(feature = "hardening"))]
    {
        let _ = (addr, c);
    }
}

/// Allocate one block of class `c` (`size` is only used for statistics).
///
/// # Safety
/// `c < SMALL_CLASSES`.
#[inline(always)]
pub(crate) unsafe fn alloc_small(size: usize, c: usize) -> *mut u8 {
    debug_assert!(c < SMALL_CLASSES);
    let t = tcache();
    // SAFETY: `t` is this thread's cache; no other reference to it is live.
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    let head = bin.head;
    if head != 0 {
        // SAFETY: cached blocks are free and store their successor in word 0.
        bin.head = unsafe { next_of(head) };
        bin.space += 1;
        // SAFETY: one block of class `c` just left `bins[c]`.
        unsafe { cache_sub(tc, c, 1) };
        unsafe { hardening_mark_alloc(head, c) };
        stats::note_alloc(size);
        return head as *mut u8;
    }
    // SAFETY: same preconditions.
    unsafe { alloc_slow(t, size, c) }
}

/// Free a block of class `c` from any thread.
///
/// # Safety
/// `ptr` is a live block of class `c` produced by this module.
#[inline(always)]
pub(crate) unsafe fn dealloc_small(ptr: *mut u8, size: usize, c: usize) {
    debug_assert!(c < SMALL_CLASSES);
    #[cfg(any(debug_assertions, feature = "hardening"))]
    debug_check(ptr, c);
    #[cfg(feature = "hardening")]
    unsafe {
        let (word, bit) = hardening_alloc_bit(ptr as usize, c);
        let old = word.fetch_and(!bit, core::sync::atomic::Ordering::Release);
        assert_ne!(old & bit, 0, "yimalloc hardening: double-free");
        let bsize = class_size(c);
        if bsize > 16 {
            core::ptr::write_bytes(ptr.add(16), 0xDF, bsize - 16);
        }
    }
    let t = tcache();
    // SAFETY: see `alloc_small`. One `&mut Tcache` for both the bin update and
    // the byte accounting: no second TLS load / alias on the free fast path.
    let tc = unsafe { &mut *t };
    let bin = tc.bins.get_unchecked_mut(c);
    // Debug-only best-effort double-free detection: without `hardening` the
    // second free silently corrupts the free list (`in_use` underflows and the
    // page can be reclaimed while still in use). Walking at most one cache's
    // worth of links is cheap in debug builds and catches immediate and
    // non-consecutive frees on the same thread. `hardening` uses the exact
    // per-page bitmap instead, which also covers cross-thread frees.
    #[cfg(all(debug_assertions, not(feature = "hardening")))]
    {
        let mut node = bin.head;
        let mut steps = 0usize;
        let cap = CAPS[c] as usize;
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
    // SAFETY: the block is being freed; word 0 becomes our intrusive link.
    unsafe { set_next(ptr as usize, bin.head) };
    bin.head = ptr as usize;
    let (next_space, underflow) = bin.space.overflowing_sub(1);
    bin.space = next_space;
    cache_add(tc, c, 1);
    stats::note_dealloc(size);
    if underflow {
        unsafe { flush_slow(t, c) };
        // Budget enforcement lives only on this already-cold branch: a full bin
        // is the natural point to shed retained bytes, so the plain
        // push-and-return path never loads `cached_bytes`.
        if unsafe { (*t).cached_bytes } > TCACHE_BIN_BUDGET {
            unsafe { flush_coldest(t, c) };
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn alloc_slow(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    let p = unsafe { alloc_slow_inner(t, size, c) };
    if unsafe { (*t).cached_bytes } > TCACHE_BIN_BUDGET {
        unsafe { flush_coldest(t, c) };
    }
    p
}

#[cold]
#[inline(never)]
unsafe fn alloc_slow_inner(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    if unsafe { (*t).state } == FRESH {
        unsafe { try_arm(t) };
    }
    let tc = unsafe { &mut *t };
    let spare = tc.spares[c];
    if spare != 0 {
        tc.spares[c] = 0;
        let bin = &mut tc.bins[c];
        debug_assert!(bin.head == 0);
        // SAFETY: `spare` is a non-empty `batch(c)` list of free blocks.
        bin.head = unsafe { next_of(spare) };
        bin.space = 1;
        // SAFETY: the spare chain moved into `bins[c]`; one block is returned.
        unsafe { cache_sub(tc, c, 1) };
        unsafe { hardening_mark_alloc(spare, c) };
        stats::note_alloc(size);
        return spare as *mut u8;
    }
    let want = if tc.state == DEAD { 1 } else { batch(c) };
    debug_assert!(want == 1 || want == batch(c));
    if want == batch(c) {
        let hint = shard_hint(tc);
        if let Some(h) = transfer_pop(c, hint) {
            let bin = &mut tc.bins[c];
            debug_assert!(bin.head == 0);
            bin.head = unsafe { next_of(h) };
            bin.space = 1;
            // SAFETY: `h` was an external chain; all but the returned block stay
            // in `bins[c]`.
            let kept = unsafe { chain_blocks(h) } - 1;
            cache_add(tc, c, kept);
            unsafe { hardening_mark_alloc(h, c) };
            stats::note_alloc(size);
            return h as *mut u8;
        }
    }
    let (head, n) = refill(c, want);
    if head == 0 {
        return core::ptr::null_mut();
    }
    let bin = &mut tc.bins[c];
    debug_assert!(bin.head == 0);
    bin.head = unsafe { next_of(head) };
    bin.space = if tc.state == DEAD {
        0
    } else {
        (batch(c) - (n - 1)) as u32
    };
    // SAFETY: `refill` handed us `n` blocks, one is returned to the caller.
    cache_add(tc, c, n - 1);
    unsafe { hardening_mark_alloc(head, c) };
    stats::note_alloc(size);
    head as *mut u8
}

#[cold]
#[inline(never)]
unsafe fn flush_slow(t: *mut Tcache, c: usize) {
    if unsafe { (*t).state } == FRESH {
        // Detach the pending freed block before `try_arm`: `exit_guard::arm()`
        // may trigger re-entrant allocations/frees (e.g. glibc pthread_key /
        // `__cxa_thread_atexit_impl` calling `calloc(1, 32)` on the same class).
        let bin = unsafe { (*t).bins.get_unchecked_mut(c) };
        let pending = bin.head;
        bin.head = 0;
        bin.space = 0;
        unsafe { try_arm(t) };
        let tc = unsafe { &mut *t };
        if tc.state == ARMED {
            if pending != 0 {
                let bin = &mut tc.bins[c];
                unsafe { set_next(pending, bin.head) };
                bin.head = pending;
                bin.space = bin.space.wrapping_sub(1);
                if bin.space != u32::MAX {
                    return;
                }
            } else {
                return;
            }
        } else {
            if pending != 0 {
                unsafe { set_next(pending, 0) };
                // SAFETY: the pending block leaves the cache for a page.
                unsafe { cache_sub(tc, c, 1) };
                let mut unmap = 0usize;
                {
                    let mut central = lock(&CENTRAL[c].0);
                    unsafe { return_blocks_to_pages(&mut central, pending, c, &mut unmap) };
                }
                unsafe { unmap_pages(unmap) };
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
    let b = batch(c);
    let bin = &mut tc.bins[c];
    // O(1) split: keep the newly freed `bin.head` and detach the `b`-block tail.
    let keep_head = bin.head;
    let chain = unsafe { next_of(keep_head) };
    unsafe { set_next(keep_head, 0) };
    bin.head = keep_head;
    bin.space = (b - 1) as u32;

    if tc.spares[c] == 0 {
        tc.spares[c] = chain;
        return;
    }
    // Retain the fresher `chain` in `spares[c]` and flush the colder batch.
    let to_flush = tc.spares[c];
    tc.spares[c] = chain;
    // SAFETY: `to_flush` is a full `b`-block spare chain leaving the cache.
    unsafe { cache_sub(tc, c, b) };

    let hint = shard_hint(tc);
    if transfer_push(c, hint, to_flush) {
        return;
    }
    let mut unmap = 0usize;
    {
        let mut central = lock(&CENTRAL[c].0);
        // Keep central chain cache compact (<= 2 chains) so excess blocks return
        // directly to owning 64 KiB pages for prompt OS reclamation (`MADV_DONTNEED`),
        // while `TRANSFER` shards buffer multi-thread bursts.
        if central.num_chains < MAX_CHAINS[c].min(2) {
            // SAFETY: `to_flush` is a free block we own.
            unsafe { set_chain_link(to_flush, central.chains) };
            central.chains = to_flush;
            central.num_chains += 1;
        } else {
            // Central chain cache is full: return blocks directly to owning pages
            // so empty pages can be unmapped after dropping CENTRAL[c].
            unsafe { return_blocks_to_pages(&mut central, to_flush, c, &mut unmap) };
        }
    }
    unsafe { unmap_pages(unmap) };
}

/// Move every cached block of class `c` back to its owning page.
fn drain_bin_to_pages(tc: &mut Tcache, c: usize) {
    let head = tc.bins[c].head;
    let spare = tc.spares[c];
    tc.bins[c].head = 0;
    tc.bins[c].space = 0;
    tc.spares[c] = 0;
    if head == 0 && spare == 0 {
        return;
    }
    // SAFETY: both chains are well-formed free lists of class `c`.
    let blocks = unsafe { chain_blocks(head) + chain_blocks(spare) };
    // SAFETY: exactly those blocks left the cache.
    unsafe { cache_sub(tc, c, blocks) };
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
    unsafe { unmap_pages(unmap) };
}

/// Slow-path budget enforcement: flush the coldest (largest retained) class
/// other than `skip_class` to CENTRAL until `cached_bytes <= TCACHE_BIN_BUDGET`
/// or at most [`COLD_FLUSH_STEPS`] classes have been flushed. Bounded work.
///
/// # Safety
/// `t` is this thread's cache. Must not be called with `CENTRAL` locks held.
#[cold]
#[inline(never)]
unsafe fn flush_coldest(t: *mut Tcache, skip_class: usize) {
    const COLD_FLUSH_STEPS: usize = 8;
    let tc = unsafe { &mut *t };
    if tc.state != ARMED {
        // FRESH/DEAD threads stay bounded through `flush_slow`'s drain paths.
        return;
    }
    for _ in 0..COLD_FLUSH_STEPS {
        if tc.cached_bytes <= TCACHE_BIN_BUDGET {
            break;
        }
        // Pick the class retaining the most bytes (excluding `skip_class`).
        let mut best = usize::MAX;
        let mut best_bytes = 0usize;
        for c in 0..SMALL_CLASSES {
            if c == skip_class {
                continue;
            }
            let head = tc.bins[c].head;
            let spare = tc.spares[c];
            if head == 0 && spare == 0 {
                continue;
            }
            // SAFETY: both are well-formed free chains of class `c`.
            let blocks = unsafe { chain_blocks(head) + chain_blocks(spare) };
            let bytes = blocks * class_size(c);
            if bytes > best_bytes {
                best_bytes = bytes;
                best = c;
            }
        }
        if best == usize::MAX {
            break;
        }
        let c = best;
        let chain = if tc.bins[c].head != 0 {
            let h = tc.bins[c].head;
            tc.bins[c].head = 0;
            tc.bins[c].space = batch(c) as u32;
            h
        } else {
            let h = tc.spares[c];
            tc.spares[c] = 0;
            h
        };
        if chain == 0 {
            break;
        }
        // SAFETY: `chain` was just detached from this class's cache.
        let blocks = unsafe { chain_blocks(chain) };
        // SAFETY: exactly `blocks` blocks of class `c` left the cache.
        unsafe { cache_sub(tc, c, blocks) };
        // TRANSFER rings and the central chain cache consume whole
        // `batch(c)` chains; a partial bin must go straight back to pages.
        if blocks == batch(c) {
            let hint = shard_hint(tc);
            if transfer_push(c, hint, chain) {
                continue;
            }
        }
        let mut unmap = 0usize;
        {
            let mut central = lock(&CENTRAL[c].0);
            if blocks == batch(c) && central.num_chains < MAX_CHAINS[c].min(2) {
                // SAFETY: `chain` is a free chain we own.
                unsafe { set_chain_link(chain, central.chains) };
                central.chains = chain;
                central.num_chains += 1;
            } else {
                // SAFETY: same as `flush_slow`'s full-central path.
                unsafe { return_blocks_to_pages(&mut central, chain, c, &mut unmap) };
            }
        }
        unsafe { unmap_pages(unmap) };
    }
}

/// Test-only: verify the accounting identities of this thread's cache.
#[cfg(test)]
pub(crate) fn check_tcache_accounting() {
    let t = tcache();
    // SAFETY: current thread's cache; single-threaded test use.
    let tc = unsafe { &*t };
    assert!(tc.state == ARMED, "accounting check on a non-ARMED tcache");
    let mut bins_bytes = 0usize;
    for c in 0..SMALL_CLASSES {
        // SAFETY: chains are well-formed free lists.
        let blocks = unsafe { chain_blocks(tc.bins[c].head) + chain_blocks(tc.spares[c]) };
        bins_bytes += blocks * class_size(c);
    }
    assert_eq!(
        bins_bytes, tc.cached_bytes,
        "tcache cached_bytes does not match bins+spares"
    );
    let mut large_bytes = 0usize;
    for slot in &tc.large {
        large_bytes += slot.size;
    }
    assert_eq!(
        large_bytes, tc.large_bytes,
        "tcache large_bytes does not match large slots"
    );
}

/// Arm `tcache` before forming any `&mut Tcache` reference.
///
/// Marks `state = DEAD` first so any re-entrant allocation during TLS destructor
/// registration (on targets whose `std` uses heap-allocated TLS destructor lists)
/// runs uncached without re-entering `try_arm` or aliasing `&mut Tcache`.
unsafe fn try_arm(t: *mut Tcache) {
    // Mark DEAD first (as before): `pthread_atfork` may allocate internally, and
    // that re-entrant allocation must run uncached instead of re-entering here.
    unsafe { (*t).state = DEAD };
    // Register fork handlers before this thread can hold any allocator lock.
    // Cold: one relaxed load per process after the first slow path.
    crate::fork_support::maybe_install();
    if exit_guard::arm() {
        let tc = unsafe { &mut *t };
        for c in 0..SMALL_CLASSES {
            let b = batch(c) as u32;
            // Every bin is empty here, so the `else` arm `b - 1` is dead:
            // * a thread reaches FRESH with all bins empty, because every free
            //   into a FRESH bin underflows `space == 0` and `flush_slow`
            //   detaches that class's pending block before arming;
            // * the re-entrant allocations allowed while `state == DEAD` above
            //   (`maybe_install`, `exit_guard::arm`) either run the DEAD path
            //   (`refill(c, 1)`, so the bin keeps `next_of(head) == 0` and
            //   `space == 0`) or their frees drain through `flush_slow`'s DEAD
            //   branch (`drain_bin_to_pages`), which clears `head`/`space`;
            // * nothing ever restores `FRESH`, so no ARMED bin state can leak
            //   into this loop.
            // Kept as a conditional (rather than simplified to `b`) because the
            // expression is obviously correct for both states.
            debug_assert_eq!(
                tc.bins[c].head, 0,
                "classical try_arm: bin {c} not empty in FRESH state"
            );
            tc.bins[c].space = if tc.bins[c].head == 0 { b } else { b - 1 };
        }
        tc.state = ARMED;
    }
}

/// Called by the exit guard: drain small & large caches and run uncached from now on.
fn thread_exit() {
    let t = tcache();
    let large = {
        let tc = unsafe { &mut *t };
        tc.state = DEAD;
        for c in 0..SMALL_CLASSES {
            drain_bin_to_pages(tc, c);
        }
        debug_assert_eq!(tc.cached_bytes, 0, "tcache accounting leak at thread exit");
        tc.cached_bytes = 0;
        let saved = tc.large;
        tc.large = [LargeSlot::EMPTY; LARGE_SLOTS];
        tc.large_bytes = 0;
        saved
    };
    for slot in large {
        if slot.ptr != 0 {
            if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                unsafe { os::big_dealloc(slot.ptr as *mut u8, l) };
            }
        }
    }
}

mod exit_guard {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            super::thread_exit();
        }
    }
    std::thread_local! {
        static GUARD: Guard = const { Guard };
    }
    pub(super) fn arm() -> bool {
        GUARD.try_with(|_| {}).is_ok()
    }
}

#[cfg(any(debug_assertions, feature = "hardening"))]
fn debug_check(ptr: *mut u8, c: usize) {
    let addr = ptr as usize;
    let base = addr & !(PAGE_SIZE - 1);
    // SAFETY: a classical block lies in a page whose immutable header is at
    // the 64 KiB base; it is copied out without forming a reference.
    let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
    assert_eq!(hdr.magic, MAGIC, "classical dealloc of a foreign pointer");
    assert_eq!(
        usize::from(hdr.class),
        c,
        "classical dealloc with wrong class"
    );
    let (off, stride) = (hdr.data_off as usize, hdr.stride as usize);
    assert!(
        addr >= base + off && (addr - base - off) % stride == 0,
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
    let base = (ptr as usize) & !(PAGE_SIZE - 1);
    // SAFETY: `PageHdr` (bytes 0..16) is immutable for the page lifetime.
    let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
    if hdr.magic == MAGIC && usize::from(hdr.class) < SMALL_CLASSES {
        let c = usize::from(hdr.class);
        Some((hdr.stride as usize, class_align(c), c))
    } else {
        None
    }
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
        let data_off = unsafe { core::ptr::read(base as *const PageHdr) }.data_off as usize;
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
            let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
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
            let hdr = unsafe { core::ptr::read(cur as *const PageHdr) };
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
        for c in 0..SMALL_CLASSES {
            assert!(CAPS[c] >= 4 && CAPS[c] <= 128);
            assert!(batch(c) >= 2 && batch(c) < CAPS[c] as usize);
        }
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
    #[cfg(feature = "hardening")]
    fn test_blocks() -> Vec<usize> {
        let local = [0u8; 512];
        let base = local.as_ptr() as usize & !0xF;
        (0..16).map(|i| base + i * 16).collect()
    }

    /// `next_mask` and `chain_mask` must be domain separated on every block.
    #[cfg(feature = "hardening")]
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
    #[cfg(feature = "hardening")]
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
            for shard in 0..TRANSFER_SHARDS {
                let h = TRANSFER[idx][shard]
                    .head
                    .0
                    .load(core::sync::atomic::Ordering::Acquire);
                let t = TRANSFER[idx][shard]
                    .tail
                    .0
                    .load(core::sync::atomic::Ordering::Acquire);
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
        for c in 0..SMALL_CLASSES {
            let central = lock(&CENTRAL[c].0);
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
        for c in 0..SMALL_CLASSES {
            assert_eq!(lock(&CENTRAL[c].0).empty_page, 0, "class {c} not purged");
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
    /// (`LARGE_BINS_GLOBAL`), not just the segment pools. Freed 64 KiB blocks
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
        // The evicted blocks sit in `LARGE_BINS_GLOBAL`; one purge must get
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
        for _ in 0..20_000 {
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
                let tc = unsafe { &*tcache() };
                assert_eq!(tc.state, DEAD, "GUARD must drop before LateDropper");
                let p = unsafe { super::alloc(layout, c) };
                assert!(!p.is_null());
                unsafe { std::ptr::write_bytes(p, 0x5c, 128) };
                unsafe { super::dealloc(p, layout) };
                assert_eq!(unsafe { &*tcache() }.bins[usize::from(c)].head, 0);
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
}
