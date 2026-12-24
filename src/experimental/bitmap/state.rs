//! `state` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) const PAGE_SIZE: usize = 64 * 1024;
pub(super) const PAGE_MASK: usize = PAGE_SIZE - 1;
pub(super) const MAX_WORDS: usize = 64; // 4096 bits
pub(super) const MAX_PAGES_PER_CLASS: usize = 32;
pub(super) const NUM_CLASSES: usize = crate::class::NUM_CLASSES;
pub(super) const SMALL_CLASSES: usize = crate::class::SMALL_CLASSES;
pub(super) const MAGIC: u64 = 0x5949_4254_4D41_5030; // "YIBITMAP0", distinct per module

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
pub(super) const STATE_OWNED: u8 = 0;
pub(super) const STATE_LINKED: u8 = 1;
pub(super) const STATE_PARKED: u8 = 2;

#[repr(C)]
pub(super) struct PageHdr {
    pub(super) magic: u64,
    pub(super) class: u8,
    // One-byte lifecycle flag inside the former `pad` bytes; the struct size
    // and all following field offsets are unchanged.
    pub(super) state: AtomicU8,
    pub(super) _pad: [u8; 2],
    pub(super) stride: u32,
    pub(super) data_off: u32,
    pub(super) nblocks: u32,
    pub(super) next_abandoned: usize,
    pub(super) words: [AtomicU64; MAX_WORDS],
}

pub(super) static ABANDONED_LOCK: Mutex<[usize; NUM_CLASSES]> = Mutex::new([0; NUM_CLASSES]);

pub(super) struct ThreadExitGuard;
impl Drop for ThreadExitGuard {
    fn drop(&mut self) {
        drain_thread_shards();
    }
}

/// Initial value of bitmap word `w` for a page of `nblocks` blocks: in-range
/// bits free (0), out-of-range tail bits preset to 1 so they are never handed
/// out (`take_from_page` scans `!word`).
pub(super) const fn initial_word(w: usize, nblocks: usize) -> u64 {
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
pub(super) unsafe fn page_has_free(page: *mut u8) -> bool {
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
pub(super) unsafe fn page_state(page: *mut u8) -> u8 {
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
pub(super) unsafe fn link_abandoned_locked(
    heads: &mut [usize; NUM_CLASSES],
    idx: usize,
    page: usize,
) -> bool {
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
pub(super) unsafe fn park_page(page: *mut u8) -> bool {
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
pub(super) unsafe fn promote_parked_locked(
    heads: &mut [usize; NUM_CLASSES],
    idx: usize,
    page: usize,
) -> bool {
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
pub(super) unsafe fn abandon_exclusive_locked(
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

pub(super) fn drain_shard_set(shards: &mut ShardSet) {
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

pub(super) fn drain_thread_shards() {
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
pub(super) fn pop_abandoned(idx: usize) -> *mut u8 {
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
pub(super) unsafe fn push_abandoned_once(idx: usize, page: *mut u8) -> bool {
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
pub(super) unsafe fn promote_parked(idx: usize, page: *mut u8) -> bool {
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: caller guarantees a live page whose bit was just cleared.
    unsafe { promote_parked_locked(&mut heads, idx, page as usize) }
}

pub(super) const fn align_up_const(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

pub(super) const DATA_OFFSET: usize = align_up_const(core::mem::size_of::<PageHdr>(), 16);

pub(super) struct ShardSet {
    // Flattened [class][slot] page bases; 0 means unused.
    pub(super) pages: [usize; NUM_CLASSES * MAX_PAGES_PER_CLASS],
    pub(super) count: [u8; NUM_CLASSES],
    pub(super) next: [u8; NUM_CLASSES],
}

impl ShardSet {
    pub(super) const fn new() -> Self {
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
    pub(super) static SHARDS: UnsafeCell<ShardSet> = const { UnsafeCell::new(ShardSet::new()) };
    pub(super) static IN_ALLOC: Cell<bool> = const { Cell::new(false) };
    pub(super) static EXIT_GUARD: ThreadExitGuard = const { ThreadExitGuard };
}

pub(super) struct ReentrancyGuard;
impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        // `try_with`: the guard can be dropped during TLS teardown, when
        // `IN_ALLOC.with` would panic.
        let _ = IN_ALLOC.try_with(|c| c.set(false));
    }
}
