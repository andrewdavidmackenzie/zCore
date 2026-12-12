use {
    super::*,
    zircon_object::{signal::*, task::*},
};

impl Syscall<'_> {
    /// Create an IO port.  
    pub fn sys_port_create(&self, options: u32, mut out: UserOutPtr<HandleValue>) -> ZxResult {
        info!("port.create: options={:#x}", options);
        self.enforce_basic_policy(PolicyCondition::NewPort)?;
        let port_handle = Handle::new(Port::new(options)?, Rights::DEFAULT_PORT);
        let handle_value = self.thread.proc().add_handle(port_handle);
        out.write(handle_value)?;
        Ok(())
    }

    /// Wait for a packet arrival in a port.  
    pub async fn sys_port_wait(
        &self,
        handle_value: HandleValue,
        deadline: Deadline,
        mut packet_res: UserOutPtr<PortPacket>,
    ) -> ZxResult {
        info!(
            "port.wait: handle={:#x}, deadline={:?}",
            handle_value, deadline
        );
        assert_eq!(core::mem::size_of::<PortPacket>(), 48);
        let proc = self.thread.proc();
        let port = proc.get_object_with_rights::<Port>(handle_value, Rights::READ)?;
        // Apply any deferred interrupt deliveries before waiting. IRQ
        // context defers the port push; the dedicated drain task is an
        // executor task and can be lost, and this waiter is the natural
        // fallback (task context, needs a packet, and interrupt drivers
        // re-enter this syscall on their own deadline) — #523 D2.
        zircon_object::dev::drain_pending_interrupt_work();
        let future = port.wait();
        pin_mut!(future);
        self.thread.set_blocking_state(ThreadState::BlockedPort);
        let packet = self
            .thread
            .blocking_run(future, ThreadState::BlockedPort, deadline.into(), None)
            .await?;
        packet_res.write(packet)?;
        Ok(())
    }

    /// Queue a packet to a port.  
    pub fn sys_port_queue(
        &self,
        handle_value: HandleValue,
        packcet_in: UserInPtr<PortPacket>,
    ) -> ZxResult {
        let proc = self.thread.proc();
        let port = proc.get_object_with_rights::<Port>(handle_value, Rights::WRITE)?;
        let packet = packcet_in.read()?;
        info!(
            "port.queue: handle={:#x}, packet={:?}",
            handle_value, packet
        );
        let result = port.push_user(packet);
        if let Err(ZxError::SHOULD_WAIT) = &result {
            // Per-port packet limit exceeded — signal a deferred policy
            // exception matching Fuchsia's
            // ZX_EXCP_POLICY_CODE_PORT_TOO_MANY_PACKETS.  The exception
            // will be delivered by the dispatch loop before returning
            // to userspace.
            use zircon_object::task::policy_code;
            self.thread
                .inner()
                .signal_policy_exception(policy_code::PORT_TOO_MANY_PACKETS, 0);
        }
        result
    }

    /// Cancel async port notifications on an object.
    pub fn sys_port_cancel(
        &self,
        port_handle: HandleValue,
        source_handle: HandleValue,
        key: u64,
    ) -> ZxResult {
        info!(
            "port.cancel: port={:#x}, source={:#x}, key={:#x}",
            port_handle, source_handle, key
        );
        let proc = self.thread.proc();
        let port = proc.get_object_with_rights::<Port>(port_handle, Rights::WRITE)?;
        let source = proc.get_dyn_object_with_rights(source_handle, Rights::WAIT)?;
        port.cancel_async_and_drain(source.id(), key)
    }

    /// Cancel all pending async waits on a port matching the given key.
    ///
    /// Unlike `port_cancel`, this does not require a source handle --
    /// it cancels all subscriptions with the matching key.
    pub fn sys_port_cancel_key(
        &self,
        port_handle: HandleValue,
        options: u32,
        key: u64,
    ) -> ZxResult {
        info!(
            "port.cancel_key: port={:#x}, options={}, key={:#x}",
            port_handle, options, key
        );
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let port = proc.get_object_with_rights::<Port>(port_handle, Rights::WRITE)?;
        port.cancel_by_key(key)
    }
}
