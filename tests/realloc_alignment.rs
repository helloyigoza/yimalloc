//! C-ABI `realloc` alignment contract.
//!
//! ISO C / POSIX `realloc` only guarantees fundamental alignment (`max_align_t`,
//! 16 bytes here) for the returned block — *not* the alignment originally
//! requested via `posix_memalign`. Relocating at the old alignment silently
//! over-allocates (e.g. a 100-byte `posix_memalign(32768, ...)` request grown to
//! 32 bytes used to come back as a 32 KiB-aligned mapping).
//!
//! Uses only the public `yimalloc::cabi` surface.

#![cfg(feature = "c-abi")]

use core::ptr::null_mut;
use yimalloc::cabi::{yi_c_free, yi_c_malloc_usable_size, yi_c_posix_memalign, yi_c_realloc};

fn pat(i: usize) -> u8 {
    (i as u8).wrapping_mul(13).wrapping_add(7)
}

/// Case A: `posix_memalign(4096, 100)` reallocated to 32 bytes must keep the
/// fundamental 16-byte alignment, report a usable size >= 32, and preserve the
/// first 32 bytes.
#[test]
fn realloc_of_page_aligned_block_keeps_fundamental_alignment() {
    // SAFETY: every pointer below is produced by a C-ABI allocation call and
    // freed exactly once through `yi_c_free`; writes stay within the requested
    // 100-byte / 32-byte bounds.
    unsafe {
        let mut p: *mut u8 = null_mut();
        // SAFETY: `&mut p` is writable; 4096 is a valid power-of-two alignment.
        let rc = yi_c_posix_memalign(&mut p, 4096, 100);
        assert_eq!(rc, 0, "posix_memalign(4096, 100) failed with {rc}");
        assert!(!p.is_null());
        assert_eq!(p as usize % 4096, 0, "posix_memalign misaligned");

        // SAFETY: `p` has at least 100 writable bytes.
        for i in 0..100 {
            p.add(i).write(pat(i));
        }

        // SAFETY: `p` is a live C-ABI pointer from `posix_memalign`.
        let q = yi_c_realloc(p, 32);
        assert!(
            !q.is_null(),
            "realloc(page-aligned 100 -> 32) returned null"
        );
        assert_eq!(q as usize % 16, 0, "realloc result lost 16-byte alignment");
        // SAFETY: `q` is live; its usable size and first 32 bytes are readable.
        let usable = yi_c_malloc_usable_size(q);
        assert!(usable >= 32, "usable={usable} < 32 after realloc");
        for i in 0..32 {
            assert_eq!(q.add(i).read(), pat(i), "realloc lost byte {i}");
        }
        // SAFETY: `q` came from the C ABI and is freed exactly once.
        yi_c_free(q);
    }
}

/// Case B: a 32 KiB-aligned 100-byte block reallocated to 32 bytes must NOT
/// pin the huge alignment: the new block's usable size stays far below 64 KiB.
#[test]
fn realloc_does_not_pin_large_requested_alignment() {
    // SAFETY: same contract as Case A; every C-ABI pointer is freed exactly
    // once and all writes stay within the allocation bounds.
    unsafe {
        let mut q: *mut u8 = null_mut();
        // SAFETY: `&mut q` is writable; 32768 is a valid alignment.
        let rc = yi_c_posix_memalign(&mut q, 32768, 100);
        assert_eq!(rc, 0, "posix_memalign(32768, 100) failed with {rc}");
        assert!(!q.is_null());
        assert_eq!(q as usize % 32768, 0);

        // SAFETY: `q` has at least 100 writable bytes.
        for i in 0..100 {
            q.add(i).write(pat(i));
        }

        // SAFETY: `q` is a live C-ABI pointer from `posix_memalign`.
        let r = yi_c_realloc(q, 32);
        assert!(
            !r.is_null(),
            "realloc(32768-aligned 100 -> 32) returned null"
        );
        assert_eq!(r as usize % 16, 0, "realloc result lost 16-byte alignment");
        // SAFETY: `r` is live.
        let usable = yi_c_malloc_usable_size(r);
        assert!(
            usable <= 64 << 10,
            "realloc pinned the old 32 KiB alignment: usable={usable}"
        );
        assert!(usable >= 32);
        // SAFETY: `r` is live and the first 32 bytes are readable.
        for i in 0..32 {
            assert_eq!(r.add(i).read(), pat(i), "realloc lost byte {i}");
        }
        // SAFETY: `r` is freed exactly once.
        yi_c_free(r);
    }
}

/// Case C: `realloc(NULL, 0)` is implementation-defined in C; document (and
/// pin) the current yimalloc behavior: it returns a non-null 1-byte block.
#[test]
fn realloc_null_zero_documents_current_semantics() {
    // SAFETY: `NULL` is a valid input to realloc; the result is a fresh
    // allocation owned by this test and freed exactly once.
    unsafe {
        let p = yi_c_realloc(null_mut(), 0);
        assert!(
            !p.is_null(),
            "realloc(NULL, 0) is expected to return a freeable 1-byte block here"
        );
        // SAFETY: `p` is a live C-ABI allocation of at least 1 byte.
        let usable = yi_c_malloc_usable_size(p);
        assert!(usable >= 1, "realloc(NULL, 0) block has usable=0");
        p.write(0x5A);
        assert_eq!(p.read(), 0x5A);
        // SAFETY: `p` is freed exactly once.
        yi_c_free(p);
    }
}

/// Case D: `realloc(ptr, 0)` on a live non-null pointer frees it and returns
/// NULL (the allocator's documented behavior).
#[test]
fn realloc_nonnull_zero_frees_and_returns_null() {
    // SAFETY: `p` is a fresh C-ABI allocation; the first write stays within its
    // 64 bytes, and `yi_c_realloc(p, 0)` consumes and frees it exactly once.
    unsafe {
        let p = yi_c_realloc(null_mut(), 64);
        assert!(!p.is_null());
        // SAFETY: `p` has 64 writable bytes.
        core::ptr::write_bytes(p, 0x11, 64);
        // SAFETY: `p` is live; the call frees it.
        let r = yi_c_realloc(p, 0);
        assert!(r.is_null(), "realloc(non-null, 0) must return NULL");
    }
}
