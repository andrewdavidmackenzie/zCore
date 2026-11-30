//! Zircon channel wrapper.

use alloc::vec::Vec;

use crate::handle::RawHandle;
use crate::{impl_handle_based, Handle, HandleBased, Status};
use zircon_abi::syscall;

/// A Zircon channel endpoint.
///
/// Channels are the primary IPC mechanism in Zircon. They transfer
/// messages consisting of bytes and handles between two endpoints.
/// Dropping a `Channel` closes the endpoint.
#[derive(Debug)]
pub struct Channel(Handle);
impl_handle_based!(Channel);

impl Channel {
    /// Create a new channel pair.
    pub fn create() -> Result<(Channel, Channel), Status> {
        let mut h0: RawHandle = 0;
        let mut h1: RawHandle = 0;
        Status::ok(syscall::zx_channel_create(0, &mut h0, &mut h1))?;
        Ok((
            Channel(Handle::from_syscall(h0)),
            Channel(Handle::from_syscall(h1)),
        ))
    }

    /// Write a message (bytes and handles) to the channel.
    ///
    /// Handles are consumed by the kernel on success or failure.
    /// The `Handle` objects are taken by value and will NOT be
    /// closed on drop (ownership transfers to the kernel).
    pub fn write(&self, bytes: &[u8], handles: &mut [Handle]) -> Result<(), Status> {
        // #536: the raw view is layout-checked by zerocopy; taking each
        // raw value leaves an invalid Handle whose drop is a no-op (the
        // kernel consumed them).
        let raws: Vec<RawHandle> = handles.iter_mut().map(|h| h.take()).collect();
        Status::ok(syscall::zx_channel_write(
            self.raw_handle(),
            0,
            bytes,
            &raws,
        ))
    }

    /// Write a message (bytes only, no handles) to the channel.
    pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), Status> {
        Status::ok(syscall::zx_channel_write(self.raw_handle(), 0, bytes, &[]))
    }

    /// Read a message from the channel.
    ///
    /// Returns `(actual_bytes, actual_handles)` on success.
    /// Received handles are returned as owned `Handle` values.
    pub fn read(&self, bytes: &mut [u8], handles: &mut [Handle]) -> Result<(usize, usize), Status> {
        let mut actual_bytes: u32 = 0;
        let mut actual_handles: u32 = 0;
        // #536: read raw values, then wrap the received ones — no
        // in-place reinterpretation.
        let mut raws: Vec<RawHandle> = alloc::vec![0; handles.len()];
        Status::ok(syscall::zx_channel_read(
            self.raw_handle(),
            0,
            bytes,
            &mut raws,
            Some(&mut actual_bytes),
            Some(&mut actual_handles),
        ))?;
        // Wrap only the handles the kernel actually received: slots
        // past `actual_handles` keep the caller's existing contents
        // (overwriting them would drop — and close — handles the
        // caller still owns).
        for (slot, raw) in handles.iter_mut().zip(raws).take(actual_handles as usize) {
            *slot = Handle::from_syscall(raw);
        }
        Ok((actual_bytes as usize, actual_handles as usize))
    }

    /// Read a message (bytes only, no handles) from the channel.
    ///
    /// Returns the number of bytes read.
    pub fn read_bytes(&self, bytes: &mut [u8]) -> Result<usize, Status> {
        let mut actual_bytes: u32 = 0;
        let mut actual_handles: u32 = 0;
        Status::ok(syscall::zx_channel_read(
            self.raw_handle(),
            0,
            bytes,
            &mut [],
            Some(&mut actual_bytes),
            Some(&mut actual_handles),
        ))?;
        Ok(actual_bytes as usize)
    }
}
