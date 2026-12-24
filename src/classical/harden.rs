//! `harden` submodule.
#[allow(unused_imports)]
use super::*;

#[cfg(feature = "hardening-light")]
pub(super) static HARDENING_COOKIE: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[cfg(feature = "hardening-light")]
#[cold]
pub(super) fn compute_hardening_cookie() -> usize {
    let stack_probe = 0usize;
    // Kernel CSPRNG entropy when available (Linux direct-VM builds). Without it
    // (non-Linux, Miri, `system-backing`, pre-3.17 kernels, seccomp-filtered
    // getrandom) fall back to address mixing, which is weaker but still
    // process-specific.
    let seed = crate::os::random_seed().unwrap_or(0) as usize;
    #[cfg(target_pointer_width = "64")]
    {
        let s = seed
            ^ (&stack_probe as *const usize as usize)
            ^ (&CENTRAL as *const _ as usize)
            ^ 0x9E37_79B9_7F4A_7C15usize;
        let mut z = (s ^ (s >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9usize);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EBusize);
        (z ^ (z >> 31)) | 0xA5A5_0001_0001_0001usize
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let s = seed
            ^ (&stack_probe as *const usize as usize)
            ^ (&CENTRAL as *const _ as usize)
            ^ 0x9E37_79B9usize;
        let mut z = (s ^ (s >> 16)).wrapping_mul(0x85EB_CA6Busize);
        z = (z ^ (z >> 13)).wrapping_mul(0xC2B2_AE35usize);
        (z ^ (z >> 16)) | 0xA5A5_0001usize
    }
}

#[cfg(feature = "hardening-light")]
#[cold]
pub(super) fn init_hardening_cookie() -> usize {
    let cookie = compute_hardening_cookie();
    match HARDENING_COOKIE.compare_exchange(
        0,
        cookie,
        core::sync::atomic::Ordering::Release,
        core::sync::atomic::Ordering::Acquire,
    ) {
        Ok(_) => cookie,
        Err(existing) => existing,
    }
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
pub(super) fn hardening_cookie() -> usize {
    let c = HARDENING_COOKIE.load(core::sync::atomic::Ordering::Acquire);
    if c != 0 {
        c
    } else {
        init_hardening_cookie()
    }
}

/// Salt selecting the transfer-chain link domain in [`mix_mask_with`].
#[cfg(feature = "hardening-light")]
#[cfg(target_pointer_width = "64")]
pub(super) const CHAIN_SALT: usize = 0x9E37_79B9_7F4A_7C15;
#[cfg(feature = "hardening-light")]
#[cfg(not(target_pointer_width = "64"))]
pub(super) const CHAIN_SALT: usize = 0x9E37_79B9;

/// Two-round SplitMix64 (64-bit) / Murmur3 finalizer (32-bit) link-mask mixer
/// keyed by `cookie`, with `salt` separating word-0 `next` and word-1 `chain`
/// link domains. Keeps low bit `1` and bits `1..3 = 0` so valid 16-aligned
/// links never encode to `0` and preserve the low-nibble tamper check.
#[cfg(feature = "hardening-light")]
#[inline(always)]
pub(super) fn mix_mask_with(block: usize, salt: usize, cookie: usize) -> usize {
    let mut z = (block >> 4) ^ cookie ^ salt;
    #[cfg(target_pointer_width = "64")]
    {
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9usize);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EBusize);
        z ^= z >> 31;
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        z = (z ^ (z >> 16)).wrapping_mul(0x85EB_CA6Busize);
        z = (z ^ (z >> 13)).wrapping_mul(0xC2B2_AE35usize);
        z ^= z >> 16;
    }
    (z & !0xF) | 1
}

/// One link-mask mixer; `salt` separates the `next` word-0 and `chain` word-1
/// link domains.
#[cfg(feature = "hardening-light")]
#[inline(always)]
pub(super) fn mix_mask(block: usize, salt: usize) -> usize {
    mix_mask_with(block, salt, hardening_cookie())
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
pub(super) fn next_mask(block: usize) -> usize {
    mix_mask(block, 0)
}

#[cfg(feature = "hardening-light")]
#[inline(always)]
pub(super) fn chain_mask(block: usize) -> usize {
    mix_mask(block, CHAIN_SALT)
}

#[inline(always)]
pub(crate) unsafe fn next_of(block: usize) -> usize {
    // SAFETY: caller guarantees `block` is a free block (>= 16 bytes, 16-aligned).
    let raw = unsafe { *(block as *const usize) };
    #[cfg(feature = "hardening-light")]
    {
        if raw == 0 {
            return 0;
        }
        let decoded = raw ^ next_mask(block);
        assert_eq!(
            decoded & 0xF,
            0,
            "yimalloc hardening: corrupted or tampered freelist link"
        );
        decoded
    }
    #[cfg(not(feature = "hardening-light"))]
    {
        raw
    }
}

#[inline(always)]
pub(crate) unsafe fn set_next(block: usize, next: usize) {
    #[cfg(feature = "hardening-light")]
    let stored = if next == 0 {
        0
    } else {
        debug_assert_eq!(next & 0xF, 0);
        next ^ next_mask(block)
    };
    #[cfg(not(feature = "hardening-light"))]
    let stored = next;
    // SAFETY: as for `next_of`; the block is owned by the caller.
    unsafe { *(block as *mut usize) = stored }
}

#[inline(always)]
pub(super) unsafe fn chain_link(block: usize) -> usize {
    // SAFETY: every class is >= 16 bytes, so word 1 is inside the block.
    let raw = unsafe { *((block + core::mem::size_of::<usize>()) as *const usize) };
    #[cfg(feature = "hardening-light")]
    {
        if raw == 0 {
            return 0;
        }
        let decoded = raw ^ chain_mask(block);
        assert_eq!(
            decoded & 0xF,
            0,
            "yimalloc hardening: corrupted or tampered chain link"
        );
        decoded
    }
    #[cfg(not(feature = "hardening-light"))]
    {
        raw
    }
}

#[inline(always)]
pub(super) unsafe fn set_chain_link(block: usize, next: usize) {
    #[cfg(feature = "hardening-light")]
    let stored = if next == 0 {
        0
    } else {
        debug_assert_eq!(next & 0xF, 0);
        next ^ chain_mask(block)
    };
    #[cfg(not(feature = "hardening-light"))]
    let stored = next;
    // SAFETY: as for `chain_link`.
    unsafe { *((block + core::mem::size_of::<usize>()) as *mut usize) = stored }
}
