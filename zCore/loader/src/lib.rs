//! Kernel-side boot image loader: builds the first user process
//! from a ZBI or rootfs. This is NOT a userspace on-demand binary
//! loader — that role belongs to `ld.so.1` (served by the kernel's
//! `LOAD_OBJECT` service). This crate creates the initial Process,
//! Thread, and VMAR mappings that become userspace.

#![no_std]

extern crate alloc;
#[macro_use]
extern crate log;

pub mod zircon;
