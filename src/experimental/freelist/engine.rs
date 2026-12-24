//! `core` submodule.
#[allow(unused_imports)]
use super::*;

pub(super) const PAGE_SIZE: usize = 64 * 1024;
pub(super) const PAGE_MASK: usize = PAGE_SIZE - 1;
pub(super) const SHARD_COUNT: usize = 64;
pub(super) const MAX_CLASSES: usize = crate::class::NUM_CLASSES;
pub(super) const MAX_PAGES: usize = 4096;
pub(super) const MAGIC: u64 = 0x5946_5245_454C_4953; // "YFREELIS"

pub(super) static REGISTRY: crate::experimental::registry::PageRegistry =
    crate::experimental::registry::PageRegistry::new();

#[repr(C)]
pub(super) struct PageHdr {
    pub(super) magic: u64,
    pub(super) class: u8,
    pub(super) _pad: [u8; 3],
    pub(super) stride: u32,
    pub(super) data_off: u32,
    pub(super) blocks: u32,
    pub(super) _pad2: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Shard {
    pub(super) head: usize,
    pub(super) tail: usize,
    pub(super) len: usize,
}

impl Shard {
    pub(super) const EMPTY: Self = Self {
        head: 0,
        tail: 0,
        len: 0,
    };
}

#[allow(clippy::declare_interior_mutable_const)]
pub(super) const EMPTY_SHARD: Mutex<Shard> = Mutex::new(Shard::EMPTY);
#[allow(clippy::declare_interior_mutable_const)]
pub(super) const EMPTY_CLASS_SHARDS: [Mutex<Shard>; SHARD_COUNT] = [EMPTY_SHARD; SHARD_COUNT];
pub(super) static SHARDS: [[Mutex<Shard>; SHARD_COUNT]; MAX_CLASSES] =
    [EMPTY_CLASS_SHARDS; MAX_CLASSES];

#[inline]
pub(super) fn shards() -> &'static [[Mutex<Shard>; SHARD_COUNT]; MAX_CLASSES] {
    &SHARDS
}

pub(super) static PAGES_RESERVED: AtomicUsize = AtomicUsize::new(0);
pub(super) static NEXT_TID: AtomicUsize = AtomicUsize::new(1);

thread_local! {
    pub(super) static TID: Cell<usize> = const { Cell::new(usize::MAX) };
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn tid() -> usize {
    let cached = TID.with(Cell::get);
    if cached == usize::MAX {
        let assigned = NEXT_TID.fetch_add(1, Ordering::Relaxed) & (SHARD_COUNT - 1);
        TID.with(|c| c.set(assigned));
        assigned
    } else {
        cached
    }
}

#[inline]
pub(super) fn align_up(x: usize, align: usize) -> usize {
    (x + align - 1) & !(align - 1)
}

/// Splice a chain `(head, tail, len)` onto `shard` without overwriting
/// any concurrently freed blocks already on `shard`.
///
/// # Safety
/// `head..=tail` must be a valid intrusive list of `len` free blocks (`tail.next == 0`).
pub(super) unsafe fn splice_onto(shard: &mut Shard, head: usize, tail: usize, len: usize) {
    if len == 0 || head == 0 {
        return;
    }
    unsafe { *(tail as *mut usize) = shard.head };
    if shard.head == 0 {
        shard.tail = tail;
    }
    shard.head = head;
    shard.len += len;
}

/// Allocate a block for `layout` in size-class `idx`. Returns null on failure.
///
/// # Safety
/// `idx` must be the dispatcher's size-class index for `layout.size()`, and
/// `layout.align()` must be <= 16.
pub(crate) unsafe fn alloc(layout: Layout, idx: u8) -> *mut u8 {
    let size = layout.size();
    if size == 0 || usize::from(idx) >= MAX_CLASSES {
        return core::ptr::null_mut();
    }
    debug_assert!(layout.align() <= 16, "freelist route requires align <= 16");

    let c = usize::from(idx);
    let my = tid();
    if let Some(p) = pop(c, my) {
        crate::stats::note_alloc(size);
        return p;
    }

    // Steal an entire chain from another shard in O(1). The scan covers every
    // peer (`1..SHARD_COUNT`): a bounded 8-peer window can strand free blocks
    // when every nearby shard is empty while a far shard holds a chain, which
    // surfaces as an unnecessary `new_page` (or a null fallback) on a
    // non-empty heap.
    //
    // Worst-case cost: up to `SHARD_COUNT - 1 = 63` uncontended mutex
    // acquisitions on this cold path (no chain found anywhere), each a single
    // short critical section. The hot path (own shard non-empty) is unchanged.
    for step in 1..SHARD_COUNT {
        let victim = (my + step) & (SHARD_COUNT - 1);
        if let Some((head, tail, stolen_len)) = take_chain(c, victim) {
            // Return the first block directly to caller; splice any remainder
            // onto `my` without walking the list or clobbering concurrent frees.
            let rest = unsafe { *(head as *const usize) };
            let rest_len = stolen_len - 1;
            if rest_len > 0 && rest != 0 {
                unsafe {
                    let mut shard = lock(&shards()[c][my]);
                    splice_onto(&mut shard, rest, tail, rest_len);
                }
            }
            crate::stats::note_alloc(size);
            return head as *mut u8;
        }
    }

    if let Some(p) = new_page(c, my) {
        crate::stats::note_alloc(size);
        return p;
    }
    core::ptr::null_mut()
}

/// Free a block previously returned by this module (or forward classical blocks).
///
/// # Safety
/// `ptr` must come from `freelist::alloc` or `classical::alloc` fallback.
pub(crate) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
    if ptr.is_null() {
        return;
    }
    let addr = ptr as usize;
    let base = addr & !PAGE_MASK;
    // Never inspect the candidate page before confirming this module owns it:
    // classical direct-VM pages have user data at their base (no header), and
    // reading it could race with another thread or be mistaken for MAGIC.
    if !REGISTRY.contains(base) {
        // SAFETY: `ptr`/`layout` satisfy classical's dealloc contract.
        unsafe { crate::classical::dealloc(ptr, layout) };
        return;
    }
    // SAFETY: base was registered only by `new_page` after the header write.
    let hdr = unsafe { &*(base as *const PageHdr) };
    let idx = usize::from(hdr.class);
    if idx >= MAX_CLASSES {
        debug_assert!(false, "freelist page has invalid class");
        return;
    }
    #[cfg(debug_assertions)]
    {
        let data_off = hdr.data_off as usize;
        let stride = hdr.stride as usize;
        assert!(
            stride != 0 && addr >= base + data_off && (addr - base - data_off) % stride == 0,
            "freelist dealloc of a misaligned pointer"
        );
    }
    let shard = tid();
    unsafe {
        let mut s = lock(&shards()[idx][shard]);
        *(ptr as *mut usize) = s.head;
        if s.head == 0 {
            s.tail = addr;
        }
        s.head = addr;
        s.len += 1;
    }
    crate::stats::note_dealloc(layout.size());
}

pub(super) fn pop(idx: usize, shard: usize) -> Option<*mut u8> {
    let mut s = lock(&shards()[idx][shard]);
    let head = s.head;
    if head == 0 || s.len == 0 {
        return None;
    }
    let next = unsafe { *(head as *const usize) };
    s.head = next;
    if next == 0 {
        s.tail = 0;
    }
    s.len -= 1;
    Some(head as *mut u8)
}

pub(super) fn take_chain(idx: usize, shard: usize) -> Option<(usize, usize, usize)> {
    let mut s = lock(&shards()[idx][shard]);
    if s.head == 0 || s.len == 0 {
        return None;
    }
    let head = s.head;
    let tail = s.tail;
    let len = s.len;
    s.head = 0;
    s.tail = 0;
    s.len = 0;
    Some((head, tail, len))
}

pub(super) fn reserve_page_slot() -> bool {
    let mut cur = PAGES_RESERVED.load(Ordering::Relaxed);
    loop {
        if cur >= MAX_PAGES {
            return false;
        }
        match PAGES_RESERVED.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(v) => cur = v,
        }
    }
}

pub(super) fn new_page(idx: usize, shard: usize) -> Option<*mut u8> {
    let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).ok()?;
    if !reserve_page_slot() {
        return None;
    }
    // SAFETY: valid layout, System explicit.
    let base_ptr = unsafe { System.alloc(layout) };
    if base_ptr.is_null() {
        PAGES_RESERVED.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    let base = base_ptr as usize;
    debug_assert_eq!(base & PAGE_MASK, 0, "System page must be 64 KiB aligned");

    let data_off = align_up(core::mem::size_of::<PageHdr>(), 16);
    let stride = align_up(crate::class::class_size(idx).max(16), 16);
    let blocks = PAGE_SIZE
        .saturating_sub(data_off)
        .checked_div(stride)
        .unwrap_or(0);
    if blocks == 0 {
        // SAFETY: fresh unused System allocation.
        unsafe { System.dealloc(base_ptr, layout) };
        PAGES_RESERVED.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    if !REGISTRY.register(base) {
        // SAFETY: fresh unused System allocation.
        unsafe { System.dealloc(base_ptr, layout) };
        PAGES_RESERVED.fetch_sub(1, Ordering::Relaxed);
        return None;
    }
    unsafe {
        core::ptr::write(
            base as *mut PageHdr,
            PageHdr {
                magic: MAGIC,
                class: idx as u8,
                _pad: [0; 3],
                stride: stride as u32,
                data_off: data_off as u32,
                blocks: blocks as u32,
                _pad2: 0,
            },
        );
    }

    // Reserve block 0 for the caller; splice blocks 1..blocks onto `shard`.
    let ret = (base + data_off) as *mut u8;
    if blocks > 1 {
        unsafe {
            let head = base + data_off + (blocks - 1) * stride;
            let tail = base + data_off + stride;
            for i in 1..blocks {
                let p = base + data_off + i * stride;
                let next = if i > 1 { p - stride } else { 0 };
                *(p as *mut usize) = next;
            }
            let mut s = lock(&shards()[idx][shard]);
            splice_onto(&mut s, head, tail, blocks - 1);
        }
    }
    Some(ret)
}
