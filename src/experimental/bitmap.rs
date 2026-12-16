//! Feature-gated bitmap-shard experiment (`x-bitmap`).
//!
//! Each thread owns up to 32 64 KiB pages per size class (matching the
//! dispatcher's 16384 B cap so even the largest routed class fits 3 blocks per
//! page). Free blocks are tracked by an inline atomic bitmap in the page
//! header; allocation is a `trailing_zeros` scan plus a CAS, deallocation is
//! a single `fetch_and`. Pages come directly from `std::alloc::System`.
//!
//! Simplifications / limitations:
//! - Maximum 32 pages per class per thread; if every page is full the module
//!   returns null and the dispatcher falls back to the classical route.
//! - Pages are never returned to `System`. A page with free space is linked
//!   into the class's global abandoned list and shared across thread exits. A
//!   page whose owner exits while every block is live is `PARKED` (reachable
//!   from no shard and no list) until `dealloc` returns its first block, which
//!   promotes it to the list. Because the non-dereferencing `registry` has no
//!   unregister operation, the base of a page stays in the ownership table;
//!   `dealloc` re-checks the header magic before touching a page, so a stale
//!   entry is benign.
//! - Page lifecycle is a three-state CAS machine (`OWNED`/`LINKED`/`PARKED`)
//!   mutated only under `ABANDONED_LOCK`, so a page is either in a shard, on
//!   the list, or parked - never two of those.
//! - The bitmap holds 4096 bits (64 words of 64 bits). Out-of-range trailing
//!   bits are preset to 1 so they can never be handed out.
//! - Double-free detection is limited to pointer/block range checks; a second
//!   free of an already-free block silently clears an already-zero bit.

use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::alloc::{GlobalAlloc, System};
use std::sync::Mutex;
use std::thread_local;

// 64 KiB pages match classical pages and fit every routed class (<= 16384 B).
const PAGE_SIZE: usize = 64 * 1024;
const PAGE_MASK: usize = PAGE_SIZE - 1;
const MAX_WORDS: usize = 64; // 4096 bits
const MAX_PAGES_PER_CLASS: usize = 32;
const NUM_CLASSES: usize = crate::class::NUM_CLASSES;
const SMALL_CLASSES: usize = crate::class::SMALL_CLASSES;
const MAGIC: u64 = 0x5949_4254_4D41_5030; // "YIBITMAP0", distinct per module

/// Page lifecycle state, stored in `PageHdr::state`.
///
/// Only `dealloc` reads it without holding `ABANDONED_LOCK` (a chance to skip
/// the lock on the common path); every mutation happens under that lock and is
/// a `compare_exchange` on this word:
///
/// ```text
///            park (owner gone)          link (has free block)
///   OWNED ───────────────────► PARKED ─────────────────────► LINKED
///     ▲                          │                              │
///     └──────────────────────────┴──────────────────────────────┘
///                    claim (pop, has free block)
/// ```
///
/// - `OWNED`: referenced by some thread's shard table (or freshly created and
///   not published yet). Exactly the shard may hand out its blocks.
/// - `LINKED`: on the class's abandoned list; any thread may adopt it. No
///   shard references it.
/// - `PARKED`: its owner went away while every block was still handed out.
///   It is reachable from no shard and no list, and it must NOT be freed: its
///   blocks are live user memory. `dealloc` links it back as soon as one block
///   is returned.
///
/// A page is therefore either in a shard (`OWNED`), linkable (`LINKED`), or
/// parked - never two of them. Every edge is a `compare_exchange` on this word
/// while `ABANDONED_LOCK` is held, so "park" and "pop" cannot both win: a
/// stale `dealloc` that observed `PARKED` and lost the race against
/// `pop_abandoned` (which moved `LINKED -> OWNED`) fails its CAS and leaves
/// the adopted page alone.
const STATE_OWNED: u8 = 0;
const STATE_LINKED: u8 = 1;
const STATE_PARKED: u8 = 2;

#[repr(C)]
struct PageHdr {
    magic: u64,
    class: u8,
    // One-byte lifecycle flag inside the former `pad` bytes; the struct size
    // and all following field offsets are unchanged.
    state: AtomicU8,
    _pad: [u8; 2],
    stride: u32,
    data_off: u32,
    nblocks: u32,
    next_abandoned: usize,
    words: [AtomicU64; MAX_WORDS],
}

static ABANDONED_LOCK: Mutex<[usize; NUM_CLASSES]> = Mutex::new([0; NUM_CLASSES]);

struct ThreadExitGuard;
impl Drop for ThreadExitGuard {
    fn drop(&mut self) {
        drain_thread_shards();
    }
}

/// Initial value of bitmap word `w` for a page of `nblocks` blocks: in-range
/// bits free (0), out-of-range tail bits preset to 1 so they are never handed
/// out (`take_from_page` scans `!word`).
const fn initial_word(w: usize, nblocks: usize) -> u64 {
    let first = w * 64;
    if first >= nblocks {
        u64::MAX
    } else if first + 64 > nblocks {
        u64::MAX << (nblocks - first) // 1..=63 in-range bits stay 0
    } else {
        0
    }
}

/// True when at least one *in-range* block of `page` is still free.
///
/// Mirrors `take_from_page`'s scan exactly: only bits `< hdr.nblocks` count,
/// so the preset out-of-range tail bits of the last word are ignored.
///
/// Loads are `SeqCst` on purpose. This predicate is the rendezvous between a
/// thread parking a page at exit and a concurrent `dealloc` clearing a bit: at
/// least one side must observe the other (see `drain_thread_shards`). Weak
/// ordering could let both sides conclude "nothing to do" and strand a page in
/// `PARKED` with a free block.
///
/// # Safety
/// `page` must be a live page previously returned by `new_page`.
unsafe fn page_has_free(page: *mut u8) -> bool {
    // SAFETY: caller guarantees a live page with a valid header at its base.
    let hdr = &*(page as *const PageHdr);
    if hdr.magic != MAGIC || usize::from(hdr.class) >= NUM_CLASSES {
        return false;
    }
    let nblocks = hdr.nblocks as usize;
    let mut first_block = 0usize;
    for word_slot in hdr.words.iter() {
        if first_block >= nblocks {
            break;
        }
        let in_range = (nblocks - first_block).min(64);
        let mask = if in_range >= 64 {
            u64::MAX
        } else {
            (1u64 << in_range) - 1
        };
        // SAFETY: `words[w]` is an initialised atomic inside a live header.
        let word = word_slot.load(Ordering::SeqCst);
        if (!word) & mask != 0 {
            return true;
        }
        first_block += 64;
    }
    false
}

#[inline]
unsafe fn page_state(page: *mut u8) -> u8 {
    // SAFETY: caller guarantees a live page with a valid header at its base.
    unsafe { (*(page as *const PageHdr)).state.load(Ordering::SeqCst) }
}

/// Link `page` as the head of abandoned class `idx`.
///
/// Required state is `STATE_PARKED` (exclusive, out of every shard); the link
/// is a `compare_exchange(PARKED -> LINKED)` so that a page can never be linked
/// twice (which would create a list cycle) and a caller holding a stale
/// observation of `PARKED` can never link a page that was concurrently adopted
/// (`LINKED -> OWNED` by `pop_abandoned`). Caller must hold `ABANDONED_LOCK`,
/// which serialises the transition with `pop_abandoned`.
///
/// Returns true when a link was added.
///
/// # Safety
/// `heads` is the guarded abandoned-list array and `page` is a live page.
unsafe fn link_abandoned_locked(heads: &mut [usize; NUM_CLASSES], idx: usize, page: usize) -> bool {
    // SAFETY: `page` is a live `new_page` result whose header we own.
    let hdr = unsafe { &*(page as *const PageHdr) };
    debug_assert_eq!(usize::from(hdr.class), idx);
    if hdr
        .state
        .compare_exchange(
            STATE_PARKED,
            STATE_LINKED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_err()
    {
        // Already linked, or concurrently adopted: never create a cycle and
        // never put a page that belongs to a shard on the list.
        return false;
    }
    // SAFETY: the link field is only touched under `ABANDONED_LOCK`.
    unsafe { (*(page as *mut PageHdr)).next_abandoned = heads[idx] };
    heads[idx] = page;
    true
}

/// Mark an exclusively referenced page as parked (owner gone).
///
/// A parked page is never handed out and never unmapped; `dealloc` links it
/// back to the abandoned list once its first block comes back.
///
/// The transition is a single CAS from `STATE_OWNED`. The old unconditional
/// `store(STATE_PARKED)` clobbered `STATE_LINKED`/`STATE_OWNED`, which defeated
/// the "already linked" guard (duplicate list entry) and parked a page already
/// adopted by another shard (double ownership). Callers must hold
/// `ABANDONED_LOCK` (the tests call it on a page no other thread knows).
///
/// Returns true when the page ends up parked, false when it is linked (a
/// linked page is refused, never silently clobbered).
///
/// # Safety
/// `page` is a live page with a valid header and no shard references it.
unsafe fn park_page(page: *mut u8) -> bool {
    let state = unsafe { &(*(page as *const PageHdr)).state };
    match state.compare_exchange(
        STATE_OWNED,
        STATE_PARKED,
        Ordering::SeqCst,
        Ordering::SeqCst,
    ) {
        Ok(_) => {}
        // Idempotent: a page can be re-parked by a later abandon attempt.
        Err(STATE_PARKED) => return true,
        // Linked: the page is on a class list and must stay adoptable.
        Err(_) => return false,
    }
    // SAFETY: the link field is only touched under `ABANDONED_LOCK`, and a
    // page that just left `STATE_OWNED` is unreachable from every shard and
    // every abandoned list.
    unsafe { (*(page as *mut PageHdr)).next_abandoned = 0 };
    true
}

/// Promote a page that `dealloc` observed as `STATE_PARKED` back into its
/// class's abandoned list. Caller must hold `ABANDONED_LOCK`.
///
/// This is the only path `dealloc` takes, and it never parks and never writes
/// a state other than `PARKED -> LINKED`. That is what closes the ABA race:
/// between `dealloc`'s unlocked `PARKED` observation and this call, a chain of
/// `PARKED -> LINKED` (another free) and `LINKED -> OWNED` (a pop) may have
/// installed the page in another thread's shard. In that case the CAS fails
/// and the adopted page is left alone; the old code ran `park_page` /
/// `link_abandoned_locked` on it unconditionally, handing the same page to two
/// shards.
///
/// # Safety
/// `page` is a live page whose block was just freed; `idx` is its class.
unsafe fn promote_parked_locked(heads: &mut [usize; NUM_CLASSES], idx: usize, page: usize) -> bool {
    // A page with no free block cannot serve another thread: leave it parked,
    // the next returned block retries.
    // SAFETY: live page, no shard references it (a parked page is exclusive).
    if !unsafe { page_has_free(page as *mut u8) } {
        return false;
    }
    // SAFETY: live page; the CAS inside refuses any non-PARKED state.
    unsafe { link_abandoned_locked(heads, idx, page) }
}

/// Abandon a page the caller exclusively owns: park it, then - only if it has
/// a free block - link it. Caller must hold `ABANDONED_LOCK`.
///
/// The park-then-test order is the store-buffer rendezvous documented on
/// `page_has_free`: park first so a concurrent `dealloc` either observes
/// `PARKED` and promotes the page itself, or this `page_has_free` observes its
/// cleared bit and links it. Either way a page with a free block can never end
/// up stranded in `PARKED`.
///
/// # Safety
/// `page` is exclusively owned by the caller (fresh, popped and unpublished,
/// or just removed from a shard) and has a valid header.
unsafe fn abandon_exclusive_locked(
    heads: &mut [usize; NUM_CLASSES],
    idx: usize,
    page: usize,
) -> bool {
    // SAFETY: live page, exclusively owned.
    unsafe { park_page(page as *mut u8) };
    // SAFETY: live page, exclusive and unreachable; the CAS inside only links
    // a page that is still PARKED.
    unsafe { promote_parked_locked(heads, idx, page) }
}

fn drain_shard_set(shards: &mut ShardSet) {
    for idx in 0..NUM_CLASSES {
        if shards.count[idx] == 0 {
            continue;
        }
        let mut cls = [0usize; MAX_PAGES_PER_CLASS];
        let base = idx * MAX_PAGES_PER_CLASS;
        cls.copy_from_slice(&shards.pages[base..base + MAX_PAGES_PER_CLASS]);
        shards.pages[base..base + MAX_PAGES_PER_CLASS].fill(0);
        shards.count[idx] = 0;
        shards.next[idx] = 0;
        let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for page in cls {
            if page != 0 {
                // SAFETY: the page was owned by this exiting thread's shards
                // and is not reachable by anyone else.
                unsafe { abandon_exclusive_locked(&mut heads, idx, page) };
            }
        }
    }
}

fn drain_thread_shards() {
    for idx in 0..NUM_CLASSES {
        let mut cls = [0usize; MAX_PAGES_PER_CLASS];
        let mut has_class = false;
        let _ = SHARDS.try_with(|cell| {
            let shards = unsafe { &mut *cell.get() };
            if shards.count[idx] == 0 {
                return;
            }
            let base = idx * MAX_PAGES_PER_CLASS;
            let pages = &mut shards.pages[base..base + MAX_PAGES_PER_CLASS];
            for (slot, p) in pages.iter_mut().enumerate() {
                if *p != 0 {
                    cls[slot] = *p;
                    *p = 0;
                    has_class = true;
                }
            }
            shards.count[idx] = 0;
            shards.next[idx] = 0;
        });
        if !has_class {
            continue;
        }
        let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for page in cls {
            if page != 0 {
                // SAFETY: the page was owned by this exiting thread's shards and
                // is not reachable by anyone else.
                unsafe { abandon_exclusive_locked(&mut heads, idx, page) };
            }
        }
    }
}

/// Pop the first abandoned page of class `idx` that still has free blocks.
///
/// The entry is removed with `compare_exchange(LINKED -> PARKED)` and only then
/// scanned; a page with a free block is published as `OWNED`, otherwise it
/// stays parked. Both transitions happen under `ABANDONED_LOCK`, i.e. they are
/// atomic with respect to every other state writer, so a page can never be
/// handed out while it is concurrently being parked. A list entry that is not
/// `LINKED` (which the fixed `link_abandoned_locked` can no longer create) is
/// dropped without touching the page: it belongs to a shard.
///
/// A page with no free block cannot be adopted (and must not be unmapped, see
/// `park_page`), so it is parked and skipped. With the invariant that linked
/// pages always have a free block (`promote_parked_locked`,
/// `drain_thread_shards`) this branch is defensive.
fn pop_abandoned(idx: usize) -> *mut u8 {
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let page = heads[idx] as *mut u8;
        if page.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: every head entry is a live page we linked ourselves.
        let hdr = unsafe { &*(page as *const PageHdr) };
        let next = hdr.next_abandoned;
        heads[idx] = next;
        // Unlink and park in ONE CAS, before scanning the bitmap. Any other
        // transition (`dealloc` promote, `park_page`) is `SeqCst` on the same
        // word under this lock, so a page can never be handed out (or linked)
        // while it is concurrently being parked.
        if hdr
            .state
            .compare_exchange(
                STATE_LINKED,
                STATE_PARKED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            // A stale duplicate entry - impossible now that every link is a
            // `PARKED -> LINKED` CAS, but if seen, drop the entry without
            // touching the page: it belongs to a shard or is parked elsewhere.
            debug_assert!(false, "pop_abandoned: unlinked page was not LINKED");
            continue;
        }
        // SAFETY: unlinked under the lock; exclusively parked.
        unsafe { (*(page as *mut PageHdr)).next_abandoned = 0 };
        // SAFETY: live page, parked, unreachable from every shard.
        if unsafe { page_has_free(page) } {
            // We hold `ABANDONED_LOCK`, so no other transition can run. A
            // `dealloc` that observed the transient `PARKED` above blocks on
            // the lock and then fails its `PARKED -> LINKED` CAS.
            //
            // The CAS must run in release builds too (it is the transition
            // itself, not a check); only the panic on failure is debug-only.
            if hdr
                .state
                .compare_exchange(
                    STATE_PARKED,
                    STATE_OWNED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_err()
            {
                debug_assert!(false, "pop_abandoned: park won the lock race");
                continue; // state changed under us: leave the page alone
            }
            return page;
        }
        // A linked page should always have a free block; if one does not, it
        // stays parked on purpose (all blocks are live user memory). The first
        // returned block promotes it, re-reading the bits after the park so a
        // concurrent free cannot be lost.
    }
}

/// Return a live, exclusively owned page of class `idx` to its class: linked
/// into the global abandoned list when it still has free space, parked
/// otherwise.
///
/// Returns `false` when the page was not linked (already linked, or parked
/// because every block is live).
///
/// # Safety
/// `page` must be a live page previously returned by `new_page` (or taken from
/// `pop_abandoned`) for class `idx`, and must not be reachable by any other
/// thread's shard table.
unsafe fn push_abandoned_once(idx: usize, page: *mut u8) -> bool {
    if page.is_null() {
        return false;
    }
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Already on the list: linking it again would create a cycle. This is the
    // documented `false` return, not a state change.
    if unsafe { page_state(page) } == STATE_LINKED {
        return false;
    }
    // The caller exclusively owns the page, so this parks it (if not already)
    // and then links it only when it has a free block. A page that still has
    // free slots can therefore never be stranded in `PARKED`.
    // SAFETY: `page` is a live `new_page` result no shard references.
    unsafe { abandon_exclusive_locked(&mut heads, idx, page as usize) }
}

/// [`promote_parked_locked`] that takes `ABANDONED_LOCK` itself.
///
/// # Safety
/// `page` is a live page of class `idx` whose block was just freed.
unsafe fn promote_parked(idx: usize, page: *mut u8) -> bool {
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: caller guarantees a live page whose bit was just cleared.
    unsafe { promote_parked_locked(&mut heads, idx, page as usize) }
}

const fn align_up_const(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

const DATA_OFFSET: usize = align_up_const(core::mem::size_of::<PageHdr>(), 16);

struct ShardSet {
    // Flattened [class][slot] page bases; 0 means unused.
    pages: [usize; NUM_CLASSES * MAX_PAGES_PER_CLASS],
    count: [u8; NUM_CLASSES],
    next: [u8; NUM_CLASSES],
}

impl ShardSet {
    const fn new() -> Self {
        Self {
            pages: [0; NUM_CLASSES * MAX_PAGES_PER_CLASS],
            count: [0; NUM_CLASSES],
            next: [0; NUM_CLASSES],
        }
    }
}

impl Drop for ShardSet {
    fn drop(&mut self) {
        drain_shard_set(self);
    }
}

thread_local! {
    static SHARDS: UnsafeCell<ShardSet> = const { UnsafeCell::new(ShardSet::new()) };
    static IN_ALLOC: Cell<bool> = const { Cell::new(false) };
    static EXIT_GUARD: ThreadExitGuard = const { ThreadExitGuard };
}

struct ReentrancyGuard;
impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        // `try_with`: the guard can be dropped during TLS teardown, when
        // `IN_ALLOC.with` would panic.
        let _ = IN_ALLOC.try_with(|c| c.set(false));
    }
}

#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(test)]
static ALLOCATED_PAGES: AtomicUsize = AtomicUsize::new(0);

/// Capacity of class `idx` in bytes (0 for out-of-range indices).
///
/// Thin wrapper over [`crate::class::class_size`] so this module and the
/// classical route always agree on the size-class table. Keeping a private
/// copy here would let the two silently diverge: a stale (smaller) stride
/// would hand out blocks too small for the class, and `dealloc` (which routes
/// by `crate::class::size_class`) would compute a wrong block index.
#[inline]
fn class_size(idx: usize) -> usize {
    crate::class::class_size(idx)
}

/// Allocate a zeroed 64 KiB page directly from System and initialise its header.
///
/// # Safety
/// The returned pointer is a fresh 64 KiB-aligned allocation owned by this
/// module; callers must only hand out block pointers inside its data area.
unsafe fn new_page(idx: u8, stride: usize) -> *mut u8 {
    let layout = match Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(), // constants are valid; never panic
    };
    // SAFETY: `layout` has non-zero size and is System-compatible; System is
    // the backing allocator explicitly allowed by the crate contract.
    let page = System.alloc_zeroed(layout);
    if page.is_null() {
        return page;
    }
    // The bitmap holds at most 4096 bits; clamp defensively for small strides.
    let nblocks = ((PAGE_SIZE - DATA_OFFSET) / stride).min(MAX_WORDS * 64);
    if nblocks == 0 {
        // SAFETY: `page` was just allocated from `System` with this exact layout.
        System.dealloc(page, layout);
        return core::ptr::null_mut();
    }
    // SAFETY: `page` is 64 KiB-aligned and freshly zeroed by System, so it is
    // valid for a mutable `PageHdr` reference; writing atomics with ptr::write
    // initialises them exactly once before any thread can observe the page.
    let hdr = &mut *(page as *mut PageHdr);
    hdr.magic = MAGIC;
    hdr.class = idx;
    // SAFETY: `state` lives in the freshly allocated header; write it exactly
    // once before any thread can observe the page.
    core::ptr::write(&mut hdr.state, AtomicU8::new(STATE_OWNED));
    hdr._pad = [0; 2];
    hdr.stride = stride as u32;
    hdr.data_off = DATA_OFFSET as u32;
    hdr.nblocks = nblocks as u32;
    for (w, slot) in hdr.words.iter_mut().enumerate() {
        let word = initial_word(w, nblocks);
        // SAFETY: `slot` is an inline array element inside the freshly
        // allocated header; each element is written exactly once here.
        core::ptr::write(slot, AtomicU64::new(word));
    }
    #[cfg(test)]
    ALLOCATED_PAGES.fetch_add(1, Ordering::Relaxed);
    // Record ownership in the non-dereferencing table. Without this the
    // deallocator could not tell one of our 64 KiB pages from a foreign or
    // classical fallback block without risking a header dereference.
    // If the table is full we must not hand the page out: return null so the
    // dispatcher serves the request from classical instead.
    if !crate::experimental::registry::register(page as usize) {
        #[cfg(test)]
        ALLOCATED_PAGES.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: `page` is the fresh allocation created above with `layout`.
        unsafe { System.dealloc(page, layout) };
        return core::ptr::null_mut();
    }
    page
}

/// Try one block from a page; returns null when every in-range bit is set.
///
/// # Safety
/// `page` must be a live page previously returned by `new_page`.
unsafe fn take_from_page(page: *mut u8) -> *mut u8 {
    // SAFETY: caller guarantees a live page with a valid header at its base.
    let hdr = &*(page as *const PageHdr);
    if hdr.magic != MAGIC || usize::from(hdr.class) >= NUM_CLASSES {
        debug_assert!(false, "bitmap page magic mismatch");
        return core::ptr::null_mut();
    }
    let stride = hdr.stride as usize;
    let nblocks = hdr.nblocks as usize;
    let data = page.add(hdr.data_off as usize);
    for (w, word_slot) in hdr.words.iter().enumerate() {
        // SAFETY: `word_slot` is an initialised atomic inside a live page header.
        let word_ptr: *const AtomicU64 = word_slot as *const AtomicU64;
        loop {
            // SAFETY: pointer points to an initialised AtomicU64.
            let cur = (*word_ptr).load(Ordering::Acquire);
            let free = !cur;
            if free == 0 {
                break;
            }
            let bit = free.trailing_zeros() as usize;
            let block = w * 64 + bit;
            if block >= nblocks {
                break; // out-of-range bits must be preset to 1; defensive only
            }
            // SAFETY: atomic CAS on an initialised AtomicU64; AcqRel publishes
            // ownership of the reserved block to later deallocations.
            match (*word_ptr).compare_exchange_weak(
                cur,
                cur | (1u64 << bit),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return data.add(block * stride),
                Err(_) => continue,
            }
        }
    }
    core::ptr::null_mut()
}

/// Allocate one block for a routed request.
///
/// # Safety
/// `layout` must describe the live request and `idx` must be its size class;
/// the dispatcher guarantees `layout.align() <= 16` and `idx < NUM_CLASSES`.
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    if layout.align() > 16 || idx as usize >= NUM_CLASSES || layout.size() == 0 {
        return core::ptr::null_mut();
    }
    let stride = class_size(idx as usize);
    if stride == 0 {
        return core::ptr::null_mut();
    }

    // Guard against unexpected re-entrancy when installed as #[global_allocator]:
    // return null so the dispatcher falls back to `classical` instead of panicking.
    // `try_with` also makes this safe during thread-local destruction.
    let already_active = match IN_ALLOC.try_with(|c| {
        let was = c.get();
        if !was {
            c.set(true);
        }
        was
    }) {
        Ok(v) => v,
        Err(_) => return core::ptr::null_mut(),
    };
    if already_active {
        return core::ptr::null_mut();
    }
    let _guard = ReentrancyGuard;

    // `try_with` (not `with`): after this thread's TLS has been destroyed the
    // dispatcher must fall back to `classical` instead of panicking or installing
    // new pages into `SHARDS` after `EXIT_GUARD` has already drained.
    if EXIT_GUARD.try_with(|_| {}).is_err() {
        return core::ptr::null_mut();
    }
    let p = match SHARDS.try_with(|cell| {
        // SAFETY: `IN_ALLOC` guarantees single non-re-entrant mutable access
        // to this thread's `ShardSet` on this thread.
        unsafe { alloc_with_shards(Some(&mut *cell.get()), layout, idx) }
    }) {
        Ok(p) => p,
        Err(_) => core::ptr::null_mut(),
    };
    if !p.is_null() {
        crate::stats::note_alloc(layout.size());
    }
    p
}

/// Body of [`alloc`] with the thread-local shard set passed explicitly (so the
/// post-teardown behavior is unit-testable by passing `None`).
///
/// # Safety
/// `layout`/`idx` must satisfy the same contract as [`alloc`]; `shards`, when
/// present, must be this thread's exclusively borrowed `ShardSet`.
unsafe fn alloc_with_shards(shards: Option<&mut ShardSet>, layout: Layout, idx: u8) -> *mut u8 {
    let Some(shards) = shards else {
        return core::ptr::null_mut();
    };
    debug_assert!(shards.count[idx as usize] as usize <= MAX_PAGES_PER_CLASS);
    let stride = class_size(idx as usize);
    if stride == 0 {
        return core::ptr::null_mut();
    }
    let stride = stride.max(layout.align());
    let base = idx as usize * MAX_PAGES_PER_CLASS;
    let start = shards.next[idx as usize] as usize % MAX_PAGES_PER_CLASS;
    for k in 0..MAX_PAGES_PER_CLASS {
        let slot = (start + k) % MAX_PAGES_PER_CLASS;
        let page = shards.pages[base + slot];
        if page == 0 {
            continue;
        }
        // SAFETY: a non-zero entry always points to one of our live pages.
        let p = take_from_page(page as *mut u8);
        if !p.is_null() {
            shards.next[idx as usize] = (slot + 1) as u8;
            return p;
        }
    }
    if shards.count[idx as usize] as usize >= MAX_PAGES_PER_CLASS {
        return core::ptr::null_mut(); // cap reached; dispatcher falls back
    }
    let reused = pop_abandoned(idx as usize);
    let page = if !reused.is_null() {
        reused
    } else {
        // SAFETY: stride is a class size (multiple of 16), so every block in
        // the new page satisfies the requested align <= 16.
        new_page(idx, stride)
    };
    if page.is_null() {
        return core::ptr::null_mut();
    }
    let mut chosen = MAX_PAGES_PER_CLASS;
    for slot in 0..MAX_PAGES_PER_CLASS {
        if shards.pages[base + slot] == 0 {
            chosen = slot;
            break;
        }
    }
    debug_assert!(chosen < MAX_PAGES_PER_CLASS);
    if chosen == MAX_PAGES_PER_CLASS {
        // Unreachable while `count` bookkeeping is correct (count < 32
        // implies a free slot). Do not leak the freshly taken page and do
        // not corrupt `count`: return the page to its class, then fall back.
        // SAFETY: page is unreachable from any shard here.
        let _ = unsafe { push_abandoned_once(idx as usize, page) };
        return core::ptr::null_mut();
    }
    unsafe { install_and_take(shards, idx, chosen, page) }
}

/// Publish `page` in slot `chosen` of class `idx`, claim a block from it, and
/// roll the publication back if the claim fails.
///
/// # Safety
/// `page` must be a live page of class `idx` that no shard references yet.
unsafe fn install_and_take(
    shards: &mut ShardSet,
    idx: u8,
    chosen: usize,
    page: *mut u8,
) -> *mut u8 {
    debug_assert!(chosen < MAX_PAGES_PER_CLASS);
    let base = idx as usize * MAX_PAGES_PER_CLASS;
    let before = shards.count[idx as usize];
    debug_assert!((before as usize) < MAX_PAGES_PER_CLASS);
    shards.pages[base + chosen] = page as usize;
    shards.count[idx as usize] = before + 1;
    shards.next[idx as usize] = (chosen + 1) as u8;
    // SAFETY: this page was just initialised with enough blocks for stride.
    let p = take_from_page(page);
    if p.is_null() {
        // Should be impossible: `pop_abandoned` only returns pages with a free
        // in-range block and `new_page` always starts non-full. Roll the
        // installation back anyway so neither `count` nor the slot table can
        // drift. `before` is the pre-install count, so restoring it is exactly
        // the "count -= 1, never below 0" rollback (it cannot underflow).
        shards.pages[base + chosen] = 0;
        shards.count[idx as usize] = before;
        shards.next[idx as usize] = chosen as u8;
        // SAFETY: page is unreachable from any shard here.
        let _ = unsafe { push_abandoned_once(idx as usize, page) };
    }
    p
}

/// Free a block previously allocated by this module (from any thread).
///
/// # Safety
/// `ptr` must be a live block returned by this module's `alloc` and `layout`
/// must match the original request.
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() || layout.size() == 0 || layout.align() > 16 {
        debug_assert!(false, "invalid bitmap dealloc input");
        return;
    }
    // NOTE: this path deliberately reads no thread-local (`SHARDS`) state: the
    // block lives in its page's bitmap, not in a per-thread shard, so it stays
    // correct even after TLS destruction at thread exit. The block's bit is
    // always cleared, keeping the page internally consistent for every later
    // free; a page that can no longer be reached from any shard is parked
    // (bounded: one page per class that had a live block at thread exit).
    let addr = ptr as usize;
    let base_addr = addr & !PAGE_MASK;
    // Ownership test WITHOUT dereferencing the candidate address: masking a
    // foreign pointer could land outside our 64 KiB pages and reading a magic
    // there could fault or alias. The registry compares stored addresses only.
    if !crate::experimental::registry::contains(base_addr) {
        // Not ours: return the block to the route that produced it.
        // SAFETY: `ptr`/`layout` satisfy classical's dealloc contract.
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    // SAFETY: `base_addr` was registered by `new_page`, so it is the start of a
    // live, mapped 64 KiB page whose header this module initialised.
    let hdr = &*(base_addr as *const PageHdr);
    if hdr.magic != MAGIC {
        debug_assert!(false, "bitmap dealloc: registered page with bad magic");
        return;
    }
    if usize::from(hdr.class) >= NUM_CLASSES {
        debug_assert!(false, "bitmap dealloc: page has invalid class");
        return;
    }
    let data_off = hdr.data_off as usize;
    let stride = hdr.stride as usize;
    let nblocks = hdr.nblocks as usize;
    if addr < base_addr + data_off {
        debug_assert!(false, "bitmap dealloc: pointer before data area");
        // SAFETY: the pointer failed our range check, so it is not one of our
        // blocks; forward it to the classical route that must own it.
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    let rel = addr - (base_addr + data_off);
    #[cfg(debug_assertions)]
    if rel % stride != 0 {
        debug_assert!(false, "bitmap dealloc: misaligned block pointer");
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    let block = rel / stride;
    if block >= nblocks {
        debug_assert!(false, "bitmap dealloc: block out of range");
        // SAFETY: outside our bitmap capacity; forward to the classical route.
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    let w = block / 64;
    let bit = block % 64;
    // SAFETY: index is bounded by nblocks <= 4096, and the word is an
    // initialised AtomicU64 in a live header.
    //
    // `SeqCst` is load-bearing, not decorative: this is one half of the
    // store-buffer pattern with `drain_thread_shards` (which parks a page and
    // then scans its words). An exiting owner and a concurrent free must not
    // both conclude "nothing to do", or a page with a free block would stay
    // parked forever. On x86 this compiles to the same `lock` RMW as Release.
    (*(&hdr.words[w] as *const AtomicU64)).fetch_and(!(1u64 << bit), Ordering::SeqCst);
    // The page was parked because its owning shard exited while this block was
    // still handed out. Now that a block is free again the page can serve
    // another thread, so link it into the abandoned list.
    //
    // `promote_parked` performs exactly one transition, `PARKED -> LINKED`,
    // and nothing else. This is load-bearing against ABA: between the
    // unlocked `page_state` load above and this call the page can be promoted
    // by another free, popped (`LINKED -> OWNED`) and installed in a different
    // thread's shard. Parking it here (the old `push_abandoned_once` behaviour)
    // would clobber that `OWNED` and hand the same page to two shards. The CAS
    // inside `link_abandoned_locked` fails in that case and leaves the adopted
    // page untouched.
    if page_state(base_addr as *mut u8) == STATE_PARKED {
        // SAFETY: page base from the registry-checked header; class checked above.
        let _ = unsafe { promote_parked(usize::from(hdr.class), base_addr as *mut u8) };
    }
    crate::stats::note_dealloc(layout.size());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn live_bytes() -> usize {
        crate::heap_stats().live_bytes as usize
    }

    #[test]
    fn round_trip_all_classes_align_8_and_16() {
        let _g = lock();
        for idx in 0..SMALL_CLASSES {
            let size = class_size(idx);
            for align in [8usize, 16] {
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: valid layout and in-range class index.
                let p = unsafe { alloc(layout, idx as u8) };
                assert!(!p.is_null(), "alloc failed idx={idx} align={align}");
                assert_eq!(p as usize % align, 0);
                for k in 0..(size / 8) {
                    // SAFETY: block has at least `size` writable bytes and
                    // 16-byte alignment, so u64 writes stay inside the block.
                    unsafe {
                        p.add(k * 8)
                            .cast::<u64>()
                            .write(0xA5A5_5A5A_0000_0000 ^ k as u64)
                    };
                }
                for k in 0..(size / 8) {
                    // SAFETY: same block, previously initialised above.
                    let v = unsafe { p.add(k * 8).cast::<u64>().read() };
                    assert_eq!(v, 0xA5A5_5A5A_0000_0000 ^ k as u64);
                }
                // SAFETY: `p` came from `alloc` with this exact layout.
                unsafe { dealloc(p, layout) };
            }
        }
    }

    #[test]
    fn cross_thread_free() {
        let _g = lock();
        let layout = Layout::from_size_align(64, 16).unwrap();
        // SAFETY: valid layout and idx 3 = 64 B class.
        let p = unsafe { alloc(layout, 3) };
        assert!(!p.is_null());
        // SAFETY: `p` is a live block; a raw address is sent because `*mut u8`
        // is not Send, and the receiving thread restores it exactly.
        let addr = p as usize;
        std::thread::scope(|s| {
            s.spawn(move || unsafe { dealloc(addr as *mut u8, layout) })
                .join()
                .unwrap();
        });
        // Reuse proves the bit was cleared from the foreign thread.
        // SAFETY: valid layout/idx; the same class page remains in this thread.
        let q = unsafe { alloc(layout, 3) };
        assert!(!q.is_null());
        // SAFETY: `q` is live and matches the layout.
        unsafe { dealloc(q, layout) };
    }

    #[test]
    fn churn_10k_no_overlap_and_stats_balanced() {
        let _g = lock();
        // SAFETY: serialization guard only; no unsafe operation involved.
        let _stats_g = crate::stats::TEST_STATS_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = live_bytes();
        let mut live: HashSet<(usize, u64)> = HashSet::new();
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut next_tag = 1u64;
        for _ in 0..10_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let alloc_round = state & 1 == 0;
            if alloc_round || live.is_empty() {
                let idx = (state >> 8) as usize % NUM_CLASSES;
                let size = class_size(idx);
                let align = if ((state >> 16) & 1) == 0 { 8 } else { 16 };
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: idx < NUM_CLASSES, align <= 16, size matches class.
                let p = unsafe { alloc(layout, idx as u8) };
                if p.is_null() {
                    continue; // cap reached; no accounting happened
                }
                let tag = next_tag;
                next_tag += 1;
                // SAFETY: block is live with >= 16 bytes and 16-byte alignment.
                unsafe { (p as *mut u64).write(tag) };
                TAG_SIZES.with(|m| m.borrow_mut().insert(tag, size));
                assert!(
                    live.insert((p as usize, tag)),
                    "overlapping block {p:?} tag={tag}"
                );
            } else {
                let n = (state % live.len() as u64) as usize;
                let entry = *live.iter().nth(n).unwrap();
                let (addr, tag) = entry;
                // Recover the exact original size: dealloc must receive the
                // same layout that was used for alloc.
                let real_size = TAG_SIZES.with(|m| *m.borrow().get(&tag).unwrap());
                let layout = Layout::from_size_align(real_size, 16).unwrap();
                // SAFETY: address originated from our alloc with this size.
                assert_eq!(unsafe { (addr as *const u64).read() }, tag);
                // SAFETY: live block with matching layout.
                unsafe { dealloc(addr as *mut u8, layout) };
                TAG_SIZES.with(|m| m.borrow_mut().remove(&tag));
                live.remove(&entry);
            }
        }
        let remaining: Vec<(usize, u64)> = live.iter().copied().collect();
        for (addr, tag) in remaining {
            let size = TAG_SIZES.with(|m| *m.borrow().get(&tag).unwrap());
            let layout = Layout::from_size_align(size, 16).unwrap();
            // SAFETY: live block with matching layout.
            unsafe { dealloc(addr as *mut u8, layout) };
            TAG_SIZES.with(|m| m.borrow_mut().remove(&tag));
        }
        live.clear();
        assert_eq!(
            live_bytes(),
            before,
            "live bytes did not return to baseline"
        );
    }

    thread_local! {
        static TAG_SIZES: core::cell::RefCell<HashMap<u64, usize>> = core::cell::RefCell::new(HashMap::new());
    }
    use std::collections::HashMap;

    #[test]
    fn reuse_does_not_grow_page_count() {
        let _g = lock();
        let layout = Layout::from_size_align(32, 16).unwrap();
        // SAFETY: valid layout, idx 1 = 32 B class; warm up the thread-local
        // shard before snapshotting, since the first alloc creates the page.
        let warm = unsafe { alloc(layout, 1) };
        assert!(!warm.is_null());
        // SAFETY: `warm` is live and matches the layout.
        unsafe { dealloc(warm, layout) };
        let before = ALLOCATED_PAGES.load(Ordering::Relaxed);
        for _ in 0..1000 {
            // SAFETY: valid layout and idx 1 = 32 B class.
            let p = unsafe { alloc(layout, 1) };
            assert!(!p.is_null());
            // SAFETY: `p` is live and matches the layout.
            unsafe { dealloc(p, layout) };
        }
        assert_eq!(ALLOCATED_PAGES.load(Ordering::Relaxed), before);
    }

    #[test]
    fn nblocks_never_exceeds_bitmap_capacity() {
        let _g = lock();
        for idx in 0..SMALL_CLASSES {
            let stride = class_size(idx).max(16);
            // SAFETY: valid class stride; new_page is a private constructor
            // that only allocates a System page and writes its own header.
            let page = unsafe { new_page(idx as u8, stride) };
            assert!(!page.is_null(), "page alloc failed for class {idx}");
            // SAFETY: `page` is a live 64 KiB page whose header we initialised.
            let hdr = unsafe { &*(page as *const PageHdr) };
            let computed = (PAGE_SIZE - DATA_OFFSET) / stride;
            assert_eq!(hdr.nblocks as usize, computed.min(MAX_WORDS * 64));
            assert!(
                (hdr.nblocks as usize) <= MAX_WORDS * 64,
                "class {idx} nblocks {} exceeds bitmap capacity",
                hdr.nblocks
            );
            // Verify out-of-range bits are preset for every routed class.
            let nblocks = hdr.nblocks as usize;
            let last_used = (nblocks - 1) / 64;
            for (w, slot) in hdr.words.iter().enumerate() {
                let word = slot.load(Ordering::Acquire);
                match w.cmp(&last_used) {
                    core::cmp::Ordering::Greater => {
                        assert_eq!(word, u64::MAX, "idx={idx} word {w} not preset");
                    }
                    core::cmp::Ordering::Equal => {
                        let used = nblocks - w * 64;
                        if used < 64 {
                            assert_eq!(word & (u64::MAX << used), u64::MAX << used);
                            assert_eq!(word & ((1u64 << used) - 1), 0);
                        }
                    }
                    core::cmp::Ordering::Less => {
                        assert_eq!(word, 0, "idx={idx} valid word {w} polluted");
                    }
                }
            }
        }
    }

    #[test]
    fn out_of_range_bits_are_preset() {
        let _g = lock();
        let layout = Layout::from_size_align(16, 16).unwrap();
        // SAFETY: idx 0 = 16 B class, align <= 16, size matches class.
        let first = unsafe { alloc(layout, 0) };
        assert!(!first.is_null());
        let addr = first as usize;
        let base = addr & !PAGE_MASK;
        // SAFETY: `first` came from our allocator, so its page base is mapped
        // and has an initialised header.
        let hdr = unsafe { &*(base as *const PageHdr) };
        let nblocks = hdr.nblocks as usize;
        assert_eq!(nblocks, (PAGE_SIZE - DATA_OFFSET) / 16);
        // SAFETY: `first` is a live block with the matching layout.
        unsafe { dealloc(first, layout) };

        // Drain every in-range slot of page 0; further allocations may use
        // other shards/pages, so verify the LAST word's out-of-range bits and
        // all words beyond the used range directly instead of relying on the
        // shard's page choice.
        // SAFETY: all 64 header words were initialised by new_page. Field access
        // through the reference is safe, so the load needs no `unsafe` block.
        let last_used = (nblocks - 1) / 64;
        for (w, slot) in hdr.words.iter().enumerate() {
            let word = slot.load(Ordering::Acquire);
            match w.cmp(&last_used) {
                core::cmp::Ordering::Greater => {
                    assert_eq!(word, u64::MAX, "word {w} beyond nblocks not preset");
                }
                core::cmp::Ordering::Equal => {
                    let used = nblocks - w * 64;
                    if used < 64 {
                        let tail = u64::MAX << used;
                        assert_eq!(word & tail, tail, "tail bits of last word not preset");
                    }
                }
                core::cmp::Ordering::Less => {}
            }
        }

        // Exhaustive reservation of exactly nblocks slots on a fresh page:
        // allocate via the private page helper so page choice is deterministic.
        // SAFETY: stride 16 matches the 16 B class.
        let page = unsafe { new_page(0, 16) };
        assert!(!page.is_null());
        // SAFETY: page is a live, freshly initialised header.
        let fresh = unsafe { &*(page as *const PageHdr) };
        let mut taken = Vec::new();
        for _ in 0..fresh.nblocks as usize {
            // SAFETY: page is a live page returned by new_page.
            let p = unsafe { take_from_page(page) };
            assert!(!p.is_null(), "in-range block unexpectedly unavailable");
            taken.push(p);
        }
        // SAFETY: page has no free in-range bits left.
        assert!(
            unsafe { take_from_page(page) }.is_null(),
            "out-of-range bit was handed out"
        );
        drop(taken); // blocks contain no user data; page stays registered
                     // Pages are never returned to System by design; the registry keeps
                     // this base for the lifetime of the process.
    }

    #[test]
    fn foreign_pointer_is_forwarded() {
        let _g = lock();
        let layout = Layout::from_size_align(64, 16).unwrap();
        // SAFETY: valid layout, idx 3 = 64 B class, stats off by default in
        // unit tests but counters are real under cfg(test).
        let p = unsafe { crate::classical::alloc(layout, 3) };
        assert!(!p.is_null());
        let before = live_bytes();
        // SAFETY: `p` is a live classical block; bitmap::dealloc must detect
        // it is not in the registry and forward it to classical::dealloc.
        unsafe { dealloc(p, layout) };
        assert_eq!(live_bytes(), before.saturating_sub(64));
        // A subsequent classical alloc/dealloc of the same size must work.
        // SAFETY: valid layout and class.
        let q = unsafe { crate::classical::alloc(layout, 3) };
        assert!(!q.is_null());
        // SAFETY: `q` is live with matching layout.
        unsafe { crate::classical::dealloc(q, layout) };
    }

    #[test]
    fn stress_like_churn_multithread() {
        // Serialise with the identity-based list tests: this test creates and
        // abandons real class pages while those assert on the class-0 list.
        let _g = lock();
        let _stats_g = crate::stats::TEST_STATS_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::thread::scope(|scope| {
            for thread_no in 0..4u64 {
                scope.spawn(move || {
                    let mut live: Vec<(*mut u8, usize, u64)> = Vec::new();
                    let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ thread_no;
                    let mut tag = (thread_no + 1) * 1_000_000;
                    for _ in 0..20_000 {
                        state = state
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        if state & 1 == 0 || live.is_empty() {
                            let idx = (state >> 8) as usize % NUM_CLASSES;
                            let size = class_size(idx);
                            let layout = Layout::from_size_align(size, 16).unwrap();
                            // SAFETY: idx < NUM_CLASSES, align 16, size matches class.
                            let p = unsafe { alloc(layout, idx as u8) };
                            if p.is_null() {
                                continue;
                            }
                            // SAFETY: live block with >= 8 writable bytes.
                            unsafe { (p as *mut u64).write(tag) };
                            live.push((p, size, tag));
                            tag += 1;
                        } else {
                            let n = (state as usize) % live.len();
                            let (p, size, expected) = live.swap_remove(n);
                            // SAFETY: tag was written to this live block.
                            assert_eq!(unsafe { (p as *const u64).read() }, expected);
                            let layout = Layout::from_size_align(size, 16).unwrap();
                            // SAFETY: live block with matching layout.
                            unsafe { dealloc(p, layout) };
                        }
                    }
                    for (p, size, expected) in live {
                        // SAFETY: all tags are validated before final free.
                        assert_eq!(unsafe { (p as *const u64).read() }, expected);
                        let layout = Layout::from_size_align(size, 16).unwrap();
                        // SAFETY: live block with matching layout.
                        unsafe { dealloc(p, layout) };
                    }
                });
            }
        });
    }

    /// `page_has_free` must mirror `take_from_page`'s in-range scan: a page
    /// with a preset tail word is not "full", and a truly full page is
    /// detected without ever treating out-of-range bits as free.
    #[test]
    fn page_has_free_matches_take_scan() {
        let _g = lock();
        // SAFETY: private constructor for a page of the 16 B class.
        let page = unsafe { new_page(0, 16) };
        assert!(!page.is_null());
        // SAFETY: live page returned by `new_page`.
        assert!(unsafe { page_has_free(page) });
        let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
        for _ in 0..nblocks {
            // SAFETY: live page.
            assert!(!unsafe { take_from_page(page) }.is_null());
        }
        // SAFETY: every in-range bit is now set; the preset tail must not
        // pretend otherwise.
        assert!(!unsafe { page_has_free(page) });
        // SAFETY: page is full; park it so no later code adopts it.
        unsafe { park_page(page) };
    }

    /// A full page must never enter the abandoned list: `push_abandoned_once`
    /// parks it, and only a later free promotes it.
    #[test]
    fn full_page_is_never_abandoned() {
        let _g = lock();
        // Class 0 slot: use a private page so the test is deterministic.
        let page = unsafe { new_page(0, 16) };
        assert!(!page.is_null());
        let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
        let mut taken = Vec::new();
        for _ in 0..nblocks {
            // SAFETY: live page.
            let p = unsafe { take_from_page(page) };
            assert!(!p.is_null());
            // Balance `stats` for the `dealloc` calls below: these blocks were
            // claimed directly from the page, bypassing `alloc`'s accounting.
            crate::stats::note_alloc(16);
            taken.push(p);
        }
        // SAFETY: full page (all blocks handed out); caller owns it.
        let linked = unsafe { push_abandoned_once(0, page) };
        assert!(!linked, "full page was linked into the abandoned list");
        // SAFETY: state inspection only, page is live.
        assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
        // The abandoned head for class 0 must not be this page. Other tests
        // may have linked pages of class 0, so check identity along the list.
        {
            let heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut cur = heads[0];
            while cur != 0 {
                assert_ne!(cur, page as usize, "full page present in abandoned list");
                // SAFETY: list entries are live pages.
                cur = unsafe { (*(cur as *const PageHdr)).next_abandoned };
            }
        }
        // Return one block: the page now has free space and `dealloc` must
        // promote it from PARKED to LINKED.
        let layout = Layout::from_size_align(16, 16).unwrap();
        // SAFETY: page is live and contains this block.
        unsafe { dealloc(taken[0], layout) };
        // SAFETY: state inspection only.
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // SAFETY: `pop_abandoned` only returns pages with free blocks.
        let adopted = pop_abandoned(0);
        assert_eq!(
            adopted as usize, page as usize,
            "promoted page not adoptable"
        );
        // SAFETY: live page, unlinked by `pop_abandoned`.
        unsafe { park_page(adopted) };
        // Free the remaining blocks; the first free re-links the page, later
        // ones must not link it twice (state guard).
        for p in &taken[1..] {
            // SAFETY: live block of this page, with matching layout.
            unsafe { dealloc(*p, layout) };
        }
        // SAFETY: state inspection only.
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // All blocks are free again: the page stays a single list entry and is
        // reusable by later allocations.
        // SAFETY: live page, unreachable from any shard.
        assert!(
            !unsafe { push_abandoned_once(0, page) },
            "page linked twice (cycle risk)"
        );
        // SAFETY: our page is at the head (single-threaded test).
        let again = pop_abandoned(0);
        assert_eq!(again as usize, page as usize);
        // SAFETY: park the test-owned page so no other test adopts it with
        // blocks that only this test knows about; it contains no user data.
        unsafe { park_page(again) };
        // Leave it linked (all blocks free) so it is reusable, not stranded.
        // SAFETY: live page, unreachable from any shard.
        assert!(unsafe { push_abandoned_once(0, page) });
    }

    /// `alloc_with_shards(None, ..)` models an `alloc` after TLS destruction:
    /// the helper must return NULL so the dispatcher falls back to classical.
    #[test]
    fn alloc_after_tls_teardown_returns_null() {
        let _g = lock();
        let layout = Layout::from_size_align(64, 16).unwrap();
        // SAFETY: `None` models a destroyed `SHARDS`; no memory is touched.
        let p = unsafe { alloc_with_shards(None, layout, 3) };
        assert!(p.is_null(), "alloc without shards must return null");
    }

    /// A destroyed `SHARDS` must not panic in `alloc`: prove the `try_with`
    /// hand-off is NULL-only by calling through the same helper used there.
    /// (Rust gives no safe way to force TLS destruction mid-test.)
    #[test]
    fn alloc_try_with_path_is_non_consuming_on_none() {
        let _g = lock();
        // Warm the shard so a real page exists in this thread's table.
        let layout = Layout::from_size_align(32, 16).unwrap();
        // SAFETY: valid layout/class.
        let p = unsafe { alloc(layout, 1) };
        assert!(!p.is_null());
        // SAFETY: live block.
        unsafe { dealloc(p, layout) };
        // The helper must not mutate any global state when shards are absent.
        let before = ALLOCATED_PAGES.load(Ordering::Relaxed);
        // SAFETY: `None` means "no shard set".
        let q = unsafe { alloc_with_shards(None, layout, 1) };
        assert!(q.is_null());
        assert_eq!(ALLOCATED_PAGES.load(Ordering::Relaxed), before);
    }

    /// `count` must never exceed the per-class page cap and must not underflow
    /// when the installation rollback path restores the pre-install value.
    #[test]
    fn shard_count_bounds_and_rollback() {
        let _g = lock();
        let idx = 5usize;
        let layout = Layout::from_size_align(class_size(idx), 16).unwrap();
        let mut shards = ShardSet::new();
        // SAFETY: `shards` is an exclusively borrowed local set; layouts match.
        unsafe { alloc_with_shards(Some(&mut shards), layout, idx as u8) };
        assert_eq!(shards.count[idx], 1);
        // Force the rollback branch with a page that cannot serve a block: a
        // page of exactly the same class, fully allocated via `take_from_page`.
        // `pop_abandoned` never returns such a page, so drive
        // `install_and_take` directly (the branch is defensive).
        let full = unsafe { new_page(idx as u8, class_size(idx)) };
        assert!(!full.is_null());
        let nblocks = unsafe { (*(full as *const PageHdr)).nblocks as usize };
        for _ in 0..nblocks {
            // SAFETY: live page.
            assert!(!unsafe { take_from_page(full) }.is_null());
        }
        let chosen = shards.pages[idx * MAX_PAGES_PER_CLASS..(idx + 1) * MAX_PAGES_PER_CLASS]
            .iter()
            .position(|&p| p == 0)
            .unwrap();
        // SAFETY: `full` is a live page of this class; the local set is ours.
        let p = unsafe { install_and_take(&mut shards, idx as u8, chosen, full) };
        assert!(p.is_null(), "full page handed out a block");
        assert_eq!(shards.count[idx], 1, "rollback did not restore `count`");
        assert_eq!(shards.pages[idx * MAX_PAGES_PER_CLASS + chosen], 0);
        assert!(shards.count[idx] as usize <= MAX_PAGES_PER_CLASS);
        // The full page is parked (all blocks live), never linked or freed; it
        // is intentionally unreachable afterwards (test-only state).
        // Fill the class to the cap and verify the cap is enforced exactly.
        while (shards.count[idx] as usize) < MAX_PAGES_PER_CLASS {
            // SAFETY: local shard set, matching class layout.
            let q = unsafe { alloc_with_shards(Some(&mut shards), layout, idx as u8) };
            assert!(!q.is_null());
        }
        assert_eq!(shards.count[idx] as usize, MAX_PAGES_PER_CLASS);
        // Once the cap is reached no new page may be installed. A further
        // alloc can still legitimately succeed from a page that has free
        // blocks (that is desired reuse), so assert the page count here, not a
        // null result.
        for _ in 0..4 {
            // SAFETY: local shard set, matching class layout.
            let _ = unsafe { alloc_with_shards(Some(&mut shards), layout, idx as u8) };
            assert_eq!(
                shards.count[idx] as usize, MAX_PAGES_PER_CLASS,
                "count must never exceed the per-class page cap"
            );
            assert!(shards.count[idx] as usize <= MAX_PAGES_PER_CLASS);
        }
    }

    /// Regression for the `dealloc` ABA: a thread that observed `PARKED` must
    /// not park or re-link a page that another thread adopted in the meantime.
    ///
    /// Interleaving (deterministic, single-threaded harness):
    /// 1. page is parked (owner gone, one block outstanding);
    /// 2. `dealloc`'s unlocked `page_state` load observes `PARKED`;
    /// 3. another thread frees a different block -> page is linked;
    /// 4. a third thread pops it -> `OWNED`, installed in a shard;
    /// 5. the stale `dealloc` from (2) now takes the lock.
    ///
    /// The old code ran `push_abandoned_once` unconditionally and parked the
    /// adopted page (`OWNED -> PARKED`), handing the same page to a second
    /// shard. The fix runs `promote_parked`, whose `PARKED -> LINKED` CAS fails
    /// and leaves the adopted page untouched.
    #[test]
    fn stale_parked_observation_never_parks_an_adopted_page() {
        let _g = lock();
        let page = unsafe { new_page(0, 16) };
        assert!(!page.is_null());
        let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
        // Make the page full so it is parked rather than linked.
        let mut taken = Vec::new();
        for _ in 0..nblocks {
            // SAFETY: live page.
            let p = unsafe { take_from_page(page) };
            assert!(!p.is_null());
            crate::stats::note_alloc(16);
            taken.push(p);
        }
        let layout = Layout::from_size_align(16, 16).unwrap();
        // Step 1: the owner goes away while every block is live.
        assert!(!unsafe { push_abandoned_once(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
        // Step 2: a `dealloc` frees one block and observes PARKED ...
        // (simulated by the state we assert above; the real load happens
        // before taking the lock).
        // ... but first another free happens, which promotes + links the page.
        unsafe { dealloc(taken[0], layout) };
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // Step 3: it is adopted by a shard.
        let adopted = pop_abandoned(0);
        assert_eq!(adopted as usize, page as usize);
        assert_eq!(unsafe { page_state(page) }, STATE_OWNED);
        // Step 4: the stale actor from step 2 finally runs its promotion. It
        // must not park (or link) a page that a shard owns now.
        assert!(!unsafe { promote_parked(0, adopted) });
        assert_eq!(
            unsafe { page_state(page) },
            STATE_OWNED,
            "stale promote stole an adopted page"
        );
        // Step 5: the adopted page still serves a block (bitmap is consistent).
        let live = unsafe { take_from_page(adopted) };
        assert!(!live.is_null(), "adopted page unusable");
        // Pair this direct claim with its `dealloc` below so `stats` balances.
        crate::stats::note_alloc(16);
        // SAFETY: `live` is a block of this page, matching layout.
        unsafe { dealloc(live, layout) };
        // Free everything else. The page is `OWNED` (adopted), so `dealloc`
        // only clears bits and leaves ownership alone.
        for p in &taken[1..] {
            // SAFETY: live block of this page, matching layout.
            unsafe { dealloc(*p, layout) };
        }
        // SAFETY: state inspection only.
        assert_eq!(unsafe { page_state(page) }, STATE_OWNED);
        // SAFETY: leave the page reusable, never stranded.
        assert!(unsafe { push_abandoned_once(0, page) });
        let again = pop_abandoned(0);
        assert_eq!(again as usize, page as usize);
        // SAFETY: park the test-owned page so no later test adopts it.
        unsafe { park_page(again) };
        assert!(unsafe { push_abandoned_once(0, page) });
    }

    /// A page with free slots must never be parked: `push_abandoned_once`
    /// always links it, and `park_page` refuses to clobber the result.
    #[test]
    fn page_with_free_slots_is_never_parked() {
        let _g = lock();
        let page = unsafe { new_page(0, 16) };
        assert!(!page.is_null());
        // All blocks free: `push` must link, not park.
        assert!(unsafe { push_abandoned_once(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // `park_page` on a LINKED page must be refused (it would strand the
        // page off-list while still claimed to be abandoned).
        unsafe { park_page(page) };
        assert_eq!(
            unsafe { page_state(page) },
            STATE_LINKED,
            "park_page clobbered LINKED"
        );
        // `dealloc`'s promote path on the linked page is a no-op.
        assert!(!unsafe { promote_parked(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // The page is still the list head and adoptable.
        let adopted = pop_abandoned(0);
        assert_eq!(adopted as usize, page as usize);
        // SAFETY: test-owned page; leave it reusable.
        unsafe { park_page(adopted) };
        assert!(unsafe { push_abandoned_once(0, page) });
    }

    /// A parked page with an outstanding block is promoted exactly once: the
    /// first free links it, concurrent-looking repeats do not duplicate the
    /// list entry (no cycle), and a second pop cannot hand it out twice.
    #[test]
    fn repeated_promotion_keeps_single_list_entry() {
        let _g = lock();
        let page = unsafe { new_page(0, 16) };
        assert!(!page.is_null());
        let nblocks = unsafe { (*(page as *const PageHdr)).nblocks as usize };
        let mut taken = Vec::new();
        for _ in 0..nblocks {
            // SAFETY: live page.
            let p = unsafe { take_from_page(page) };
            assert!(!p.is_null());
            // Balance the `dealloc` calls below (direct claims bypass `alloc`).
            crate::stats::note_alloc(16);
            taken.push(p);
        }
        let layout = Layout::from_size_align(16, 16).unwrap();
        // Full page parks itself and stays off the list.
        assert!(!unsafe { push_abandoned_once(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
        // No free block yet: promotion must leave it parked.
        assert!(!unsafe { promote_parked(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_PARKED);
        // The first returned block promotes (links) it.
        // SAFETY: live block of this page, matching layout.
        unsafe { dealloc(taken[0], layout) };
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // A stale second promote must not add a duplicate entry.
        assert!(!unsafe { promote_parked(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        // Walk the list for class 0: the page must occur exactly once.
        let occurrences = {
            let heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut n = 0usize;
            let mut cur = heads[0];
            let mut guard = 0usize;
            while cur != 0 {
                if cur == page as usize {
                    n += 1;
                }
                // SAFETY: list entries are live pages.
                cur = unsafe { (*(cur as *const PageHdr)).next_abandoned };
                guard += 1;
                assert!(
                    guard <= NUM_CLASSES * MAX_PAGES_PER_CLASS,
                    "list cycle detected"
                );
            }
            n
        };
        assert_eq!(occurrences, 1, "page listed more than once");
        let adopted = pop_abandoned(0);
        assert_eq!(adopted as usize, page as usize);
        // `taken[0]` was freed above, the rest are still live.
        for p in &taken[1..] {
            // SAFETY: live block of this page, matching layout.
            unsafe { dealloc(*p, layout) };
        }
        // All blocks free again: still owned, and adoptable.
        assert!(unsafe { push_abandoned_once(0, page) });
        assert_eq!(unsafe { page_state(page) }, STATE_LINKED);
        let again = pop_abandoned(0);
        assert_eq!(again as usize, page as usize);
        // SAFETY: test-owned page; park it so no other test adopts it.
        assert!(unsafe { park_page(again) });
        assert!(unsafe { park_page(again) }, "park_page not idempotent");
    }

    #[test]
    fn alloc_after_exit_guard_teardown_returns_null_without_leaking() {
        let _g = lock();
        struct LateAllocInDtor;
        impl Drop for LateAllocInDtor {
            fn drop(&mut self) {
                let layout = Layout::from_size_align(64, 16).unwrap();
                let idx = crate::class::size_class(64).unwrap();
                // EXIT_GUARD has already dropped in LIFO order before LateAllocInDtor.
                let p = unsafe { super::alloc(layout, idx) };
                assert!(
                    p.is_null(),
                    "bitmap::alloc must fail closed (null -> classical fallback) after EXIT_GUARD teardown"
                );
            }
        }
        thread_local! {
            static LATE: LateAllocInDtor = const { LateAllocInDtor };
        }
        let run = || {
            std::thread::spawn(|| {
                // Touch LATE first so EXIT_GUARD registers later and drops first.
                LATE.with(|_| {});
                let layout = Layout::from_size_align(64, 16).unwrap();
                let idx = crate::class::size_class(64).unwrap();
                let p = unsafe { super::alloc(layout, idx) };
                assert!(!p.is_null());
                unsafe { super::dealloc(p, layout) };
            })
            .join()
            .unwrap();
        };
        run();
        let before = ALLOCATED_PAGES.load(Ordering::Relaxed);
        for _ in 0..8 {
            run();
        }
        let after = ALLOCATED_PAGES.load(Ordering::Relaxed);
        assert_eq!(before, after, "bitmap teardown alloc leaked pages");
    }
}
