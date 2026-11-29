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

/// Strictly parse the `value unit` part of a `/proc/self/status` line.
///
/// Accepted shape: optional spaces/tabs, one or more ASCII digits, optional
/// spaces/tabs, the exact case-sensitive unit `kB`, optional spaces/tabs, then
/// end of line. A missing/truncated/mistyped unit (`k`, `kb`, `MB`) or trailing
/// junk is rejected. The digit fold and the final `* 1024` use checked
/// arithmetic, so an absurd value is unparseable rather than saturated.
fn parse_kb_value(rest: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    let digits_start = i;
    let mut value: usize = 0;
    while i < rest.len() && rest[i].is_ascii_digit() {
        value = value
            .checked_mul(10)?
            .checked_add((rest[i] - b'0') as usize)?;
        i += 1;
    }
    if i == digits_start {
        return None; // at least one digit is required
    }
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    if rest.get(i) != Some(&b'k') || rest.get(i + 1) != Some(&b'B') {
        return None;
    }
    i += 2;
    while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\t') {
        i += 1;
    }
    if i != rest.len() {
        return None; // trailing junk such as "kB extra"
    }
    value.checked_mul(1024)
}

/// Parse "VmRSS:" and "VmHWM:" lines (values are kB) from /proc/self/status.
///
/// Lines whose value does not have the strict `digits kB` shape are ignored
/// (so `Name:`, `VmPeak:` and malformed fields never contribute). If the same
/// key appears more than once (synthetic input only; Linux emits each key
/// exactly once), the **last** occurrence wins, even when that occurrence is
/// malformed and leaves the field `None`.
fn parse_status(buf: &[u8]) -> (Option<usize>, Option<usize>) {
    let mut rss = None;
    let mut hwm = None;
    for line in buf.split(|&b| b == b'\n') {
        let (key, rest) = match line.iter().position(|&b| b == b':') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => continue,
        };
        let slot = match key {
            b"VmRSS" => &mut rss,
            b"VmHWM" => &mut hwm,
            _ => continue,
        };
        *slot = parse_kb_value(rest);
    }
    (rss, hwm)
}

/// Read `/proc/self/status` into a fixed buffer, returning `(bytes_filled, buf)`.
///
/// Loops on `read` until EOF or the buffer is full, retrying `Interrupted`, so a
/// short read never silently truncates. `[u8; 8192]` (not `Vec`) keeps this
/// diagnostic path allocation-free. On Linux `VmRSS`/`VmHWM` live in the first
/// ~1 KiB of the file, so exhausting 8 KiB without EOF is harmless: parsing the
/// filled prefix still sees both fields. Returns `None` on open failure, an
/// error before any byte was read, or an empty file; a read error after some
/// bytes keeps the partial snapshot.
fn status_bytes() -> Option<(usize, [u8; 8192])> {
    use std::io::Read;
    let mut file = std::fs::File::open("/proc/self/status").ok()?;
    let mut buf = [0u8; 8192];
    let mut off = 0;
    loop {
        if off == buf.len() {
            break; // buffer full: VmRSS/VmHWM are in the first ~1 KiB anyway
        }
        match file.read(&mut buf[off..]) {
            Ok(0) => break, // EOF
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if off == 0 {
                    return None;
                }
                break;
            }
        }
    }
    if off == 0 {
        None
    } else {
        Some((off, buf))
    }
}

/// Current resident set size in bytes, from `/proc/self/status` VmRSS.
///
/// Available in every feature configuration (never called per allocation).
pub fn current_rss_bytes() -> Option<usize> {
    let (n, buf) = status_bytes()?;
    parse_status(&buf[..n]).0
}

/// Peak resident set size in bytes, from `/proc/self/status` VmHWM.
///
/// Available in every feature configuration (never called per allocation).
pub fn peak_rss_bytes() -> usize {
    match status_bytes() {
        Some((n, buf)) => parse_status(&buf[..n]).1.unwrap_or(0),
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
        let (n, buf) = status_bytes().expect("/proc/self/status readable");
        assert!(n > 0);
        let (rss, hwm) = parse_status(&buf[..n]);
        assert!(rss.unwrap_or(0) > 0);
        assert!(hwm.unwrap_or(0) >= rss.unwrap_or(0));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn status_bytes_returns_consistent_snapshot() {
        // Both helpers read /proc/self/status separately, so this is not one
        // atomic snapshot; VmHWM is a monotone high-water mark, hence reading
        // it after VmRSS must still yield peak >= current.
        let current = current_rss_bytes();
        let peak = peak_rss_bytes();
        assert!(current.is_some(), "current_rss_bytes must be Some on Linux");
        assert!(peak > 0, "peak_rss_bytes must be > 0 on Linux");
        if let Some(c) = current {
            assert!(peak >= c, "peak {peak} < current {c}");
        }
    }

    #[test]
    fn parse_status_rejects_bad_units_and_truncation() {
        // (input, expected (rss, hwm))
        type Case<'a> = (&'a [u8], (Option<usize>, Option<usize>));
        let cases: &[Case<'_>] = &[
            (
                b"VmRSS:\t 1234 kB\nVmHWM: 5678 kB\n",
                (Some(1234 * 1024), Some(5678 * 1024)),
            ),
            (b"VmRSS: 1234 MB\n", (None, None)),
            (b"VmRSS: 1234\n", (None, None)),
            (b"VmRSS: 12 k", (None, None)),
            (b"VmRSS: 12 kB", (Some(12 * 1024), None)),
            (b"VmRSS: 999999999999999999999999 kB\n", (None, None)),
            (b"VmRSS: 5 kB extra\n", (None, None)),
            (b"Name:\ttest\n", (None, None)),
        ];
        for (input, expected) in cases {
            assert_eq!(
                parse_status(input),
                *expected,
                "input: {:?}",
                String::from_utf8_lossy(input)
            );
        }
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
