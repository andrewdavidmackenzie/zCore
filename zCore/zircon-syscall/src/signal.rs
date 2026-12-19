use {
    super::*,
    core::time::Duration,
    zircon_object::{signal::*, task::PolicyCondition},
};

impl Syscall<'_> {
    /// Create a timer.  
    ///   
    /// The timer is an object that can signal when a specified point in time has been reached.
    pub fn sys_timer_create(
        &self,
        options: u32,
        clock_id: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "timer.create: options={:#x}, clock_id={:#x}",
            options, clock_id
        );
        // Accept ZX_CLOCK_MONOTONIC (0) and ZX_CLOCK_BOOT (1).
        // Since zCore doesn't suspend, both clocks advance identically.
        if clock_id > 1 {
            return Err(ZxError::INVALID_ARGS);
        }
        self.enforce_basic_policy(PolicyCondition::NewTimer)?;
        let proc = self.thread.proc();
        let slack = match options {
            0 => Slack::Center,
            1 => Slack::Early,
            2 => Slack::Late,
            _ => return Err(ZxError::INVALID_ARGS),
        };
        let handle = Handle::new(Timer::with_slack(slack), Rights::DEFAULT_TIMER);
        out.write(proc.add_handle(handle))?;
        Ok(())
    }

    /// Create an event.  
    pub fn sys_event_create(&self, options: u32, mut out: UserOutPtr<HandleValue>) -> ZxResult {
        info!("event.create: options={:#x}", options);
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        self.enforce_basic_policy(PolicyCondition::NewEvent)?;
        let proc = self.thread.proc();
        let handle = Handle::new(Event::new(), Rights::DEFAULT_EVENT);
        out.write(proc.add_handle(handle))?;
        Ok(())
    }

    /// Create an event pair.  
    pub fn sys_eventpair_create(
        &self,
        options: u32,
        mut out0: UserOutPtr<HandleValue>,
        mut out1: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!("eventpair.create: options={:#x}", options);
        if options != 0 {
            return Err(ZxError::NOT_SUPPORTED);
        }
        self.enforce_basic_policy(PolicyCondition::NewEvent)?;
        let proc = self.thread.proc();
        let (event0, event1) = EventPair::create();
        let handle0 = Handle::new(event0, Rights::DEFAULT_EVENTPAIR);
        let handle1 = Handle::new(event1, Rights::DEFAULT_EVENTPAIR);
        out0.write(proc.add_handle(handle0))?;
        out1.write(proc.add_handle(handle1))?;
        Ok(())
    }

    /// Start a timer.  
    ///   
    /// To fire the timer immediately pass a deadline less than or equal to 0.  
    /// The slack parameter specifies a range from deadline - slack to deadline + slack during which the timer is allowed to fire.
    pub fn sys_timer_set(&self, handle: HandleValue, deadline: Deadline, slack: i64) -> ZxResult {
        info!(
            "timer.set: handle={:#x}, deadline={:#x?}, slack={:#x}",
            handle, deadline, slack
        );
        // LOCAL ONLY #1062 diag: who arms which timer, and when. The
        // black-screen boot shows timer expirations nearly stopping after
        // early boot (expired=218 -> 219 over 700s) while the bochs
        // framebuffer's fake vsync should be a ~33ms repeating timer armed
        // at the display mode-set. A SET line with no subsequent
        // expirations = the lost wake, one level into the timer wheel.
        {
            let now = hal_impl::timer::timer_now().as_nanos() as i64;
            let dl = deadline.as_nanos();
            lock::early_error_fmt(format_args!(
                "[tmr] SET proc={} handle={:#x} now={}.{:03}s due={}.{:03}s slack={}\n",
                self.thread.proc().name(),
                handle,
                now / 1_000_000_000,
                (now % 1_000_000_000) / 1_000_000,
                dl / 1_000_000_000,
                (dl % 1_000_000_000) / 1_000_000,
                slack
            ));
        }
        if slack.is_negative() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let proc = self.thread.proc();
        let timer = proc.get_object_with_rights::<Timer>(handle, Rights::WRITE)?;
        timer.set(Duration::from(deadline), Duration::from_nanos(slack as u64));
        Ok(())
    }

    /// Cancel a timer.  
    pub fn sys_timer_cancel(&self, handle: HandleValue) -> ZxResult {
        info!("timer.cancel: handle={:#x}", handle);
        let proc = self.thread.proc();
        let timer = proc.get_object_with_rights::<Timer>(handle, Rights::WRITE)?;
        timer.cancel();
        Ok(())
    }
}
