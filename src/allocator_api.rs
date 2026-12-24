//! Nightly-only `core::alloc::Allocator` implementations (`allocator-api` feature).
//!
//! This module is only compiled when `--features allocator-api` is enabled on a
//! Nightly compiler (the crate root enables `feature(allocator_api)` under the
//! same `cfg`). Stable builds (MSRV 1.80) never see this module.
//!
//! All methods delegate once to the type's existing `GlobalAlloc` implementation
//! (`alloc`, `alloc_zeroed`, `dealloc`), so internal accounting / profile hooks
//! fire exactly once per operation and no internal entry point is double-counted.
//! `grow` / `grow_zeroed` / `shrink` use the trait's default implementations
//! (allocate + copy + deallocate), which satisfy the `Allocator` contract.

use core::alloc::{AllocError, Allocator, GlobalAlloc, Layout};
use core::ptr::NonNull;

macro_rules! impl_allocator {
    ($ty:ty) => {
        // SAFETY: `allocate`/`allocate_zeroed` return non-null pointers (or
        // `Err(AllocError)` on OOM) with alignment and size matching `layout`,
        // and a slice length equal to `layout.size()`. `deallocate` forwards
        // the caller-guaranteed `ptr`/`layout` verbatim to `GlobalAlloc::dealloc`.
        unsafe impl Allocator for $ty {
            #[inline]
            fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                // SAFETY: GlobalAlloc contract forwarded verbatim.
                let p = unsafe { <Self as GlobalAlloc>::alloc(self, layout) };
                let nonnull = NonNull::new(p).ok_or(AllocError)?;
                Ok(NonNull::slice_from_raw_parts(nonnull, layout.size()))
            }

            #[inline]
            fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                // SAFETY: GlobalAlloc contract forwarded verbatim.
                let p = unsafe { <Self as GlobalAlloc>::alloc_zeroed(self, layout) };
                let nonnull = NonNull::new(p).ok_or(AllocError)?;
                Ok(NonNull::slice_from_raw_parts(nonnull, layout.size()))
            }

            #[inline]
            unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
                // SAFETY: caller of `Allocator::deallocate` guarantees `ptr`
                // came from this allocator with `layout`.
                unsafe { <Self as GlobalAlloc>::dealloc(self, ptr.as_ptr(), layout) };
            }
        }
    };
}

impl_allocator!(crate::Yimalloc);
impl_allocator!(crate::profiles::EscapeAgent);
impl_allocator!(crate::profiles::FudChartsApp);
impl_allocator!(crate::profiles::FudChartsFootprint);
