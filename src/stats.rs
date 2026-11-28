//! Global allocator statistics and Linux RSS helpers.
//!
//! Accounting is a **compile-time** decision: the four global atomics exist
//! only when the `stats` cargo feature is enabled (or under `cfg(test)`, so the
//! crate's own unit tests always exercise the real counters). Without the
//! feature every `note_alloc`/`note_dealloc` call compiles to nothing and
//! `heap_stats()` reports zeros — see [`stats_enabled`].
//!
//! `total_allocated`/`total_deallocated` count *operations*, not bytes.
//!
//! Note for integrators: `cfg(test)` is only set for the crate's own unit tests,
//! not for integration tests under `tests/`. Those see accounting disabled
//! unless they are run with `--features stats`; gate assertions on
//! [`stats_enabled`].
//!
//! RSS helpers are deliberately **not** gated: they are diagnostic functions
//! called a handful of times per process (never per allocation), so removing
//! them would only break callers without buying any hot-path speed.

/// True when the per-operation counters are compiled in.
///
/// `const`, so callers can use it in `if` statements that the optimiser folds
/// away entirely in the disabled configuration.
pub const fn stats_enabled() -> bool {
    cfg!(any(feature = "stats", test))
}

/// Snapshot of the global counters. All fields are cumulative operation counts
/// except `live_*`, which are current values. Counters use relaxed wrapping
/// atomics, so a snapshot taken under concurrency may be momentarily
/// inconsistent across fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    pub live_bytes: usize,
    pub live_allocations: usize,
    pub total_allocated: usize,
    pub total_deallocated: usize,
}

#[cfg(any(feature = "stats", test))]
mod imp {
    use super::HeapStats;
    use core::sync::atomic::{AtomicUsize, Ordering};

    static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
    static LIVE_ALLOCS: AtomicUsize = AtomicUsize::new(0);
    static TOTAL_ALLOCS: AtomicUsize = AtomicUsize::new(0);
    static TOTAL_DEALLOCS: AtomicUsize = AtomicUsize::new(0);

    #[inline]
    pub(crate) fn note_alloc(size: usize) {
        LIVE_BYTES.fetch_add(size, Ordering::Relaxed);
        LIVE_ALLOCS.fetch_add(1, Ordering::Relaxed);
        TOTAL_ALLOCS.fetch_add(1, Ordering::Relaxed);
    }

    /// Three unconditional `fetch_*` operations, no CAS loop.
    ///
    /// `GlobalAlloc` guarantees that every deallocation matches an earlier
    /// allocation with the same layout, so at the moment of a dealloc
    /// `LIVE_BYTES >= size` and `LIVE_ALLOCS >= 1` for a correct program:
    /// underflow is impossible and a compare-exchange retry loop was pure cost
    /// (up to four RMWs per free in the worst case). A `debug_assert!` on the
    /// shared counters is intentionally absent: it would need an extra load and
    /// would be racy, because a concurrent dealloc legitimately lowers the
    /// counter between our load and our subtract. The only way to observe
    /// wraparound is calling `reset_stats()` while blocks are still live (tests
    /// do this only around balanced churn).
    #[inline]
    pub(crate) fn note_dealloc(size: usize) {
        LIVE_BYTES.fetch_sub(size, Ordering::Relaxed);
        LIVE_ALLOCS.fetch_sub(1, Ordering::Relaxed);
        TOTAL_DEALLOCS.fetch_add(1, Ordering::Relaxed);
    }

    /// In-place resize of a live block (same size class / System realloc):
    /// adjusts `LIVE_BYTES` only; operation counts are unchanged.
    #[inline]
    pub(crate) fn note_realloc(old: usize, new: usize) {
        if new >= old {
            LIVE_BYTES.fetch_add(new - old, Ordering::Relaxed);
        } else {
            LIVE_BYTES.fetch_sub(old - new, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn snapshot() -> HeapStats {
        HeapStats {
            live_bytes: LIVE_BYTES.load(Ordering::Relaxed),
            live_allocations: LIVE_ALLOCS.load(Ordering::Relaxed),
            total_allocated: TOTAL_ALLOCS.load(Ordering::Relaxed),
            total_deallocated: TOTAL_DEALLOCS.load(Ordering::Relaxed),
        }
    }

    #[inline]
    pub(crate) fn clear() {
        LIVE_BYTES.store(0, Ordering::Relaxed);
        LIVE_ALLOCS.store(0, Ordering::Relaxed);
        TOTAL_ALLOCS.store(0, Ordering::Relaxed);
        TOTAL_DEALLOCS.store(0, Ordering::Relaxed);
    }
}

#[cfg(not(any(feature = "stats", test)))]
mod imp {
    use super::HeapStats;

    #[inline(always)]
    pub(crate) fn note_alloc(_size: usize) {}

    #[inline(always)]
    pub(crate) fn note_dealloc(_size: usize) {}

    #[inline(always)]
    pub(crate) fn note_realloc(_old: usize, _new: usize) {}

    #[inline(always)]
    pub(crate) fn snapshot() -> HeapStats {
        HeapStats::default()
    }

    #[inline(always)]
    pub(crate) fn clear() {}
}

pub(crate) use imp::{clear, note_alloc, note_dealloc, note_realloc, snapshot};

/// Current counter snapshot (all zeros when the `stats` feature is disabled).
pub fn heap_stats() -> HeapStats {
    snapshot()
}

/// Zero the counters. No-op when the `stats` feature is disabled.
///
/// Only sound for balanced heaps: resetting while blocks are live makes the
/// later deallocation subtract from a zeroed counter.
pub fn reset_stats() {
    clear()
}

/// Serialises accounting-sensitive tests in one process (stats are global).
#[cfg(test)]
pub(crate) static TEST_STATS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Parse "VmRSS:" and "VmHWM:" lines (values are kB) from /proc/self/status.
fn parse_status(buf: &[u8]) -> (Option<usize>, Option<usize>) {
    let mut rss = None;
    let mut hwm = None;
    for line in buf.split(|&b| b == b'\n') {
        let (key, rest) = match line.iter().position(|&b| b == b':') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => continue,
        };
        let value = rest
            .iter()
            .skip_while(|&&b| b == b' ' || b == b'\t')
            .take_while(|&&b| b.is_ascii_digit())
            .fold(0usize, |acc, &b| {
                acc.saturating_mul(10).saturating_add((b - b'0') as usize)
            });
        let mut rest_iter = rest.iter().skip_while(|&&b| b == b' ' || b == b'\t');
        if rest_iter.next().map_or(true, |&b| !b.is_ascii_digit()) {
            continue;
        }
        if key == b"VmRSS" {
            rss = Some(value.saturating_mul(1024));
        } else if key == b"VmHWM" {
            hwm = Some(value.saturating_mul(1024));
        }
    }
    (rss, hwm)
}

fn status_bytes() -> Option<[u8; 8192]> {
    use std::io::Read;
    let mut file = std::fs::File::open("/proc/self/status").ok()?;
    let mut buf = [0u8; 8192];
    let n = file.read(&mut buf).ok()?;
    if n == 0 {
        return None;
    }
    Some(buf)
}

/// Current resident set size in bytes, from `/proc/self/status` VmRSS.
///
/// Available in every feature configuration (never called per allocation).
pub fn current_rss_bytes() -> Option<usize> {
    let buf = status_bytes()?;
    parse_status(&buf).0
}

/// Peak resident set size in bytes, from `/proc/self/status` VmHWM.
///
/// Available in every feature configuration (never called per allocation).
pub fn peak_rss_bytes() -> usize {
    match status_bytes() {
        Some(buf) => parse_status(&buf).1.unwrap_or(0),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_status_parse() {
        let text = b"Name:\ttest\nVmRSS:\t  1234 kB\nVmHWM: 5678 kB\nVmSize: 9 kB\n";
        assert_eq!(parse_status(text), (Some(1234 * 1024), Some(5678 * 1024)));
        assert_eq!(
            parse_status(b"VmRSS: xyz kB\nVmHWM: 12 kB\n"),
            (None, Some(12 * 1024))
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn real_status_smoke() {
        let buf = status_bytes().expect("/proc/self/status readable");
        let (rss, hwm) = parse_status(&buf);
        assert!(rss.unwrap_or(0) > 0);
        assert!(hwm.unwrap_or(0) >= rss.unwrap_or(0));
    }

    #[test]
    fn counters_use_operation_semantics() {
        let _guard = TEST_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(stats_enabled(), "unit tests must always have counters");
        reset_stats();
        note_alloc(64);
        note_alloc(16);
        note_dealloc(64);
        let s = heap_stats();
        assert_eq!(s.total_allocated, 2);
        assert_eq!(s.total_deallocated, 1);
        assert_eq!(s.live_bytes, 16);
        assert_eq!(s.live_allocations, 1);
        reset_stats();
        assert_eq!(heap_stats(), HeapStats::default());
    }

    #[test]
    fn dealloc_after_alloc_never_wraps() {
        let _guard = TEST_STATS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_stats();
        // Balanced churn keeps LIVE_BYTES at zero: fetch_sub cannot wrap.
        for size in [16usize, 32, 4096, 65536] {
            note_alloc(size);
            note_dealloc(size);
        }
        let s = heap_stats();
        assert_eq!(s.live_bytes, 0);
        assert_eq!(s.live_allocations, 0);
        assert_eq!(s.total_allocated, 4);
        assert_eq!(s.total_deallocated, 4);
    }
}
