//! Feature-gated experimental allocators. Routing and precedence live in the crate root.

#![allow(dead_code)]

#[cfg(feature = "x-arena")]
pub(crate) mod arena;
#[cfg(feature = "x-bitmap")]
pub(crate) mod bitmap;
#[cfg(feature = "x-freelist")]
pub(crate) mod freelist;
// Non-dereferencing page-ownership table: bitmap pages are 1 MiB, so masking a
// foreign (classical) pointer's address could land in unmapped memory.
#[cfg(feature = "x-bitmap")]
pub(crate) mod registry;
#[cfg(feature = "x-slab")]
pub(crate) mod slab;
#[cfg(feature = "x-transfer")]
pub(crate) mod transfer;
