use {
    super::*,
    bitflags::bitflags,
    hal_impl::DevVAddr,
    zircon_object::{dev::*, signal::*, task::*, vm::*},
};

impl Syscall<'_> {
    /// Create a new object in the kernel representing an IOMMU device.
    pub fn sys_iommu_create(
        &self,
        resource: HandleValue,
        type_: u32,
        desc: UserInPtr<u8>,
        desc_size: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "iommu.create: resource={:#x}, type={:#x}, desc={:#x?} desc_size={:#x} out={:#x?}",
            resource, type_, desc, desc_size, out
        );
        let proc = self.thread.proc();
        let res = proc.get_resource(resource)?;
        // Accept ROOT resource or SYSTEM resource with IOMMU base.
        if res.validate(ResourceKind::ROOT).is_err() {
            res.validate_ranged_resource(ResourceKind::SYSTEM, ZX_RSRC_SYSTEM_IOMMU_BASE, 1)?;
        }
        if desc_size > IOMMU_MAX_DESC_LEN {
            return Err(ZxError::INVALID_ARGS);
        }
        if desc_size != IOMMU_DESC_SIZE {
            return Err(ZxError::INVALID_ARGS);
        }
        if type_ != IOMMU_TYPE_DUMMY {
            // TODO: implement non-dummy IOMMU types
            warn!("iommu.create: type {} not supported (only dummy)", type_);
            return Err(ZxError::NOT_SUPPORTED);
        }
        let _copied_desc = desc.read_array(desc_size)?;
        let iommu = Iommu::create();
        let handle = proc.add_handle(Handle::new(iommu, Rights::DEFAULT_CHANNEL));
        info!("iommu handle value {:#x}", handle);
        out.write(handle)?;
        Ok(())
    }
    /// Creates a new bus transaction initiator.
    ///
    /// `iommu: HandleValue`, a handle to an IOMMU.
    /// `options: u32`, must be 0 (reserved for future definition of creation flags).
    /// `bti_id: u64`, a hardware transaction identifier for a device downstream of that IOMMU.
    pub fn sys_bti_create(
        &self,
        iommu: HandleValue,
        options: u32,
        bti_id: u64,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "bti.create: iommu={:#x}, options={:?}, bti_id={:#x?}",
            iommu, options, bti_id
        );
        let proc = self.thread.proc();
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let iommu = proc.get_object::<Iommu>(iommu)?;
        if !iommu.is_valid_bus_txn_id() {
            return Err(ZxError::INVALID_ARGS);
        }
        let bti = BusTransactionInitiator::create(iommu, bti_id);
        let handle = proc.add_handle(Handle::new(bti, Rights::DEFAULT_BTI));
        out.write(handle)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    /// Pin pages and grant devices access to them.
    pub async fn sys_bti_pin(
        &self,
        bti: HandleValue,
        options: u32,
        vmo: HandleValue,
        offset: usize,
        size: usize,
        mut addrs: UserOutPtr<DevVAddr>,
        addrs_count: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let options = BtiOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        // At least one permission flag must be set.
        if !options
            .intersects(BtiOptions::PERM_READ | BtiOptions::PERM_WRITE | BtiOptions::PERM_EXECUTE)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        info!(
            "bti.pin: bti={:#x}, options={:?}, vmo={:#x}, offset={:#x}, size={:#x}, addrs={:#x?}, addrs_count={:#x}",
            bti, options, vmo, offset, size, addrs, addrs_count
        );
        let proc = self.thread.proc();
        let bti = proc.get_object_with_rights::<BusTransactionInitiator>(bti, Rights::MAP)?;
        if !page_aligned(offset) || !page_aligned(size) {
            return Err(ZxError::INVALID_ARGS);
        }
        // Reject if the output buffer would exceed the maximum
        // user-copy size (PAGE_SIZE * 64 = 256KB), matching Fuchsia.
        if addrs_count * core::mem::size_of::<DevVAddr>() > PAGE_SIZE * 64 {
            return Err(ZxError::INVALID_ARGS);
        }
        let vmo = proc.get_object_with_rights::<VmObject>(vmo, options.to_vmo_rights())?;
        let compress_results = options.contains(BtiOptions::COMPRESS);
        let contiguous = options.contains(BtiOptions::CONTIGUOUS);
        if contiguous && (compress_results || !vmo.is_contiguous()) {
            return Err(ZxError::INVALID_ARGS);
        }
        // For pager-backed VMOs, demand-page the pages before pinning.
        // The pin needs committed pages, so we wait for the pager to
        // supply them. Use blocking_run so Thread::kill() can interrupt.
        // For pager-backed VMOs, handle supply + dirty in 3 phases:
        //   Phase 1: DIRTY for already-supplied clean pages
        //   Phase 2: READ for unsupplied pages (pager supplies them)
        //   Phase 3: DIRTY for newly-supplied pages from Phase 2
        if vmo.is_pager_backed() || vmo.is_in_pager_tree() {
            use zircon_object::task::ThreadState;
            let pager_vmo = if vmo.is_pager_backed() {
                vmo.clone()
            } else {
                vmo.find_root_pager_vmo().unwrap_or_else(|| vmo.clone())
            };
            let is_write = options.contains(BtiOptions::PERM_WRITE);
            let is_trap_dirty = is_write && pager_vmo.is_trap_dirty() && pager_vmo.has_pager();
            let start_page = offset / PAGE_SIZE;
            let end_page = offset
                .checked_add(size)
                .ok_or(ZxError::OUT_OF_RANGE)?
                .div_ceil(PAGE_SIZE);

            // Phase 1: DIRTY for supplied-but-clean pages.
            if is_trap_dirty {
                let mut first_clean = None;
                let mut last_clean = start_page;
                for pg in start_page..end_page {
                    if pager_vmo.committed_pages_in_range(pg, pg + 1) > 0
                        && !pager_vmo.is_page_dirty(pg)
                    {
                        if first_clean.is_none() {
                            first_clean = Some(pg);
                        }
                        last_clean = pg + 1;
                    }
                }
                if let Some(fc) = first_clean {
                    let req_off = fc * PAGE_SIZE;
                    let req_len = (last_clean - fc) * PAGE_SIZE;
                    match pager_vmo.request_dirty(req_off, req_len) {
                        Err(ZxError::SHOULD_WAIT) => {}
                        Err(e) => return Err(e),
                        Ok(()) => {}
                    }
                    // Wait per-page, tracking which pages failed.
                    let mut any_dirtied = false;
                    let mut failed_pages: alloc::vec::Vec<usize> = alloc::vec![];
                    let mut last_err = ZxError::INTERNAL;
                    for pg in fc..last_clean {
                        if pager_vmo.is_page_dirty(pg) {
                            any_dirtied = true;
                            continue;
                        }
                        let future = pager_vmo.wait_for_dirty(pg * PAGE_SIZE);
                        futures::pin_mut!(future);
                        self.thread.set_blocking_state(ThreadState::BlockedPager);
                        match self
                            .thread
                            .blocking_run::<_, (), _>(
                                future,
                                ThreadState::BlockedPager,
                                core::time::Duration::from_nanos(u64::MAX),
                                None,
                            )
                            .await
                        {
                            Ok(()) => {
                                any_dirtied = true;
                            }
                            Err(e) => {
                                failed_pages.push(pg);
                                last_err = e;
                            }
                        }
                    }
                    // Retry failed pages only if some pages were
                    // dirtied (partial success). If all failed,
                    // propagate the error without retry.
                    if !failed_pages.is_empty() {
                        if !any_dirtied {
                            return Err(last_err);
                        }
                        for &pg in &failed_pages {
                            let _ = pager_vmo.request_dirty(pg * PAGE_SIZE, PAGE_SIZE);
                            let future = pager_vmo.wait_for_dirty(pg * PAGE_SIZE);
                            futures::pin_mut!(future);
                            self.thread.set_blocking_state(ThreadState::BlockedPager);
                            self.thread
                                .blocking_run::<_, (), _>(
                                    future,
                                    ThreadState::BlockedPager,
                                    core::time::Duration::from_nanos(u64::MAX),
                                    None,
                                )
                                .await?;
                        }
                    }
                }
            }

            // Phase 2: READ for unsupplied pages.
            for page_idx in start_page..end_page {
                if pager_vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                    || pager_vmo.has_zero_marker(page_idx)
                {
                    continue;
                }
                if page_idx * PAGE_SIZE >= vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                let _ = pager_vmo.request_pages(page_idx * PAGE_SIZE, PAGE_SIZE);
                let future = pager_vmo.wait_for_page(page_idx * PAGE_SIZE);
                futures::pin_mut!(future);
                self.thread.set_blocking_state(ThreadState::BlockedPager);
                self.thread
                    .blocking_run::<_, (), _>(
                        future,
                        ThreadState::BlockedPager,
                        core::time::Duration::from_nanos(u64::MAX),
                        None,
                    )
                    .await?;
            }
        }
        // Phase 3: DIRTY for pages supplied in Phase 2 (newly supplied).
        if vmo.is_pager_backed() || vmo.is_in_pager_tree() {
            let pager_vmo = if vmo.is_pager_backed() {
                vmo.clone()
            } else {
                vmo.find_root_pager_vmo().unwrap_or_else(|| vmo.clone())
            };
            let is_write = options.contains(BtiOptions::PERM_WRITE);
            if is_write && pager_vmo.is_trap_dirty() && pager_vmo.has_pager() {
                use zircon_object::task::ThreadState;
                let start_page = offset / PAGE_SIZE;
                let end_page = (offset + size).div_ceil(PAGE_SIZE);
                for pg in start_page..end_page {
                    if pager_vmo.is_page_dirty(pg) {
                        continue;
                    }
                    match pager_vmo.request_dirty(pg * PAGE_SIZE, PAGE_SIZE) {
                        Err(ZxError::SHOULD_WAIT) => {}
                        Err(e) => return Err(e),
                        Ok(()) => continue,
                    }
                    let mut retries = 0;
                    loop {
                        let future = pager_vmo.wait_for_dirty(pg * PAGE_SIZE);
                        futures::pin_mut!(future);
                        self.thread.set_blocking_state(ThreadState::BlockedPager);
                        match self
                            .thread
                            .blocking_run::<_, (), _>(
                                future,
                                ThreadState::BlockedPager,
                                core::time::Duration::from_nanos(u64::MAX),
                                None,
                            )
                            .await
                        {
                            Ok(()) => break,
                            Err(e) => {
                                if retries >= 1 {
                                    return Err(e);
                                }
                                retries += 1;
                                let _ = pager_vmo.request_dirty(pg * PAGE_SIZE, PAGE_SIZE);
                            }
                        }
                    }
                }
            }
        }
        let pmt = bti.pin(vmo.clone(), offset, size, options.to_iommu_perms())?;
        // Pin-for-write sets the modified flag and marks pages dirty
        // on pager-backed VMOs (pin with WRITE implies data change).
        // For slices, propagate to the parent pager VMO.
        if options.contains(BtiOptions::PERM_WRITE) {
            let pager_vmo = if vmo.has_pager() || vmo.was_pager_backed() {
                Some(vmo.clone())
            } else if vmo.is_slice_vmo() {
                vmo.find_root_pager_vmo()
            } else {
                None
            };
            if let Some(pv) = pager_vmo {
                pv.set_modified();
                let parent_offset = offset + vmo.get_slice_offset();
                if pv.is_trap_dirty() {
                    pv.mark_pages_dirty(parent_offset, size)?;
                } else {
                    let start_page = parent_offset / PAGE_SIZE;
                    let end_page = (parent_offset + size).div_ceil(PAGE_SIZE);
                    for pg in start_page..end_page {
                        pv.auto_mark_dirty(pg);
                    }
                }
            }
        }
        let encoded_addrs = pmt.encode_addrs(compress_results, contiguous)?;
        if encoded_addrs.len() != addrs_count {
            // Unpin and remove the PMT — we can't return it to user
            // space with the wrong address count.
            bti.release_pmt(pmt.id());
            pmt.unpin();
            return Err(ZxError::INVALID_ARGS);
        }
        addrs.write_array(&encoded_addrs)?;
        let handle = proc.add_handle(Handle::new(pmt, Rights::INSPECT));
        out.write(handle)?;
        Ok(())
    }

    /// Unpins pages that were previously pinned by `zx_bti_pin()`.
    pub fn sys_pmt_unpin(&self, pmt: HandleValue) -> ZxResult {
        info!("pmt.unpin: pmt={:#x}", pmt);
        let proc = self.thread.proc();
        let pmt = proc.remove_object::<PinnedMemoryToken>(pmt)?;
        pmt.unpin();
        Ok(())
    }

    /// Releases all quarantined PMTs for the given BTI.
    pub fn sys_bti_release_quarantine(&self, bti: HandleValue) -> ZxResult {
        info!("bti.release_quarantine: bti = {:#x}", bti);
        let proc = self.thread.proc();
        let bti = proc.get_object_with_rights::<BusTransactionInitiator>(bti, Rights::WRITE)?;
        bti.release_quarantine();
        Ok(())
    }

    /// Get PC firmware tables (ACPI, SMBIOS).
    #[allow(unused_variables, unused_mut)]
    pub fn sys_pc_firmware_tables(
        &self,
        resource: HandleValue,
        mut acpi_rsdp_ptr: UserOutPtr<u64>,
        mut smbios_ptr: UserOutPtr<u64>,
    ) -> ZxResult {
        info!("pc_firmware_tables: handle={:?}", resource);
        let proc = self.thread.proc();
        proc.get_resource(resource)?.validate(ResourceKind::ROOT)?;
        cfg_if::cfg_if! {
            if #[cfg(all(target_arch = "x86_64", target_os = "none"))] {
                let (acpi_rsdp, smbios) = hal_impl::x86_64::pc_firmware_tables();
                acpi_rsdp_ptr.write(acpi_rsdp)?;
                smbios_ptr.write(smbios)?;
                Ok(())
            } else {
                Err(ZxError::NOT_SUPPORTED)
            }
        }
    }

    /// Creates an interrupt object which represents a physical or virtual interrupt.
    pub fn sys_interrupt_create(
        &self,
        resource: HandleValue,
        src_num: usize,
        options: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "interrupt.create: handle={:?} src_num={:?} options={:?}",
            resource, src_num, options
        );
        let proc = self.thread.proc();
        let options = InterruptOptions::from_bits_truncate(options);
        let interrupt = if options.contains(InterruptOptions::VIRTUAL) {
            // VIRTUAL may be combined with WAKE_VECTOR; reject other flags.
            let allowed = InterruptOptions::VIRTUAL | InterruptOptions::WAKE_VECTOR;
            if options & !allowed != InterruptOptions::empty() {
                return Err(ZxError::INVALID_ARGS);
            }
            // WAKE_VECTOR requires a valid resource handle.
            let is_wake = options.contains(InterruptOptions::WAKE_VECTOR);
            if is_wake {
                proc.get_resource(resource)?;
            }
            let intr = if is_wake {
                Interrupt::new_virtual_wake()
            } else {
                Interrupt::new_virtual()
            };
            if is_wake {
                zircon_object::dev::register_wake_source(intr.id());
            }
            intr
        } else {
            let resource = proc.get_resource(resource)?;
            resource.validate_ranged_resource(ResourceKind::IRQ, src_num, 1)?;
            Interrupt::new_physical(src_num, options)?
        };
        let handle = proc.add_handle(Handle::new(interrupt, Rights::DEFAULT_INTERRUPT));
        out.write(handle)?;
        Ok(())
    }

    /// Binds or unbinds an interrupt object to a port.
    ///
    /// The key used when binding the interrupt will be present in the key field of the `zx_port_packet_t`.
    pub fn sys_interrupt_bind(
        &self,
        interrupt: HandleValue,
        port: HandleValue,
        key: u64,
        options: u32,
    ) -> ZxResult {
        info!(
            "interrupt.bind: interrupt={:?} port={:?} key={:?} options={:?}",
            interrupt, port, key, options
        );
        let proc = self.thread.proc();
        let interrupt = proc.get_object_with_rights::<Interrupt>(interrupt, Rights::READ)?;
        let port = proc.get_object_with_rights::<Port>(port, Rights::WRITE)?;
        if !port.can_bind_to_interrupt() {
            return Err(ZxError::WRONG_TYPE);
        }
        if options == InterruptOp::Bind as _ {
            interrupt.bind(&port, key)
        } else if options == InterruptOp::Unbind as _ {
            interrupt.unbind(&port)
        } else {
            Err(ZxError::INVALID_ARGS)
        }
    }

    /// Triggers a virtual interrupt object.
    pub fn sys_interrupt_trigger(
        &self,
        interrupt: HandleValue,
        options: u32,
        timestamp: i64,
    ) -> ZxResult {
        info!(
            "interrupt.trigger: interrupt={:?} options={:?} timestamp={:?}",
            interrupt, options, timestamp
        );
        let interrupt = self
            .thread
            .proc()
            .get_object_with_rights::<Interrupt>(interrupt, Rights::SIGNAL)?;
        // Record wake source trigger for suspend reports.
        // Use the caller-provided timestamp (boot time at trigger).
        zircon_object::dev::wake_source_triggered(interrupt.id(), timestamp as u64);
        interrupt.trigger(timestamp)
    }

    /// Acknowledge an interrupt and re-arm it.
    ///
    /// This system call acknowledges an interrupt object, causing it to be eligible to trigger again (and delivering a packet to the port it is bound to).
    pub fn sys_interrupt_ack(&self, interrupt: HandleValue) -> ZxResult {
        info!("interupt.ack: interrupt={:?}", interrupt);
        let interrupt = self
            .thread
            .proc()
            .get_object_with_rights::<Interrupt>(interrupt, Rights::WRITE)?;
        let koid = interrupt.id();
        let now = hal_impl::timer::timer_now().as_nanos() as u64;
        let re_triggered = interrupt.ack()?;
        // Record wake source ack for suspend reports.
        // If the interrupt immediately re-triggered (pending coalesced trigger),
        // keep the wake source signaled. Otherwise, clear signaled state.
        if re_triggered {
            zircon_object::dev::wake_source_ack_remain_signaled(koid, now);
        } else {
            zircon_object::dev::wake_source_acked(koid, now);
        }
        Ok(())
    }

    /// Destroys an interrupt object.
    pub fn sys_interrupt_destroy(&self, interrupt: HandleValue) -> ZxResult {
        info!("interupt.destory: interrupt={:?}", interrupt);
        let interrupt = self.thread.proc().get_object::<Interrupt>(interrupt)?;
        interrupt.destroy()
    }

    /// A blocking syscall which causes the caller to wait until an interrupt is triggered.
    pub async fn sys_interrupt_wait(
        &self,
        interrupt: HandleValue,
        mut out: UserOutPtr<i64>,
    ) -> ZxResult {
        info!("interrupt.wait: handle={:?}", interrupt);
        assert_eq!(core::mem::size_of::<PortPacket>(), 48);
        let proc = self.thread.proc();
        let interrupt = proc.get_object_with_rights::<Interrupt>(interrupt, Rights::WAIT)?;
        // Resilience (#523 D2): see sys_port_wait — an interrupt waiter
        // must not depend on the drain task surviving.
        zircon_object::dev::drain_pending_interrupt_work();
        let future = interrupt.wait();
        pin_mut!(future);
        self.thread
            .set_blocking_state(ThreadState::BlockedInterrupt);
        // #903/Fuchsia semantics: suspensions do NOT escape
        // zx_interrupt_wait. The test thread in
        // InterruptTest.WaitThreadFunctionsAfterSuspendResume blocks,
        // is suspended (state: SUSPENDED while the wait stays armed),
        // resumes (state: BLOCKED_INTERRUPT again), and only the
        // interrupt trigger resolves the wait. With the interruptible
        // blocking_run, suspend aborted the wait with
        // ZX_ERR_INTERNAL_INTR_RETRY and the thread's hand-rolled
        // entry crashed on the unexpected error (ud2) — killing the
        // whole test process.
        let timestamp = self
            .thread
            .blocking_run_uninterruptible(
                future,
                ThreadState::BlockedInterrupt,
                Deadline::forever().into(),
                None,
            )
            .await?;
        out.write_if_not_null(timestamp)?;
        Ok(())
    }

    /// Request access to I/O ports (x86-only).
    pub fn sys_ioports_request(&self, resource: HandleValue, io_addr: u16, len: u32) -> ZxResult {
        info!(
            "ioports.request: resource={:#x}, addr={:#x}, len={}",
            resource, io_addr, len
        );
        let proc = self.thread.proc();
        proc.get_resource(resource)?.validate_ranged_resource(
            ResourceKind::IOPORT,
            io_addr as usize,
            len as usize,
        )?;
        if len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // The x86 I/O port space ends at 0x10000. The bootstrap ioport
        // resource is a ranged root (accepts any sub-range), so the
        // syscall itself must reject requests that extend past the
        // hardware end — `ioports_allow` silently truncates them
        // otherwise, "succeeding" while granting only part of the
        // request.
        if io_addr as u64 + len as u64 > 0x1_0000 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
        {
            Err(ZxError::NOT_SUPPORTED)
        }
        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            hal_impl::ioport::ioports_allow(io_addr, len);
            Ok(())
        }
    }

    /// Release access to I/O ports (x86-only).
    pub fn sys_ioports_release(&self, resource: HandleValue, io_addr: u16, len: u32) -> ZxResult {
        info!(
            "ioports.release: resource={:#x}, addr={:#x}, len={}",
            resource, io_addr, len
        );
        let proc = self.thread.proc();
        proc.get_resource(resource)?.validate_ranged_resource(
            ResourceKind::IOPORT,
            io_addr as usize,
            len as usize,
        )?;
        if len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // Mirror the request-side bound: a range past the hardware end
        // was never grantable as a whole.
        if io_addr as u64 + len as u64 > 0x1_0000 {
            return Err(ZxError::OUT_OF_RANGE);
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
        {
            Err(ZxError::NOT_SUPPORTED)
        }
        #[cfg(all(target_arch = "x86_64", target_os = "none"))]
        {
            hal_impl::ioport::ioports_deny(io_addr, len);
            Ok(())
        }
    }

    /// Make an ARM Secure Monitor Call (aarch64-only).
    pub fn sys_smc_call(
        &self,
        handle: HandleValue,
        _parameters: usize,
        _out_result: usize,
    ) -> ZxResult {
        info!("smc.call: handle={:#x}", handle);
        let proc = self.thread.proc();
        proc.get_resource(handle)?.validate(ResourceKind::SMC)?;
        // Would issue SMC instruction on bare metal aarch64
        Err(ZxError::NOT_SUPPORTED)
    }

    /// Allocate a block of MSI interrupt vectors.
    ///
    /// The resource handle must be of kind `ZX_RSRC_KIND_SYSTEM` with
    /// base `ZX_RSRC_SYSTEM_MSI_BASE`, or the root resource.
    /// Count must be a power of two (1, 2, 4, 8, 16, or 32).
    pub fn sys_msi_allocate(
        &self,
        resource: HandleValue,
        count: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!("msi.allocate: resource={:#x}, count={}", resource, count);
        let proc = self.thread.proc();
        let res = proc.get_resource(resource)?;
        if res.validate(ResourceKind::ROOT).is_err() {
            res.validate_ranged_resource(ResourceKind::SYSTEM, ZX_RSRC_SYSTEM_MSI_BASE, 1)?;
        }
        if count == 0 || count > 32 || !count.is_power_of_two() {
            return Err(ZxError::INVALID_ARGS);
        }
        // Allocate hardware MSI vectors via the HAL. If the platform
        // has no MSI controller (e.g. aarch64 GICv2 without an ITS),
        // report NOT_SUPPORTED — matching Fuchsia. pci-bus then falls
        // back to legacy INTx (virtio's PciBackend::ConfigureInterruptMode
        // does exactly this). Previously this fabricated a software-only
        // allocation with base_irq=0; drivers still proceeded to program
        // the device's MSI-X table, and the kernel-side write to that
        // BAR could fault-loop on aarch64 (#523 D2).
        let base_irq = match hal_impl::interrupt::msi_alloc_block(count as usize) {
            Ok(range) => range.start,
            Err(_) => return Err(ZxError::NOT_SUPPORTED),
        };
        let alloc = MsiAllocation::create(count, base_irq);
        // MSI allocation objects get BASIC rights (TRANSFER | DUPLICATE | WAIT | INSPECT).
        let handle = proc.add_handle(Handle::new(alloc, Rights::BASIC));
        out.write(handle)?;
        Ok(())
    }

    /// Create an interrupt object from an MSI allocation.
    ///
    /// `handle` must be an MSI allocation object. `options` must be 0.
    /// `msi_id` selects the vector within the allocation.
    #[allow(clippy::too_many_arguments)]
    pub fn sys_msi_create(
        &self,
        handle: HandleValue,
        options: u32,
        msi_id: u32,
        vmo_handle: HandleValue,
        vmo_offset: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "msi.create: handle={:#x}, options={}, msi_id={}, vmo={:#x}, vmo_off={:#x}",
            handle, options, msi_id, vmo_handle, vmo_offset
        );
        const ZX_MSI_MODE_MSI_X: u32 = 1;
        if options & !ZX_MSI_MODE_MSI_X != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let alloc = proc.get_object::<MsiAllocation>(handle)?;
        // Validate the VMO handle.
        let vmo = proc.get_object_with_rights::<VmObject>(vmo_handle, Rights::MAP)?;
        // Validate msi_id is within the allocation.
        if msi_id >= alloc.count() {
            return Err(ZxError::INVALID_ARGS);
        }
        let is_msix = options & ZX_MSI_MODE_MSI_X != 0;
        // The capability/table structures are arrays of 32-bit device
        // registers: the base offset must be dword aligned. Reject a
        // misaligned offset here, before a vector is reserved, rather
        // than tripping the dword-alignment assertion deep in the
        // access path (a kernel panic during a syscall).
        if !vmo_offset.is_multiple_of(4) {
            return Err(ZxError::INVALID_ARGS);
        }
        // Validate vmo_offset: must have enough space for the capability
        // structure (MSI: 24 bytes, MSI-X: 16 bytes per entry).
        let cap_size = if is_msix {
            16 * (msi_id as usize + 1) // MSI-X table entry per vector
        } else {
            24 // MSI capability structure
        };
        if vmo_offset >= vmo.len() || vmo.len() - vmo_offset < cap_size {
            return Err(ZxError::INVALID_ARGS);
        }
        // For MSI (non-MSI-X), validate the capability ID in the VMO.
        if !is_msix {
            let mut id_buf = [0u8; 1];
            vmo.read(vmo_offset, &mut id_buf)?;
            if id_buf[0] != 0x05 {
                // MSI capability ID
                return Err(ZxError::INVALID_ARGS);
            }
        }
        alloc.use_vector(msi_id)?;
        // Back the interrupt with its MSI vector when the allocation
        // has a real platform backend: the device's MSI/MSI-X entry
        // (written below) targets `base_irq + msi_id`, which is the
        // Local APIC vector the block allocated. Registering the
        // handler there connects the hardware delivery — previously
        // every MSI interrupt was a pure virtual object that never
        // fired, hanging drivers that wait for their first device
        // interrupt in Start() (ahci) or servicing none afterwards.
        // base_irq == 0 means msi_alloc_block had no backend (the
        // allocation is software-only) — keep the old virtual
        // behavior there.
        let msi_range = alloc.base_irq()..alloc.base_irq() + alloc.count() as usize;
        let interrupt = if msi_range.start != 0 {
            Interrupt::new_msi(msi_range, msi_id as usize)?
        } else {
            Interrupt::new_virtual()
        };
        // Set up the capability structure and on-close callback.
        // If any VMO operation fails, release the vector before returning.
        let setup_result = if is_msix {
            // MSI-X table entry: msg_addr(4) + msg_upper_addr(4)
            //   + msg_data(4) + vector_control(4) = 16 bytes per entry.
            let entry_base = vmo_offset + (msi_id as usize) * 16;
            let target_addr: u64 = 0xFEE0_0000;
            let target_data: u32 = alloc.base_irq() as u32 + msi_id;
            (|| -> ZxResult {
                // The PCI spec requires aligned dword accesses to MSI-X
                // table entries; use device-register accesses, never
                // byte-wise copies (see `VMObjectPhysical::write`).
                vmo.write_mmio32(entry_base, target_addr as u32)?;
                vmo.write_mmio32(entry_base + 4, (target_addr >> 32) as u32)?;
                vmo.write_mmio32(entry_base + 8, target_data)?;
                // Vector control: bit 0 masks the vector; bits 31:1 are
                // reserved and must be written as zero, so this is a
                // plain store rather than a read-modify-write.
                vmo.write_mmio32(entry_base + 12, 0)?;
                Ok(())
            })()
            .map(|()| {
                // On close: mask first, then clear, then release.
                let vmo_clone = vmo.clone();
                let alloc_clone = alloc.clone();
                interrupt.set_on_close(move || {
                    // Re-mask before clearing/releasing.
                    let _ = vmo_clone.write_mmio32(entry_base + 12, 1);
                    let _ = vmo_clone.write_mmio32(entry_base, 0);
                    let _ = vmo_clone.write_mmio32(entry_base + 4, 0);
                    let _ = vmo_clone.write_mmio32(entry_base + 8, 0);
                    alloc_clone.release_vector(msi_id);
                });
            })
        } else {
            // MSI capability: mask_bits_32.
            // Offset depends on whether 64-bit addressing is enabled.
            // Check control register bit 7 (64-bit capable).
            let mut control_buf = [0u8; 2];
            vmo.read(vmo_offset + 2, &mut control_buf).and_then(|()| {
                let control = u16::from_le_bytes(control_buf);
                let is_64bit = control & (1 << 7) != 0;
                let mask_offset = if is_64bit {
                    vmo_offset + 0x10 // 64-bit: mask at offset 16
                } else {
                    vmo_offset + 0x0C // 32-bit: mask at offset 12
                };
                // Mask bits are a 32-bit device register: dword access.
                let mask = vmo.read_mmio32(mask_offset)?;
                let val = mask & !(1u32 << msi_id);
                vmo.write_mmio32(mask_offset, val)?;
                // On close: re-mask and release vector.
                let vmo_clone = vmo.clone();
                let alloc_clone = alloc.clone();
                interrupt.set_on_close(move || {
                    if let Ok(mask) = vmo_clone.read_mmio32(mask_offset) {
                        let val = mask | (1u32 << msi_id);
                        let _ = vmo_clone.write_mmio32(mask_offset, val);
                    }
                    alloc_clone.release_vector(msi_id);
                });
                Ok(())
            })
        };
        if let Err(e) = setup_result {
            // new_msi registered a vector handler whose closure retains
            // the interrupt (interrupt → trait_ → handler → interrupt):
            // no handle exists to break the cycle via last-close, and
            // the vector's handler slot would keep firing into a dead
            // object. Destroy first (unregisters the handler), then
            // return the vector to the allocation.
            let _ = interrupt.destroy();
            alloc.release_vector(msi_id);
            return Err(e);
        }
        let handle = proc.add_handle(Handle::new(interrupt, Rights::DEFAULT_INTERRUPT));
        out.write(handle)?;
        Ok(())
    }

    /// Bind an interrupt object to a virtual CPU.
    ///
    /// When the interrupt fires, it will be delivered to the guest
    /// vCPU as a virtual interrupt. Options must be 0.
    pub fn sys_interrupt_bind_vcpu(
        &self,
        interrupt: HandleValue,
        vcpu: HandleValue,
        options: u32,
    ) -> ZxResult {
        info!(
            "interrupt.bind_vcpu: interrupt={:#x}, vcpu={:#x}, options={}",
            interrupt, vcpu, options
        );
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let _interrupt_obj = proc.get_object_with_rights::<Interrupt>(interrupt, Rights::READ)?;

        #[cfg(feature = "hypervisor")]
        {
            use zircon_object::hypervisor::Vcpu;
            let _vcpu_obj = proc.get_object_with_rights::<Vcpu>(vcpu, Rights::WRITE)?;
            // Both handles validated. The actual interrupt-to-vCPU
            // delivery requires adding a vCPU binding to the Interrupt
            // object's trigger path (Interrupt::bind_vcpu method),
            // which will call vcpu.virtual_interrupt(vector) when the
            // interrupt fires. This wiring is a follow-up.
            warn!("interrupt.bind_vcpu: handles validated, delivery wiring TBD");
            Ok(())
        }

        #[cfg(not(feature = "hypervisor"))]
        {
            let _ = vcpu;
            Err(ZxError::NOT_SUPPORTED)
        }
    }
}

const IOMMU_TYPE_DUMMY: u32 = 0;
const IOMMU_MAX_DESC_LEN: usize = 4096;
const IOMMU_DESC_SIZE: usize = 1;

bitflags! {
    struct BtiOptions: u32 {
        #[allow(clippy::identity_op)]
        const PERM_READ             = 1 << 0;
        const PERM_WRITE            = 1 << 1;
        const PERM_EXECUTE          = 1 << 2;
        const COMPRESS              = 1 << 3;
        const CONTIGUOUS            = 1 << 4;
    }
}

enum InterruptOp {
    Bind = 0,
    Unbind = 1,
}

impl BtiOptions {
    /// Get desired rights of VMO handle.
    fn to_vmo_rights(self) -> Rights {
        let mut rights = Rights::MAP;
        if self.contains(BtiOptions::PERM_READ) {
            rights.insert(Rights::READ);
        }
        if self.contains(BtiOptions::PERM_WRITE) {
            rights.insert(Rights::WRITE);
        }
        if self.contains(BtiOptions::PERM_EXECUTE) {
            // NOTE: Check Rights::READ instead of Rights::EXECUTE,
            // because Rights::EXECUTE applies to the execution permission of the host CPU,
            // but ZX_BTI_PERM_EXECUTE applies to transactions initiated by the bus device.
            rights.insert(Rights::READ);
        }
        rights
    }

    fn to_iommu_perms(self) -> IommuPerms {
        let mut perms = IommuPerms::empty();
        if self.contains(BtiOptions::PERM_READ) {
            perms.insert(IommuPerms::PERM_READ)
        }
        if self.contains(BtiOptions::PERM_WRITE) {
            perms.insert(IommuPerms::PERM_WRITE);
        }
        if self.contains(BtiOptions::PERM_EXECUTE) {
            perms.insert(IommuPerms::PERM_EXECUTE);
        }
        perms
    }
}
