//! Growable `Copy` table backed by `VirtualAlloc`.
//!
//! Used for segment directories and side tables. Growth never calls
//! `std::alloc::System`, so it is safe while yimalloc is the global allocator.

use super::vm;
use core::ptr::null_mut;

pub(super) struct Table<T: Copy> {
    ptr: *mut T,
    len: usize,
    cap: usize,
}

// SAFETY: the table owns its `VirtualAlloc` buffer exclusively; `ForkMutex`
// serializes mutation, and `T: Copy` values are plain data.
unsafe impl<T: Copy + Send> Send for Table<T> {}

impl<T: Copy> Table<T> {
    pub(super) const fn new() -> Self {
        Self {
            ptr: null_mut(),
            len: 0,
            cap: 0,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn get(&self, index: usize) -> T {
        debug_assert!(index < self.len);
        // SAFETY: `index` is in `0..len` and `ptr` holds `len` initialized `T`s.
        unsafe { *self.ptr.add(index) }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: usize) -> &mut T {
        debug_assert!(index < self.len);
        // SAFETY: exclusive `&mut self` and `index < len`.
        unsafe { &mut *self.ptr.add(index) }
    }

    pub(super) fn insert_at(&mut self, index: usize, value: T) -> bool {
        if index > self.len {
            return false;
        }
        if !self.reserve(self.len + 1) {
            return false;
        }
        // SAFETY: `reserve` ensured capacity for `len + 1` elements; shifting
        // right by one opens `index` without overlapping uninit tail writes.
        unsafe {
            if index < self.len {
                core::ptr::copy(
                    self.ptr.add(index),
                    self.ptr.add(index + 1),
                    self.len - index,
                );
            }
            self.ptr.add(index).write(value);
        }
        self.len += 1;
        true
    }

    pub(super) fn push(&mut self, value: T) -> bool {
        self.insert_at(self.len, value)
    }

    pub(super) fn remove(&mut self, index: usize) -> Option<T> {
        if index >= self.len {
            return None;
        }
        let value = self.get(index);
        // SAFETY: shift the tail left over `index`; `len` live elements exist.
        unsafe {
            if index + 1 < self.len {
                core::ptr::copy(
                    self.ptr.add(index + 1),
                    self.ptr.add(index),
                    self.len - index - 1,
                );
            }
        }
        self.len -= 1;
        Some(value)
    }

    pub(super) fn swap_remove(&mut self, index: usize) -> Option<T> {
        if index >= self.len {
            return None;
        }
        let value = self.get(index);
        let last = self.len - 1;
        if index != last {
            let tail = self.get(last);
            *self.get_mut(index) = tail;
        }
        self.len -= 1;
        Some(value)
    }

    fn reserve(&mut self, need: usize) -> bool {
        if need <= self.cap {
            return true;
        }
        let mut cap = self.cap.max(8);
        while cap < need {
            cap = match cap.checked_mul(2) {
                Some(v) => v,
                None => return false,
            };
        }
        let bytes = match cap.checked_mul(core::mem::size_of::<T>()) {
            Some(v) => v,
            None => return false,
        };
        let raw = unsafe { vm::reserve_commit(bytes) };
        if raw.is_null() {
            return false;
        }
        let next = raw as *mut T;
        if self.len != 0 {
            // SAFETY: `next` has room for `cap >= len` elements and `ptr` holds
            // `len` initialized values.
            unsafe { core::ptr::copy_nonoverlapping(self.ptr, next, self.len) };
        }
        if !self.ptr.is_null() {
            unsafe { vm::release(self.ptr as *mut u8) };
        }
        self.ptr = next;
        self.cap = cap;
        true
    }
}
