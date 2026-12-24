//! `guarded` submodule.
#[allow(unused_imports)]
use super::*;

// ------------------------------------------- Guarded Large Cache (hardening)
// Retains standalone `PROT_NONE`-guarded extents without unmapping them.
// Payload is `mprotect(PROT_NONE)` on free (so dangling access faults with
// SIGSEGV and guard pages remain intact) and `mprotect(RW)` on exact hit.
// Guard pages stay `PROT_NONE` at all times. Capacity and total bytes are
// bounded and drained by `purge()` / OOM recovery.
#[cfg(feature = "hardening")]
pub(super) mod guarded_large_cache {
    use super::*;
    use core::sync::atomic::AtomicBool;

    pub(in super::super) const SLOTS: usize = 16;
    pub(in super::super) const MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = 256 * 1024;

    #[derive(Clone, Copy)]
    pub(in super::super) struct Entry {
        pub user: usize,
        pub req: usize,
        pub align: usize,
        pub total_span: usize, // page + req + page from guard_pre
    }

    const EMPTY: Entry = Entry {
        user: 0,
        req: 0,
        align: 0,
        total_span: 0,
    };

    pub(in super::super) struct Cache {
        pub entries: [Entry; SLOTS],
        pub len: usize,
        pub bytes: usize,
        pub cursor: usize,
    }

    pub(in super::super) static CACHE: ForkMutex<Cache> = ForkMutex::new(Cache {
        entries: [EMPTY; SLOTS],
        len: 0,
        bytes: 0,
        cursor: 0,
    });
    pub(in super::super) static NONEMPTY: AtomicBool = AtomicBool::new(false);

    pub(in super::super) fn pop(req: usize, align: usize) -> *mut u8 {
        if !NONEMPTY.load(Ordering::Relaxed) {
            return null_mut();
        }
        let hit = {
            let mut c = lock(&CACHE);
            let mut found = null_mut();
            let mut i = 0usize;
            while i < c.len {
                let e = c.entries[i];
                if e.req == req && e.align == align {
                    let new_len = c.len - 1;
                    c.len = new_len;
                    c.bytes -= e.req;
                    let last = c.entries[new_len];
                    c.entries[i] = last;
                    c.entries[new_len] = EMPTY;
                    found = e.user as *mut u8;
                    break;
                }
                i += 1;
            }
            NONEMPTY.store(c.len > 0, Ordering::Relaxed);
            found
        };
        if !hit.is_null() {
            if unsafe { raw_mprotect(hit, req, PROT_READ | PROT_WRITE) } {
                return hit;
            }
            let page = page_size();
            unsafe { raw_munmap((hit as usize - page) as *mut u8, page + req + page) };
            return null_mut();
        }
        null_mut()
    }

    /// Try to retain a guarded standalone extent in the cache. Returns
    /// `true` if cached (ownership transferred); on `false` caller unmaps.
    pub(in super::super) fn push(user: usize, req: usize, align: usize) -> bool {
        let page = page_size();
        let total_span = page + req + page;
        if req > MAX_ENTRY_BYTES || align != page {
            return false;
        }
        let mut evict = [(0usize, 0usize); SLOTS + 1];
        let mut n_evict = 0usize;
        let mut pushed = false;
        {
            let mut c = lock(&CACHE);
            while c.len == SLOTS || (c.len > 0 && c.bytes + req > MAX_TOTAL_BYTES) {
                let cur_len = c.len;
                if cur_len == 0 {
                    break;
                }
                let idx = c.cursor % cur_len;
                c.cursor = c.cursor.wrapping_add(1);
                let old = c.entries[idx];
                let last = c.entries[cur_len - 1];
                c.entries[idx] = last;
                c.entries[cur_len - 1] = EMPTY;
                c.len = cur_len - 1;
                c.bytes -= old.req;
                evict[n_evict] = (old.user - page, old.total_span);
                n_evict += 1;
            }
            let cur_len = c.len;
            if cur_len < SLOTS
                && c.bytes + req <= MAX_TOTAL_BYTES
                && unsafe { raw_mprotect(user as *mut u8, req, PROT_NONE) }
            {
                c.entries[cur_len] = Entry {
                    user,
                    req,
                    align,
                    total_span,
                };
                c.len = cur_len + 1;
                c.bytes += req;
                NONEMPTY.store(true, Ordering::Relaxed);
                pushed = true;
            }
        }
        for &(p, l) in &evict[..n_evict] {
            unsafe { raw_munmap(p as *mut u8, l) };
        }
        pushed
    }

    pub(in super::super) fn purge() -> usize {
        if !NONEMPTY.load(Ordering::Relaxed) {
            return 0;
        }
        let mut unmap = [(0usize, 0usize); SLOTS];
        let mut n = 0usize;
        let freed;
        {
            let mut c = lock(&CACHE);
            freed = c.bytes;
            let cur_len = c.len;
            for slot in c.entries.iter_mut().take(cur_len) {
                let e = *slot;
                unmap[n] = (e.user - page_size(), e.total_span);
                n += 1;
                *slot = EMPTY;
            }
            c.len = 0;
            c.bytes = 0;
            NONEMPTY.store(false, Ordering::Relaxed);
        }
        for &(p, l) in &unmap[..n] {
            unsafe { raw_munmap(p as *mut u8, l) };
        }
        freed
    }
}
