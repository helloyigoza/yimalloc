//! `syscalls` submodule.
#[allow(unused_imports)]
use super::*;

/// 2-level (48-bit) + 3-level (`LA57` 57-bit) lazy radix map: 16 KiB static
/// L1 directory (`SEG_ROOT_LEN = 2048`), with 16 KiB leaves each covering
/// `65,536` 2 MiB segments (`128 GiB` VA) x 2 bits/segment (`00` unknown,
/// `01` small, `10` large). Only 16 KiB per touched 128 GiB arena is mapped.
#[cfg(feature = "c-abi")]
pub(super) const SEG_RADIX_LEAF_SEGS: usize = 1usize << 16;
#[cfg(feature = "c-abi")]
pub(super) const SEG_RADIX_LEAF_WORDS: usize = SEG_RADIX_LEAF_SEGS / 32;
#[cfg(feature = "c-abi")]
pub(super) const SEG_RADIX_LEAF_BYTES: usize = SEG_RADIX_LEAF_WORDS * 8;
#[cfg(feature = "c-abi")]
pub(super) const SEG_ROOT_LEN: usize = 1usize << (48 - SEG_SHIFT - 16); // 2048
#[cfg(feature = "c-abi")]
pub(super) const SEG_HIGH_SLOTS: usize = 1usize << (57 - 48); // 512 LA57 slices

#[cfg_attr(not(feature = "hardening"), allow(dead_code))]
pub(super) const PROT_NONE: usize = 0;
pub(super) const PROT_READ: usize = 1;
pub(super) const PROT_WRITE: usize = 2;
pub(super) const MAP_PRIVATE: usize = 2;
pub(super) const MAP_ANONYMOUS: usize = 32;
pub(super) const MAP_NORESERVE: usize = 0x4000;
pub(super) const MADV_DONTNEED: usize = 4;
/// Refuse transparent huge pages for a mapping (Linux `MADV_NOHUGEPAGE`).
pub(super) const MADV_NOHUGEPAGE: usize = 15;
pub(super) const MREMAP_MAYMOVE: usize = 1;

#[cfg(target_arch = "x86_64")]
pub(super) mod sys {
    pub(in super::super) const SYS_READ: usize = 0;
    pub(in super::super) const SYS_CLOSE: usize = 3;
    pub(in super::super) const SYS_OPENAT: usize = 257;
    pub(in super::super) const SYS_MMAP: usize = 9;
    pub(in super::super) const SYS_MPROTECT: usize = 10;
    pub(in super::super) const SYS_MUNMAP: usize = 11;
    pub(in super::super) const SYS_MREMAP: usize = 25;
    pub(in super::super) const SYS_MADVISE: usize = 28;
    pub(in super::super) const SYS_GETRANDOM: usize = 318;
    #[cfg_attr(feature = "hardening", allow(dead_code))]
    pub(in super::super) const SYS_CLOCK_GETTIME: usize = 228;
}

#[cfg(target_arch = "aarch64")]
pub(super) mod sys {
    pub(in super::super) const SYS_READ: usize = 63;
    pub(in super::super) const SYS_CLOSE: usize = 57;
    pub(in super::super) const SYS_OPENAT: usize = 56;
    pub(in super::super) const SYS_MMAP: usize = 222;
    pub(in super::super) const SYS_MPROTECT: usize = 226;
    pub(in super::super) const SYS_MUNMAP: usize = 215;
    pub(in super::super) const SYS_MREMAP: usize = 216;
    pub(in super::super) const SYS_MADVISE: usize = 233;
    pub(in super::super) const SYS_GETRANDOM: usize = 278;
    #[cfg_attr(feature = "hardening", allow(dead_code))]
    pub(in super::super) const SYS_CLOCK_GETTIME: usize = 113;
}
#[cfg_attr(feature = "hardening", allow(dead_code))]
pub(super) const CLOCK_MONOTONIC_COARSE: usize = 6;

#[inline(always)]
pub(super) unsafe fn syscall3(nr: usize, a0: usize, a1: usize, a2: usize) -> usize {
    let ret: usize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: caller upholds Linux x86_64 syscall contract.
    unsafe {
        asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            lateout("rax") ret,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: caller upholds Linux aarch64 syscall contract.
    unsafe {
        asm!(
            "svc #0",
            in("x8") nr,
            in("x0") a0,
            in("x1") a1,
            in("x2") a2,
            lateout("x0") ret,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
pub(super) unsafe fn syscall5(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
) -> usize {
    let ret: usize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: caller upholds Linux x86_64 syscall contract.
    unsafe {
        asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") a4,
            lateout("rax") ret,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: caller upholds Linux aarch64 syscall contract.
    unsafe {
        asm!(
            "svc #0",
            in("x8") nr,
            in("x0") a0,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            lateout("x0") ret,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
pub(super) unsafe fn syscall6(
    nr: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> usize {
    let ret: usize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: caller upholds Linux x86_64 syscall contract.
    unsafe {
        asm!(
            "syscall",
            in("rax") nr,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            in("r8") a4,
            in("r9") a5,
            lateout("rax") ret,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: caller upholds Linux aarch64 syscall contract.
    unsafe {
        asm!(
            "svc #0",
            in("x8") nr,
            in("x0") a0,
            in("x1") a1,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            in("x5") a5,
            lateout("x0") ret,
            options(nostack),
        );
    }
    ret
}

#[inline(always)]
pub(super) fn is_syscall_ok(ret: usize) -> bool {
    // Linux reports -errno as a value in the last 4095 bytes of the address
    // space; this is the MAX_ERRNO band, not a page size.
    ret <= (usize::MAX - 4096)
}

#[inline(always)]
pub(super) fn is_eintr(ret: usize) -> bool {
    ret == (-4isize) as usize
}

#[cfg(test)]
pub(super) static TEST_FAIL_MMAP: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
pub(super) static TEST_FAIL_MADVISE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
pub(super) static TEST_FAIL_MPROTECT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

#[inline]
pub(super) unsafe fn raw_mmap_flags(len: usize, extra_flags: usize) -> *mut u8 {
    if len == 0 {
        return null_mut();
    }
    #[cfg(test)]
    if TEST_FAIL_MMAP.load(Ordering::Relaxed) {
        return null_mut();
    }
    let ret = unsafe {
        syscall6(
            sys::SYS_MMAP,
            0,
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS | extra_flags,
            usize::MAX, // -1 fd
            0,
        )
    };
    if is_syscall_ok(ret) {
        ret as *mut u8
    } else {
        null_mut()
    }
}

#[inline]
pub(crate) unsafe fn raw_mmap(len: usize) -> *mut u8 {
    unsafe { raw_mmap_flags(len, 0) }
}

#[inline]
pub(crate) unsafe fn raw_mmap_noreserve(len: usize) -> *mut u8 {
    unsafe { raw_mmap_flags(len, MAP_NORESERVE) }
}

#[inline]
pub(crate) unsafe fn raw_munmap(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len != 0 {
        let _ = unsafe { syscall3(sys::SYS_MUNMAP, ptr as usize, len, 0) };
    }
}

/// `MADV_DONTNEED`; `false` on failure (the range keeps its backing).
#[inline]
pub(super) unsafe fn raw_madvise_dontneed(ptr: *mut u8, len: usize) -> bool {
    if ptr.is_null() || len == 0 {
        return false;
    }
    #[cfg(test)]
    if TEST_FAIL_MADVISE.load(Ordering::Relaxed) {
        return false;
    }
    let ret = unsafe { syscall3(sys::SYS_MADVISE, ptr as usize, len, MADV_DONTNEED) };
    is_syscall_ok(ret)
}

/// Compile-time switch for [`advise_nohugepage`] (set to `false` to opt
/// back into THP for pool mappings).
pub(super) const ADVISE_NOHUGEPAGE: bool = true;

/// Best-effort `MADV_NOHUGEPAGE` for a freshly mapped pool segment
/// (`SmallSeg`, `LargeSeg`, or a `c-abi` `LARGE_MAP` chunk).
///
/// Trade-off: THP can back a whole 2 MiB pool segment with one 2 MiB page
/// as soon as a single 64 KiB slice is touched, pinning far more resident
/// memory than the workload allocated (idle-RSS bloat). Refusing THP costs
/// TLB coverage on large, densely-used heaps. Failures (unsupported
/// advice, older kernels) are ignored: this is only a hint and the mapping
/// remains valid.
#[inline]
pub(super) fn advise_nohugepage(ptr: *mut u8, len: usize) {
    if !ADVISE_NOHUGEPAGE || ptr.is_null() || len == 0 {
        return;
    }
    // SAFETY: callers pass a mapped, kernel-page-aligned span; an
    // unsupported advice fails with EINVAL and is deliberately ignored.
    let _ = unsafe { syscall3(sys::SYS_MADVISE, ptr as usize, len, MADV_NOHUGEPAGE) };
}

/// Kernel CSPRNG sample used to seed the `hardening` freelist cookie.
///
/// `None` when the syscall is unavailable (pre-3.17 kernels, seccomp
/// filters) so callers can mix whatever other entropy they have instead of
/// failing hardening entirely.
#[cfg_attr(not(feature = "hardening-light"), allow(dead_code))]
pub(crate) fn random_seed() -> Option<u64> {
    let mut out: u64 = 0;
    // SAFETY: `out` is a valid, aligned, writable 8-byte buffer and the
    // kernel writes at most `8` bytes into it.
    let ret = unsafe { syscall3(sys::SYS_GETRANDOM, &mut out as *mut u64 as usize, 8, 0) };
    if ret == 8 {
        Some(out)
    } else {
        None
    }
}

#[cfg_attr(not(feature = "hardening"), allow(dead_code))]
#[inline]
pub(super) unsafe fn raw_mprotect(ptr: *mut u8, len: usize, prot: usize) -> bool {
    #[cfg(test)]
    if TEST_FAIL_MPROTECT.load(Ordering::Relaxed) {
        return false;
    }
    let ret = unsafe { syscall3(sys::SYS_MPROTECT, ptr as usize, len, prot) };
    is_syscall_ok(ret)
}

#[inline]
pub(super) unsafe fn raw_mremap(
    ptr: *mut u8,
    old_len: usize,
    new_len: usize,
    may_move: bool,
) -> *mut u8 {
    let flags = if may_move { MREMAP_MAYMOVE } else { 0 };
    let ret = unsafe { syscall5(sys::SYS_MREMAP, ptr as usize, old_len, new_len, flags, 0) };
    if is_syscall_ok(ret) {
        ret as *mut u8
    } else {
        null_mut()
    }
}

#[inline]
pub(super) const fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

pub(super) unsafe fn raw_mmap_aligned(size: usize, align: usize) -> *mut u8 {
    let page = page_size();
    let size = align_up(size, page);
    let align = align.max(page);
    if align <= page {
        return unsafe { raw_mmap(size) };
    }
    let extra = match align.checked_sub(page) {
        Some(e) => e,
        None => return null_mut(),
    };
    let total = match size.checked_add(extra) {
        Some(t) => t,
        None => return null_mut(),
    };
    let base = unsafe { raw_mmap(total) };
    if base.is_null() {
        return null_mut();
    }
    let addr = base as usize;
    let aligned = align_up(addr, align);
    let prefix = aligned - addr;
    let suffix = (addr + total) - (aligned + size);
    if prefix != 0 {
        unsafe { raw_munmap(base, prefix) };
    }
    if suffix != 0 {
        unsafe { raw_munmap((aligned + size) as *mut u8, suffix) };
    }
    aligned as *mut u8
}

pub(super) fn lock<T>(m: &ForkMutex<T>) -> ForkMutexGuard<'_, T> {
    m.lock()
}
