//! `page` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(test)]
pub(super) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(test)]
pub(super) static ALLOCATED_PAGES: AtomicUsize = AtomicUsize::new(0);

/// Capacity of class `idx` in bytes (0 for out-of-range indices).
///
/// Thin wrapper over [`crate::class::class_size`] so this module and the
/// classical route always agree on the size-class table. Keeping a private
/// copy here would let the two silently diverge: a stale (smaller) stride
/// would hand out blocks too small for the class, and `dealloc` (which routes
/// by `crate::class::size_class`) would compute a wrong block index.
#[inline]
pub(super) fn class_size(idx: usize) -> usize {
    crate::class::class_size(idx)
}

/// Allocate a zeroed 64 KiB page directly from System and initialise its header.
///
/// # Safety
/// The returned pointer is a fresh 64 KiB-aligned allocation owned by this
/// module; callers must only hand out block pointers inside its data area.
pub(super) unsafe fn new_page(idx: u8, stride: usize) -> *mut u8 {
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
pub(super) unsafe fn take_from_page(page: *mut u8) -> *mut u8 {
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
pub(super) unsafe fn alloc_with_shards(
    shards: Option<&mut ShardSet>,
    layout: Layout,
    idx: u8,
) -> *mut u8 {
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
pub(super) unsafe fn install_and_take(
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
