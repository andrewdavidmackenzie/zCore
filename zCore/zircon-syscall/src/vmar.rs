use hal::PAGE_SIZE;
use {super::*, bitflags::bitflags, core::time::Duration, zircon_object::vm::*};

fn amount_of_alignments(options: u32) -> ZxResult<usize> {
    let mut align_pow2 = (options >> 24) as usize;
    if align_pow2 == 0 {
        align_pow2 = PAGE_SIZE_LOG2;
    }
    // Fuchsia allows alignment from 2^10 (1KB) to 2^32.
    // Sub-page alignments (10, 11) are accepted but effectively
    // rounded up to page alignment by the allocator.
    if !(10..=32).contains(&align_pow2) {
        Err(ZxError::INVALID_ARGS)
    } else {
        // Ensure alignment is at least page-aligned.
        Ok(1usize << align_pow2.max(PAGE_SIZE_LOG2))
    }
}

impl Syscall<'_> {
    /// Allocate a new subregion.
    ///
    /// Creates a new VMAR within the one specified by `parent_vmar`.
    pub fn sys_vmar_allocate(
        &self,
        parent_vmar: HandleValue,
        options: u32,
        offset: u64,
        size: u64,
        mut out_child_vmar: UserOutPtr<HandleValue>,
        mut out_child_addr: UserOutPtr<usize>,
    ) -> ZxResult {
        // Strip alignment bits (24-31) before parsing VmOptions.
        let vm_options =
            VmOptions::from_bits(options & 0x00FF_FFFF).ok_or(ZxError::INVALID_ARGS)?;
        info!(
            "vmar.allocate: parent={:#x?}, options={:#x?}, offset={:#x?}, size={:#x?}",
            parent_vmar, options, offset, size,
        );
        // try to get parent_vmar
        let perm_rights = vm_options.to_rights();
        let proc = self.thread.proc();
        let parent = self.get_vmar_with_pseudo(parent_vmar, perm_rights)?;

        if vm_options.intersects(VmOptions::PERM_RXW | VmOptions::MAP_RANGE) {
            return Err(ZxError::INVALID_ARGS);
        }
        // Size must be page-aligned.
        if !(size as usize).is_multiple_of(PAGE_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }
        // OFFSET_IS_UPPER_LIMIT is mutually exclusive with SPECIFIC and SPECIFIC_OVERWRITE.
        if vm_options.contains(VmOptions::OFFSET_IS_UPPER_LIMIT)
            && vm_options.intersects(VmOptions::SPECIFIC | VmOptions::SPECIFIC_OVERWRITE)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        // get vmar_flags
        let vmar_flags = vm_options.to_flags();
        if vmar_flags.intersects(
            !(VmarFlags::SPECIFIC
                | VmarFlags::CAN_MAP_SPECIFIC
                | VmarFlags::COMPACT
                | VmarFlags::CAN_MAP_RXW),
        ) {
            return Err(ZxError::INVALID_ARGS);
        }

        // get align
        let align = amount_of_alignments(options)?;

        let upper_limit = if vm_options.contains(VmOptions::OFFSET_IS_UPPER_LIMIT) {
            Some(offset as usize)
        } else {
            None
        };
        // get offset with options
        let offset = if vm_options.contains(VmOptions::SPECIFIC) {
            Some(offset as usize)
        } else if vm_options.contains(VmOptions::SPECIFIC_OVERWRITE) {
            return Err(ZxError::INVALID_ARGS);
        } else if !vm_options.contains(VmOptions::OFFSET_IS_UPPER_LIMIT) {
            if offset != 0 {
                return Err(ZxError::INVALID_ARGS);
            }
            None
        } else {
            None
        };

        let size = roundup_pages(size as usize);
        if size == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // OFFSET_IS_UPPER_LIMIT validation.
        if let Some(limit) = upper_limit {
            if limit > parent.get_info().len {
                return Err(ZxError::INVALID_ARGS);
            }
            if size > limit {
                return Err(ZxError::INVALID_ARGS);
            }
        }
        let child =
            parent.allocate_with_upper_limit(offset, size, vmar_flags, align, upper_limit)?;
        let child_addr = child.addr();
        let child_handle = proc.add_handle(Handle::new(child, Rights::DEFAULT_VMAR | perm_rights));
        out_child_vmar.write(child_handle)?;
        out_child_addr.write(child_addr)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    /// Add a memory mapping.
    ///
    /// Maps the given VMO into the given virtual memory address region.
    pub fn sys_vmar_map(
        &self,
        vmar_handle: HandleValue,
        options: u32,
        vmar_offset: usize,
        vmo_handle: HandleValue,
        vmo_offset: usize,
        len: usize,
        mut mapped_addr: UserOutPtr<VirtAddr>,
    ) -> ZxResult {
        // Extract alignment from bits 24-31 before parsing the rest.
        let align = amount_of_alignments(options)?;
        let options = VmOptions::from_bits(options & 0x00FF_FFFF).ok_or(ZxError::INVALID_ARGS)?;
        let proc = self.thread.proc();
        let (vmar, vmar_rights) =
            self.get_vmar_and_rights_with_pseudo(vmar_handle, Rights::empty())?;
        let (vmo, vmo_rights) = proc.get_object_and_rights::<VmObject>(vmo_handle)?;
        if !vmo_rights.contains(Rights::MAP) {
            return Err(ZxError::ACCESS_DENIED);
        };
        if options
            .intersects(VmOptions::CAN_MAP_RXW | VmOptions::CAN_MAP_SPECIFIC | VmOptions::COMPACT)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        if options.contains(VmOptions::REQUIRE_NON_RESIZABLE) && vmo.is_resizable() {
            return Err(ZxError::NOT_SUPPORTED);
        }
        // FAULT_BEYOND_STREAM_SIZE requires ALLOW_FAULTS.
        if options.contains(VmOptions::FAULT_BEYOND_STREAM_SIZE)
            && !options.contains(VmOptions::ALLOW_FAULTS)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        // FAULT_BEYOND_STREAM_SIZE is not supported on physical or
        // contiguous VMOs — their stream size is always zero so the
        // mapping would always fault. (Fuchsia returns NOT_SUPPORTED.)
        if options.contains(VmOptions::FAULT_BEYOND_STREAM_SIZE)
            && (!vmo.is_paged() || vmo.is_contiguous())
        {
            return Err(ZxError::NOT_SUPPORTED);
        }
        // OFFSET_IS_UPPER_LIMIT is mutually exclusive with SPECIFIC/SPECIFIC_OVERWRITE.
        if options.contains(VmOptions::OFFSET_IS_UPPER_LIMIT)
            && options.intersects(VmOptions::SPECIFIC | VmOptions::SPECIFIC_OVERWRITE)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        // check SPECIFIC options with offset
        let is_specific = options.contains(VmOptions::SPECIFIC)
            || options.contains(VmOptions::SPECIFIC_OVERWRITE);
        let is_upper_limit = options.contains(VmOptions::OFFSET_IS_UPPER_LIMIT);
        if !is_specific && !is_upper_limit && vmar_offset != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // SPECIFIC/SPECIFIC_OVERWRITE requires CAN_MAP_SPECIFIC on the VMAR.
        if is_specific && !vmar.flags().contains(VmarFlags::CAN_MAP_SPECIFIC) {
            return Err(ZxError::ACCESS_DENIED);
        }
        if !vmar_rights.contains(options.to_required_rights()) {
            return Err(ZxError::ACCESS_DENIED);
        }
        let mut permissions = MMUFlags::empty();
        permissions.set(MMUFlags::READ, vmo_rights.contains(Rights::READ));
        permissions.set(MMUFlags::WRITE, vmo_rights.contains(Rights::WRITE));
        permissions.set(MMUFlags::EXECUTE, vmo_rights.contains(Rights::EXECUTE));
        let mut mapping_flags = MMUFlags::USER;
        // On architectures without XOM (execute-only memory) support
        // (x86_64), PERM_READ_IF_XOM_UNSUPPORTED is treated as PERM_READ.
        let has_read = options.contains(VmOptions::PERM_READ)
            || options.contains(VmOptions::PERM_READ_IF_XOM_UNSUPPORTED);
        mapping_flags.set(MMUFlags::READ, has_read);
        mapping_flags.set(MMUFlags::WRITE, options.contains(VmOptions::PERM_WRITE));
        mapping_flags.set(MMUFlags::EXECUTE, options.contains(VmOptions::PERM_EXECUTE));
        // WRITE without READ is invalid (Fuchsia ABI requirement).
        if mapping_flags.contains(MMUFlags::WRITE) && !mapping_flags.contains(MMUFlags::READ) {
            return Err(ZxError::INVALID_ARGS);
        }
        let overwrite = options.contains(VmOptions::SPECIFIC_OVERWRITE);
        // The explicit MAP_RANGE flag is incompatible with SPECIFIC_OVERWRITE.
        // (Implicit eager commit from bare-metal mode is fine.)
        if overwrite && options.contains(VmOptions::MAP_RANGE) {
            return Err(ZxError::INVALID_ARGS);
        }
        // Explicit MAP_RANGE with mapping beyond VMO is OUT_OF_RANGE.
        let explicit_map_range = options.contains(VmOptions::MAP_RANGE);
        let map_range = if cfg!(any(feature = "deny-page-fault", not(target_os = "none"))) {
            // On platforms that don't support page faults, reject
            // FAULT_BEYOND_STREAM_SIZE since it requires lazy mapping.
            if options.contains(VmOptions::FAULT_BEYOND_STREAM_SIZE) {
                return Err(ZxError::NOT_SUPPORTED);
            }
            true
        } else if options.contains(VmOptions::ALLOW_FAULTS) {
            // ALLOW_FAULTS: lazy commit, pages faulted in on demand
            false
        } else {
            // Default for bare-metal: eagerly commit pages.
            // For COW children and initially-empty VMOs, this will
            // demand-fault on access since commit_page may create
            // new pages. Fuchsia only maps existing committed pages
            // during map and demand-faults the rest.
            true
        };
        // Reject explicit MAP_RANGE when the mapping extends past the VMO,
        // UNLESS the VMO is resizable (Fuchsia allows this — commits
        // only existing pages, the rest are demand-paged after resize).
        if explicit_map_range && !vmo.is_resizable() {
            let vmo_len = vmo.len();
            if vmo_offset > vmo_len || len > vmo_len.saturating_sub(vmo_offset) {
                return Err(ZxError::OUT_OF_RANGE);
            }
        }

        info!(
            "mmuflags: {:?}, is_specific {:?}, overwrite {:?}, map_range {:?}",
            mapping_flags, is_specific, overwrite, map_range
        );
        // Note: SPECIFIC_OVERWRITE with eager commit is valid — the VMAR
        // layer removes existing mappings before creating the new one.
        // Note: we should reject non-page-aligned length here,
        // but since zCore use different memory layout from zircon,
        // we should not reject them and round up them instead
        // TODO: reject non-page-aligned length after we have the same memory layout with zircon
        // Check for overflow before rounding up: if rounding would
        // wrap to 0, the original size is too large.
        let raw_len = len;
        let len = roundup_pages(len);
        if len == 0 {
            // A raw len of 0 is INVALID_ARGS; a non-zero len that
            // rounds to 0 (overflow) is OUT_OF_RANGE.
            return Err(if raw_len == 0 {
                ZxError::INVALID_ARGS
            } else {
                ZxError::OUT_OF_RANGE
            });
        }
        let upper_limit = if is_upper_limit {
            Some(vmar_offset)
        } else {
            None
        };
        let vmar_offset = if is_specific { Some(vmar_offset) } else { None };
        let fault_beyond = options.contains(VmOptions::FAULT_BEYOND_STREAM_SIZE);
        // Validate upper limit.
        if let Some(limit) = upper_limit {
            let vmar_info = vmar.get_info();
            if limit > vmar_info.len {
                return Err(ZxError::INVALID_ARGS);
            }
            if len > limit {
                return Err(ZxError::INVALID_ARGS);
            }
        }
        let vaddr = vmar.map_ext_with_limit(
            vmar_offset,
            vmo.clone(),
            vmo_offset,
            len,
            permissions,
            mapping_flags,
            overwrite,
            map_range,
            fault_beyond,
            upper_limit,
            align,
        )?;
        mapped_addr.write(vaddr)?;
        Ok(())
    }

    /// Destroy a virtual memory address region.
    ///
    /// Unmaps all mappings within the given region, and destroys all sub-regions of the region.
    /// > This operation is logically recursive.
    pub fn sys_vmar_destroy(&self, handle_value: HandleValue) -> ZxResult {
        info!("vmar.destroy: handle={:#x?}", handle_value);
        let vmar = self.get_vmar_with_pseudo(handle_value, Rights::OP_CHILDREN)?;
        vmar.destroy()?;
        Ok(())
    }

    /// Set protection of virtual memory pages.
    pub fn sys_vmar_protect(
        &self,
        handle_value: HandleValue,
        options: u32,
        addr: u64,
        len: u64,
    ) -> ZxResult {
        // vmar_protect does not use alignment bits — reject any
        // unknown/reserved bits.
        // Address arguments (unlike user pointers) must not be tagged:
        // a tagged/out-of-range address is INVALID_ARGS, not NOT_FOUND.
        if !super::task::is_user_address(addr as usize) {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut options = VmOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        // On architectures without XOM (execute-only memory) support
        // (x86_64), PERM_READ_IF_XOM_UNSUPPORTED is treated as PERM_READ.
        if options.contains(VmOptions::PERM_READ_IF_XOM_UNSUPPORTED) {
            options.remove(VmOptions::PERM_READ_IF_XOM_UNSUPPORTED);
            options.insert(VmOptions::PERM_READ);
        }
        info!(
            "vmar.protect: handle={:#x}, options={:#x}, addr={:#x}, len={:#x}",
            handle_value, options, addr, len
        );
        let required_rights = options.to_required_rights();
        let (vmar, vmar_rights) =
            self.get_vmar_and_rights_with_pseudo(handle_value, Rights::empty())?;
        if !vmar_rights.contains(required_rights) {
            return Err(ZxError::ACCESS_DENIED);
        }
        if options.intersects(!VmOptions::PERM_RXW) {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut mapping_flags = MMUFlags::empty();
        mapping_flags.set(MMUFlags::READ, options.contains(VmOptions::PERM_READ));
        mapping_flags.set(MMUFlags::WRITE, options.contains(VmOptions::PERM_WRITE));
        mapping_flags.set(MMUFlags::EXECUTE, options.contains(VmOptions::PERM_EXECUTE));
        // Hardware page tables don't support write-only or execute-only
        // pages (x86_64, aarch64, riscv64 all require READ for WRITE/EXECUTE).
        if (mapping_flags.contains(MMUFlags::WRITE) || mapping_flags.contains(MMUFlags::EXECUTE))
            && !mapping_flags.contains(MMUFlags::READ)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        info!("mmuflags: {:?}", mapping_flags);
        let len = roundup_pages(len as usize);
        if len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let op_children = vmar_rights.contains(Rights::OP_CHILDREN);
        vmar.protect_ext(addr as usize, len, mapping_flags, op_children, false)?;
        Ok(())
    }

    /// Perform an operation on VMOs mapped within the given address range.
    pub async fn sys_vmar_op_range(
        &self,
        handle_value: HandleValue,
        op: u32,
        addr: u64,
        size: u64,
        _buffer: usize,
        buffer_size: usize,
    ) -> ZxResult {
        // Note: a tagged address is accepted here and fails the range
        // check as OUT_OF_RANGE, matching Fuchsia's address-tagging test
        // (protect/unmap instead reject tags as INVALID_ARGS).
        let op = VmarOpType::try_from_raw(op)?;
        info!(
            "vmar.op_range: handle={:#x}, op={:?}, addr={:#x}, size={:#x}",
            handle_value, op, addr, size,
        );
        if buffer_size != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // Address and size must be page-aligned, and size must be non-zero.
        if !page_aligned(addr as usize) || !page_aligned(size as usize) || size == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let required_rights = match op {
            VmarOpType::Commit | VmarOpType::Decommit | VmarOpType::Zero => Rights::WRITE,
            VmarOpType::MapRange | VmarOpType::Prefetch => Rights::READ,
            // DONT_NEED and ALWAYS_NEED require no handle rights.
            VmarOpType::DontNeed | VmarOpType::AlwaysNeed => Rights::empty(),
        };
        let (vmar, vmar_rights) =
            self.get_vmar_and_rights_with_pseudo(handle_value, Rights::empty())?;
        if !vmar_rights.contains(required_rights) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // Range boundary check — must be within the VMAR. Check this
        // early so oversized ranges return OUT_OF_RANGE before any
        // children-overlap check could return INVALID_ARGS.
        let addr_usize = addr as usize;
        let size_usize = size as usize;
        let end = addr_usize
            .checked_add(size_usize)
            .ok_or(ZxError::OUT_OF_RANGE)?;
        if addr_usize < vmar.addr() || end > vmar.addr() + vmar.get_info().len {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // MAP_RANGE, DONT_NEED, ALWAYS_NEED can traverse children
        // but require OP_CHILDREN right. Check this up front.
        // COMMIT, DECOMMIT, ZERO, and PREFETCH cannot operate through
        // sub-VMARs — but this is checked INSIDE op_range() after gap
        // detection, matching Fuchsia where BAD_STATE (gap) takes
        // priority over INVALID_ARGS (sub-VMAR).
        if vmar.has_children_in_range(addr_usize, size_usize)
            && matches!(
                op,
                VmarOpType::MapRange | VmarOpType::DontNeed | VmarOpType::AlwaysNeed
            )
            && !vmar_rights.contains(Rights::OP_CHILDREN)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        // For pager-backed VMOs, Commit/AlwaysNeed/Prefetch need async
        // demand-paging. Find all pager-backed mappings in the range and
        // demand-page each one before the sync op_range.
        // Skip this when children overlap and the op would be rejected —
        // otherwise an unresponsive pager could hang before op_range
        // returns INVALID_ARGS.
        let has_children = vmar.has_children_in_range(addr_usize, size_usize);
        let skip_pager_wait = has_children
            && matches!(
                op,
                VmarOpType::Commit | VmarOpType::Decommit | VmarOpType::Zero | VmarOpType::Prefetch
            );
        if !skip_pager_wait
            && matches!(
                op,
                VmarOpType::Commit | VmarOpType::AlwaysNeed | VmarOpType::Prefetch
            )
        {
            use zircon_object::task::ThreadState;
            use zircon_object::vm::PAGE_SIZE;
            let pager_vmos = vmar.find_pager_vmos_in_range(addr as usize, size as usize);
            for (vmo, vmo_offset, page_count) in pager_vmos {
                let start_page = vmo_offset / PAGE_SIZE;
                let end_page = start_page + page_count;
                // Send separate requests for each consecutive run of
                // uncommitted pages (don't batch across committed gaps).
                let mut p = start_page;
                while p < end_page {
                    if vmo.committed_pages_in_range(p, p + 1) > 0 {
                        p += 1;
                        continue;
                    }
                    let run_start = p;
                    while p < end_page && vmo.committed_pages_in_range(p, p + 1) == 0 {
                        p += 1;
                    }
                    let req_off = run_start * PAGE_SIZE;
                    let req_len = (p - run_start) * PAGE_SIZE;
                    match vmo.request_pages(req_off, req_len) {
                        Err(ZxError::SHOULD_WAIT) => {
                            for pg in run_start..p {
                                if vmo.committed_pages_in_range(pg, pg + 1) == 0 {
                                    // Suspend/resume retry loop.
                                    loop {
                                        let future = vmo.wait_for_page(pg * PAGE_SIZE);
                                        pin_mut!(future);
                                        self.thread.set_blocking_state(ThreadState::BlockedPager);
                                        match self
                                            .thread
                                            .blocking_run_suspendable(
                                                future,
                                                ThreadState::BlockedPager,
                                                Duration::from_nanos(u64::MAX),
                                            )
                                            .await
                                        {
                                            Ok(()) => break,
                                            Err(ZxError::CANCELED) => {
                                                self.thread.wait_for_resume().await;
                                                if self.thread.state() == ThreadState::Dying {
                                                    return Err(ZxError::STOP);
                                                }
                                                if vmo.committed_pages_in_range(pg, pg + 1) > 0 {
                                                    break;
                                                }
                                                vmo.cancel_outstanding_requests_in_range(
                                                    pg * PAGE_SIZE,
                                                    PAGE_SIZE,
                                                );
                                                let _ =
                                                    vmo.request_pages(pg * PAGE_SIZE, PAGE_SIZE);
                                                continue;
                                            }
                                            Err(ZxError::STOP) => return Err(ZxError::STOP),
                                            Err(e) => return Err(e),
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => return Err(e),
                        Ok(()) => {}
                    }
                }
            }
        }
        vmar.op_range(op, addr as usize, size as usize)?;
        Ok(())
    }

    /// Unmap virtual memory pages.
    pub fn sys_vmar_unmap(&self, handle_value: HandleValue, addr: usize, len: usize) -> ZxResult {
        info!(
            "vmar.unmap: handle_value={:#x}, addr={:#x}, len={:#x}",
            handle_value, addr, len
        );
        // Address arguments must not be tagged (Fuchsia's address-tagging
        // tests expect INVALID_ARGS for a tagged unmap address).
        if !super::task::is_user_address(addr) {
            return Err(ZxError::INVALID_ARGS);
        }
        let (vmar, vmar_rights) =
            self.get_vmar_and_rights_with_pseudo(handle_value, Rights::empty())?;
        let len = pages(len) * PAGE_SIZE;
        // If the unmap range spans child VMARs, require OP_CHILDREN.
        if vmar.has_children_in_range(addr, len) && !vmar_rights.contains(Rights::OP_CHILDREN) {
            return Err(ZxError::INVALID_ARGS);
        }
        vmar.unmap(addr, len)?;
        Ok(())
    }

    /// Map a kernel clock object's transformation state into user address space.
    ///
    /// The mapping is read-only (PERM_WRITE and PERM_EXECUTE are rejected).
    /// This allows userspace to read the clock without a syscall.
    /// Map a kernel clock object's transformation state into user address space.
    ///
    /// Creates a VMO from the clock's state and maps it read-only
    /// into the VMAR. Userspace can then read the clock without a
    /// syscall by computing: `clock = (mono - ref) * rate + offset`.
    #[allow(clippy::too_many_arguments)]
    pub fn sys_vmar_map_clock(
        &self,
        handle: HandleValue,
        options: u32,
        vmar_offset: u64,
        clock_handle: HandleValue,
        len: u64,
        mut mapped_addr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "vmar.map_clock: vmar={:#x}, options={:#x}, clock={:#x}",
            handle, options, clock_handle
        );
        let options = VmOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        // Reject write/execute permissions — clock mapping is read-only.
        if options.contains(VmOptions::PERM_WRITE) || options.contains(VmOptions::PERM_EXECUTE) {
            return Err(ZxError::INVALID_ARGS);
        }
        // FAULT_BEYOND_STREAM_SIZE is not valid for clock mappings —
        // clocks are not streams and don't have a content size.
        if options.contains(VmOptions::FAULT_BEYOND_STREAM_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        // Handle pseudo-handle for root VMAR (ZX_HANDLE_VMAR_ROOT_SELF).
        let vmar = if let Some(obj) = self.resolve_pseudo_handle(handle) {
            obj.downcast_arc::<VmAddressRegion>()
                .map_err(|_| ZxError::WRONG_TYPE)?
        } else {
            proc.get_object::<VmAddressRegion>(handle)?
        };
        let clock = proc.get_object_with_rights::<zircon_object::signal::Clock>(
            clock_handle,
            Rights::READ | Rights::MAP,
        )?;

        // Fault-beyond-stream-size mappings require a stream-size
        // manager on the VMO (Fuchsia's vmo->stream_size_manager());
        // clock state VMOs have none — reject like Fuchsia does.
        if options.contains(VmOptions::FAULT_BEYOND_STREAM_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }

        // Create a VMO with the clock's transformation state.
        let vmo = clock.create_state_vmo()?;
        let map_len = if len > 0 {
            roundup_pages(len as usize)
        } else {
            PAGE_SIZE
        };

        // Map read-only into the VMAR.
        let mapping_flags = MMUFlags::USER | MMUFlags::READ;
        let is_specific = options.contains(VmOptions::SPECIFIC)
            || options.contains(VmOptions::SPECIFIC_OVERWRITE);
        if is_specific && !vmar.flags().contains(VmarFlags::CAN_MAP_SPECIFIC) {
            return Err(ZxError::ACCESS_DENIED);
        }
        let vmar_off = if is_specific {
            Some(vmar_offset as usize)
        } else {
            None
        };
        let overwrite = options.contains(VmOptions::SPECIFIC_OVERWRITE);
        let vaddr = vmar.map_ext(
            vmar_off,
            vmo,
            0,
            map_len,
            mapping_flags,
            mapping_flags,
            overwrite,
            true,
            false,
        )?;
        info!("vmar.map_clock: mapped at {:#x}", vaddr);
        mapped_addr.write(vaddr)?;
        Ok(())
    }

    /// Map an IOBuffer region into user address space.
    ///
    /// Maps the VMO backing a specific IOB region into the process's
    /// address space, subject to the endpoint's per-region access flags.
    /// Map an IOBuffer region into user address space.
    ///
    /// Extracts the VMO backing the specified IOB region and maps it
    /// into the VMAR, subject to the endpoint's per-region access
    /// flags and the requested VM options.
    #[allow(clippy::too_many_arguments)]
    pub fn sys_vmar_map_iob(
        &self,
        handle: HandleValue,
        options: u32,
        vmar_offset: usize,
        iob_handle: HandleValue,
        region_index: u32,
        region_offset: u64,
        region_len: usize,
        mut addr_out: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "vmar.map_iob: vmar={:#x}, options={:#x}, iob={:#x}, region={}, offset={:#x}",
            handle, options, iob_handle, region_index, vmar_offset
        );
        let options = VmOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        let proc = self.thread.proc();
        let vmar = self.get_vmar_with_pseudo(handle, Rights::empty())?;
        let iob =
            proc.get_object_with_rights::<zircon_object::ipc::IoBuffer>(iob_handle, Rights::MAP)?;

        // Get the region's VMO, size, and access flags.
        let (vmo, region_size, access) = iob.get_region(region_index as usize)?;
        let ep_idx = iob.endpoint_index();

        // Check endpoint access permissions against requested options.
        let can_read = if ep_idx == 0 {
            access & 0x01 != 0 // EP0_CAN_MAP_READ
        } else {
            access & 0x10 != 0 // EP1_CAN_MAP_READ
        };
        let can_write = if ep_idx == 0 {
            access & 0x02 != 0 // EP0_CAN_MAP_WRITE
        } else {
            access & 0x20 != 0 // EP1_CAN_MAP_WRITE
        };
        if options.contains(VmOptions::PERM_READ) && !can_read {
            return Err(ZxError::ACCESS_DENIED);
        }
        if options.contains(VmOptions::PERM_WRITE) && !can_write {
            return Err(ZxError::ACCESS_DENIED);
        }
        // Execute permission is never allowed on IOB regions.
        if options.contains(VmOptions::PERM_EXECUTE) {
            return Err(ZxError::ACCESS_DENIED);
        }

        // Determine the mapping length.
        let len = if region_len > 0 {
            roundup_pages(region_len)
        } else {
            roundup_pages(region_size)
        };
        if len == 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // The mapping starts at region_offset within the region's VMO
        // (the ring-buffer library maps the first page again at the
        // end for wraparound handling). Page-aligned, in bounds.
        let vmo_offset = region_offset as usize;
        if !vmo_offset.is_multiple_of(hal::PAGE_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }
        if vmo_offset
            .checked_add(len)
            .is_none_or(|end| end > region_size)
        {
            return Err(ZxError::OUT_OF_RANGE);
        }

        // Build MMU flags from the requested options.
        let mut mapping_flags = MMUFlags::USER;
        mapping_flags.set(MMUFlags::READ, options.contains(VmOptions::PERM_READ));
        mapping_flags.set(MMUFlags::WRITE, options.contains(VmOptions::PERM_WRITE));

        // Determine if specific placement is requested.
        let is_specific = options.contains(VmOptions::SPECIFIC)
            || options.contains(VmOptions::SPECIFIC_OVERWRITE);
        if is_specific && !vmar.flags().contains(VmarFlags::CAN_MAP_SPECIFIC) {
            return Err(ZxError::ACCESS_DENIED);
        }
        let vmar_offset = if is_specific { Some(vmar_offset) } else { None };
        let overwrite = options.contains(VmOptions::SPECIFIC_OVERWRITE);

        // Map the region's VMO into the VMAR.
        let permissions = mapping_flags;
        let vaddr = vmar.map_ext(
            vmar_offset,
            vmo,
            vmo_offset,
            len,
            permissions,
            mapping_flags,
            overwrite,
            true,  // map_range: commit pages immediately
            false, // fault_beyond_stream_size
        )?;
        info!(
            "vmar.map_iob: mapped region {} at {:#x}",
            region_index, vaddr
        );
        addr_out.write(vaddr)?;
        Ok(())
    }
}

bitflags! {
    struct VmOptions: u32 {
        #[allow(clippy::identity_op)]
        const PERM_READ             = 1 << 0;
        const PERM_WRITE            = 1 << 1;
        const PERM_EXECUTE          = 1 << 2;
        const COMPACT               = 1 << 3;
        const SPECIFIC              = 1 << 4;
        const SPECIFIC_OVERWRITE    = 1 << 5;
        const CAN_MAP_SPECIFIC      = 1 << 6;
        const CAN_MAP_READ          = 1 << 7;
        const CAN_MAP_WRITE         = 1 << 8;
        const CAN_MAP_EXECUTE       = 1 << 9;
        const MAP_RANGE             = 1 << 10;
        const REQUIRE_NON_RESIZABLE = 1 << 11;
        const ALLOW_FAULTS          = 1 << 12;
        const OFFSET_IS_UPPER_LIMIT = 1 << 13;
        const PERM_READ_IF_XOM_UNSUPPORTED = 1 << 14;
        /// Allow page faults beyond the stream content size.
        const FAULT_BEYOND_STREAM_SIZE = 1 << 15;
        const CAN_MAP_RXW           = Self::CAN_MAP_READ.bits | Self::CAN_MAP_EXECUTE.bits | Self::CAN_MAP_WRITE.bits;
        const PERM_RXW           = Self::PERM_READ.bits | Self::PERM_WRITE.bits | Self::PERM_EXECUTE.bits;
    }
}

impl VmOptions {
    fn to_rights(self) -> Rights {
        let mut rights = Rights::empty();
        if self.contains(VmOptions::CAN_MAP_READ) {
            rights.insert(Rights::READ);
        }
        if self.contains(VmOptions::CAN_MAP_WRITE) {
            rights.insert(Rights::WRITE);
        }
        if self.contains(VmOptions::CAN_MAP_EXECUTE) {
            rights.insert(Rights::EXECUTE);
        }
        rights
    }

    fn to_required_rights(self) -> Rights {
        let mut rights = Rights::empty();
        if self.contains(VmOptions::PERM_READ) {
            rights.insert(Rights::READ);
        }
        if self.contains(VmOptions::PERM_WRITE) {
            rights.insert(Rights::WRITE);
        }
        if self.contains(VmOptions::PERM_EXECUTE) {
            rights.insert(Rights::EXECUTE);
        }
        rights
    }

    fn to_flags(self) -> VmarFlags {
        let mut flags = VmarFlags::empty();
        if self.contains(VmOptions::COMPACT) {
            flags.insert(VmarFlags::COMPACT);
        }
        if self.contains(VmOptions::SPECIFIC) {
            flags.insert(VmarFlags::SPECIFIC);
        }
        if self.contains(VmOptions::SPECIFIC_OVERWRITE) {
            flags.insert(VmarFlags::SPECIFIC_OVERWRITE);
        }
        if self.contains(VmOptions::CAN_MAP_SPECIFIC) {
            flags.insert(VmarFlags::CAN_MAP_SPECIFIC);
        }
        if self.contains(VmOptions::CAN_MAP_READ) {
            flags.insert(VmarFlags::CAN_MAP_READ);
        }
        if self.contains(VmOptions::CAN_MAP_WRITE) {
            flags.insert(VmarFlags::CAN_MAP_WRITE);
        }
        if self.contains(VmOptions::CAN_MAP_EXECUTE) {
            flags.insert(VmarFlags::CAN_MAP_EXECUTE);
        }
        if self.contains(VmOptions::REQUIRE_NON_RESIZABLE) {
            flags.insert(VmarFlags::REQUIRE_NON_RESIZABLE);
        }
        if self.contains(VmOptions::ALLOW_FAULTS) {
            flags.insert(VmarFlags::ALLOW_FAULTS);
        }
        flags
    }
}
