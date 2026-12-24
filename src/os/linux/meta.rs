//! `meta` submodule.
#[allow(unused_imports)]
use super::*;

// --------------------------------------------------- growable mmap metadata array

pub(super) struct MetaVec<T: Copy> {
    pub(super) inline: [T; 256],
    pub(super) extra: *mut T,
    pub(super) extra_cap: usize,
    pub(super) len: usize,
}

impl<T: Copy> MetaVec<T> {
    pub(super) const fn new(zero: T) -> Self {
        Self {
            inline: [zero; 256],
            extra: null_mut(),
            extra_cap: 0,
            len: 0,
        }
    }

    #[inline]
    pub(super) fn get(&self, i: usize) -> &T {
        if i < 256 {
            &self.inline[i]
        } else {
            // SAFETY: `i < self.len <= 256 + self.extra_cap`.
            unsafe { &*self.extra.add(i - 256) }
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, i: usize) -> &mut T {
        if i < 256 {
            &mut self.inline[i]
        } else {
            // SAFETY: `i < self.len <= 256 + self.extra_cap`.
            unsafe { &mut *self.extra.add(i - 256) }
        }
    }

    /// Raw pointer to slot `i` (same split as [`get`](Self::get)).
    ///
    /// `inline` and `extra` are **separate allocations**: a bulk copy must
    /// never straddle index 256, so callers split at that boundary.
    #[inline]
    pub(super) fn ptr_at(&self, i: usize) -> *const T {
        if i < 256 {
            self.inline.as_ptr().wrapping_add(i)
        } else {
            // SAFETY-free offset: `i < self.len <= 256 + self.extra_cap`.
            unsafe { self.extra.add(i - 256) as *const T }
        }
    }

    /// Raw mutable pointer to slot `i` (same split as [`get_mut`](Self::get_mut)).
    ///
    /// Like [`ptr_at`](Self::ptr_at), valid only within one allocation.
    #[inline]
    pub(super) fn ptr_at_mut(&mut self, i: usize) -> *mut T {
        if i < 256 {
            self.inline.as_mut_ptr().wrapping_add(i)
        } else {
            // SAFETY: `i < self.len <= 256 + self.extra_cap`.
            unsafe { self.extra.add(i - 256) }
        }
    }

    pub(super) fn push(&mut self, val: T) -> Option<usize> {
        let idx = self.len;
        if idx < 256 {
            self.inline[idx] = val;
            self.len = idx + 1;
            return Some(idx);
        }
        let ext_idx = idx - 256;
        if ext_idx == self.extra_cap {
            // `extra_cap` was derived from a page-rounded `new_bytes`, so
            // rounding the capacity-derived length recovers the exact
            // mapping length `mremap` was given.
            let old_bytes = align_up(self.extra_cap * core::mem::size_of::<T>(), page_size());
            let new_cap = if self.extra_cap == 0 {
                1024
            } else {
                self.extra_cap * 2
            };
            // Mapping length (not logical bookkeeping): round to the
            // kernel page size, matching `raw_mremap`'s `old_bytes` above.
            let new_bytes = align_up(new_cap * core::mem::size_of::<T>(), page_size());
            let actual_cap = new_bytes / core::mem::size_of::<T>();
            let new_mem = if self.extra.is_null() {
                unsafe { raw_mmap_noreserve(new_bytes) }
            } else {
                unsafe { raw_mremap(self.extra as *mut u8, old_bytes, new_bytes, true) }
            };
            if new_mem.is_null() {
                return None;
            }
            advise_nohugepage(new_mem, new_bytes);
            self.extra = new_mem as *mut T;
            self.extra_cap = actual_cap;
        }
        // SAFETY: `ext_idx < self.extra_cap`.
        unsafe { self.extra.add(ext_idx).write(val) };
        self.len = idx + 1;
        Some(idx)
    }

    /// Insert `val` at `i`, shifting the tail right. `i <= self.len`.
    pub(super) fn insert_at(&mut self, i: usize, val: T) -> bool {
        debug_assert!(i <= self.len);
        // Grow first so a failed allocation leaves the vector untouched.
        if self.push(val).is_none() {
            return false;
        }
        // `push` wrote `val` at `len - 1`, so slots `[i, len - 1)` move right
        // by one. `inline` and `extra` are SEPARATE allocations, so a single
        // bulk copy would run off the end of `inline` through the
        // `extra`/`extra_cap`/`len` fields; the move is split at index 256.
        let last = self.len - 1;
        // 1) High side first: the `extra` portion shifts up within `extra`.
        if last > 256 {
            let s = i.max(256);
            if s < last {
                unsafe {
                    core::ptr::copy(self.ptr_at(s), self.ptr_at_mut(s + 1), last - s);
                }
            }
        }
        // 2) Boundary handoff: old `inline[255]` becomes `extra[0]`. Read it
        // before the inline shift overwrites slot 255, and write it after
        // the extra shift above has freed `extra[0]`.
        if i <= 255 && last >= 256 {
            let boundary = self.inline[255];
            // SAFETY: `last >= 256` means `extra` holds at least one slot.
            unsafe { self.extra.write(boundary) };
        }
        // 3) Inline portion shifts up; destinations stay <= 255.
        let inline_hi = last.min(255);
        if i < inline_hi {
            unsafe {
                core::ptr::copy(self.ptr_at(i), self.ptr_at_mut(i + 1), inline_hi - i);
            }
        }
        *self.get_mut(i) = val;
        true
    }

    /// Remove `i`, shifting the tail left so index order is preserved.
    pub(super) fn remove(&mut self, i: usize) -> T {
        let removed = *self.get(i);
        let last = self.len - 1;
        // Slots `(i, last]` move left by one, split at index 256 because
        // `inline` and `extra` are separate allocations.
        // 1) Low side first: the inline portion shifts down within `inline`.
        let inline_hi = last.min(255);
        if i < inline_hi {
            unsafe {
                core::ptr::copy(self.ptr_at(i + 1), self.ptr_at_mut(i), inline_hi - i);
            }
        }
        // 2) Boundary handoff: `extra[0]` becomes `inline[255]`. Read it
        // before the extra shift below overwrites `extra[0]`.
        if i <= 255 && last >= 256 {
            // SAFETY: `last >= 256` means `extra` holds at least one slot.
            let boundary = unsafe { self.extra.read() };
            self.inline[255] = boundary;
        }
        // 3) Extra portion shifts down within `extra`.
        if last > 256 {
            let s = i.max(256);
            if s < last {
                unsafe {
                    core::ptr::copy(self.ptr_at(s + 1), self.ptr_at_mut(s), last - s);
                }
            }
        }
        self.len = last;
        // Drop the external mapping once the inline array can hold every
        // live element again, so a one-off segment burst does not pin its
        // metadata mapping for the process lifetime.
        if last <= 256 && !self.extra.is_null() {
            let bytes = align_up(self.extra_cap * core::mem::size_of::<T>(), page_size());
            // SAFETY: `extra` was mapped by `raw_mmap_noreserve`/`raw_mremap`
            // with exactly this page-rounded length and no live element
            // remains in it (`last <= 256`).
            unsafe { raw_munmap(self.extra as *mut u8, bytes) };
            self.extra = null_mut();
            self.extra_cap = 0;
        }
        removed
    }
}

#[cfg(test)]
pub(super) mod meta_vec_tests {
    use super::MetaVec;

    fn contents(v: &MetaVec<usize>) -> Vec<usize> {
        (0..v.len).map(|i| *v.get(i)).collect()
    }

    /// `inline` and `extra` are separate allocations, so a shift that
    /// crosses index 256 must be split at the boundary. A single bulk copy
    /// would run off `inline` through the `extra`/`extra_cap`/`len` fields
    /// and corrupt the table; this test fails on that version.
    #[test]
    fn removing_below_inline_boundary_releases_extra_mapping() {
        let mut v: MetaVec<usize> = MetaVec::new(0);
        for i in 0..400usize {
            assert_eq!(v.push(i), Some(i));
        }
        assert!(!v.extra.is_null());
        for _ in 0..200usize {
            let last = v.len - 1;
            assert_eq!(v.remove(last), last);
        }
        assert!(
            v.extra.is_null(),
            "extra mapping retained after shrink to inline"
        );
        assert_eq!(v.extra_cap, 0);
        assert_eq!(v.len, 200);
        // Must be able to grow across the boundary again after release.
        for i in 200..500usize {
            assert_eq!(v.push(i), Some(i));
        }
        assert_eq!(
            (0..500).map(|i| *v.get(i)).collect::<Vec<_>>(),
            (0..500).collect::<Vec<_>>()
        );
    }

    #[test]
    fn shifts_across_inline_extra_boundary_preserve_order() {
        let mut v: MetaVec<usize> = MetaVec::new(0);
        let mut model: Vec<usize> = Vec::new();
        for i in 0..300usize {
            assert_eq!(v.push(i), Some(i));
            model.push(i);
        }
        assert_eq!(v.len, 300);

        // Below the boundary (inline -> extra handoff), at the very front,
        // and on both exact boundary slots.
        assert!(v.insert_at(5, 1005));
        model.insert(5, 1005);
        assert!(v.insert_at(0, 2005));
        model.insert(0, 2005);
        assert!(v.insert_at(255, 1255));
        model.insert(255, 1255);
        assert!(v.insert_at(256, 1256));
        model.insert(256, 1256);

        // Removals below, at, and above the boundary.
        assert_eq!(v.remove(3), model.remove(3));
        assert_eq!(v.remove(256), model.remove(256));
        assert_eq!(v.remove(258), model.remove(258));
        assert_eq!(v.len, model.len());
        assert_eq!(
            contents(&v),
            model,
            "order corrupted across the 256 boundary"
        );

        let mut sorted = model.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), model.len(), "duplicate or dropped element");
    }
}
