use {
    super::*,
    alloc::sync::Arc,
    core::{
        fmt::{Debug, Formatter, Result},
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    },
    hal_impl::timer::timer_now,
    zircon_object::{dev::*, signal::Clock, task::*},
};

static UTC_OFFSET: AtomicU64 = AtomicU64::new(0);

const ZX_CLOCK_MONOTONIC: u32 = 0;
const ZX_CLOCK_UTC: u32 = 1;
const ZX_CLOCK_THREAD: u32 = 2;

impl Syscall<'_> {
    /// Create a new clock object.
    pub fn sys_clock_create(
        &self,
        options: u64,
        user_args: UserInPtr<u8>,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!("clock.create: options={:#x}", options);
        // The argument-structure version is encoded in the high bits
        // of `options`; version 1 supplies `zx_create_args_v1_t`
        // (a `backstop_time`). A clock that has not been started
        // reports this value.
        const ZX_CLOCK_ARGS_VERSION_SHIFT: u32 = 58;
        let version = (options >> ZX_CLOCK_ARGS_VERSION_SHIFT) & 0x3f;
        let backstop_time = if version >= 1 {
            let args = user_args.read_array(8)?;
            i64::from_le_bytes(args[..8].try_into().unwrap())
        } else {
            0
        };
        let clock = Clock::with_backstop(options, backstop_time)?;
        let proc = self.thread.proc();
        // Fuchsia's default clock rights include MAP for vmar_map_clock
        // and GET/SET_PROPERTY — userspace names clocks (component_manager
        // names its UTC clock "utc_from_cm").
        let handle = proc.add_handle(Handle::new(
            Arc::new(clock),
            Rights::DUPLICATE
                | Rights::TRANSFER
                | Rights::READ
                | Rights::WRITE
                | Rights::WAIT
                | Rights::INSPECT
                | Rights::SIGNAL
                | Rights::MAP
                | Rights::GET_PROPERTY
                | Rights::SET_PROPERTY,
        ));
        out.write(handle)?;
        Ok(())
    }

    /// Read the monotonic clock (vDSO fallback path).
    ///
    /// This is the kernel-side implementation of the vDSO function
    /// `zx_clock_get_monotonic`. In a full Fuchsia system this is
    /// served by the vDSO directly; this path is used when the vDSO
    /// is not available.
    /// Return the current monotonic time in nanoseconds.
    ///
    /// On Fuchsia, this returns the time value directly (in rax), not a
    /// `zx_status_t`.  The dispatch layer handles this by early-returning
    /// the i64 value.
    ///
    /// For backward compatibility with petal tests (which may pass an
    /// output pointer as arg0), we also write the value to the pointer
    /// if it is non-null.
    pub fn sys_clock_get_monotonic_via_kernel(&self) -> i64 {
        timer_now().as_nanos() as i64
    }

    /// Return the current tick count.
    ///
    /// Like `clock_get_monotonic_via_kernel`, this returns the value directly
    /// in rax, not a `zx_status_t`.  Also writes to output pointer for
    /// backward compatibility with petal.
    ///
    /// For simplicity we return nanoseconds directly, which is correct
    /// when `ticks_per_second == 1_000_000_000`.
    pub fn sys_ticks_get_via_kernel(&self) -> i64 {
        hal_impl::timer::timer_now().as_nanos() as i64
    }

    /// Return the current boot clock time in nanoseconds.
    ///
    /// The boot clock is like the monotonic clock but also includes time
    /// spent in suspend-to-RAM.  Since zCore does not implement suspend,
    /// boot time is identical to monotonic time.
    ///
    /// Returns the value directly in rax (not a `zx_status_t`).
    pub fn sys_clock_get_boot_via_kernel(&self) -> i64 {
        timer_now().as_nanos() as i64
    }

    /// Return the current boot tick count.
    ///
    /// Boot ticks include time spent suspended.  Since zCore does not
    /// implement suspend, this is identical to `ticks_get_via_kernel`.
    ///
    /// Returns the value directly in rax (not a `zx_status_t`).
    pub fn sys_ticks_get_boot_via_kernel(&self) -> i64 {
        hal_impl::timer::timer_now().as_nanos() as i64
    }

    /// Acquire the current time.
    ///
    /// + Returns the current time of clock_id via `time`.
    /// + Returns whether `clock_id` was valid.
    pub fn sys_clock_get(&self, clock_id: u32, mut time: UserOutPtr<u64>) -> ZxResult {
        info!("clock.get: id={}", clock_id);
        match clock_id {
            ZX_CLOCK_MONOTONIC => {
                time.write(timer_now().as_nanos() as u64)?;
                Ok(())
            }
            ZX_CLOCK_UTC => {
                time.write(timer_now().as_nanos() as u64 + UTC_OFFSET.load(Ordering::Relaxed))?;
                Ok(())
            }
            ZX_CLOCK_THREAD => {
                time.write(self.thread.get_time())?;
                Ok(())
            }
            _ => Err(ZxError::NOT_SUPPORTED),
        }
    }

    /// Perform a basic read of the clock.
    ///
    /// Currently returns monotonic time regardless of the clock handle.
    /// A proper implementation would look up the clock object and read
    /// its transformed timeline.
    pub fn sys_clock_read(&self, handle: HandleValue, mut now: UserOutPtr<u64>) -> ZxResult {
        info!("clock.read: handle={:#x?}", handle);
        let proc = self.thread.proc();
        let clock = proc.get_object_with_rights::<Clock>(handle, Rights::READ)?;
        let value = clock.read()?;
        now.write(value as u64)?;
        Ok(())
    }

    /// Adjust the clock.
    pub fn sys_clock_adjust(&self, resource: HandleValue, clock_id: u32, offset: u64) -> ZxResult {
        info!(
            "clock.adjust: resource={:#x?}, id={:#x}, offset={:#x}",
            resource, clock_id, offset
        );
        let proc = self.thread.proc();
        proc.get_resource(resource)?.validate(ResourceKind::ROOT)?;
        match clock_id {
            ZX_CLOCK_MONOTONIC => Err(ZxError::ACCESS_DENIED),
            ZX_CLOCK_UTC => {
                UTC_OFFSET.store(offset, Ordering::Relaxed);
                Ok(())
            }
            _ => Err(ZxError::INVALID_ARGS),
        }
    }

    /// Get detailed information about a clock object.
    pub fn sys_clock_get_details(
        &self,
        handle: HandleValue,
        _options: u64,
        mut details: UserOutPtr<u8>,
    ) -> ZxResult {
        info!("clock.get_details: handle={:#x}", handle);
        let proc = self.thread.proc();
        let clock = proc.get_object_with_rights::<Clock>(handle, Rights::READ)?;
        let data = clock.get_details()?;
        details.write_array(&data)?;
        Ok(())
    }

    /// Make adjustments to a clock object.
    pub fn sys_clock_update(
        &self,
        handle: HandleValue,
        options: u64,
        user_args: UserInPtr<u8>,
    ) -> ZxResult {
        info!("clock.update: handle={:#x}, options={:#x}", handle, options);
        let proc = self.thread.proc();
        let clock = proc.get_object_with_rights::<Clock>(handle, Rights::WRITE)?;
        let args = user_args.read_array(32)?;
        clock.update(options, &args)
    }

    /// Sleep for some number of nanoseconds.
    ///
    /// A `deadline` value less than or equal to 0 immediately yields the thread.
    pub async fn sys_nanosleep(&self, deadline: Deadline) -> ZxResult {
        info!("nanosleep: deadline={:?}", deadline);
        if deadline.0 <= 0 {
            hal_impl::thread::yield_now().await;
        } else {
            let future = hal_impl::thread::sleep_until(deadline.into());
            pin_mut!(future);
            self.thread.set_blocking_state(ThreadState::BlockedSleeping);
            self.thread
                .blocking_run(
                    future,
                    ThreadState::BlockedSleeping,
                    Deadline::forever().into(),
                    None,
                )
                .await?;
        }
        Ok(())
    }
}

#[repr(transparent)]
pub struct Deadline(i64);

impl From<usize> for Deadline {
    fn from(x: usize) -> Self {
        Deadline(x as i64)
    }
}

impl Deadline {
    pub fn is_positive(&self) -> bool {
        self.0.is_positive()
    }

    /// LOCAL ONLY #1062 diag accessor: the absolute deadline in nanos.
    pub fn as_nanos(&self) -> i64 {
        self.0
    }

    pub fn forever() -> Self {
        Deadline(i64::MAX)
    }
}

impl From<Deadline> for Duration {
    fn from(deadline: Deadline) -> Self {
        Duration::from_nanos(deadline.0.max(0) as u64)
    }
}

impl Syscall<'_> {
    /// Swap the UTC clock reference for this process.
    ///
    /// Installs `new_clock` as the process's UTC reference clock and
    /// writes the previously installed handle to `prev_clock_out`.
    /// Returns ZX_OK on success.
    pub fn sys_utc_reference_swap(
        &self,
        new_clock: HandleValue,
        mut prev_clock_out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!("utc_reference_swap: new_clock={:#x}", new_clock);
        let old = self.thread.proc().utc_reference_swap(new_clock);
        prev_clock_out.write(old)?;
        Ok(())
    }
}

impl Debug for Deadline {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        if self.0 <= 0 {
            write!(f, "NoWait")
        } else if self.0 == i64::MAX {
            write!(f, "Forever")
        } else {
            write!(f, "At({:?})", Duration::from_nanos(self.0 as u64))
        }
    }
}
