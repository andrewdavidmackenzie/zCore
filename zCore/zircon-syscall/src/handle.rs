use {super::*, core::convert::TryFrom};

impl Syscall<'_> {
    /// Creates a duplicate of handle.
    ///
    /// Referring to the same underlying object, with new access rights rights.
    pub fn sys_handle_duplicate(
        &self,
        handle_value: HandleValue,
        rights: u32,
        mut new_handle_value: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let rights = Rights::try_from(rights)?;
        info!(
            "handle.dup: handle={:#x?}, rights={:?}",
            handle_value, rights
        );
        let proc = self.thread.proc();
        // LOCAL ONLY #1052 diag: log the SOURCE handle's rights for every
        // duplicate attempt in scenic (success or failure) — the failing
        // zx_handle_duplicate(SAME_RIGHTS) that leaves Mesa's poison
        // appears here with the rights the handle actually holds.
        if proc.name().contains("scenic") {
            let src = proc
                .get_handle_info(handle_value)
                .map(|i| (i.koid(), i.rights()))
                .unwrap_or((0, 0));
            lock::early_error_fmt(format_args!(
                "[hdl] DUPTRY proc={} from={:#x} koid={} src_rights={:#x} want={:#x}\n",
                proc.name(),
                handle_value,
                src.0,
                src.1,
                rights.bits()
            ));
        }
        // Handle pseudo-handles: create a real handle from the pseudo-handle object.
        if let Some(obj) = self.resolve_pseudo_handle(handle_value) {
            let dup_rights = if rights == Rights::SAME_RIGHTS {
                Rights::all()
            } else {
                rights
            };
            let new_value = proc.add_handle(Handle::new(obj, dup_rights));
            new_handle_value.write(new_value)?;
            return Ok(());
        }
        let new_value = proc.dup_handle_operating_rights(handle_value, |handle_rights| {
            if !handle_rights.contains(Rights::DUPLICATE) {
                return Err(ZxError::ACCESS_DENIED);
            }
            // ZX_RIGHT_SAME_RIGHTS is an exact sentinel: a mask mixing it
            // with real rights is not "keep the source rights" but a
            // (nonsensical) explicit-rights request the source cannot
            // satisfy. Fuchsia compares with ==; so do object.rs and
            // channel.rs.
            if rights != Rights::SAME_RIGHTS {
                if (handle_rights & rights).bits() != rights.bits() {
                    return Err(ZxError::INVALID_ARGS);
                }
                Ok(rights)
            } else {
                Ok(handle_rights)
            }
        })?;
        new_handle_value.write(new_value)?;
        Ok(())
    }

    /// Check that a handle is valid (exists in the process's handle table).
    ///
    /// In Fuchsia this is a vDSO-only function that checks the handle table
    /// directly. In zCore we implement it as a lightweight syscall since
    /// userspace cannot access the handle table.
    /// Check that a handle is valid (exists in the process's handle table).
    ///
    /// In Fuchsia this is a vDSO-only function that checks the handle table
    /// directly. In zCore we implement it as a lightweight syscall since
    /// userspace cannot access the handle table.
    ///
    /// Returns `NOT_FOUND` for handles that don't exist in the table
    /// (matching the error code used by the Fuchsia test suite).
    /// Check that a handle is valid.
    ///
    /// Fuchsia's error codes:
    /// - `INVALID_ARGS` for `ZX_HANDLE_INVALID` (0)
    /// - `OUT_OF_RANGE` for odd handle values (invalid format)
    /// - `NOT_FOUND` for even non-zero handles not in the table
    pub fn sys_handle_check_valid(&self, handle: HandleValue) -> ZxResult {
        info!("handle.check_valid: handle={:#x}", handle);
        if handle == INVALID_HANDLE {
            return Err(ZxError::INVALID_ARGS);
        }
        // Handle values always have bits 0-1 = 0b11 (from add_handle).
        // Any other pattern is an invalid format.
        if handle & 0x3 != 0x3 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Pseudo-handles are always valid.
        if self.resolve_pseudo_handle(handle).is_some() {
            return Ok(());
        }
        let proc = self.thread.proc();
        proc.get_handle_info(handle)
            .map(|_| ())
            // Fuchsia reports invalid handles as ZX_ERR_BAD_HANDLE
            // (matching zx_handle_close on a dead handle value).
            .map_err(|_| ZxError::BAD_HANDLE)
    }

    /// Close a handle and reclaim the underlying object if no other handles to it exist.
    pub fn sys_handle_close(&self, handle: HandleValue) -> ZxResult {
        info!("handle.close: handle={:?}", handle);
        if handle == INVALID_HANDLE {
            return Ok(());
        }
        // Pseudo-handles cannot be closed (Fuchsia returns BAD_HANDLE).
        if self.resolve_pseudo_handle(handle).is_some() {
            return Err(ZxError::BAD_HANDLE);
        }
        let proc = self.thread.proc();
        proc.remove_handle(handle)?;
        Ok(())
    }

    /// Close a number of handles.
    pub fn sys_handle_close_many(
        &self,
        handles: UserInPtr<HandleValue>,
        num_handles: usize,
    ) -> ZxResult {
        info!(
            "handle.close_many: handles=({:#x?}; {:#x?})",
            handles, num_handles,
        );
        let proc = self.thread.proc();
        let mut first_err = None;
        for handle in handles.read_array(num_handles)? {
            if handle != INVALID_HANDLE {
                if let Err(e) = proc.remove_handle(handle) {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        // Close all handles even if some are invalid.
        // Return the first error encountered (Fuchsia behavior).
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Creates a replacement for handle.
    ///
    /// Referring to the same underlying object, with new access rights rights.
    pub fn sys_handle_replace(
        &self,
        handle_value: HandleValue,
        rights: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let rights = Rights::try_from(rights)?;
        info!(
            "handle.replace: handle={:#x?}, rights={:?}",
            handle_value, rights
        );
        let proc = self.thread.proc();
        let new_value = proc.dup_handle_operating_rights(handle_value, |handle_rights| {
            // ZX_RIGHT_SAME_RIGHTS is a request to keep the source handle's
            // rights, not a right to store: `zx_handle_replace(h,
            // ZX_RIGHT_SAME_RIGHTS, &out)` must yield a handle with h's
            // rights. Storing the SAME_RIGHTS bit itself (0x8000_0000)
            // silently strips every real right, because none of them are
            // set in the new mask: the handle can no longer be signalled,
            // duplicated, transferred or waited on. Mesa's lavapipe import
            // path (zx_handle_replace(handle, ZX_RIGHT_SAME_RIGHTS) in
            // lvp_pipe_sync_fuchsia) then failed
            // zx_handle_duplicate(SAME_RIGHTS) with ACCESS_DENIED and left
            // the frame-completion handles poisoned with 0xAAAAAAAA
            // (#1052: scenic stopped presenting after the second frame).
            if rights == Rights::SAME_RIGHTS {
                return Ok(handle_rights);
            }
            if (handle_rights & rights).bits() != rights.bits() {
                return Err(ZxError::INVALID_ARGS);
            }
            Ok(rights)
        })?;
        proc.remove_handle(handle_value)?;
        if let Err(e) = out.write(new_value) {
            // The caller never learns the new handle value, so the entry
            // would leak in the table (and the object's handle count
            // stays inflated) until process exit. The source stays
            // consumed: that is the replace contract on failure.
            let _ = proc.remove_handle(new_value);
            return Err(e.into());
        }
        Ok(())
    }
}
