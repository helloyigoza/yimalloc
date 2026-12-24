//! Win32 virtual-memory primitives used by the Windows backend.
//!
//! All mappings go through `VirtualAlloc` / `VirtualFree` so the allocator never
//! re-enters `std::alloc::System` while it is installed as `#[global_allocator]`.
//! Page size and allocation granularity come from `GetSystemInfo` and are cached
//! for the process lifetime.

use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};

pub(super) const PAGE_SIZE: usize = 64 * 1024;
pub(super) const OS_PAGE: usize = 4096;
pub(super) const SEG_SIZE: usize = 2 * 1024 * 1024;
pub(super) const SEG_SHIFT: u32 = 21;
pub(super) const SMALL_USER_MASK: u32 = !1u32;
pub(super) const LARGE_BINS: usize = 12;
pub(super) const LARGE_POOL_MAX: usize = 1024 * 1024;
pub(super) const HUGE_CACHE_MAX_SIZE: usize = 8 * 1024 * 1024;
pub(super) const HUGE_CACHE_SLOTS: usize = 48;
pub(super) const WIN_ALLOC_GRANULARITY: usize = 64 * 1024;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_READWRITE: u32 = 0x04;

static PAGE_SIZE_CACHE: AtomicUsize = AtomicUsize::new(0);
static ALLOC_GRANULARITY_CACHE: AtomicUsize = AtomicUsize::new(0);

#[repr(C)]
struct SystemInfo {
    processor_architecture: u16,
    reserved: u16,
    page_size: u32,
    min_app_addr: *mut u8,
    max_app_addr: *mut u8,
    active_processor_mask: usize,
    number_of_processors: u32,
    processor_type: u32,
    allocation_granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemInfo(info: *mut SystemInfo);
    fn VirtualAlloc(addr: *mut u8, size: usize, alloc_type: u32, protect: u32) -> *mut u8;
    fn VirtualFree(addr: *mut u8, size: usize, free_type: u32) -> i32;
    fn VirtualProtect(addr: *mut u8, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn GetTickCount64() -> u64;
}

#[link(name = "advapi32")]
extern "system" {
    fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
}

#[inline]
pub(super) const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

fn detect_system_info() -> SystemInfo {
    let mut info = SystemInfo {
        processor_architecture: 0,
        reserved: 0,
        page_size: 0,
        min_app_addr: null_mut(),
        max_app_addr: null_mut(),
        active_processor_mask: 0,
        number_of_processors: 0,
        processor_type: 0,
        allocation_granularity: 0,
        processor_level: 0,
        processor_revision: 0,
    };
    // SAFETY: `info` is a valid writable `SYSTEM_INFO` for the process lifetime
    // of this call; `GetSystemInfo` does not allocate.
    unsafe { GetSystemInfo(&mut info) };
    info
}

/// Runtime Windows page size (`dwPageSize`), typically 4 KiB.
pub(super) fn page_size() -> usize {
    let cached = PAGE_SIZE_CACHE.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    let detected = detect_system_info().page_size as usize;
    let page = if detected.is_power_of_two() && (4096..=65536).contains(&detected) {
        detected
    } else {
        OS_PAGE
    };
    PAGE_SIZE_CACHE.store(page, Ordering::Release);
    page
}

/// Runtime allocation granularity (`dwAllocationGranularity`), typically 64 KiB.
pub(super) fn alloc_granularity() -> usize {
    let cached = ALLOC_GRANULARITY_CACHE.load(Ordering::Acquire);
    if cached != 0 {
        return cached;
    }
    let detected = detect_system_info().allocation_granularity as usize;
    let gran = if detected.is_power_of_two() && detected >= page_size() {
        detected
    } else {
        WIN_ALLOC_GRANULARITY
    };
    ALLOC_GRANULARITY_CACHE.store(gran, Ordering::Release);
    gran
}

pub(super) fn monotonic_millis() -> u64 {
    // SAFETY: `GetTickCount64` reads a process-wide millisecond counter.
    unsafe { GetTickCount64() }
}

/// Reserve+commit `len` bytes. Returns null on failure.
pub(super) unsafe fn reserve_commit(len: usize) -> *mut u8 {
    if len == 0 {
        return null_mut();
    }
    // SAFETY: a null base asks the kernel to choose the address; `len` is the
    // requested byte count and the protection is read/write.
    unsafe { VirtualAlloc(null_mut(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }
}

/// Release a mapping previously returned by [`reserve_commit`] or
/// [`map_aligned`]. `raw` must be the original reservation base.
pub(super) unsafe fn release(raw: *mut u8) {
    if !raw.is_null() {
        // SAFETY: `MEM_RELEASE` requires size 0 and the original base address.
        let _ = unsafe { VirtualFree(raw, 0, MEM_RELEASE) };
    }
}

/// Decommit `[ptr, ptr+len)` while keeping the reservation.
pub(super) unsafe fn decommit(ptr: *mut u8, len: usize) -> bool {
    if ptr.is_null() || len == 0 {
        return false;
    }
    // SAFETY: caller guarantees `[ptr, ptr+len)` is inside a live reservation
    // and is page-aligned.
    unsafe { VirtualFree(ptr, len, MEM_DECOMMIT) != 0 }
}

/// Recommit a previously decommitted span.
pub(super) unsafe fn commit(ptr: *mut u8, len: usize) -> bool {
    if ptr.is_null() || len == 0 {
        return false;
    }
    // SAFETY: caller guarantees `[ptr, ptr+len)` is inside a live reservation.
    !unsafe { VirtualAlloc(ptr, len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
}

#[cfg_attr(not(feature = "hardening"), allow(dead_code))]
pub(super) unsafe fn protect_none(ptr: *mut u8, len: usize) -> bool {
    let mut old = 0u32;
    // SAFETY: caller guarantees a committed span covering `[ptr, ptr+len)`.
    unsafe { VirtualProtect(ptr, len, PAGE_NOACCESS, &mut old) != 0 }
}

#[cfg_attr(not(feature = "hardening"), allow(dead_code))]
pub(super) unsafe fn protect_rw(ptr: *mut u8, len: usize) -> bool {
    let mut old = 0u32;
    // SAFETY: caller guarantees a reserved span covering `[ptr, ptr+len)`.
    unsafe { VirtualProtect(ptr, len, PAGE_READWRITE, &mut old) != 0 }
}

/// Aligned mapping. Windows cannot release a prefix/suffix independently, so
/// the original reservation is retained until [`Mapping::release`].
#[derive(Clone, Copy)]
pub(super) struct Mapping {
    pub raw: *mut u8,
    #[allow(dead_code)]
    pub raw_len: usize,
    pub user: *mut u8,
    pub user_len: usize,
}

// SAFETY: mappings are process-global VM ranges; ownership is transferred
// under the backend mutexes, never aliased as unique Rust references.
unsafe impl Send for Mapping {}

impl Mapping {
    pub(super) const EMPTY: Self = Self {
        raw: null_mut(),
        raw_len: 0,
        user: null_mut(),
        user_len: 0,
    };

    pub(super) fn is_null(self) -> bool {
        self.user.is_null()
    }

    pub(super) unsafe fn release(self) {
        unsafe { release(self.raw) };
    }
}

/// Map `size` bytes aligned to `align`. Both are rounded up to the OS page.
pub(super) unsafe fn map_aligned(size: usize, align: usize) -> Mapping {
    let page = page_size();
    let size = align_up(size.max(1), page);
    let align = align.max(page);
    let extra = if align <= alloc_granularity() {
        0
    } else {
        align
    };
    let raw_len = match size.checked_add(extra) {
        Some(v) => v,
        None => return Mapping::EMPTY,
    };
    let raw = unsafe { reserve_commit(raw_len) };
    if raw.is_null() {
        return Mapping::EMPTY;
    }
    let aligned = align_up(raw as usize, align);
    if aligned + size > raw as usize + raw_len {
        unsafe { release(raw) };
        return Mapping::EMPTY;
    }
    Mapping {
        raw,
        raw_len,
        user: aligned as *mut u8,
        user_len: size,
    }
}

/// Kernel CSPRNG sample for the hardening cookie.
#[cfg_attr(not(feature = "hardening-light"), allow(dead_code))]
pub(super) fn random_seed() -> Option<u64> {
    let mut out = 0u64;
    // SAFETY: `out` is a writable 8-byte buffer; `RtlGenRandom` writes `len` bytes.
    let ok = unsafe { SystemFunction036(&mut out as *mut u64 as *mut u8, 8) };
    if ok != 0 {
        Some(out)
    } else {
        None
    }
}
