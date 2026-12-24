//! `quarantine` submodule.
#[allow(unused_imports)]
use super::*;

// ------------------------------------------- Per-thread FIFO quarantine ring
#[cfg(feature = "hardening-quarantine")]
pub(super) const QUAR_CAP: usize = 512;
#[cfg(feature = "hardening-quarantine")]
pub(super) const QUAR_BYTE_BUDGET: usize = 128 * 1024;
#[cfg(feature = "hardening-quarantine")]
pub(super) const QUAR_MAX_STRIDE: usize = 2048;

#[cfg(feature = "hardening-quarantine")]
#[derive(Clone, Copy)]
pub(super) struct QuarEntry {
    pub(super) ptr: usize,
    pub(super) stride: usize,
    pub(super) c: usize,
}

#[cfg(feature = "hardening-quarantine")]
pub(super) struct QuarRing {
    pub(super) slots: [QuarEntry; QUAR_CAP],
    pub(super) head: usize,
    pub(super) len: usize,
    pub(super) bytes: usize,
    pub(super) seq: usize,
}

#[cfg(feature = "hardening-quarantine")]
impl QuarRing {
    pub(super) const fn new() -> Self {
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
    pub(super) static QUAR_TLS: core::cell::UnsafeCell<QuarRing> = const {
        core::cell::UnsafeCell::new(QuarRing::new())
    };
}

/// Push an already bitmap-cleared, already poisoned free block into the
/// thread-local quarantine ring. Returns `true` if retained. Does NOT touch
/// `bin.head`, `bin.space`, `armed_bytes`, or stats.
#[cfg(feature = "hardening-quarantine")]
#[inline(always)]
pub(super) fn quar_push(ptr: usize, stride: usize, c: usize) -> bool {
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
pub(super) fn quar_pop() -> Option<QuarEntry> {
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
pub(super) fn quar_return_checked(e: QuarEntry) {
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
pub(super) fn quar_evict_one_to_pages() {
    if let Some(e) = quar_pop() {
        quar_return_checked(e);
    }
}

#[cfg(feature = "hardening-quarantine")]
#[inline]
pub(super) unsafe fn quarantine_defer(ptr: *mut u8, stride: usize, c: usize) -> bool {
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
pub(super) fn quar_flush_to_pages() {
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
pub(super) fn quar_flush_to_pages() {}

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
