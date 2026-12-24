//! `rss` submodule.
#[allow(unused_imports)]
use super::*;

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
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_kb_value(rest: &[u8]) -> Option<usize> {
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
#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_status(buf: &[u8]) -> (Option<usize>, Option<usize>) {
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
#[cfg(target_os = "linux")]
pub(super) fn status_bytes() -> Option<(usize, [u8; 8192])> {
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

/// Current resident set size in bytes.
///
/// Linux reads `VmRSS` from `/proc/self/status`. Windows reads
/// `WorkingSetSize` from `GetProcessMemoryInfo`. Other platforms return `None`.
/// Available in every feature configuration (never called per allocation).
pub fn current_rss_bytes() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let (n, buf) = status_bytes()?;
        parse_status(&buf[..n]).0
    }
    #[cfg(target_os = "windows")]
    {
        windows_memory_counters().map(|(rss, _)| rss)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Peak resident set size in bytes.
///
/// Linux reads `VmHWM` from `/proc/self/status`. Windows reads
/// `PeakWorkingSetSize` from `GetProcessMemoryInfo`. Other platforms return 0.
/// Available in every feature configuration (never called per allocation).
pub fn peak_rss_bytes() -> usize {
    #[cfg(target_os = "linux")]
    {
        match status_bytes() {
            Some((n, buf)) => parse_status(&buf[..n]).1.unwrap_or(0),
            None => 0,
        }
    }
    #[cfg(target_os = "windows")]
    {
        windows_memory_counters().map(|(_, peak)| peak).unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        0
    }
}

#[cfg(target_os = "windows")]
pub(super) fn windows_memory_counters() -> Option<(usize, usize)> {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool: usize,
        quota_paged_pool: usize,
        quota_peak_non_paged_pool: usize,
        quota_non_paged_pool: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCounters {
        cb: core::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool: 0,
        quota_paged_pool: 0,
        quota_peak_non_paged_pool: 0,
        quota_non_paged_pool: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    // SAFETY: `counters` is a valid writable `PROCESS_MEMORY_COUNTERS` whose
    // `cb` field matches the struct size; the pseudo-handle from
    // `GetCurrentProcess` does not need to be closed.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        None
    } else {
        Some((counters.working_set_size, counters.peak_working_set_size))
    }
}
