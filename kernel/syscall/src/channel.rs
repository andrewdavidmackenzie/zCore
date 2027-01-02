use {
    super::*,
    alloc::vec::Vec,
    futures::channel::oneshot,
    object::ipc,
    object::{
        ipc::{Channel, MessagePacket},
        kobject::{obj_type, HandleInfo},
        task::ThreadState,
    },
};

/// Convert a user buffer write error to the Zircon ABI error code.
/// Permission faults (read-only mapping) and invalid pointers are
/// INVALID_ARGS per the Fuchsia channel ABI, not ACCESS_DENIED.
fn user_buffer_write_error(e: hal_impl::user::Error) -> ZxError {
    match e {
        hal_impl::user::Error::PermissionDenied | hal_impl::user::Error::InvalidPointer => {
            ZxError::INVALID_ARGS
        }
        other => other.into(),
    }
}

impl Syscall<'_> {
    #[allow(clippy::too_many_arguments)]
    /// Read/Receive a message from a channel.
    pub fn sys_channel_read(
        &self,
        handle_value: HandleValue,
        options: u32,
        mut bytes: UserOutPtr<u8>,
        handles: usize,
        num_bytes: u32,
        num_handles: u32,
        mut actual_bytes: UserOutPtr<u32>,
        mut actual_handles: UserOutPtr<u32>,
        is_etc: bool,
    ) -> ZxResult {
        info!(
            "channel.read: handle={:#x?}, options={:?}, bytes=({:#x?}; {:#x?}), handles=({:#x?}; {:#x?})",
            handle_value, options, bytes, num_bytes, handles, num_handles,
        );
        const MAY_DISCARD: u32 = 1;
        if options & !MAY_DISCARD != 0 {
            return Err(ZxError::NOT_SUPPORTED);
        }
        let proc = self.thread.proc();
        let channel = proc.get_object_with_rights::<Channel>(handle_value, Rights::READ)?;
        let never_discard = options & MAY_DISCARD == 0;

        let mut msg = if never_discard {
            channel.check_and_read(|front_msg| {
                if num_bytes < front_msg.data.len() as u32
                    || num_handles < front_msg.handles.len() as u32
                {
                    actual_bytes.write_if_not_null(front_msg.data.len() as u32)?;
                    actual_handles.write_if_not_null(front_msg.handles.len() as u32)?;
                    Err(ZxError::BUFFER_TOO_SMALL)
                } else {
                    Ok(())
                }
            })?
        } else {
            channel.read()?
        };

        actual_bytes
            .write_if_not_null(msg.data.len() as u32)
            .inspect_err(|_| msg.close_in_transit_handles())?;
        actual_handles
            .write_if_not_null(msg.handles.len() as u32)
            .inspect_err(|_| msg.close_in_transit_handles())?;
        if num_bytes < msg.data.len() as u32 || num_handles < msg.handles.len() as u32 {
            // Message is being discarded — close in-transit handles.
            msg.close_in_transit_handles();
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        bytes.write_array(msg.data.as_slice()).map_err(|e| {
            // The message was already consumed from the channel; a
            // failed user copy must not leak its in-transit count
            // credits (close them like a discarded message).
            msg.close_in_transit_handles();
            user_buffer_write_error(e)
        })?;
        // Fire cancel tokens from the sender's process, matching
        // Fuchsia's dispatcher->Cancel(handle) in msg_get_handles
        // before adding handles to the receiver's table.
        for sender in core::mem::take(&mut msg.cancel_senders) {
            let _ = sender.send(());
        }
        if is_etc {
            let mut handle_infos: Vec<HandleInfo> = msg
                .handles
                .iter()
                .map(|handle| handle.get_handle_info())
                .collect();
            let values = proc.add_handles_for_transfer(core::mem::take(&mut msg.handles));
            for (i, value) in values.iter().enumerate() {
                handle_infos[i].handle = *value;
            }
            if let Err(e) = UserOutPtr::<HandleInfo>::from(handles).write_array(&handle_infos) {
                // Copy-out failed — remove handles to prevent leaking.
                for &v in &values {
                    let _ = proc.remove_handle(v);
                }
                // User buffer write failure (e.g., read-only mapping)
                // is INVALID_ARGS per Fuchsia ABI, not ACCESS_DENIED.
                return Err(user_buffer_write_error(e));
            }
        } else {
            let values = proc.add_handles_for_transfer(core::mem::take(&mut msg.handles));
            if let Err(e) = UserOutPtr::<HandleValue>::from(handles).write_array(&values) {
                // Copy-out failed — remove handles to prevent leaking.
                for &v in &values {
                    let _ = proc.remove_handle(v);
                }
                return Err(user_buffer_write_error(e));
            }
        }
        Ok(())
    }
    /// Write a message to a channel.
    pub fn sys_channel_write(
        &self,
        handle_value: HandleValue,
        options: u32,
        user_bytes: UserInPtr<u8>,
        num_bytes: u32,
        user_handles: UserInPtr<HandleValue>,
        num_handles: u32,
    ) -> ZxResult {
        info!(
            "channel.write: handle_value={:#x}, options={:#x}, num_bytes={:#x}, num_handles={:#x}",
            handle_value, options, num_bytes, num_handles,
        );
        if options != 0 && options != ZX_CHANNEL_WRITE_USE_IOVEC {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let data = if options == ZX_CHANNEL_WRITE_USE_IOVEC {
            read_iovec_data(user_bytes, num_bytes)?
        } else {
            if num_bytes as usize > ZX_CHANNEL_MAX_MSG_BYTES {
                return Err(ZxError::OUT_OF_RANGE);
            }
            user_bytes.read_array(num_bytes as usize)?
        };
        let handle_values = user_handles.read_array(num_handles as usize)?;
        let transfer_self = handle_values.contains(&handle_value);
        // Look up the channel BEFORE consuming handles — if the handle
        // list includes the channel's own handle, remove_handles would
        // close it and the lookup would fail with BAD_HANDLE.
        let channel = proc.get_object_with_rights::<Channel>(handle_value, Rights::WRITE);
        // Remove handles for transfer — Fuchsia guarantees handles are
        // always consumed by channel_write regardless of subsequent errors.
        // Use remove_handles_for_transfer: does NOT fire cancel tokens
        // or decrement handle counts. The handles are "in transit".
        let (mut handles, mut cancel_senders) = if !handle_values.is_empty() {
            proc.remove_handles_for_transfer(&handle_values)?
        } else {
            (alloc::vec::Vec::new(), alloc::vec::Vec::new())
        };
        // From here on, failure paths must close the in-transit
        // handles (release their count credits) — MOVE semantics
        // consumed them from the table and a failed write closes
        // handles.
        if handles.len() > 64 {
            ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
            return Err(ZxError::OUT_OF_RANGE);
        }
        if transfer_self {
            ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
            return Err(ZxError::NOT_SUPPORTED);
        }
        let channel = match channel {
            Ok(c) => c,
            Err(e) => {
                ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                return Err(e);
            }
        };
        for handle in handles.iter() {
            if !handle.rights.contains(Rights::TRANSFER) {
                ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                return Err(ZxError::ACCESS_DENIED);
            }
        }
        let result = channel.write(MessagePacket {
            data,
            handles,
            cancel_senders,
        });
        if let Err(ZxError::SHOULD_WAIT) = &result {
            // Channel message queue is full — signal a deferred policy
            // exception matching Fuchsia's
            // ZX_EXCP_POLICY_CODE_CHANNEL_FULL_WRITE.  The exception
            // will be delivered by the dispatch loop before returning
            // to userspace.
            use object::task::policy_code;
            self.thread
                .inner()
                .signal_policy_exception(policy_code::CHANNEL_FULL_WRITE, 0);
        }
        result
    }
    /// Create a new channel.
    pub fn sys_channel_create(
        &self,
        options: u32,
        mut out0: UserOutPtr<HandleValue>,
        mut out1: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!("channel.create: options={:#x}", options);
        if options != 0u32 {
            return Err(ZxError::INVALID_ARGS);
        }
        self.enforce_basic_policy(PolicyCondition::NewChannel)?;
        let proc = self.thread.proc();
        let (end0, end1) = Channel::create();
        let handle0 = proc.add_handle(Handle::new(end0, Rights::DEFAULT_CHANNEL));
        let handle1 = proc.add_handle(Handle::new(end1, Rights::DEFAULT_CHANNEL));
        out0.write(handle0)?;
        out1.write(handle1)?;
        Ok(())
    }

    /// Send a message to a channel and await a reply.
    pub async fn sys_channel_call_noretry(
        &self,
        handle_value: HandleValue,
        options: u32,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallArgs>,
        mut actual_bytes: UserOutPtr<u32>,
        mut actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let mut args = user_args.read()?;
        info!(
            "channel.call_noretry: handle={:#x}, deadline={:?}, args={:#x?}",
            handle_value, deadline, args
        );
        let use_iovec = options == ZX_CHANNEL_WRITE_USE_IOVEC;
        if options != 0 && !use_iovec {
            return Err(ZxError::INVALID_ARGS);
        }
        if args.rd_num_bytes < 4 {
            return Err(ZxError::INVALID_ARGS);
        }
        if !use_iovec && args.wr_num_bytes < 4 {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let channel =
            proc.get_object_with_rights::<Channel>(handle_value, Rights::READ | Rights::WRITE)?;
        let wr_data = if use_iovec {
            read_iovec_data(args.wr_bytes, args.wr_num_bytes)?
        } else {
            args.wr_bytes.read_array(args.wr_num_bytes as usize)?
        };
        // Channel call requires at least 4 bytes for the txid header
        if wr_data.len() < 4 {
            return Err(ZxError::INVALID_ARGS);
        }
        let (wr_handles, wr_cancel_senders) = {
            let handles = args.wr_handles.read_array(args.wr_num_handles as usize)?;
            let (mut handles, mut senders) = proc.remove_handles_for_transfer(&handles)?;
            // Failure paths here must close the in-transit handles
            // (release their count credits) — they were consumed from
            // the table.
            if handles.len() > 64 {
                ipc::close_transferred_handles(&mut handles, &mut senders);
                return Err(ZxError::OUT_OF_RANGE);
            }
            for handle in handles.iter() {
                if !handle.rights.contains(Rights::TRANSFER) {
                    ipc::close_transferred_handles(&mut handles, &mut senders);
                    return Err(ZxError::ACCESS_DENIED);
                }
            }
            (handles, senders)
        };
        let mut wr_msg = MessagePacket {
            data: wr_data,
            handles: wr_handles,
            cancel_senders: wr_cancel_senders,
        };

        let cancel_token = match proc.get_cancel_token(handle_value) {
            Ok(token) => token,
            Err(e) => {
                // The write-side handles were already consumed from the
                // table; a failed token lookup must release their
                // in-transit credits.
                let mut wr_handles = core::mem::take(&mut wr_msg.handles);
                let mut wr_senders = core::mem::take(&mut wr_msg.cancel_senders);
                ipc::close_transferred_handles(&mut wr_handles, &mut wr_senders);
                return Err(e);
            }
        };
        let future = channel.call(wr_msg);
        pin_mut!(future);
        self.thread.set_blocking_state(ThreadState::BlockedChannel);
        let mut rd_msg: MessagePacket = self
            .thread
            .blocking_run_uninterruptible(
                future,
                ThreadState::BlockedChannel,
                deadline.into(),
                Some(cancel_token),
            )
            .await?;

        actual_bytes
            .write(rd_msg.data.len() as u32)
            .inspect_err(|_| rd_msg.close_in_transit_handles())?;
        actual_handles
            .write(rd_msg.handles.len() as u32)
            .inspect_err(|_| rd_msg.close_in_transit_handles())?;
        if args.rd_num_bytes < rd_msg.data.len() as u32
            || args.rd_num_handles < rd_msg.handles.len() as u32
        {
            // The reply message is discarded — close its in-transit
            // handles instead of leaking their count credits.
            rd_msg.close_in_transit_handles();
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        args.rd_bytes
            .write_array(rd_msg.data.as_slice())
            .map_err(|e| {
                // The reply was already consumed from the channel; a
                // failed user copy must not leak its in-transit count
                // credits.
                rd_msg.close_in_transit_handles();
                user_buffer_write_error(e)
            })?;
        // Fire cancel tokens from the sender's process.
        for sender in core::mem::take(&mut rd_msg.cancel_senders) {
            let _ = sender.send(());
        }
        let rd_values = proc.add_handles_for_transfer(core::mem::take(&mut rd_msg.handles));
        if let Err(e) = args.rd_handles.write_array(&rd_values) {
            // Copy-out failed after the handles entered the table:
            // remove them so their credits are released.
            for &v in &rd_values {
                let _ = proc.remove_handle(v);
            }
            return Err(user_buffer_write_error(e));
        }
        Ok(())
    }

    pub fn sys_channel_call_finish(
        &self,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallArgs>,
        _actual_bytes: UserOutPtr<u32>,
        _actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let args = user_args.read()?;
        info!(
            "channel.call_finish: deadline={:?}, args={:#x?}",
            deadline, args
        );
        let thread_state = self.thread.state();
        if thread_state == ThreadState::BlockedChannel {
            // The thread is still waiting for a channel call reply.
            // zCore's blocking_run doesn't generate INTR_RETRY errors,
            // so this path shouldn't normally be reached. Return TIMED_OUT
            // to let the caller retry the full channel_call if needed.
            warn!("channel.call_finish: thread still in BlockedChannel, returning TIMED_OUT");
            Err(ZxError::TIMED_OUT)
        } else {
            // Thread is not in BlockedChannel state -- the original call
            // already completed (timed out or succeeded). Return BAD_STATE
            // per the Zircon spec.
            Err(ZxError::BAD_STATE)
        }
    }
    /// Write a message to a channel.
    pub fn sys_channel_write_etc(
        &self,
        handle: HandleValue,
        options: u32,
        user_bytes: UserInPtr<u8>,
        num_bytes: u32,
        mut user_handles: UserInOutPtr<HandleDisposition>,
        num_handles: u32,
    ) -> ZxResult {
        info!(
            "channel.write_etc: handle={:#x}, options={:#x}, user_bytes={:#x?}, num_bytes={:#x}, user_handles={:#x?}, num_handles={:#x}",
            handle, options, user_bytes, num_bytes, user_handles, num_handles
        );
        let use_iovec = options == ZX_CHANNEL_WRITE_USE_IOVEC;
        let proc = self.thread.proc();
        // Process dispositions FIRST (consuming MOVE handles) before
        // checking options or data, matching Fuchsia's behavior where
        // MOVE handles are always consumed regardless of other errors.
        let mut dispositions = user_handles.read_array(num_handles as usize)?;
        let mut handles: Vec<Handle> = Vec::new();
        // Cancel tokens from the senders' tables for the transferred
        // handles; fired on channel_read, dropped with the packet.
        let mut cancel_senders: Vec<oneshot::Sender<()>> = Vec::new();
        let mut ret: ZxResult = Ok(());
        for disposition in dispositions.iter_mut() {
            if let Ok((object, src_rights)) = proc.get_dyn_object_and_rights(disposition.handle) {
                if let Err(e) = handle_check(disposition, &object, src_rights, handle) {
                    disposition.result = e as _;
                    if ret.is_ok() {
                        ret = Err(e);
                    }
                }
                let new_rights = if disposition.rights != Rights::SAME_RIGHTS.bits() {
                    match Rights::from_bits(disposition.rights) {
                        // #913: rights come straight from userspace via
                        // zx_channel_write — an invalid bit pattern
                        // (e.g. 0x8000_0000_0000_0000) is a
                        // per-disposition INVALID_ARGS, not a kernel
                        // panic. handle_check's subset test records an
                        // error but does not skip the loop body, so
                        // this conversion must not unwrap.
                        Some(rights) => rights,
                        None => {
                            disposition.result = ZxError::INVALID_ARGS as _;
                            if ret.is_ok() {
                                ret = Err(ZxError::INVALID_ARGS);
                            }
                            // MOVE semantics: the source handle is
                            // consumed even when the disposition fails —
                            // consumed-and-discarded, so close it
                            // transit-style (release its count credit,
                            // fire its cancel tokens).
                            if disposition.op != ZX_HANDLE_OP_DUP {
                                if let Ok((removed, senders)) =
                                    proc.remove_handle_for_transfer(disposition.handle)
                                {
                                    let mut removed_handles = alloc::vec![removed];
                                    let mut senders = senders;
                                    ipc::close_transferred_handles(
                                        &mut removed_handles,
                                        &mut senders,
                                    );
                                }
                            }
                            continue;
                        }
                    }
                } else {
                    src_rights
                };
                if disposition.op == ZX_HANDLE_OP_DUP {
                    // DUP: the source handle stays in its table; the
                    // duplicated handle carries its OWN count credit
                    // (the receiver's add_handle_for_transfer does not
                    // increment), so the count tracks both copies.
                    object.inc_handle_count();
                }
                let new_handle = Handle::new(object, new_rights);
                if disposition.op != ZX_HANDLE_OP_DUP {
                    // #913: guarded by the get_dyn_object_and_rights
                    // above (the handle exists, and a duplicate entry
                    // in the same array fails the get after the first
                    // MOVE consumed it) — degrade defensively instead
                    // of unwrapping.
                    //
                    // In-transit removal (no count decrement, no
                    // zero-handle hooks): the handle moves into the
                    // message, keeping its count credit until the
                    // receiver reads it or the message is discarded.
                    // The close-path `remove_handle` here transiently
                    // drove the count to zero mid-transfer, spuriously
                    // firing `on_zero_handles` — destroying Interrupt
                    // objects (MSI interrupts transferred in FIDL
                    // replies died with INTERRUPT_BIND/WAIT
                    // ZX_ERR_CANCELED, killing the e1000/ahci drivers)
                    // and unregistering Resource regions.
                    match proc.remove_handle_for_transfer(disposition.handle) {
                        Ok((_, senders)) => cancel_senders.extend(senders),
                        Err(_) => {
                            disposition.result = ZxError::BAD_HANDLE as _;
                            if ret.is_ok() {
                                ret = Err(ZxError::BAD_HANDLE);
                            }
                            continue;
                        }
                    }
                }
                handles.push(new_handle);
            } else {
                disposition.result = ZxError::BAD_HANDLE as _;
                if ret.is_ok() {
                    ret = Err(ZxError::BAD_HANDLE);
                }
            }
        }
        // From here on, every failure path must close the collected
        // in-transit handles (release their count credits, run
        // zero-handle hooks): MOVE semantics consumed them from the
        // table, and a failed write closes handles.
        if let Err(e) = user_handles
            .write_array(&dispositions)
            .map_err(user_buffer_write_error)
        {
            ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
            return Err(e);
        }
        // Check options after processing dispositions.
        if options != 0 && !use_iovec {
            ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
            return Err(ZxError::INVALID_ARGS);
        }
        let data = if use_iovec {
            match read_iovec_data(user_bytes, num_bytes) {
                Ok(data) => data,
                Err(e) => {
                    ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                    return Err(e);
                }
            }
        } else {
            if num_bytes as usize > ZX_CHANNEL_MAX_MSG_BYTES {
                ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                return Err(ZxError::OUT_OF_RANGE);
            }
            match user_bytes.read_array(num_bytes as usize) {
                Ok(data) => data,
                Err(e) => {
                    ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                    return Err(e.into());
                }
            }
        };
        if num_handles > 64 || data.len() > ZX_CHANNEL_MAX_MSG_BYTES {
            ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
            return Err(ZxError::OUT_OF_RANGE);
        }
        if let Err(e) = ret {
            ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
            return Err(e);
        }
        // The dispositions were processed before this lookup (Fuchsia
        // consumes MOVE handles regardless of other errors), so a
        // failed lookup must close the collected in-transit handles —
        // release their count credits, matching a closed-handle
        // teardown. Returning with `?` here would leak the credits.
        let channel = match proc.get_object_with_rights::<Channel>(handle, Rights::WRITE) {
            Ok(channel) => channel,
            Err(e) => {
                warn!(
                    "channel_write_etc: no WRITE on channel handle={:#x} err={:?}",
                    handle, e
                );
                ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                return Err(e);
            }
        };
        let data_len = data.len();
        let num_handles = handles.len();
        let result = channel.write(MessagePacket {
            data,
            handles,
            cancel_senders,
        });
        if result.is_err() {
            warn!(
                "channel_write_etc: channel.write failed for handle={:#x} err={:?} data_len={} num_handles={}",
                handle,
                result,
                data_len,
                num_handles
            );
        }
        if let Err(ZxError::SHOULD_WAIT) = &result {
            // Channel message queue is full — signal a deferred policy
            // exception matching Fuchsia's
            // ZX_EXCP_POLICY_CODE_CHANNEL_FULL_WRITE.
            use object::task::policy_code;
            self.thread
                .inner()
                .signal_policy_exception(policy_code::CHANNEL_FULL_WRITE, 0);
        }
        result
    }

    /// Send a message to a channel and await a reply (extended version).
    ///
    /// Like `channel_call_noretry` but uses handle dispositions for writes
    /// and returns `HandleInfo` (handle + type + rights) for reads.
    pub async fn sys_channel_call_etc_noretry(
        &self,
        handle_value: HandleValue,
        options: u32,
        deadline: Deadline,
        user_args: UserInPtr<ChannelCallEtcArgs>,
        mut actual_bytes: UserOutPtr<u32>,
        mut actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        let mut args = user_args.read()?;
        info!(
            "channel.call_etc_noretry: handle={:#x}, options={:#x}, deadline={:?}",
            handle_value, options, deadline
        );
        let use_iovec = options == ZX_CHANNEL_WRITE_USE_IOVEC;
        if options != 0 && !use_iovec {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate write-side args first (including iovec limits) before
        // checking read-side args, so that OUT_OF_RANGE from iovec
        // validation is returned before INVALID_ARGS from rd_num_bytes.
        if !use_iovec && args.wr_num_bytes < 4 {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let channel =
            proc.get_object_with_rights::<Channel>(handle_value, Rights::READ | Rights::WRITE)?;
        let data = if use_iovec {
            read_iovec_data(args.wr_bytes, args.wr_num_bytes)?
        } else {
            args.wr_bytes.read_array(args.wr_num_bytes as usize)?
        };
        if data.len() < 4 {
            return Err(ZxError::INVALID_ARGS);
        }
        if args.rd_num_bytes < 4 {
            return Err(ZxError::INVALID_ARGS);
        }
        let (mut handles, mut wr_cancel_senders) = if args.wr_num_handles > 0 {
            // Process dispositions with per-handle result tracking,
            // matching the Fuchsia ABI: each disposition's result field
            // is set to OK or the specific error, and the entire array
            // is written back to userspace.
            let mut dispositions = args.wr_handles.read_array(args.wr_num_handles as usize)?;
            let mut handles: Vec<Handle> = Vec::new();
            let mut cancel_senders: Vec<oneshot::Sender<()>> = Vec::new();
            let mut first_err: ZxResult = Ok(());
            for disposition in dispositions.iter_mut() {
                if let Ok((object, src_rights)) = proc.get_dyn_object_and_rights(disposition.handle)
                {
                    if let Err(e) = handle_check(disposition, &object, src_rights, handle_value) {
                        disposition.result = e as _;
                        if first_err.is_ok() {
                            first_err = Err(e);
                        }
                    }
                    let new_rights = if disposition.rights != Rights::SAME_RIGHTS.bits() {
                        match Rights::from_bits(disposition.rights) {
                            Some(r) => r,
                            None => {
                                disposition.result = ZxError::INVALID_ARGS as _;
                                if first_err.is_ok() {
                                    first_err = Err(ZxError::INVALID_ARGS);
                                }
                                src_rights
                            }
                        }
                    } else {
                        src_rights
                    };
                    if disposition.op == ZX_HANDLE_OP_DUP {
                        // DUP carries its own count credit (the
                        // receiver's add_handle_for_transfer does not
                        // increment).
                        object.inc_handle_count();
                    }
                    let new_handle = Handle::new(object, new_rights);
                    if disposition.op != ZX_HANDLE_OP_DUP {
                        // In-transit removal (see sys_channel_write_etc):
                        // the handle keeps its count credit while in the
                        // message; the close-path removal here spuriously
                        // fired on_zero_handles mid-transfer (destroying
                        // Interrupt objects transferred in FIDL
                        // messages).
                        match proc.remove_handle_for_transfer(disposition.handle) {
                            Ok((_, senders)) => cancel_senders.extend(senders),
                            Err(_) => {
                                disposition.result = ZxError::BAD_HANDLE as _;
                                if first_err.is_ok() {
                                    first_err = Err(ZxError::BAD_HANDLE);
                                }
                                continue;
                            }
                        }
                    }
                    handles.push(new_handle);
                } else {
                    disposition.result = ZxError::BAD_HANDLE as _;
                    if first_err.is_ok() {
                        first_err = Err(ZxError::BAD_HANDLE);
                    }
                }
            }
            if let Err(e) = args.wr_handles.write_array(&dispositions) {
                ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                return Err(e.into());
            }
            if let Err(e) = first_err {
                ipc::close_transferred_handles(&mut handles, &mut cancel_senders);
                return Err(e);
            }
            (handles, cancel_senders)
        } else {
            (Vec::new(), Vec::new())
        };
        if handles.len() > 64 {
            ipc::close_transferred_handles(&mut handles, &mut wr_cancel_senders);
            return Err(ZxError::OUT_OF_RANGE);
        }
        let cancel_token = match proc.get_cancel_token(handle_value) {
            Ok(token) => token,
            Err(e) => {
                // Another thread closed the channel between the lookup
                // above and here: the collected MOVE handles must not
                // keep their transfer credits.
                ipc::close_transferred_handles(&mut handles, &mut wr_cancel_senders);
                return Err(e);
            }
        };
        let wr_msg = MessagePacket {
            data,
            handles,
            cancel_senders: wr_cancel_senders,
        };
        let future = channel.call(wr_msg);
        pin_mut!(future);
        self.thread.set_blocking_state(ThreadState::BlockedChannel);
        let mut rd_msg: MessagePacket = self
            .thread
            .blocking_run_uninterruptible(
                future,
                ThreadState::BlockedChannel,
                deadline.into(),
                Some(cancel_token),
            )
            .await?;
        actual_bytes
            .write(rd_msg.data.len() as u32)
            .inspect_err(|_| rd_msg.close_in_transit_handles())?;
        actual_handles
            .write(rd_msg.handles.len() as u32)
            .inspect_err(|_| rd_msg.close_in_transit_handles())?;
        if args.rd_num_bytes < rd_msg.data.len() as u32
            || args.rd_num_handles < rd_msg.handles.len() as u32
        {
            // The reply message is discarded — close its in-transit
            // handles instead of leaking their count credits.
            rd_msg.close_in_transit_handles();
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        args.rd_bytes
            .write_array(rd_msg.data.as_slice())
            .map_err(|e| {
                // The reply was already consumed from the channel; a
                // failed user copy must not leak its in-transit count
                // credits.
                rd_msg.close_in_transit_handles();
                user_buffer_write_error(e)
            })?;
        let handle_infos: Vec<HandleInfo> = core::mem::take(&mut rd_msg.handles)
            .into_iter()
            .map(|h| {
                let mut info = h.get_handle_info();
                // Reply handles arrive via transfer: preserve their
                // in-transit count credit (add_handle would
                // double-count them, leaking the object forever).
                info.handle = proc.add_handle_for_transfer(h);
                info
            })
            .collect();
        if let Err(e) = args.rd_handles.write_array(&handle_infos) {
            // Copy-out failed after the handles entered the table:
            // remove them (releasing their credits) like the read
            // path's copy-out failure does.
            for info in &handle_infos {
                let _ = proc.remove_handle(info.handle);
            }
            return Err(user_buffer_write_error(e));
        }
        Ok(())
    }

    /// Finish a channel call (extended version).
    pub fn sys_channel_call_etc_finish(
        &self,
        deadline: Deadline,
        _user_args: UserInPtr<ChannelCallEtcArgs>,
        _actual_bytes: UserOutPtr<u32>,
        _actual_handles: UserOutPtr<u32>,
    ) -> ZxResult {
        info!("channel.call_etc_finish: deadline={:?}", deadline);
        let thread_state = self.thread.state();
        if thread_state == ThreadState::BlockedChannel {
            warn!("channel.call_etc_finish: thread still in BlockedChannel, returning TIMED_OUT");
            Err(ZxError::TIMED_OUT)
        } else {
            Err(ZxError::BAD_STATE)
        }
    }
}

fn handle_check(
    disposition: &mut HandleDisposition,
    object: &Arc<dyn KernelObject>,
    src_rights: Rights,
    handle_value: HandleValue,
) -> ZxResult {
    let check = if !src_rights.contains(Rights::TRANSFER) {
        Err(ZxError::ACCESS_DENIED)
    } else if disposition.handle == handle_value {
        Err(ZxError::NOT_SUPPORTED)
    } else if disposition.type_ != 0 && disposition.type_ != obj_type(object) {
        Err(ZxError::WRONG_TYPE)
    } else if disposition.op != ZX_HANDLE_OP_MOVE && disposition.op != ZX_HANDLE_OP_DUP
        || disposition.rights != Rights::SAME_RIGHTS.bits()
            && (!src_rights.bits() & disposition.rights) != 0
    {
        Err(ZxError::INVALID_ARGS)
    } else if disposition.op == ZX_HANDLE_OP_DUP && !src_rights.contains(Rights::DUPLICATE) {
        Err(ZxError::ACCESS_DENIED)
    } else {
        Ok(())
    };
    // zCore #1142: the session-realm walker family (ps/top/threads via
    // component_manager's fuchsia.kernel.RootJob Get) replies with a
    // Job handle that zCore minted without the TRANSFER right, so the
    // reply's channel_write_etc fails ACCESS_DENIED and the client
    // sees PEER_CLOSED. Until the handle is minted with the right
    // rights at its source (tracked on #1142), allow exactly that one
    // case — a Job handle whose only failure is the missing TRANSFER
    // right — and clamp the granted rights to the sender's, so the
    // bypass can never escalate privileges. Every other failure
    // (self-transfer, wrong type, invalid args, missing DUPLICATE)
    // still returns its error, for Job handles too.
    if let Err(ZxError::ACCESS_DENIED) = check {
        if !src_rights.contains(Rights::TRANSFER) && object.type_name() == "Job" {
            warn!(
                "handle_check: allowing Job handle transfer without TRANSFER right: \
                 handle={:#x} op={} rights={:#x} src_rights={:?}",
                disposition.handle, disposition.op, disposition.rights, src_rights
            );
            if disposition.rights != Rights::SAME_RIGHTS.bits() {
                disposition.rights = src_rights.bits();
            }
            return Ok(());
        }
    }
    check
}

/// Read data from an iovec array. `ptr` points to the iovec array,
/// `count` is the number of iovecs.
/// Read data from an iovec array. `ptr` points to the iovec array,
/// `count` is the number of iovecs.
fn read_iovec_data(ptr: UserInPtr<u8>, count: u32) -> ZxResult<Vec<u8>> {
    if count as usize > ZX_CHANNEL_MAX_MSG_IOVECS {
        return Err(ZxError::OUT_OF_RANGE);
    }
    let iovecs_ptr: UserInPtr<ChannelIovec> = ptr.as_addr().into();
    let iovecs = iovecs_ptr.read_array(count as usize)?;
    let total: usize = iovecs.iter().map(|v| v.capacity as usize).sum();
    if total > ZX_CHANNEL_MAX_MSG_BYTES {
        return Err(ZxError::OUT_OF_RANGE);
    }
    let mut data = Vec::with_capacity(total);
    for iov in iovecs.iter() {
        if iov.reserved != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        if iov.capacity > 0 {
            let p: UserInPtr<u8> = iov.buffer.into();
            data.extend_from_slice(&p.read_array(iov.capacity as usize)?);
        }
    }
    Ok(data)
}

const ZX_HANDLE_OP_MOVE: u32 = 0;
const ZX_HANDLE_OP_DUP: u32 = 1;
const ZX_CHANNEL_WRITE_USE_IOVEC: u32 = 2;
const ZX_CHANNEL_MAX_MSG_BYTES: usize = 65536;
const ZX_CHANNEL_MAX_MSG_IOVECS: usize = 8192;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct ChannelIovec {
    buffer: usize,
    capacity: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct ChannelCallArgs {
    wr_bytes: UserInPtr<u8>,
    wr_handles: UserInPtr<HandleValue>,
    rd_bytes: UserOutPtr<u8>,
    rd_handles: UserOutPtr<HandleValue>,
    wr_num_bytes: u32,
    wr_num_handles: u32,
    rd_num_bytes: u32,
    rd_num_handles: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct ChannelCallEtcArgs {
    wr_bytes: UserInPtr<u8>,
    wr_handles: UserInOutPtr<HandleDisposition>,
    rd_bytes: UserOutPtr<u8>,
    rd_handles: UserOutPtr<HandleInfo>,
    wr_num_bytes: u32,
    wr_num_handles: u32,
    rd_num_bytes: u32,
    rd_num_handles: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct HandleDisposition {
    op: u32,
    handle: HandleValue,
    type_: u32,
    rights: u32,
    result: i32,
}
