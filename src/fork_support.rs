//! Fork-handler registration for the allocator locks.
#[cfg(all(target_os = "linux", not(miri)))]
mod imp {
    use core::cell::Cell;
    use core::ffi::c_int;
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::thread_local;

    const UNINSTALLED: u64 = 0;
    /// Some thread is inside `pthread_atfork` right now. Waiting threads yield
    /// boundedly and recover orphaned child states; see `install`.
    const INSTALLING: u64 = 1;
    const INSTALLED: u64 = 2;
    const STATE_MASK: u64 = 0b11;
    const PID_SHIFT: u32 = 2;

    /// Bounded spin + yield budget before backing off uncached to avoid AB-BA
    /// deadlocks against glibc's internal atfork / dynamic-linker locks.
    const SPIN_LIMIT: u32 = 64;
    const YIELD_LIMIT: u32 = 256;

    /// Installation state and installer PID packed into one word:
    /// `state | (pid << PID_SHIFT)`. A single CAS publishes both atomically,
    /// closing the window where a fork child could observe `INSTALLING` with
    /// PID 0 and fail to recover.
    static STATE_WORD: AtomicU64 = AtomicU64::new(UNINSTALLED);

    #[inline]
    const fn pack(state: u64, pid: u32) -> u64 {
        state | ((pid as u64) << PID_SHIFT)
    }

    #[inline]
    const fn state_of(word: u64) -> u64 {
        word & STATE_MASK
    }

    #[inline]
    const fn pid_of(word: u64) -> u32 {
        (word >> PID_SHIFT) as u32
    }

    // True only on the thread currently inside `pthread_atfork`. `pthread_atfork`
    // is allowed to allocate internally; such a re-entrant `malloc` must return
    // immediately (uncached) instead of waiting for its own registration or
    // starting a second one.
    thread_local! {
        static IN_INSTALL: Cell<bool> = const { Cell::new(false) };
    }

    /// True when this thread is inside `pthread_atfork`. `try_with` keeps this
    /// panic-free if the TLS is already destroyed during thread teardown.
    #[inline]
    fn in_install() -> bool {
        IN_INSTALL.try_with(|f| f.get()).unwrap_or(false)
    }

    /// Enter the installer role on this thread, returning `None` when this
    /// thread is already inside `pthread_atfork` (a re-entrant `malloc`) or the
    /// TLS is gone during thread teardown. Both cases must return without
    /// waiting or registering: waiting would self-deadlock on the re-entrant
    /// call and registration is meaningless while a thread is tearing down.
    fn enter_install() -> Option<InstallGuard> {
        match IN_INSTALL.try_with(|f| {
            if f.get() {
                false
            } else {
                f.set(true);
                true
            }
        }) {
            Ok(true) => Some(InstallGuard),
            _ => None,
        }
    }

    /// Clears `IN_INSTALL` on drop, so the flag is reset even if
    /// `pthread_atfork` panics through FFI.
    struct InstallGuard;

    impl Drop for InstallGuard {
        fn drop(&mut self) {
            let _ = IN_INSTALL.try_with(|f| f.set(false));
        }
    }

    extern "C" {
        fn pthread_atfork(
            prepare: Option<unsafe extern "C" fn()>,
            parent: Option<unsafe extern "C" fn()>,
            child: Option<unsafe extern "C" fn()>,
        ) -> c_int;
    }

    unsafe extern "C" fn prepare() {
        // SAFETY: runs in the forking thread. Every lock is acquired in the
        // same global order used at runtime (map -> central -> page pools), so
        // no cycle exists and the child receives an unlocked allocator.
        unsafe {
            #[cfg(feature = "c-abi")]
            {
                crate::cabi::atfork_prepare();
            }
            #[cfg(not(feature = "c-abi"))]
            {
                crate::classical::atfork_prepare();
                crate::os::atfork_prepare();
            }
        }
    }

    unsafe extern "C" fn parent() {
        // SAFETY: balanced reverse-order release after `prepare`.
        unsafe {
            #[cfg(feature = "c-abi")]
            {
                crate::cabi::atfork_parent();
            }
            #[cfg(not(feature = "c-abi"))]
            {
                crate::os::atfork_parent();
                crate::classical::atfork_parent();
            }
        }
    }

    unsafe extern "C" fn child() {
        // SAFETY: resets lock words in the single-threaded fork child.
        unsafe {
            #[cfg(feature = "c-abi")]
            {
                crate::cabi::atfork_child();
            }
            #[cfg(not(feature = "c-abi"))]
            {
                crate::os::atfork_child();
                crate::classical::atfork_child();
            }
        }
        // The child must not inherit the parent's committed profile totals or
        // the forking thread's local counters. The parent process is unaffected
        // (copy-on-write). Non-Linux has no atfork handlers, so no call there.
        #[cfg(feature = "profile")]
        crate::profile::fork_reset_child();
    }

    pub(crate) fn install() -> bool {
        // The installer holds NO allocator locks while calling
        // `pthread_atfork`: `maybe_install` runs before the first lock in
        // `big_alloc`, `big_alloc_zeroed` and `try_arm`, the `.init_array` entry
        // runs before `main` and any allocation, and preload's `ensure_atfork`
        // runs before allocation as well.
        if in_install() {
            // Re-entrant `malloc` from inside `pthread_atfork` on the installing
            // thread. Never block or register again: run uncached and let the
            // outer call finish.
            return false;
        }
        let my_pid = std::process::id();
        let mut spins = 0u32;
        let mut yields = 0u32;
        loop {
            let word = STATE_WORD.load(Ordering::Acquire);
            let state = state_of(word);
            if state == INSTALLED {
                return true;
            }
            if state == INSTALLING {
                // Another thread (or a pre-fork parent thread whose child
                // inherited stale `INSTALLING`) owns registration. The owner
                // PID is published atomically with the state transition.
                let owner = pid_of(word);
                if owner != 0 && owner != my_pid {
                    // A fork child cannot resume the parent's installer
                    // thread; reset `INSTALLING` and re-register safely.
                    let _ = STATE_WORD.compare_exchange(
                        word,
                        UNINSTALLED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    continue;
                }
                if spins < SPIN_LIMIT {
                    spins += 1;
                    core::hint::spin_loop();
                } else if yields < YIELD_LIMIT {
                    yields += 1;
                    std::thread::yield_now();
                } else {
                    // Timed out waiting on `INSTALLING`: this thread may hold
                    // an internal libc lock (e.g. `atfork_lock` or loader lock)
                    // that `pthread_atfork` needs. Back off uncached (`DEAD`)
                    // instead of deadlocking.
                    return false;
                }
                continue;
            }
            if STATE_WORD
                .compare_exchange(
                    UNINSTALLED,
                    pack(INSTALLING, my_pid),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                // Registration window: mark this thread re-entrant so a `malloc`
                // performed inside `pthread_atfork` returns immediately instead
                // of waiting on its own `INSTALLING` state. The guard also
                // clears the flag if `pthread_atfork` unwinds.
                let _guard = match enter_install() {
                    Some(g) => g,
                    // TLS disappeared during thread teardown between the check
                    // and the CAS: undo and let the caller run uncached.
                    None => {
                        STATE_WORD.store(UNINSTALLED, Ordering::Release);
                        return false;
                    }
                };
                // SAFETY: first and only registration of these handlers in this
                // state. A failure is NOT latched: early process constructors can
                // run before libc's atfork list is ready on some loaders, and a
                // later allocator slow path should be able to retry.
                let rc = unsafe { pthread_atfork(Some(prepare), Some(parent), Some(child)) };
                // The guard lives until this block ends, i.e. after the state
                // store below: a re-entrant malloc must still see IN_INSTALL.
                if rc == 0 {
                    STATE_WORD.store(INSTALLED, Ordering::Release);
                    return true;
                }
                STATE_WORD.store(UNINSTALLED, Ordering::Release);
                return false;
            }
            // Lost the race to another installer; re-read the state and retry.
        }
    }

    /// Register on allocator slow paths as well as from the constructor: the
    /// `.init_array` entry can be dropped by the linker when this object file
    /// is not otherwise referenced, so lazy registration makes `fork()` safety
    /// independent of link-time reachability. One relaxed load on cold paths
    /// only — the fast path never observes it.
    ///
    /// `install()` is entered for both `UNINSTALLED` and `INSTALLING`: if
    /// another thread is mid-registration this thread must wait for the
    /// handlers to exist rather than proceed unregistered. The re-entrant
    /// `malloc` from the installer's own `pthread_atfork` is distinguished by
    /// the thread-local guard inside `install()` and returns immediately.
    #[inline]
    pub(crate) fn maybe_install() {
        if state_of(STATE_WORD.load(Ordering::Relaxed)) != INSTALLED {
            install();
        }
    }

    pub(crate) fn installed() -> bool {
        state_of(STATE_WORD.load(Ordering::Acquire)) == INSTALLED
    }

    // Process constructor: register before `main`, so a `fork()` racing with
    // allocations in other threads cannot leave locks held in the child.
    #[used]
    #[link_section = ".init_array"]
    static INIT_ARRAY_ENTRY: unsafe extern "C" fn() = {
        unsafe extern "C" fn init() {
            install();
        }
        init
    };

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn packed_state_carries_pid_atomically() {
            let w = pack(INSTALLING, 0xC0FFEE);
            assert_eq!(state_of(w), INSTALLING);
            assert_eq!(pid_of(w), 0xC0FFEE);
            assert_eq!(state_of(pack(INSTALLED, 0)), INSTALLED);
            assert_eq!(state_of(pack(UNINSTALLED, 0)), UNINSTALLED);
            // State bits never bleed into the PID field and vice versa.
            assert_eq!(pid_of(pack(INSTALLED, 1234)), 1234);
        }
    }
}

#[cfg(not(all(target_os = "linux", not(miri))))]
mod stub {
    pub(crate) fn install() -> bool {
        false
    }

    /// No-op: these platforms have no `pthread_atfork` registration to perform.
    #[inline(always)]
    pub(crate) fn maybe_install() {}

    pub(crate) fn installed() -> bool {
        false
    }
}

#[cfg(all(target_os = "linux", not(miri)))]
pub(crate) use imp::{install, installed, maybe_install};
#[cfg(not(all(target_os = "linux", not(miri))))]
pub(crate) use stub::{install, installed, maybe_install};
