//! Fixed-size, lock-free registry of experiment page bases.
//!
//! Needed by experiments that cannot identify their own pointers by a header
//! magic alone: deriving the page base by address masking is only safe when
//! the masked address is guaranteed mapped. For a *foreign* pointer (a block
//! that the dispatcher fell back to `classical::alloc` for) the masked base may
//! be unmapped, and under direct-VM classical pages the first bytes are user
//! data rather than a header. This registry compares stored addresses only and
//! never dereferences the candidate pointer.
//!
//! Storage is a fixed `[AtomicUsize; 16384]` (128 KiB of static metadata) with
//! linear probing and a 50% max load factor (`MAX_ENTRIES = 8192`), so there is
//! no heap allocation, no lock on the hot path, and misses terminate in O(1)
//! expected probes even near full page capacity.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Power-of-two slot count (2x `MAX_ENTRIES` so load factor stays <= 50%).
pub(crate) const SLOTS: usize = 16384;
pub(crate) const MAX_ENTRIES: usize = 8192;
const MASK: usize = SLOTS - 1;
const EMPTY: usize = 0;
// `AtomicUsize` is not `Copy`, so a `static` array of atomics can only be
// initialised by repeating a `const` value.
#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_SLOT: AtomicUsize = AtomicUsize::new(EMPTY);

/// Independent, non-dereferencing ownership table for one experiment module.
///
/// Each experiment embeds its own static instance; entries are never removed
/// (experimental pages are retained for the process lifetime), so a hit means
/// the page was allocated and initialized by that module.
pub(crate) struct PageRegistry {
    table: [AtomicUsize; SLOTS],
    registered: AtomicUsize,
}

impl PageRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            table: [EMPTY_SLOT; SLOTS],
            registered: AtomicUsize::new(0),
        }
    }

    /// First probe index for a base address. Pages are 64 KiB-aligned, so bits
    /// `16..` carry the identity; the multiply spreads them across the table.
    #[inline]
    fn home(base: usize) -> usize {
        #[cfg(target_pointer_width = "64")]
        {
            ((base >> 16).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 50) & MASK
        }
        #[cfg(not(target_pointer_width = "64"))]
        {
            ((base >> 16).wrapping_mul(0x9E37_79B9) >> 18) & MASK
        }
    }

    fn reserve_entry(&self) -> bool {
        let mut cur = self.registered.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_ENTRIES {
                return false;
            }
            match self.registered.compare_exchange_weak(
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

    /// Register `base`. Returns `false` when `MAX_ENTRIES` is reached.
    pub(crate) fn register(&self, base: usize) -> bool {
        debug_assert!(base != EMPTY, "cannot register the empty sentinel");
        if self.contains(base) {
            return true;
        }
        if !self.reserve_entry() {
            return false;
        }
        let mut i = Self::home(base);
        for _ in 0..SLOTS {
            let cur = self.table[i].load(Ordering::Acquire);
            if cur == base {
                // Another thread registered `base` concurrently: release our reservation.
                self.registered.fetch_sub(1, Ordering::Relaxed);
                return true;
            }
            if cur == EMPTY {
                match self.table[i].compare_exchange(
                    EMPTY,
                    base,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return true,
                    Err(_) => continue, // lost the race; re-examine this slot
                }
            }
            i = (i + 1) & MASK;
        }
        self.registered.fetch_sub(1, Ordering::Relaxed);
        false
    }

    /// True when `base` was registered. Never dereferences `base`.
    pub(crate) fn contains(&self, base: usize) -> bool {
        if base == EMPTY {
            return false;
        }
        let mut i = Self::home(base);
        for _ in 0..SLOTS {
            let cur = self.table[i].load(Ordering::Acquire);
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
}

// Compatibility wrappers used by the bitmap experiment, which predates the
// generic struct and owns a single registry.
#[cfg(feature = "x-bitmap")]
static BITMAP_REGISTRY: PageRegistry = PageRegistry::new();

/// Register `base` for the bitmap experiment.
#[cfg(feature = "x-bitmap")]
pub(crate) fn register(base: usize) -> bool {
    BITMAP_REGISTRY.register(base)
}

/// True when `base` was registered for the bitmap experiment.
#[cfg(feature = "x-bitmap")]
pub(crate) fn contains(base: usize) -> bool {
    BITMAP_REGISTRY.contains(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_and_lookup() {
        let reg = PageRegistry::new();
        // Distinct 64 KiB-aligned bases, as the experiments use.
        let bases = [1usize << 16, 2 << 16, 3 << 16, (1 << 16) * 977];
        for &b in &bases {
            assert!(!reg.contains(b), "base {b:#x} visible before registration");
            assert!(reg.register(b));
            assert!(reg.contains(b));
            // Idempotent.
            assert!(reg.register(b));
        }
        // A different base with the same home slot must not alias.
        assert!(!reg.contains((1usize << 16) * 12345));
    }

    #[test]
    fn never_dereferences_candidate() {
        let reg = PageRegistry::new();
        // An unmapped-looking address must simply miss, not fault.
        assert!(!reg.contains(0xdead_0000_0000));
        assert!(!reg.contains(usize::MAX & !0xfff));
    }

    #[test]
    fn independent_registries_do_not_alias() {
        let a = PageRegistry::new();
        let b = PageRegistry::new();
        let base = 7usize << 16;
        assert!(a.register(base));
        assert!(a.contains(base));
        assert!(!b.contains(base));
    }
}
