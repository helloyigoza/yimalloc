//! Runtime kernel page size (`AT_PAGESZ`) and integration coverage for the VM
//! paths at that page size.
//!
//! The allocator's logical pool granule is 4 KiB, but every syscall length and
//! address alignment must use the *kernel* page size (4 KiB, 16 KiB or 64 KiB);
//! otherwise `munmap` / `madvise` / `mprotect` would clobber a live neighbour
//! that shares the final kernel page. The unit-level assertion for
//! `os::page_size()` lives in `src/os.rs`; this file is the integration guard:
//! it reads `/proc/self/auxv` itself and proves ordinary VM-backed
//! alloc/realloc/dealloc cycles work at whatever page size the kernel reports.
//!
//! Gated off Miri: the file reads `/proc/self/auxv` and drives real multi-MiB
//! VM mappings, neither of which Miri models.

#![cfg(all(target_os = "linux", not(miri)))]

use std::alloc::{GlobalAlloc, Layout};
use yimalloc::Yimalloc;

/// `AT_PAGESZ` from `<linux/auxv.h>` / `<elf.h>`.
const AT_PAGESZ: usize = 6;

/// Read `AT_PAGESZ` from `/proc/self/auxv`.
///
/// The auxv file is a sequence of native-endian `(type, value)` `usize` pairs
/// terminated by a type-0 (`AT_NULL`) entry. Parsing is capped at 4096 bytes.
fn read_auxv_at_pagesz() -> Option<usize> {
    let mut bytes = std::fs::read("/proc/self/auxv").ok()?;
    // The file is a few hundred bytes; cap the parse defensively at 4096.
    bytes.truncate(4096);

    let width = core::mem::size_of::<usize>();
    let mut off = 0usize;
    while off + 2 * width <= bytes.len() {
        let mut key_bytes = [0u8; core::mem::size_of::<usize>()];
        key_bytes.copy_from_slice(&bytes[off..off + width]);
        let key = usize::from_ne_bytes(key_bytes);
        let mut val_bytes = [0u8; core::mem::size_of::<usize>()];
        val_bytes.copy_from_slice(&bytes[off + width..off + 2 * width]);
        let val = usize::from_ne_bytes(val_bytes);
        if key == AT_PAGESZ {
            return Some(val);
        }
        if key == 0 {
            break;
        }
        off += 2 * width;
    }
    None
}

/// Deterministic per-byte pattern so a copy or mapping that lands in the wrong
/// place is caught.
fn pat(i: usize) -> u8 {
    (i as u8).wrapping_mul(31).wrapping_add(9)
}

fn fill_and_verify(p: *mut u8, len: usize) {
    // SAFETY: caller guarantees `len` writable bytes at `p`.
    unsafe {
        let bytes = core::slice::from_raw_parts_mut(p, len);
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = pat(i);
        }
        for (i, &b) in bytes.iter().enumerate() {
            assert_eq!(b, pat(i), "pattern corrupted at byte {i} (len={len})");
        }
    }
}

#[test]
fn runtime_page_size_is_plausible() {
    let Some(page) = read_auxv_at_pagesz() else {
        eprintln!("skipping: /proc/self/auxv is unreadable on this platform");
        return;
    };
    assert!(
        page.is_power_of_two(),
        "AT_PAGESZ={page} is not a power of two"
    );
    assert!(page >= 4096, "AT_PAGESZ={page} below the 4 KiB floor");
    assert!(page <= 65536, "AT_PAGESZ={page} above the 64 KiB ceiling");
    eprintln!("runtime kernel page size: {page} bytes");
}

/// Allocate, write, read back, realloc up/down and free blocks sized around
/// runtime page multiples. `1 MiB + 1` is deliberately *not* a page multiple so
/// the VM layer must round a partial trailing page without unmapping the head
/// of a neighbouring mapping.
#[test]
fn vm_ops_work_at_runtime_page_size() {
    if let Some(page) = read_auxv_at_pagesz() {
        assert!(page.is_power_of_two() && (4096..=65536).contains(&page));
        // The page-multiple sizes used below are exact multiples of the runtime
        // page, which is what makes them safe to decommit/unmap as a whole unit.
        assert_eq!((64 << 10) % page, 0, "64 KiB not a multiple of {page}");
        assert_eq!((1 << 20) % page, 0, "1 MiB not a multiple of {page}");
    }

    let a = Yimalloc::new();
    let layouts = [
        Layout::from_size_align(64 << 10, 16).unwrap(),
        Layout::from_size_align(1 << 20, 16).unwrap(),
        Layout::from_size_align((1 << 20) + 1, 16).unwrap(),
        Layout::from_size_align(8 << 20, 16).unwrap(),
        // Over-aligned request: exercises aligned standalone mappings at the
        // runtime page size.
        Layout::from_size_align(64 << 10, 64 << 10).unwrap(),
    ];

    let mut live: Vec<(*mut u8, Layout)> = Vec::with_capacity(layouts.len());
    for layout in layouts {
        // SAFETY: non-empty valid layout; the pairing dealloc below uses the
        // same layout.
        let p = unsafe { a.alloc(layout) };
        assert!(
            !p.is_null(),
            "alloc failed size={} align={}",
            layout.size(),
            layout.align()
        );
        assert_eq!(
            (p as usize) % layout.align(),
            0,
            "misaligned size={} align={}",
            layout.size(),
            layout.align()
        );
        fill_and_verify(p, layout.size());
        live.push((p, layout));
    }

    // Realloc the 1 MiB block up across the 1 MiB pool cap and back down below
    // it, verifying the preserved prefix at every hop.
    let (p, old_layout) = live.remove(1);
    assert_eq!(old_layout.size(), 1 << 20);
    let grown_size = (1 << 20) + (64 << 10);
    // SAFETY: `p` is live with `old_layout`; realloc copies the prefix.
    let grown = unsafe { a.realloc(p, old_layout, grown_size) };
    assert!(!grown.is_null(), "realloc 1 MiB -> {grown_size} failed");
    // SAFETY: `grown` has at least `grown_size` bytes, and the first 1 MiB was
    // initialized by `fill_and_verify`.
    unsafe {
        for i in 0..(1 << 20) {
            assert_eq!(grown.add(i).read(), pat(i), "realloc grow lost byte {i}");
        }
        core::ptr::write_bytes(grown.add(1 << 20), 0xC3, grown_size - (1 << 20));
    }

    let shrunk_size = 256 << 10;
    let grown_layout = Layout::from_size_align(grown_size, 16).unwrap();
    // SAFETY: `grown` is live with `grown_layout`.
    let shrunk = unsafe { a.realloc(grown, grown_layout, shrunk_size) };
    assert!(
        !shrunk.is_null(),
        "realloc {grown_size} -> {shrunk_size} failed"
    );
    // SAFETY: `shrunk` has at least `shrunk_size` bytes and the surviving
    // prefix was initialized by `fill_and_verify` / the grow copy.
    unsafe {
        for i in 0..shrunk_size {
            assert_eq!(shrunk.add(i).read(), pat(i), "realloc shrink lost byte {i}");
        }
        a.dealloc(shrunk, Layout::from_size_align(shrunk_size, 16).unwrap());
    }

    for (p, layout) in live {
        // SAFETY: `p` was allocated with exactly `layout` above.
        unsafe { a.dealloc(p, layout) };
    }
}
