#![forbid(unsafe_code)]

//! `EscapeAgent` profile as `#[global_allocator]` in a safe-only test crate.

mod profile_common;

#[global_allocator]
static ALLOC: yimalloc::profiles::EscapeAgent = yimalloc::profiles::EscapeAgent;

profile_common::define_profile_tests!(
    yimalloc::profiles::EscapeAgent,
    yimalloc::profiles::ESCAPE_AGENT_SPEC
);
