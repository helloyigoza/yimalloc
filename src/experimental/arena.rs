//! Feature-gated arena experiment (`x-arena`), talc-style simplification.
//!
//! One global `Mutex<Arena>` owns up to 1024 chunks of 176 KiB obtained directly
//! from `std::alloc::System` (never the process global allocator, so no
//! recursion when yimalloc is the `#[global_allocator]`). Chunks are bump
//! allocated; freed blocks are recycled through per-class free lists held in
//! fixed static arrays behind one mutex per class. Ownership checks in
//! `dealloc` fast-reject out-of-range pointers atomically via `MIN_BASE`/`MAX_END`
//! and otherwise binary-search sorted chunk bases (`O(log n)`).
//!
//! Since deallocation receives the exact `Layout`, the class is recovered from
//! the request size and no page header is needed. Blocks are stored as
//! intrusive free lists inside the user memory (first 8 bytes = next pointer);
//! class sizes are at least 16 bytes and alignment at most 16, so this is safe.
//!
//! Limits: 1024 chunks (~176 MiB bump capacity); on exhaustion the module returns
//! null and the dispatcher falls back to the classical route. Chunks are never
//! returned to the OS.

use core::alloc::Layout;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::{GlobalAlloc, System};
use std::sync::Mutex;

const CHUNK_SIZE: usize = 176 * 1024;
const CHUNK_ALIGN: usize = 4096;
// 1024 chunks x 176 KiB = ~176 MiB bump capacity; tests never exhaust this.
const MAX_CHUNKS: usize = 1024;

/// Test-only override so the chunk cap can be forced cheaply (a real cap is
/// ~176 MiB, far too much for a unit test). `usize::MAX` = use `MAX_CHUNKS`.
#[cfg(test)]
static TEST_CHUNK_CAP: AtomicUsize = AtomicUsize::new(usize::MAX);

#[cfg(test)]
fn chunk_cap() -> usize {
    let c = TEST_CHUNK_CAP.load(Ordering::Relaxed);
    if c == usize::MAX {
        MAX_CHUNKS
    } else {
        c.min(MAX_CHUNKS)
    }
}

#[cfg(not(test))]
#[inline(always)]
fn chunk_cap() -> usize {
    MAX_CHUNKS
}

#[derive(Copy, Clone)]
struct ChunkRec {
    base: usize,
    used: usize,
}

struct Arena {
    active: ChunkRec,
    sorted_bases: [usize; MAX_CHUNKS],
    nchunks: usize,
}

impl Arena {
    const fn new() -> Self {
        Self {
            active: ChunkRec { base: 0, used: 0 },
            sorted_bases: [0; MAX_CHUNKS],
            nchunks: 0,
        }
    }
}

static ARENA: Mutex<Arena> = Mutex::new(Arena::new());
static MIN_BASE: AtomicUsize = AtomicUsize::new(usize::MAX);
static MAX_END: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct FreeNode {
    next: usize,
}

struct FreeList {
    head: usize,
    len: usize,
}

impl FreeList {
    const fn new() -> Self {
        Self { head: 0, len: 0 }
    }
}

// 88 entries; explicit to preserve the exact class count and work with older
// compilers that cap array-repeat expressions for non-Copy types.
macro_rules! free_lists {
    () => {
        [
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
            Mutex::new(FreeList::new()),
        ]
    };
}
static FREE: [Mutex<FreeList>; 88] = free_lists!();

#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(test)]
static ALLOCATED_CHUNKS: AtomicUsize = AtomicUsize::new(0);

fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

/// Capacity of class `idx` in bytes (0 for out-of-range indices).
///
/// Thin wrapper over [`crate::class::class_size`] so this module and the
/// classical route always agree on the size-class table. Keeping a private
/// copy here would let the two silently diverge: a stale (smaller) stride
/// would hand out blocks too small for the class, and `dealloc` (which routes
/// by `crate::class::size_class`) would push them onto the wrong free list.
#[inline]
fn class_size(idx: usize) -> usize {
    crate::class::class_size(idx)
}

/// Bump-claim `stride` bytes from the arena, adding a chunk if necessary.
///
/// # Safety
/// Only called with `stride <= CHUNK_SIZE` and a multiple of 16.
unsafe fn bump(stride: usize) -> *mut u8 {
    let mut arena = ARENA.lock().unwrap_or_else(|e| e.into_inner());
    if arena.nchunks > 0 {
        let start = align_up(arena.active.used, 16);
        if start + stride <= CHUNK_SIZE {
            arena.active.used = start + stride;
            return (arena.active.base + start) as *mut u8;
        }
    }
    if arena.nchunks >= chunk_cap() {
        // Genuine capacity exhaustion: the dispatcher falls back to classical.
        return core::ptr::null_mut();
    }
    let layout = match Layout::from_size_align(CHUNK_SIZE, CHUNK_ALIGN) {
        Ok(l) => l,
        Err(_) => return core::ptr::null_mut(),
    };
    // SAFETY: System accepts this layout; using System explicitly avoids
    // recursion through the global allocator this crate may install.
    let page = System.alloc(layout);
    if page.is_null() {
        return core::ptr::null_mut();
    }
    let base = page as usize;
    debug_assert_eq!(base % 16, 0);
    // SAFETY: `base` points to a fresh, properly aligned System allocation of
    // CHUNK_SIZE bytes; we only hand out slices inside it and never free it.
    let n = arena.nchunks;
    let pos = arena.sorted_bases[..n].partition_point(|&b| b < base);
    arena.sorted_bases.copy_within(pos..n, pos + 1);
    arena.sorted_bases[pos] = base;
    arena.active = ChunkRec { base, used: stride };
    arena.nchunks = n + 1;
    MIN_BASE.fetch_min(base, Ordering::Release);
    MAX_END.fetch_max(base + CHUNK_SIZE, Ordering::Release);
    #[cfg(test)]
    ALLOCATED_CHUNKS.fetch_add(1, Ordering::Relaxed);
    base as *mut u8
}

/// Allocate one block for a routed request, reusing a freed block if possible.
///
/// # Safety
/// `layout` must describe the live request with `align <= 16`, and `idx` must
/// be its size class (< 88), as guaranteed by the dispatcher.
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    if idx as usize >= 88 || layout.size() == 0 || layout.align() > 16 {
        return core::ptr::null_mut();
    }
    let stride = class_size(idx as usize);
    if stride == 0 {
        return core::ptr::null_mut();
    }
    let stride = align_up(stride.max(layout.align()), 16);
    if stride > CHUNK_SIZE {
        return core::ptr::null_mut();
    }
    // Poison-tolerant per-class free-list pop.
    {
        let mut list = FREE[idx as usize].lock().unwrap_or_else(|e| e.into_inner());
        if list.head != 0 {
            // SAFETY: every stored head was written by `dealloc` as a pointer
            // to a live block of this class inside one of our chunks.
            let node = &*(list.head as *const FreeNode);
            let p = list.head;
            list.head = node.next;
            list.len -= 1;
            crate::stats::note_alloc(layout.size());
            return p as *mut u8;
        }
    }
    // SAFETY: stride is a class-size multiple of 16 and <= CHUNK_SIZE.
    let p = bump(stride);
    if !p.is_null() {
        crate::stats::note_alloc(layout.size());
    }
    p
}

/// Free a block allocated by this module (from any thread).
///
/// # Safety
/// `ptr` must be a live block returned by this module **or** a
/// `classical::alloc` fallback block taken by the dispatcher when the arena was
/// at its chunk cap, with the matching `layout`. It must not already be freed.
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() || layout.size() == 0 || layout.align() > 16 {
        debug_assert!(false, "invalid arena dealloc input");
        return;
    }
    // Ownership test: arena blocks live inside one of our chunks. A fallback
    // block came from a classical page and is not inside any chunk, so it is
    // returned to classical instead of being adopted into our free list.
    // Fast-reject pointers outside [MIN_BASE, MAX_END) without taking ARENA;
    // otherwise binary-search sorted chunk bases (O(log n)).
    let addr = ptr as usize;
    let owns = if addr < MIN_BASE.load(Ordering::Acquire) || addr >= MAX_END.load(Ordering::Acquire)
    {
        false
    } else {
        let arena = ARENA.lock().unwrap_or_else(|e| e.into_inner());
        let bases = &arena.sorted_bases[..arena.nchunks];
        let pos = bases.partition_point(|&b| b <= addr);
        pos > 0 && addr < bases[pos - 1] + CHUNK_SIZE
    };
    if !owns {
        // SAFETY: `ptr`/`layout` satisfy classical's dealloc contract.
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    let idx = match crate::class::size_class(layout.size()) {
        Some(v) if (v as usize) < 88 => v as usize,
        _ => {
            debug_assert!(false, "arena dealloc: size outside class range");
            return;
        }
    };
    // Class sizes are >= 16 bytes and alignment <= 16, so the block can hold
    // an intrusive next pointer. SAFETY: caller guarantees a live, writable
    // block of this class; keep all freed blocks on the intrusive free list so
    // none are permanently leaked.
    let mut list = FREE[idx].lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: `ptr` is writable for at least 16 bytes; writing the next
    // pointer over user data after the caller stopped using it is allowed.
    *(ptr as *mut FreeNode) = FreeNode { next: list.head };
    list.head = ptr as usize;
    list.len += 1;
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
        for idx in 0..88usize {
            let size = class_size(idx);
            for align in [8usize, 16] {
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: valid layout, in-range class, align <= 16.
                let p = unsafe { alloc(layout, idx as u8) };
                assert!(!p.is_null(), "alloc failed idx={idx} align={align}");
                assert_eq!(p as usize % align, 0);
                for k in 0..(size / 8) {
                    // SAFETY: block has `size` writable bytes and 16-byte
                    // alignment, so every u64 write stays in the block.
                    unsafe {
                        p.add(k * 8)
                            .cast::<u64>()
                            .write(0xC3C3_3C3C_0000_0000 ^ k as u64)
                    };
                }
                for k in 0..(size / 8) {
                    // SAFETY: same block, initialised above.
                    let v = unsafe { p.add(k * 8).cast::<u64>().read() };
                    assert_eq!(v, 0xC3C3_3C3C_0000_0000 ^ k as u64);
                }
                // SAFETY: `p` is live and matches the layout.
                unsafe { dealloc(p, layout) };
            }
        }
    }

    #[test]
    fn cross_thread_free() {
        let _g = lock();
        let layout = Layout::from_size_align(64, 16).unwrap();
        // SAFETY: valid layout, idx 3 = 64 B class.
        let p = unsafe { alloc(layout, 3) };
        assert!(!p.is_null());
        // SAFETY: `p` is live; a usize is sent because `*mut u8` is not Send.
        let addr = p as usize;
        std::thread::scope(|s| {
            s.spawn(move || unsafe { dealloc(addr as *mut u8, layout) })
                .join()
                .unwrap();
        });
        // SAFETY: valid layout/idx; the freed block is on the free list.
        let q = unsafe { alloc(layout, 3) };
        assert!(!q.is_null());
        // SAFETY: `q` is live with matching layout.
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
        let mut live: HashSet<(usize, u64, usize)> = HashSet::new();
        let mut state = 0xDEAD_BEEF_1234_5678u64;
        let mut next_tag = 1u64;
        for _ in 0..10_000 {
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
                let tag = next_tag;
                next_tag += 1;
                // SAFETY: live block with >= 8 writable bytes.
                unsafe { (p as *mut u64).write(tag) };
                assert!(live.insert((p as usize, tag, size)), "overlap {p:?}");
            } else {
                let n = (state % live.len() as u64) as usize;
                let entry = *live.iter().nth(n).unwrap();
                let (addr, tag, size) = entry;
                // SAFETY: address is a live block and the tag was written there.
                assert_eq!(unsafe { (addr as *const u64).read() }, tag);
                let layout = Layout::from_size_align(size, 16).unwrap();
                // SAFETY: live block with matching layout.
                unsafe { dealloc(addr as *mut u8, layout) };
                live.remove(&entry);
            }
        }
        let remaining: Vec<(usize, u64, usize)> = live.iter().copied().collect();
        for (addr, _tag, size) in remaining {
            let layout = Layout::from_size_align(size, 16).unwrap();
            // SAFETY: live block with matching layout.
            unsafe { dealloc(addr as *mut u8, layout) };
        }
        assert_eq!(
            live_bytes(),
            before,
            "live bytes did not return to baseline"
        );
    }

    #[test]
    fn reuse_does_not_grow_chunk_count() {
        let _g = lock();
        let layout = Layout::from_size_align(32, 16).unwrap();
        // Warm up chunk 0 before snapshotting so the test is order-independent.
        let warm = unsafe { alloc(layout, 1) };
        assert!(!warm.is_null());
        unsafe { dealloc(warm, layout) };
        let before = ALLOCATED_CHUNKS.load(Ordering::Relaxed);
        for _ in 0..1000 {
            // SAFETY: valid layout, idx 1 = 32 B class.
            let p = unsafe { alloc(layout, 1) };
            assert!(!p.is_null());
            // SAFETY: `p` is live and matches the layout.
            unsafe { dealloc(p, layout) };
        }
        assert_eq!(ALLOCATED_CHUNKS.load(Ordering::Relaxed), before);
    }

    /// Regression for the SIGABRT: once the chunk cap is exhausted, the module
    /// returns null and the DISPATCHER must serve the request from classical,
    /// and the resulting block must free correctly through the dispatcher.
    #[test]
    fn cap_exhaustion_falls_back_to_classical_and_frees() {
        let _g = lock();
        let _sg = crate::stats::TEST_STATS_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let layout = Layout::from_size_align(64, 16).unwrap();
        let idx = crate::class::size_class(64).unwrap();

        // Force the cap to zero so `bump` can never satisfy a request.
        TEST_CHUNK_CAP.store(0, Ordering::Relaxed);
        // Drain this class's recycled blocks so `alloc` really reaches `bump`.
        let mut drained: Vec<*mut u8> = Vec::new();
        loop {
            // SAFETY: matching dealloc for every returned block below.
            let p = unsafe { alloc(layout, idx) };
            if p.is_null() {
                break;
            }
            drained.push(p);
            assert!(
                drained.len() <= (MAX_CHUNKS * CHUNK_SIZE) / 64,
                "free list not bounded"
            );
        }
        // SAFETY: matching dealloc for the probe block below.
        let probe = unsafe { alloc(layout, idx) };
        assert!(probe.is_null(), "arena served a request with cap 0");

        // The dispatcher must still succeed (classical fallback).
        // SAFETY: valid layout; freed through the same dispatcher below.
        let q = unsafe { crate::raw_alloc(layout) };
        assert!(!q.is_null(), "dispatcher did not fall back to classical");
        // SAFETY: block has >= 64 writable bytes.
        unsafe { std::ptr::write_bytes(q, 0x77, 64) };
        // SAFETY: `q` came from `crate::raw_alloc` with this layout.
        unsafe { crate::raw_dealloc(q, layout) };

        TEST_CHUNK_CAP.store(usize::MAX, Ordering::Relaxed);
        for p in drained {
            // SAFETY: blocks came from `alloc` above with this layout.
            unsafe { dealloc(p, layout) };
        }
    }
}
