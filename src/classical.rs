//! Classical allocator: size-classed thread caches over 64 KiB pages.
//!
//! All backing memory comes from `std::alloc::System` explicitly (never the
//! free `alloc`/`dealloc` functions, which would recurse when this crate is
//! installed as the global allocator).
//!
//! * **Pages.** 64 KiB, 64 KiB-aligned, obtained from `System`. Bytes `0..16`
//!   at the page base hold an immutable header written before publication;
//!   bytes `16..` hold central-only mutable metadata protected by `CENTRAL[c]`
//!   (no `&mut` to the immutable header ever exists). Blocks start at
//!   `data_off >= class_align(c)` and are `class_size(c)` apart, so every block
//!   is aligned to the class's natural alignment.
//! * **Thread cache.** Per class an intrusive LIFO list with a byte-budgeted
//!   cap, plus a 4-slot large-block reuse cache (`<= 16 MiB`). The alloc/free
//!   hit paths touch only thread-local memory: no atomics, no locks, no
//!   page-header load, no division.
//! * **Reclamation.** Excess flushed chains and thread-exit drains return
//!   blocks to their owning 64 KiB pages under `CENTRAL[c]`. When a page's
//!   `in_use` count reaches 0 (zero live blocks and zero cached blocks in any
//!   tcache or central chain), excess empty pages are returned to `System`.
//! * **Thread exit.** On glibc Linux a TLS guard drains the thread cache and
//!   large-block cache when the thread exits.

use crate::class::{class_align, class_size};
use crate::stats;
use core::cell::UnsafeCell;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::{Mutex, MutexGuard, PoisonError};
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
const LARGE_SLOTS: usize = 16;
const MAX_LARGE_BYTES: usize = 16 * 1024 * 1024;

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
}

const _: () = assert!(core::mem::size_of::<PageHdr>() == 16);
const _: () = assert!(core::mem::offset_of!(PageFull, meta) == 16);

// ---------------------------------------------------------------- raw links

#[inline(always)]
unsafe fn next_of(block: usize) -> usize {
    // SAFETY: caller guarantees `block` is a free block (>= 16 bytes, 16-aligned).
    unsafe { *(block as *const usize) }
}

#[inline(always)]
unsafe fn set_next(block: usize, next: usize) {
    // SAFETY: as for `next_of`; the block is owned by the caller.
    unsafe { *(block as *mut usize) = next }
}

#[inline(always)]
unsafe fn chain_link(block: usize) -> usize {
    // SAFETY: every class is >= 16 bytes, so word 1 is inside the block.
    unsafe { *((block + 8) as *const usize) }
}

#[inline(always)]
unsafe fn set_chain_link(block: usize, next: usize) {
    // SAFETY: as for `chain_link`.
    unsafe { *((block + 8) as *mut usize) = next }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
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
struct Slot(Mutex<Central>);

#[allow(clippy::declare_interior_mutable_const)]
const SLOT_INIT: Slot = Slot(Mutex::new(Central {
    chains: 0,
    num_chains: 0,
    loose: 0,
    avail_head: 0,
    empty_page: 0,
}));

static CENTRAL: [Slot; SMALL_CLASSES] = [SLOT_INIT; SMALL_CLASSES];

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
    let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).ok()?;
    // SAFETY: non-empty power-of-two layout; System is explicit.
    let base_ptr = unsafe { System.alloc(layout) };
    if base_ptr.is_null() {
        return None;
    }
    let base = base_ptr as usize;
    let stride = class_size(c);
    let data_off = class_align(c).max(core::mem::size_of::<PageFull>());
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
/// Caller holds `CENTRAL[c]` lock. Any excess empty pages are returned to `System`.
unsafe fn return_blocks_to_pages(central: &mut Central, mut head: usize, c: usize) {
    let _ = c;
    let mut to_unmap: [usize; 16] = [0; 16];
    let mut unmap_n = 0usize;

    while head != 0 {
        let block = head;
        head = unsafe { next_of(block) };
        let base = block & !(PAGE_SIZE - 1);
        #[cfg(debug_assertions)]
        {
            let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
            debug_assert_eq!(hdr.magic, MAGIC);
            debug_assert_eq!(usize::from(hdr.class), c);
        }
        let p = unsafe { &mut *meta_ptr(base) };
        unsafe { set_next(block, p.free_list) };
        p.free_list = block;
        p.in_use -= 1;

        if p.in_use == 0 {
            unsafe { avail_remove(central, base) };
            if central.empty_page == 0 {
                unsafe { reset_page_empty(base) };
                central.empty_page = base;
            } else if unmap_n < to_unmap.len() {
                to_unmap[unmap_n] = base;
                unmap_n += 1;
            } else {
                // Buffer full: unmap immediately (still safe, 0 blocks live).
                if let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
                    unsafe { System.dealloc(base as *mut u8, layout) };
                }
            }
        } else if p.in_avail == 0 {
            unsafe { avail_push(central, base) };
        }
    }

    if unmap_n > 0 {
        if let Ok(layout) = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
            for &base in &to_unmap[..unmap_n] {
                // SAFETY: `in_use == 0` and unlinked from `avail_head` and `empty_page`.
                unsafe { System.dealloc(base as *mut u8, layout) };
            }
        }
    }
}

const TRANSFER_SHARDS: usize = 4;
const MAX_SHARD_CHAINS: usize = 8;

#[repr(C)]
struct TransferBag {
    head: usize,
    count: usize,
}

#[repr(align(64))]
struct TransferShard(Mutex<TransferBag>);

#[allow(clippy::declare_interior_mutable_const)]
const TRANSFER_INIT: TransferShard = TransferShard(Mutex::new(TransferBag { head: 0, count: 0 }));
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

/// Try popping one full `batch(c)` chain from the sharded transfer cache.
#[inline]
fn transfer_pop(c: usize, hint: usize) -> Option<usize> {
    let shards = &TRANSFER[c];
    for step in 0..TRANSFER_SHARDS {
        let idx = (hint + step) & (TRANSFER_SHARDS - 1);
        if let Ok(mut bag) = shards[idx].0.try_lock() {
            if bag.head != 0 {
                let h = bag.head;
                bag.head = unsafe { chain_link(h) };
                bag.count -= 1;
                return Some(h);
            }
        }
    }
    None
}

/// Try pushing one full `batch(c)` chain into a non-full transfer shard.
#[inline]
fn transfer_push(c: usize, hint: usize, chain: usize) -> bool {
    let shards = &TRANSFER[c];
    let limit = (MAX_CHAINS[c] / TRANSFER_SHARDS).max(MAX_SHARD_CHAINS);
    for step in 0..TRANSFER_SHARDS {
        let idx = (hint + step) & (TRANSFER_SHARDS - 1);
        if let Ok(mut bag) = shards[idx].0.try_lock() {
            if bag.count < limit {
                unsafe { set_chain_link(chain, bag.head) };
                bag.head = chain;
                bag.count += 1;
                return true;
            }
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

    // 3) Split a chain (only for partial requests, e.g. exiting threads).
    if central.chains != 0 {
        let h = central.chains;
        let need = want - n;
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

        // 4b) Carve from bump region.
        if n < want && p.bump < p.end {
            let k = (want - n).min((p.end - p.bump) / stride);
            let start = p.bump;
            p.bump += k * stride;
            p.in_use += k as u16;
            for i in 0..k {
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
    len: u32,
    cap: u32,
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
    large: [LargeSlot; LARGE_SLOTS],
    large_bytes: usize,
    large_cursor: usize,
    state: u8,
    shard: u8,
}

thread_local! {
    static TC: UnsafeCell<Tcache> = const {
        UnsafeCell::new(Tcache {
            bins: [Bin { head: 0, len: 0, cap: 0 }; SMALL_CLASSES],
            large: [LargeSlot::EMPTY; LARGE_SLOTS],
            large_bytes: 0,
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

/// Try popping an exact-layout large block from this thread's large cache.
#[inline]
pub(crate) fn large_cache_pop(size: usize, align: usize) -> Option<*mut u8> {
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

/// Try caching a freed large block; returns `true` if retained, `false` if caller must free.
#[inline]
pub(crate) fn large_cache_push(ptr: *mut u8, size: usize, align: usize) -> bool {
    if size > MAX_LARGE_BYTES {
        return false;
    }
    let tc = unsafe { &mut *tcache() };
    if tc.state == DEAD {
        return false;
    }
    if tc.state == FRESH {
        arm(tc);
    }
    // Free slots until we have room within MAX_LARGE_BYTES and an empty slot.
    let mut empty_idx = None;
    for (i, slot) in tc.large.iter().enumerate() {
        if slot.ptr == 0 {
            empty_idx = Some(i);
            break;
        }
    }
    if empty_idx.is_none() || tc.large_bytes + size > MAX_LARGE_BYTES {
        for _ in 0..LARGE_SLOTS {
            let idx = tc.large_cursor % LARGE_SLOTS;
            tc.large_cursor = tc.large_cursor.wrapping_add(1);
            let slot = tc.large[idx];
            if slot.ptr != 0 {
                tc.large[idx] = LargeSlot::EMPTY;
                tc.large_bytes -= slot.size;
                if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                    // SAFETY: slot holds a live System allocation with this layout.
                    unsafe { System.dealloc(slot.ptr as *mut u8, l) };
                }
                if empty_idx.is_none() {
                    empty_idx = Some(idx);
                }
                if tc.large_bytes + size <= MAX_LARGE_BYTES {
                    break;
                }
            }
        }
    }
    if tc.large_bytes + size <= MAX_LARGE_BYTES {
        if let Some(i) = empty_idx {
            tc.large[i] = LargeSlot {
                ptr: ptr as usize,
                size,
                align,
            };
            tc.large_bytes += size;
            return true;
        }
    }
    false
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
    let bin = unsafe { (*t).bins.get_unchecked_mut(c) };
    let head = bin.head;
    if head != 0 {
        // SAFETY: cached blocks are free and store their successor in word 0.
        bin.head = unsafe { next_of(head) };
        bin.len -= 1;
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
    #[cfg(debug_assertions)]
    debug_check(ptr, c);
    let t = tcache();
    // SAFETY: see `alloc_small`.
    let bin = unsafe { (*t).bins.get_unchecked_mut(c) };
    // SAFETY: the block is being freed; word 0 becomes our intrusive link.
    unsafe { set_next(ptr as usize, bin.head) };
    bin.head = ptr as usize;
    bin.len += 1;
    let over = bin.len > bin.cap;
    stats::note_dealloc(size);
    if over {
        // SAFETY: `bin` is no longer used.
        unsafe { flush_slow(t, c) };
    }
}

#[cold]
#[inline(never)]
unsafe fn alloc_slow(t: *mut Tcache, size: usize, c: usize) -> *mut u8 {
    let tc = unsafe { &mut *t };
    if tc.state == FRESH {
        arm(tc);
    }
    let want = if tc.state == DEAD { 1 } else { batch(c) };
    if want == batch(c) {
        let hint = shard_hint(tc);
        if let Some(h) = transfer_pop(c, hint) {
            let bin = &mut tc.bins[c];
            debug_assert!(bin.head == 0);
            bin.head = unsafe { next_of(h) };
            bin.len = (want - 1) as u32;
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
    bin.len = (n - 1) as u32;
    stats::note_alloc(size);
    head as *mut u8
}

#[cold]
#[inline(never)]
unsafe fn flush_slow(t: *mut Tcache, c: usize) {
    let tc = unsafe { &mut *t };
    match tc.state {
        FRESH => {
            arm(tc);
            if tc.bins[c].len <= tc.bins[c].cap {
                return;
            }
        }
        DEAD => {
            drain_bin_to_pages(tc, c);
            return;
        }
        _ => {}
    }
    let bin = &mut tc.bins[c];
    let keep = bin.len as usize - batch(c);
    // SAFETY: the bin holds `len` linked free blocks.
    let chain = unsafe {
        let mut last = bin.head;
        for _ in 1..keep {
            last = next_of(last);
        }
        let chain = next_of(last);
        set_next(last, 0);
        chain
    };
    bin.len = keep as u32;
    let hint = shard_hint(tc);
    if transfer_push(c, hint, chain) {
        return;
    }
    let mut central = lock(&CENTRAL[c].0);
    if central.num_chains < MAX_CHAINS[c] {
        // SAFETY: `chain` is a free block we own.
        unsafe { set_chain_link(chain, central.chains) };
        central.chains = chain;
        central.num_chains += 1;
    } else {
        // Central chain cache is full: return blocks directly to owning pages
        // so empty pages can be returned to System.
        unsafe { return_blocks_to_pages(&mut central, chain, c) };
    }
}

/// Move every cached block of class `c` back to its owning page.
fn drain_bin_to_pages(tc: &mut Tcache, c: usize) {
    let bin = &mut tc.bins[c];
    let head = bin.head;
    if head == 0 {
        return;
    }
    bin.head = 0;
    bin.len = 0;
    let mut central = lock(&CENTRAL[c].0);
    unsafe { return_blocks_to_pages(&mut central, head, c) };
}

fn arm(tc: &mut Tcache) {
    exit_guard::arm();
    for (bin, &cap) in tc.bins.iter_mut().zip(CAPS.iter()) {
        bin.cap = cap;
    }
    tc.state = ARMED;
}

/// Called by the exit guard: drain small & large caches and run uncached from now on.
#[allow(dead_code)]
fn thread_exit() {
    let tc = unsafe { &mut *tcache() };
    tc.state = DEAD;
    for c in 0..SMALL_CLASSES {
        tc.bins[c].cap = 0;
        drain_bin_to_pages(tc, c);
    }
    for slot in &mut tc.large {
        if slot.ptr != 0 {
            if let Ok(l) = Layout::from_size_align(slot.size, slot.align) {
                unsafe { System.dealloc(slot.ptr as *mut u8, l) };
            }
            *slot = LargeSlot::EMPTY;
        }
    }
    tc.large_bytes = 0;
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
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
    pub(super) fn arm() {
        let _ = GUARD.try_with(|_| {});
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod exit_guard {
    pub(super) fn arm() {}
}

#[cfg(debug_assertions)]
fn debug_check(ptr: *mut u8, c: usize) {
    let addr = ptr as usize;
    let base = addr & !(PAGE_SIZE - 1);
    // SAFETY: a classical block lies in a page whose immutable header is at
    // the 64 KiB base; it is copied out without forming a reference.
    let hdr = unsafe { core::ptr::read(base as *const PageHdr) };
    assert_eq!(hdr.magic, MAGIC, "classical dealloc of a foreign pointer");
    assert_eq!(usize::from(hdr.class), c, "classical dealloc with wrong class");
    let (off, stride) = (hdr.data_off as usize, hdr.stride as usize);
    assert!(
        addr >= base + off && (addr - base - off) % stride == 0,
        "classical dealloc of a misaligned pointer"
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::{Mutex as TestMutex, MutexGuard};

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

    /// Thread churn must not leak thread caches (exit guard on glibc).
    #[test]
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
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
}
