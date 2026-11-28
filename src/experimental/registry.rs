//! Fixed-size, lock-free registry of experiment page bases.
//!
//! Needed by experiments that cannot identify their own pointers by a header
//! magic alone: deriving the page base by address masking is only safe when
//! the masked address is guaranteed mapped. For a *foreign* pointer (a block
//! that the dispatcher fell back to `classical::alloc` for) the masked base may
//! be unmapped, so reading a magic there could fault. This registry compares
//! stored addresses only and never dereferences the candidate pointer.
//!
//! Storage is a fixed `[AtomicUsize; 8192]` (64 KiB of static metadata) with
//! linear probing, so there is no heap allocation and no lock on the hot path.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Power-of-two slot count.
pub(crate) const SLOTS: usize = 8192;
const MASK: usize = SLOTS - 1;
const EMPTY: usize = 0;
// `AtomicUsize` is not `Copy`, so a `static` array of atomics can only be
// initialised by repeating a `const` value (inline `const` blocks would raise
// the crate's 1.75 MSRV). The const is never used as a standalone item; it is
// only a template for the array below, which is the standard idiom for
// const-initialised atomic tables.
#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_SLOT: AtomicUsize = AtomicUsize::new(EMPTY);

static TABLE: [AtomicUsize; SLOTS] = [EMPTY_SLOT; SLOTS];

/// First probe index for a base address. Pages are large and aligned, so the
/// high bits carry the identity; the multiply spreads them across the table.
#[inline]
fn home(base: usize) -> usize {
    #[cfg(target_pointer_width = "64")]
    {
        ((base >> 16).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 51) & MASK
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        ((base >> 16).wrapping_mul(0x9E37_79B9) >> 19) & MASK
    }
}

/// Register `base`. Returns `false` only when the table is completely full.
pub(crate) fn register(base: usize) -> bool {
    debug_assert!(base != EMPTY, "cannot register the empty sentinel");
    let mut i = home(base);
    for _ in 0..SLOTS {
        let cur = TABLE[i].load(Ordering::Acquire);
        if cur == base {
            return true; // already registered (idempotent)
        }
        if cur == EMPTY {
            match TABLE[i].compare_exchange(EMPTY, base, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(_) => continue, // lost the race; re-examine this slot
            }
        }
        i = (i + 1) & MASK;
    }
    false
}

/// True when `base` was registered. Never dereferences `base`.
pub(crate) fn contains(base: usize) -> bool {
    if base == EMPTY {
        return false;
    }
    let mut i = home(base);
    for _ in 0..SLOTS {
        let cur = TABLE[i].load(Ordering::Acquire);
        if cur == EMPTY {
            return false;
        }
        if cur == base {
            return true;
        }
        i = (i + 1) & MASK;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_and_lookup() {
        // Distinct 1 MiB-aligned bases, as the bitmap experiment uses.
        let bases = [1usize << 20, 2 << 20, 3 << 20, (1 << 20) * 977];
        for &b in &bases {
            assert!(!contains(b), "base {b:#x} visible before registration");
            assert!(register(b));
            assert!(contains(b));
            // Idempotent.
            assert!(register(b));
        }
        // A different base with the same home slot must not alias.
        assert!(!contains((1usize << 20) * 12345));
    }

    #[test]
    fn never_dereferences_candidate() {
        // An unmapped-looking address must simply miss, not fault.
        assert!(!contains(0xdead_0000_0000));
        assert!(!contains(usize::MAX & !0xfff));
    }
}
