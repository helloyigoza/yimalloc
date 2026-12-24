//! Fork-safe mutual-exclusion primitive (`ForkMutex`).
//!
//! Uses a single 32-bit atomic word (`0` = unlocked, `1` = locked uncontended,
//! `2` = locked with potential waiters), Linux `SYS_futex` private wait/wake on
//! Linux `x86_64`/`aarch64` outside Miri, Windows `WaitOnAddress` /
//! `WakeByAddressSingle` on Windows outside Miri, and `std::thread::yield_now()`
//! elsewhere. Unlike `std::sync::Mutex`, it provides explicit raw acquire and
//! release methods so `pthread_atfork(prepare, parent, child)` handlers can
//! serialize and cleanly reset locks across `fork()`.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};

pub(crate) struct ForkMutex<T> {
    state: AtomicU32,
    data: UnsafeCell<T>,
}

// SAFETY: mutual exclusion guarantees `&mut T` access to at most one thread at a time.
unsafe impl<T: Send> Sync for ForkMutex<T> {}
// SAFETY: `ForkMutex<T>` owns `T` and adds no thread-affine state.
unsafe impl<T: Send> Send for ForkMutex<T> {}

pub(crate) struct ForkMutexGuard<'a, T> {
    lock: &'a ForkMutex<T>,
}

impl<T> Deref for ForkMutexGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: guard guarantees exclusive access until dropped.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for ForkMutexGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: guard guarantees exclusive access until dropped.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for ForkMutexGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: we acquired the lock in `ForkMutex::lock`.
        unsafe { self.lock.unlock_raw() };
    }
}

impl<T> ForkMutex<T> {
    pub(crate) const fn new(val: T) -> Self {
        Self {
            state: AtomicU32::new(0),
            data: UnsafeCell::new(val),
        }
    }

    #[inline]
    pub(crate) fn lock(&self) -> ForkMutexGuard<'_, T> {
        // SAFETY: balanced by `ForkMutexGuard::drop`.
        unsafe { self.lock_raw() };
        ForkMutexGuard { lock: self }
    }

    /// Non-blocking acquisition used by opportunistic maintenance paths that
    /// should skip work when another thread already holds the lock.
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn try_lock(&self) -> Option<ForkMutexGuard<'_, T>> {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(ForkMutexGuard { lock: self })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) unsafe fn lock_raw(&self) {
        if self
            .state
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_contended();
        }
    }

    #[cold]
    #[inline(never)]
    fn lock_contended(&self) {
        let mut spins = 0u32;
        while self.state.load(Ordering::Relaxed) == 1 && spins < 32 {
            spins += 1;
            core::hint::spin_loop();
            if self
                .state
                .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
        while self.state.swap(2, Ordering::Acquire) != 0 {
            futex_wait(&self.state, 2);
        }
    }

    #[inline]
    pub(crate) unsafe fn unlock_raw(&self) {
        if self.state.swap(0, Ordering::Release) == 2 {
            futex_wake_one(&self.state);
        }
    }

    /// Release after `fork()` inside the child process (no peer threads exist).
    #[cfg_attr(not(feature = "c-abi"), allow(dead_code))]
    #[inline]
    pub(crate) unsafe fn unlock_fork_child(&self) {
        self.state.store(0, Ordering::Release);
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]
#[inline]
fn futex_wait(word: &AtomicU32, expected: u32) {
    use core::arch::asm;
    #[cfg(target_arch = "x86_64")]
    const SYS_FUTEX: usize = 202;
    #[cfg(target_arch = "aarch64")]
    const SYS_FUTEX: usize = 98;
    const FUTEX_WAIT_PRIVATE: usize = 128;

    let addr = word as *const AtomicU32 as usize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: valid private futex wait on an aligned `AtomicU32`.
    unsafe {
        let mut _ret: usize;
        asm!(
            "syscall",
            in("rax") SYS_FUTEX,
            in("rdi") addr,
            in("rsi") FUTEX_WAIT_PRIVATE,
            in("rdx") expected as usize,
            in("r10") 0usize,
            in("r8") 0usize,
            in("r9") 0usize,
            lateout("rax") _ret,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: valid private futex wait on an aligned `AtomicU32`.
    unsafe {
        let mut _ret: usize;
        asm!(
            "svc #0",
            in("x8") SYS_FUTEX,
            in("x0") addr,
            in("x1") FUTEX_WAIT_PRIVATE,
            in("x2") expected as usize,
            in("x3") 0usize,
            in("x4") 0usize,
            in("x5") 0usize,
            lateout("x0") _ret,
            options(nostack),
        );
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64"),
    not(miri)
))]
#[inline]
fn futex_wake_one(word: &AtomicU32) {
    use core::arch::asm;
    #[cfg(target_arch = "x86_64")]
    const SYS_FUTEX: usize = 202;
    #[cfg(target_arch = "aarch64")]
    const SYS_FUTEX: usize = 98;
    const FUTEX_WAKE_PRIVATE: usize = 129;

    let addr = word as *const AtomicU32 as usize;
    #[cfg(target_arch = "x86_64")]
    // SAFETY: valid private futex wake on an aligned `AtomicU32`.
    unsafe {
        let mut _ret: usize;
        asm!(
            "syscall",
            in("rax") SYS_FUTEX,
            in("rdi") addr,
            in("rsi") FUTEX_WAKE_PRIVATE,
            in("rdx") 1usize,
            in("r10") 0usize,
            in("r8") 0usize,
            in("r9") 0usize,
            lateout("rax") _ret,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: valid private futex wake on an aligned `AtomicU32`.
    unsafe {
        let mut _ret: usize;
        asm!(
            "svc #0",
            in("x8") SYS_FUTEX,
            in("x0") addr,
            in("x1") FUTEX_WAKE_PRIVATE,
            in("x2") 1usize,
            in("x3") 0usize,
            in("x4") 0usize,
            in("x5") 0usize,
            lateout("x0") _ret,
            options(nostack),
        );
    }
}

#[cfg(all(target_os = "windows", not(miri)))]
#[inline]
fn futex_wait(word: &AtomicU32, expected: u32) {
    #[link(name = "kernel32")]
    extern "system" {
        fn WaitOnAddress(
            address: *const u8,
            compare: *const u8,
            address_size: usize,
            milliseconds: u32,
        ) -> i32;
    }
    let compare = expected;
    // SAFETY: `word` is an aligned `AtomicU32`; `WaitOnAddress` compares
    // `address_size` bytes and returns when the value changes or on timeout.
    unsafe {
        let _ = WaitOnAddress(
            word as *const AtomicU32 as *const u8,
            &compare as *const u32 as *const u8,
            core::mem::size_of::<u32>(),
            0xFFFF_FFFF,
        );
    }
}

#[cfg(all(target_os = "windows", not(miri)))]
#[inline]
fn futex_wake_one(word: &AtomicU32) {
    #[link(name = "kernel32")]
    extern "system" {
        fn WakeByAddressSingle(address: *const u8);
    }
    // SAFETY: `word` is the same aligned atomic waited on by `futex_wait`.
    unsafe { WakeByAddressSingle(word as *const AtomicU32 as *const u8) };
}

#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        not(miri)
    ),
    all(target_os = "windows", not(miri))
)))]
#[inline]
fn futex_wait(_word: &AtomicU32, _expected: u32) {
    std::thread::yield_now();
}

#[cfg(not(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64"),
        not(miri)
    ),
    all(target_os = "windows", not(miri))
)))]
#[inline]
fn futex_wake_one(_word: &AtomicU32) {}
