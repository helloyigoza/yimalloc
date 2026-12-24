//! `hooks` submodule.
#![allow(dead_code)]
#[allow(unused_imports)]
use super::*;

use super::imp::bump_local;
use super::{align_bucket, size_bucket};

#[inline(always)]
pub(crate) fn note_alloc(size: usize, align: usize) {
    let sb = size_bucket(size);
    let ab = align_bucket(align);
    bump_local(|h| {
        h.alloc_counts[sb] = h.alloc_counts[sb].wrapping_add(1);
        h.alloc_bytes[sb] = h.alloc_bytes[sb].wrapping_add(size as u64);
        h.align_counts[ab] = h.align_counts[ab].wrapping_add(1);
    });
}

#[inline(always)]
pub(crate) fn note_dealloc(size: usize) {
    let sb = size_bucket(size);
    bump_local(|h| {
        h.dealloc_counts[sb] = h.dealloc_counts[sb].wrapping_add(1);
        h.dealloc_bytes[sb] = h.dealloc_bytes[sb].wrapping_add(size as u64);
    });
}

#[inline(always)]
pub(crate) fn note_alloc_fail() {
    bump_local(|h| {
        h.alloc_fail_count = h.alloc_fail_count.wrapping_add(1);
    });
}

#[inline(always)]
pub(crate) fn note_alloc_zeroed(size: usize, align: usize, success: bool) {
    if !success {
        note_alloc_fail();
        return;
    }
    let sb = size_bucket(size);
    let ab = align_bucket(align);
    bump_local(|h| {
        h.alloc_counts[sb] = h.alloc_counts[sb].wrapping_add(1);
        h.alloc_bytes[sb] = h.alloc_bytes[sb].wrapping_add(size as u64);
        h.align_counts[ab] = h.align_counts[ab].wrapping_add(1);
        h.alloc_zeroed_count = h.alloc_zeroed_count.wrapping_add(1);
    });
}

#[inline(always)]
pub(crate) fn note_realloc_success(old_size: usize, new_size: usize, align: usize) {
    let old_b = size_bucket(old_size);
    let new_b = size_bucket(new_size);
    let ab = align_bucket(align);
    let transition = old_size != new_size || old_b != new_b;
    bump_local(|h| {
        h.realloc_count = h.realloc_count.wrapping_add(1);
        if transition {
            h.dealloc_counts[old_b] = h.dealloc_counts[old_b].wrapping_add(1);
            h.dealloc_bytes[old_b] = h.dealloc_bytes[old_b].wrapping_add(old_size as u64);
            h.alloc_counts[new_b] = h.alloc_counts[new_b].wrapping_add(1);
            h.alloc_bytes[new_b] = h.alloc_bytes[new_b].wrapping_add(new_size as u64);
            h.align_counts[ab] = h.align_counts[ab].wrapping_add(1);
        }
    });
}

#[inline(always)]
pub(crate) fn note_realloc_null_success() {
    bump_local(|h| {
        h.realloc_count = h.realloc_count.wrapping_add(1);
    });
}

#[inline(always)]
pub(crate) fn note_realloc_fail() {
    note_alloc_fail();
}

macro_rules! slow_inc_fns {
    ($(($fn_name:ident, $field:ident)),* $(,)?) => {
        $(
            #[inline(always)]
            pub(crate) fn $fn_name() {
                bump_local(|h| {
                    h.slow.$field = h.slow.$field.wrapping_add(1);
                });
            }
        )*
    };
}

slow_inc_fns! {
    (note_refill, refill),
    (note_flush_slow, flush_slow),
    (note_flush_coldest, flush_coldest),
    (note_alloc_slow, alloc_slow),
    (note_dealloc_overflow, dealloc_overflow),
    (note_transfer_push, transfer_push),
    (note_transfer_pop, transfer_pop),
    (note_central_lock, central_lock),
    (note_new_page, new_page),
    (note_page_unmap, page_unmap),
    (note_try_arm, try_arm),
    (note_large_cache_hit, large_cache_hit),
    (note_large_cache_miss, large_cache_miss),
    (note_large_cache_push, large_cache_push),
    (note_large_bin_hit, large_bin_hit),
    (note_large_bin_miss, large_bin_miss),
    (note_huge_cache_hit, huge_cache_hit),
    (note_huge_cache_miss, huge_cache_miss),
    (note_huge_cache_evict, huge_cache_evict),
    (note_huge_cache_push, huge_cache_push),
    (note_oom_purge, oom_purge),
    (note_purge_call, purge_calls),
    (note_purge_warm_call, purge_warm_calls),
    (note_purge_large_bin_call, purge_large_bin_calls),
    (note_thread_exit_drains, thread_exit_drains),
    (note_small_page_alloc, small_page_alloc),
    (note_small_page_free, small_page_free),
    (note_big_alloc, big_alloc),
    (note_big_alloc_zeroed, big_alloc_zeroed),
    (note_big_dealloc, big_dealloc),
}

#[inline(always)]
pub(crate) fn note_purge_bytes(bytes: usize) {
    bump_local(|h| {
        h.slow.purge_bytes = h.slow.purge_bytes.wrapping_add(bytes as u64);
    });
}

#[inline(always)]
pub(crate) fn note_thread_exit_cached_bytes(bytes: usize) {
    bump_local(|h| {
        h.slow.thread_exit_cached_bytes =
            h.slow.thread_exit_cached_bytes.wrapping_add(bytes as u64);
    });
}
