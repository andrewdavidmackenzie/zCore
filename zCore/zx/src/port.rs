//! Zircon port wrapper.

use crate::handle::RawHandle;
use crate::{impl_handle_based, Handle, HandleBased, Status};
use zircon_abi::syscall;
use zircon_abi::types::PortPacket;

/// A Zircon port object for receiving asynchronous notifications.
#[derive(Debug)]
pub struct Port(Handle);
impl_handle_based!(Port);

impl Port {
    /// Create a new port.
    pub fn create() -> Result<Port, Status> {
        let mut handle: RawHandle = 0;
        Status::ok(syscall::zx_port_create(0, &mut handle))?;
        Ok(Port(Handle::from_syscall(handle)))
    }

    /// Wait for a packet on the port.
    ///
    /// Blocks until a packet is available or the deadline expires.
    pub fn wait(&self, deadline: i64) -> Result<PortPacket, Status> {
        let mut packet = PortPacket::default();
        Status::ok(syscall::zx_port_wait(
            self.raw_handle(),
            deadline,
            &mut packet,
        ))?;
        Ok(packet)
    }

    /// Queue a user packet to the port.
    pub fn queue(&self, packet: &PortPacket) -> Result<(), Status> {
        Status::ok(syscall::zx_port_queue(self.raw_handle(), packet))
    }
}
