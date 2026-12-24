//! Sorted 2 MiB segment tag table for C-ABI pointer classification.
//!
//! Linux uses a lazy radix over the kernel VA space. Windows user VA is sparse
//! enough that a sorted `(base, tag)` table is sufficient and stays allocation-
//! free on the lookup path after the table itself has been grown with
//! `VirtualAlloc`.

use super::table::Table;
use super::vm::SEG_SHIFT;
use crate::sync::ForkMutex;

#[cfg(feature = "c-abi")]
pub(super) const SEG_TAG_SMALL: u8 = 1;
#[cfg(feature = "c-abi")]
pub(super) const SEG_TAG_LARGE: u8 = 2;
const SEG_TAG_UNKNOWN: u8 = 0;

#[derive(Clone, Copy)]
struct Entry {
    base: usize,
    tag: u8,
}

struct SegTable {
    entries: Table<Entry>,
}

static SEGS: ForkMutex<SegTable> = ForkMutex::new(SegTable {
    entries: Table::new(),
});

fn find(table: &SegTable, base: usize) -> Option<usize> {
    let mut lo = 0usize;
    let mut hi = table.entries.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let got = table.entries.get(mid).base;
        if got == base {
            return Some(mid);
        }
        if got < base {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

fn insert_pos(table: &SegTable, base: usize) -> usize {
    let mut lo = 0usize;
    let mut hi = table.entries.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if table.entries.get(mid).base < base {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub(super) fn set_tag(seg_base: usize, tag: u8) -> bool {
    let mut table = SEGS.lock();
    if tag == SEG_TAG_UNKNOWN {
        if let Some(i) = find(&table, seg_base) {
            table.entries.remove(i);
        }
        return true;
    }
    if let Some(i) = find(&table, seg_base) {
        table.entries.get_mut(i).tag = tag;
        return true;
    }
    let pos = insert_pos(&table, seg_base);
    table.entries.insert_at(
        pos,
        Entry {
            base: seg_base,
            tag,
        },
    )
}

pub(super) fn tag(ptr: usize) -> u8 {
    if ptr == 0 {
        return SEG_TAG_UNKNOWN;
    }
    let base = ptr & !((1usize << SEG_SHIFT) - 1);
    let table = SEGS.lock();
    match find(&table, base) {
        Some(i) => table.entries.get(i).tag,
        None => SEG_TAG_UNKNOWN,
    }
}

pub(super) fn contains_small_page(ptr: usize) -> bool {
    tag(ptr) == 1
}

#[allow(dead_code)]
pub(super) fn unlock_raw() {
    // SAFETY: atfork prepare/parent pairing; Windows never forks, but the
    // shared `os` surface still exposes the hooks.
    unsafe { SEGS.unlock_raw() };
}

#[allow(dead_code)]
pub(super) fn unlock_fork_child() {
    unsafe { SEGS.unlock_fork_child() };
}
