//! Feature-gated bitmap-shard experiment (`x-bitmap`).
//!
//! Each thread owns up to 32 64 KiB pages per size class (matching the
//! dispatcher's 16384 B cap so even the largest routed class fits 3 blocks per
//! page). Free blocks are tracked by an inline atomic bitmap in the page
//! header; allocation is a `trailing_zeros` scan plus a CAS, deallocation is
//! a single `fetch_and`. Pages come directly from `std::alloc::System` and
//! are never returned to the OS.
//!
//! Simplifications / limitations:
//! - Maximum 32 pages per class per thread; if every page is full the module
//!   returns null and the dispatcher falls back to the classical route.
//! - The bitmap holds 4096 bits (64 words of 64 bits). Out-of-range trailing
//!   bits are preset to 1 so they can never be handed out.
//! - Double-free detection is limited to pointer/block range checks; a second
//!   free of an already-free block silently clears an already-zero bit.

use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
#[cfg(test)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicU64, Ordering};
use std::alloc::{GlobalAlloc, System};
use std::sync::Mutex;
use std::thread_local;

// 64 KiB pages match classical pages and fit every routed class (<= 16384 B).
const PAGE_SIZE: usize = 64 * 1024;
const PAGE_MASK: usize = PAGE_SIZE - 1;
const MAX_WORDS: usize = 64; // 4096 bits
const MAX_PAGES_PER_CLASS: usize = 32;
const MAGIC: u64 = 0x5949_4254_4D41_5030; // "YIBITMAP0", distinct per module

#[repr(C)]
struct PageHdr {
    magic: u64,
    class: u8,
    pad: [u8; 3],
    stride: u32,
    data_off: u32,
    nblocks: u32,
    next_abandoned: usize,
    words: [AtomicU64; MAX_WORDS],
}

static ABANDONED_LOCK: Mutex<[usize; 88]> = Mutex::new([0; 88]);

struct ThreadExitGuard;
impl Drop for ThreadExitGuard {
    fn drop(&mut self) {
        drain_thread_shards();
    }
}

fn drain_thread_shards() {
    let mut drained = [0usize; 88 * MAX_PAGES_PER_CLASS];
    let mut has_any = false;
    let _ = SHARDS.try_with(|cell| {
        let shards = unsafe { &mut *cell.get() };
        for i in 0..shards.pages.len() {
            let p = shards.pages[i];
            if p != 0 {
                drained[i] = p;
                shards.pages[i] = 0;
                has_any = true;
            }
        }
        shards.count = [0; 88];
        shards.next = [0; 88];
    });
    if !has_any {
        return;
    }
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    for idx in 0..88 {
        let base = idx * MAX_PAGES_PER_CLASS;
        for slot in 0..MAX_PAGES_PER_CLASS {
            let page = drained[base + slot];
            if page != 0 {
                // SAFETY: `page` was owned by this exiting thread's `SHARDS`.
                unsafe { (*(page as *mut PageHdr)).next_abandoned = heads[idx] };
                heads[idx] = page;
            }
        }
    }
}

fn pop_abandoned(idx: usize) -> *mut u8 {
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let page = heads[idx];
    if page != 0 {
        // SAFETY: page came from `drain_thread_shards` with valid `PageHdr`.
        heads[idx] = unsafe { (*(page as *const PageHdr)).next_abandoned };
        unsafe { (*(page as *mut PageHdr)).next_abandoned = 0 };
        page as *mut u8
    } else {
        core::ptr::null_mut()
    }
}

/// Return a live, fully-owned page of class `idx` to the global abandoned list
/// so another thread can reuse it instead of leaking it.
///
/// # Safety
/// `page` must be a live page previously returned by `new_page` (or taken from
/// `pop_abandoned`) for class `idx`, and must not be reachable by any other
/// thread's shard table.
unsafe fn push_abandoned(idx: usize, page: *mut u8) {
    if page.is_null() {
        return;
    }
    let mut heads = ABANDONED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: `page` is a live `new_page` result; `next_abandoned` is ours to
    // overwrite because no shard table references this page any more.
    unsafe { (*(page as *mut PageHdr)).next_abandoned = heads[idx] };
    heads[idx] = page as usize;
}

const fn align_up_const(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

const DATA_OFFSET: usize = align_up_const(core::mem::size_of::<PageHdr>(), 16);

struct ShardSet {
    // Flattened [class][slot] page bases; 0 means unused.
    pages: [usize; 88 * MAX_PAGES_PER_CLASS],
    count: [u8; 88],
    next: [u8; 88],
}

impl ShardSet {
    const fn new() -> Self {
        Self {
            pages: [0; 88 * MAX_PAGES_PER_CLASS],
            count: [0; 88],
            next: [0; 88],
        }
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
        IN_ALLOC.with(|c| c.set(false));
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
    hdr.pad = [0; 3];
    hdr.stride = stride as u32;
    hdr.data_off = DATA_OFFSET as u32;
    hdr.nblocks = nblocks as u32;
    for w in 0..MAX_WORDS {
        let first = w * 64;
        let used = if first >= nblocks {
            64
        } else if first + 64 > nblocks {
            nblocks - first // 1..=63
        } else {
            0
        };
        let word = if used == 0 {
            0
        } else if used >= 64 {
            u64::MAX
        } else {
            u64::MAX << used
        };
        // SAFETY: `words` is an inline array inside the freshly allocated
        // header; each element is written exactly once during initialisation.
        core::ptr::write(&mut hdr.words[w], AtomicU64::new(word));
    }
    #[cfg(test)]
    ALLOCATED_PAGES.fetch_add(1, Ordering::Relaxed);
    // Record ownership in the non-dereferencing table. Without this the
    // deallocator could not tell one of our 64 KiB pages from a foreign or
    // classical fallback block without risking a header dereference.
    // If the table is full we must not hand the page out: return null so the
    // dispatcher serves the request from classical instead.
    if !crate::experimental::registry::register(page as usize) {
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
    if hdr.magic != MAGIC || hdr.class >= 88 {
        debug_assert!(false, "bitmap page magic mismatch");
        return core::ptr::null_mut();
    }
    let stride = hdr.stride as usize;
    let nblocks = hdr.nblocks as usize;
    let data = page.add(hdr.data_off as usize);
    for w in 0..MAX_WORDS {
        // SAFETY: `words[w]` is an initialised atomic inside a live page header.
        let word_ptr: *const AtomicU64 = &hdr.words[w] as *const AtomicU64;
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
/// the dispatcher guarantees `layout.align() <= 16` and `idx < 88`.
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    if layout.align() > 16 || idx as usize >= 88 || layout.size() == 0 {
        return core::ptr::null_mut();
    }
    let stride = class_size(idx as usize);
    if stride == 0 {
        return core::ptr::null_mut();
    }
    let stride = stride.max(layout.align());

    // Guard against unexpected re-entrancy when installed as #[global_allocator]:
    // return null so the dispatcher falls back to `classical` instead of panicking.
    let already_active = IN_ALLOC.with(|c| {
        let was = c.get();
        if !was {
            c.set(true);
        }
        was
    });
    if already_active {
        return core::ptr::null_mut();
    }
    let _guard = ReentrancyGuard;

    SHARDS
        .with(|cell| {
            let _ = EXIT_GUARD.try_with(|_| {});
            // SAFETY: `IN_ALLOC` guarantees single non-re-entrant mutable access
            // to this thread's `ShardSet` on this thread.
            let shards = unsafe { &mut *cell.get() };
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
                // implies a free slot). Do not leak the freshly taken page and
                // do not corrupt `count`: hand the page to the global abandoned
                // list so a later thread can reuse it, then fall back.
                unsafe { push_abandoned(idx as usize, page) };
                return core::ptr::null_mut();
            }
            shards.pages[base + chosen] = page as usize;
            shards.count[idx as usize] += 1;
            shards.next[idx as usize] = (chosen + 1) as u8;
            // SAFETY: this page was just initialised with enough blocks for stride.
            take_from_page(page)
        })
        .pipe(|p| {
            if !p.is_null() {
                crate::stats::note_alloc(layout.size());
            }
            p
        })
}

// Tiny local extension trait to keep the closure result readable without
// introducing any allocation or dependency.
trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl<T: Sized> Pipe for T {}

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
    // initialised AtomicU64 in a live header. Release makes the block visible
    // to allocating threads after the free.
    (*(&hdr.words[w] as *const AtomicU64)).fetch_and(!(1u64 << bit), Ordering::Release);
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
        for idx in 0..80usize {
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
                let idx = ((state >> 8) % 88) as usize;
                let size = class_size(idx);
                let align = if state >> 16 & 1 == 0 { 8 } else { 16 };
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: idx < 88, align <= 16, size matches class.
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
        for idx in 0..80usize {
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
            for w in 0..MAX_WORDS {
                let word = hdr.words[w].load(Ordering::Acquire);
                if w > last_used {
                    assert_eq!(word, u64::MAX, "idx={idx} word {w} not preset");
                } else if w == last_used {
                    let used = nblocks - w * 64;
                    if used < 64 {
                        assert_eq!(word & (u64::MAX << used), u64::MAX << used);
                        assert_eq!(word & ((1u64 << used) - 1), 0);
                    }
                } else {
                    assert_eq!(word, 0, "idx={idx} valid word {w} polluted");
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
        for w in 0..MAX_WORDS {
            let last_used = (nblocks - 1) / 64;
            let word = hdr.words[w].load(Ordering::Acquire);
            if w > last_used {
                assert_eq!(word, u64::MAX, "word {w} beyond nblocks not preset");
            } else if w == last_used {
                let used = nblocks - w * 64;
                if used < 64 {
                    let tail = u64::MAX << used;
                    assert_eq!(word & tail, tail, "tail bits of last word not preset");
                }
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
                            let idx = ((state >> 8) % 88) as usize;
                            let size = class_size(idx);
                            let layout = Layout::from_size_align(size, 16).unwrap();
                            // SAFETY: idx < 88, align 16, size matches class.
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
}
