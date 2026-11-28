//! Feature-gated experimental allocators. Routing and precedence live in the crate root.

#![allow(dead_code)]

#[cfg(feature = "x-arena")]
pub(crate) mod arena;
#[cfg(feature = "x-bitmap")]
pub(crate) mod bitmap;
#[cfg(feature = "x-freelist")]
pub(crate) mod freelist;
// Non-dereferencing page-ownership table: avoids masking and dereferencing
// foreign pointers that may not belong to `bitmap`'s 64 KiB pages.
#[cfg(feature = "x-bitmap")]
pub(crate) mod registry;
#[cfg(feature = "x-slab")]
pub(crate) mod slab;
#[cfg(feature = "x-transfer")]
pub(crate) mod transfer;
