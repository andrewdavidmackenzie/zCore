use {super::*, zircon_object::task::ThreadState};

impl Syscall<'_> {
    /// Validate that a futex address is mapped in the process address space.
    /// Returns `NOT_FOUND` if the address is unmapped, matching Fuchsia's
    /// behavior (preventing a kernel page fault in `Futex::load_user_value`).
    fn validate_futex_addr(&self, addr: usize) -> ZxResult {
        // Fuchsia does not walk the VMAR on futex syscalls — probe the
        // word with a fault-recovering guarded copy instead. The VMAR
        // walk took VmarInner (a KernelMutex) + a linear mapping scan
        // + the mapping lock on EVERY futex_wait/wake/requeue, which
        // dominated the lock contention under futex churn
        // (SchedulerProfileTest.DeadlinePiUtilizationPanicRepro).
        // An unmapped address returns NOT_FOUND (Fuchsia semantics;
        // FutexTest.UnmappedAddress).
        UserInPtr::<i32>::from(addr)
            .read()
            .map_err(|_| ZxError::NOT_FOUND)?;
        Ok(())
    }

    /// Wait on a futex.
    pub async fn sys_futex_wait(
        &self,
        value_ptr: UserInPtr<AtomicI32>,
        current_value: i32,
        new_futex_owner: HandleValue,
        deadline: Deadline,
    ) -> ZxResult {
        info!(
            "futex.wait: value_ptr={:#x?}, current_value={:#x}, new_futex_owner={:#x}, deadline={:?}",
            value_ptr, current_value, new_futex_owner, deadline
        );
        if value_ptr.is_null() || !value_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        self.validate_futex_addr(value_ptr.as_addr())?;
        let proc = self.thread.proc();
        let futex = proc.get_futex(value_ptr.as_addr());
        let new_owner = if new_futex_owner == INVALID_HANDLE {
            None
        } else {
            let owner = self.get_thread_with_pseudo(new_futex_owner)?;
            // Fuchsia rejects an owner thread that has not been started yet.
            if owner.state() == ThreadState::New {
                return Err(ZxError::INVALID_ARGS);
            }
            // Fuchsia rejects the calling thread as the new owner — a
            // thread can't own the futex it's about to sleep on.
            // This check is safe now that _zx_thread_self reads a real
            // per-thread handle from TLS (fs:[0x20]), not a shared
            // pseudo-handle. Cross-thread futex_wait works because real
            // handles resolve to the correct thread via the handle table.
            if owner.id() == self.thread.inner().id() {
                return Err(ZxError::INVALID_ARGS);
            }
            Some(owner)
        };
        // LOCAL ONLY #1062 diag: terminal.cm parks 4 threads on futexes
        // for the whole late boot — record each contended wait (and its
        // deadline) so the wake-side log can show whether a wake ever
        // targets the same address.
        if proc.name().contains("terminal") {
            lock::early_error_fmt(format_args!(
                "[fux] WAIT proc={} tid={} addr={:#x} val={:#x} owner={:#x} deadline={}
",
                proc.name(),
                self.thread.inner().id(),
                value_ptr.as_addr(),
                current_value,
                new_futex_owner,
                deadline.as_nanos()
            ));
        }
        let future = futex.wait_with_owner(current_value, Some(self.thread.inner()), new_owner);
        self.thread
            .blocking_run::<_, (), _>(future, ThreadState::BlockedFutex, deadline.into(), None)
            .await?;
        Ok(())
    }

    /// Wake some waiters and requeue other waiters.
    pub fn sys_futex_requeue(
        &self,
        value_ptr: UserInPtr<AtomicI32>,
        wake_count: u32,
        current_value: i32,
        requeue_ptr: UserInPtr<AtomicI32>,
        requeue_count: u32,
        new_requeue_owner: HandleValue,
    ) -> ZxResult {
        info!(
            "futex.requeue: value_ptr={:?}, wake_count={:#x}, current_value={:#x}, requeue_ptr={:?}, requeue_count={:#x}, new_requeue_owner={:#x}",
            value_ptr, wake_count, current_value, requeue_ptr, requeue_count, new_requeue_owner
        );
        if value_ptr.is_null() || !value_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        if value_ptr.as_addr() == requeue_ptr.as_addr() {
            return Err(ZxError::INVALID_ARGS);
        }
        self.validate_futex_addr(value_ptr.as_addr())?;
        let proc = self.thread.proc();
        let new_requeue_owner = if new_requeue_owner == INVALID_HANDLE {
            None
        } else {
            let owner = self.get_thread_with_pseudo(new_requeue_owner)?;
            let state = owner.state();
            if state == ThreadState::New {
                return Err(ZxError::INVALID_ARGS);
            }
            Some(owner)
        };
        let wake_futex = proc.get_futex(value_ptr.as_addr());
        let requeue_futex = proc.get_futex(requeue_ptr.as_addr());
        wake_futex.requeue(
            current_value,
            wake_count as usize,
            requeue_count as usize,
            &requeue_futex,
            new_requeue_owner,
            true,
        )?;
        Ok(())
    }

    /// Wake some number of threads waiting on a futex.
    pub fn sys_futex_wake(&self, value_ptr: UserInPtr<AtomicI32>, count: u32) -> ZxResult {
        info!("futex.wake: value_ptr={:?}, count={:#x}", value_ptr, count);
        if value_ptr.is_null() || !value_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        self.validate_futex_addr(value_ptr.as_addr())?;
        let proc = self.thread.proc();
        let futex = proc.get_futex(value_ptr.as_addr());
        let woken = futex.wake(count as usize);
        // LOCAL ONLY #1062 diag: wake-side counterpart of [fux] WAIT —
        // a wake that hits the same address with woken=0 while waiters
        // stay parked is the lost-wake; woken>0 with still-parked
        // waiters means the wake landed but the waiter refused it.
        if proc.name().contains("terminal") {
            lock::early_error_fmt(format_args!(
                "[fux] WAKE proc={} tid={} addr={:#x} req={} woken={}
",
                proc.name(),
                self.thread.inner().id(),
                value_ptr.as_addr(),
                count,
                woken
            ));
        }
        Ok(())
    }

    /// Like `futex_requeue`, but assigns ownership of the requeue futex
    /// to the thread that was woken.
    pub fn sys_futex_requeue_single_owner(
        &self,
        value_ptr: UserInPtr<AtomicI32>,
        current_value: i32,
        requeue_ptr: UserInPtr<AtomicI32>,
        requeue_count: u32,
        new_requeue_owner: HandleValue,
    ) -> ZxResult {
        info!(
            "futex.requeue_single_owner: value_ptr={:?}, current_value={:#x}, requeue_ptr={:?}, requeue_count={:#x}, new_requeue_owner={:?}",
            value_ptr, current_value, requeue_ptr, requeue_count, new_requeue_owner
        );
        if value_ptr.is_null() || !value_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        if requeue_ptr.is_null() || !requeue_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        if value_ptr.as_addr() == requeue_ptr.as_addr() {
            return Err(ZxError::INVALID_ARGS);
        }
        self.validate_futex_addr(value_ptr.as_addr())?;
        let proc = self.thread.proc();
        let new_requeue_owner = if new_requeue_owner == INVALID_HANDLE {
            None
        } else {
            let owner = self.get_thread_with_pseudo(new_requeue_owner)?;
            // Reject unstarted threads as futex owners.
            // Dead/dying threads are accepted per Fuchsia spec.
            let state = owner.state();
            if state == ThreadState::New {
                return Err(ZxError::INVALID_ARGS);
            }
            Some(owner)
        };
        let wake_futex = proc.get_futex(value_ptr.as_addr());
        let requeue_futex = proc.get_futex(requeue_ptr.as_addr());
        wake_futex.requeue(
            current_value,
            1,
            requeue_count as usize,
            &requeue_futex,
            new_requeue_owner,
            true,
        )?;
        Ok(())
    }

    /// Query the owner of a futex.
    ///
    /// Returns the koid of the thread that owns the futex, or
    /// `ZX_KOID_INVALID` (0) if the futex has no owner.
    ///
    /// Note: like other futex syscalls, this only validates pointer
    /// alignment and nullness. A full mapping check would require
    /// address space lookup (tracked as a broader futex hardening issue).
    pub fn sys_futex_get_owner(
        &self,
        value_ptr: UserInPtr<AtomicI32>,
        mut koid: UserOutPtr<u64>,
    ) -> ZxResult {
        info!("futex.get_owner: value_ptr={:?}", value_ptr);
        if value_ptr.is_null() || !value_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let futex = proc.get_futex(value_ptr.as_addr());
        let owner_koid = futex.owner().map_or(0u64, |t| t.id());
        koid.write(owner_koid)?;
        Ok(())
    }

    /// Wake one waiter and transfer ownership of the futex to it.
    pub fn sys_futex_wake_single_owner(&self, value_ptr: UserInPtr<AtomicI32>) -> ZxResult {
        info!("futex.wake_single_owner: value_ptr={:?}", value_ptr);
        if value_ptr.is_null() || !value_ptr.as_addr().is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        proc.get_futex(value_ptr.as_addr()).wake_single_owner();
        Ok(())
    }
}
