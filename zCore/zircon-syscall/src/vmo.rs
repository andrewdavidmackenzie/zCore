use {
    super::*,
    bitflags::bitflags,
    core::time::Duration,
    hal_impl::CachePolicy,
    numeric_enum_macro::numeric_enum,
    zircon_object::{dev::*, task::PolicyCondition, vm::*},
};

impl Syscall<'_> {
    /// Create a new virtual memory object(VMO).
    pub fn sys_vmo_create(
        &self,
        size: u64,
        options: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "vmo.create: size={:#x?}, options={:#x?}, out={:#x?}",
            size, options, out
        );
        // Accept known VMO creation flags.
        const ZX_VMO_RESIZABLE: u32 = 1 << 1; // 0x02
        const ZX_VMO_DISCARDABLE: u32 = 1 << 2; // 0x04
        const ZX_VMO_UNBOUNDED: u32 = 1 << 4; // 0x10 (matches Fuchsia ABI)
        if options & !(ZX_VMO_RESIZABLE | ZX_VMO_DISCARDABLE | ZX_VMO_UNBOUNDED) != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let resizable = options & ZX_VMO_RESIZABLE != 0;
        let unbounded = options & ZX_VMO_UNBOUNDED != 0;
        // UNBOUNDED and RESIZABLE are mutually exclusive.
        if unbounded && resizable {
            return Err(ZxError::INVALID_ARGS);
        }
        let proc = self.thread.proc();
        let size_usize = size as usize;
        let rounded = roundup_pages(size_usize);
        // Reject sizes that overflow when rounded up to page boundary.
        if rounded < size_usize {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // UNBOUNDED VMOs have maximum capacity; the create size is
        // only the initial content_size (stream size).
        let vmo_pages = if unbounded {
            // Use a large but finite capacity (256K pages = 1GB).
            // Pages are allocated lazily on demand.
            256 * 1024
        } else {
            pages(size_usize)
        };
        let vmo = VmObject::new_paged_with_resizable(resizable, vmo_pages);
        if options & ZX_VMO_DISCARDABLE != 0 {
            vmo.set_discardable();
        }
        // Set content_size to the exact user-requested size.
        vmo.set_content_size(size_usize)?;
        // Default VMO rights do not include EXECUTE. The caller must
        // use zx_vmo_replace_as_executable to add EXECUTE rights.
        // RESIZE right is only granted when the VMO is resizable.
        let mut vmo_rights = Rights::DEFAULT_VMO;
        if resizable {
            vmo_rights.insert(Rights::RESIZE);
        }
        let handle_value = proc.add_handle(Handle::new(vmo, vmo_rights));
        out.write(handle_value)?;
        Ok(())
    }

    /// Read bytes from a VMO.
    ///
    /// For pager-backed VMOs, this will demand-page any missing pages
    /// by sending `ZX_PAGER_VMO_READ` requests to the pager's port
    /// and waiting for the pager to supply the pages.
    pub async fn sys_vmo_read(
        &self,
        handle_value: HandleValue,
        mut buf: UserOutPtr<u8>,
        offset: u64,
        buf_size: usize,
    ) -> ZxResult {
        info!(
            "vmo.read: handle={:#x?}, offset={:#x?}, buf=({:#x?}; {:#x?})",
            handle_value, offset, buf, buf_size,
        );
        let proc = self.thread.proc();
        let vmo = proc.get_object_with_rights::<VmObject>(handle_value, Rights::READ)?;
        // Check VMO bounds first — Fuchsia returns OUT_OF_RANGE for
        // reads beyond the VMO size, even if the buffer is also bad.
        if offset as usize > vmo.len() || buf_size > vmo.len() - (offset as usize) {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Fuchsia returns NOT_FOUND for null, kernel-space, or
        // boundary-spanning user buffers.
        if buf_size > 0 && buf.is_null() {
            return Err(ZxError::NOT_FOUND);
        }
        // Kernel-space buffers are rejected for real user syscalls. The
        // kernel-mode test harness has no user address space and passes
        // kernel buffers by design, so the range check does not apply
        // there (the guarded copy still rejects unmapped pointers).
        if !self.thread.is_kernel_test() {
            if buf.as_addr() >= zircon_object::vm::KERNEL_ASPACE_BASE as usize {
                return Err(ZxError::NOT_FOUND);
            }
            match buf.as_addr().checked_add(buf_size) {
                Some(end) if end > zircon_object::vm::KERNEL_ASPACE_BASE as usize => {
                    return Err(ZxError::NOT_FOUND);
                }
                None => return Err(ZxError::NOT_FOUND),
                _ => {}
            }
        }
        // For pager-backed VMOs, interleave demand-paging with data copy.
        // Send one batched request for all uncommitted pages, then wait
        // and copy page by page. This allows "early wake" — data becomes
        // available in the user buffer as pages are supplied.
        if (vmo.is_pager_backed() || vmo.is_in_pager_tree()) && buf_size > 0 {
            use zircon_object::task::ThreadState;
            use zircon_object::vm::PAGE_SIZE;
            let start = offset as usize;
            let end = start + buf_size;
            let start_page = start / PAGE_SIZE;
            let end_page = end.div_ceil(PAGE_SIZE);

            // For clones in a pager tree, route requests to the root
            // pager VMO. For direct pager VMOs, use the VMO itself.
            // Also get the cumulative offset from clone to root for
            // translating clone-space addresses to root-space.
            let (pager_vmo_opt, clone_to_root_offset) = if vmo.is_pager_backed() {
                (Some(vmo.clone()), 0usize)
            } else {
                match vmo.find_root_pager_vmo_with_offset() {
                    Some((root, offset)) => (Some(root), offset),
                    None => (None, 0),
                }
            };
            // If we can't find a pager VMO, fall through to the normal read.
            let Some(pager_vmo) = pager_vmo_opt else {
                // fall through to non-pager read below
                let mut vmo_offset2 = offset as usize;
                buf.for_each_chunk_mut::<ZxError>(buf_size, |chunk| {
                    vmo.read(vmo_offset2, chunk)?;
                    let n = chunk.len();
                    vmo_offset2 += n;
                    Ok(n)
                })
                .map_err(|e| {
                    if e == ZxError::INVALID_ARGS {
                        ZxError::NOT_FOUND
                    } else {
                        e
                    }
                })?;
                return Ok(());
            };

            // Read page by page. For each page, check if it's committed
            // in the reading VMO (clone tree) or root pager VMO. If not,
            // find the next run of missing pages, request them, and wait.
            // This generates requests ONE RUN AT A TIME (not all upfront),
            // matching Fuchsia's LookupCursor which re-scans after each
            // partial supply and discovers newly-forked clone pages.
            // Data is copied to user buffer as soon as each page is ready.
            let mut vmo_offset = start;
            let mut buf_written = 0usize;
            // Page offset from clone to root pager VMO. When the clone
            // has a non-zero parent_offset, pages in the clone's
            // coordinate space correspond to different pages in the root.
            let root_page_off = clone_to_root_offset / PAGE_SIZE;
            // For unbounded VMOs, pages beyond content_size (stream_size)
            // read as zeros without pager requests. Get the boundary.
            let content_boundary = if vmo.is_unbounded() {
                vmo.content_size().div_ceil(PAGE_SIZE)
            } else {
                usize::MAX
            };
            for page_idx in start_page..end_page {
                // Skip pages already committed or with zero markers
                // in the reading VMO's clone tree.
                if vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                    || vmo.has_zero_marker(page_idx)
                {
                    // Page available locally — no pager needed.
                } else if page_idx >= content_boundary {
                    // Beyond stream_size on unbounded VMO — reads
                    // return zeros from commit_page, no pager needed.
                } else if pager_vmo.committed_pages_in_range(
                    page_idx + root_page_off,
                    page_idx + root_page_off + 1,
                ) == 0
                    && !pager_vmo.has_zero_marker(page_idx + root_page_off)
                {
                    let rp = page_idx + root_page_off; // root-space page index
                                                       // Page not committed — find the run of consecutive
                                                       // missing pages and send ONE batched request. Stop
                                                       // the run at the first committed page (in clone or
                                                       // root), matching Fuchsia's LookupCursor batching.
                    {
                        let mut run_end = page_idx + 1;
                        while run_end < end_page
                            && vmo.committed_pages_in_range(run_end, run_end + 1) == 0
                            && !vmo.has_zero_marker(run_end)
                            && pager_vmo.committed_pages_in_range(
                                run_end + root_page_off,
                                run_end + root_page_off + 1,
                            ) == 0
                            && !pager_vmo.has_zero_marker(run_end + root_page_off)
                        {
                            run_end += 1;
                        }
                        let req_offset = rp * PAGE_SIZE;
                        let req_length = (run_end - page_idx) * PAGE_SIZE;
                        let _ = pager_vmo.request_pages(req_offset, req_length);
                    }
                    loop {
                        // Check if page was supplied in the meantime
                        // (or forked in the clone while we waited).
                        if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0
                            || pager_vmo.has_zero_marker(rp)
                            || vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                            || vmo.has_zero_marker(page_idx)
                        {
                            break;
                        }
                        if pager_vmo.get_failed_page(rp).is_some() {
                            // Page was failed by OP_FAIL. Clear the marker
                            // and re-request so the pager gets a fresh
                            // chance to supply.
                            pager_vmo.clear_failed_page(rp);
                            let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                        }
                        let future = pager_vmo.wait_for_page(rp * PAGE_SIZE);
                        pin_mut!(future);
                        self.thread.set_blocking_state(ThreadState::BlockedPager);
                        let result = self
                            .thread
                            .blocking_run_suspendable(
                                future,
                                ThreadState::BlockedPager,
                                Duration::from_nanos(u64::MAX),
                            )
                            .await;
                        match result {
                            Ok(()) => break,
                            Err(ZxError::STOP) => return Err(ZxError::STOP),
                            Err(ZxError::OUT_OF_RANGE) => return Err(ZxError::OUT_OF_RANGE),
                            Err(ZxError::BAD_STATE) => return Err(ZxError::BAD_STATE),
                            Err(ZxError::SHOULD_WAIT) => {
                                let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                                continue;
                            }
                            Err(ZxError::CANCELED) => {
                                self.thread.wait_for_resume().await;
                                if self.thread.state() == ThreadState::Dying {
                                    return Err(ZxError::STOP);
                                }
                                if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0 {
                                    break;
                                }
                                pager_vmo.cancel_outstanding_requests_in_range(
                                    rp * PAGE_SIZE,
                                    PAGE_SIZE,
                                );
                                let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                                continue;
                            }
                            Err(e) => {
                                // Per-waiter error from request
                                // completion. Return directly.
                                return Err(e);
                            }
                        }
                    }
                }
                // Copy this page's data to user buffer.
                let page_start = page_idx * PAGE_SIZE;
                let page_end = (page_idx + 1) * PAGE_SIZE;
                let copy_start = vmo_offset.max(page_start);
                let copy_end = end.min(page_end);
                if copy_start < copy_end {
                    let chunk_len = copy_end - copy_start;
                    let mut tmp = alloc::vec![0u8; chunk_len];
                    // Try reading from the clone's COW tree first.
                    // If the page isn't reachable through the clone tree
                    // (SHOULD_WAIT from a pager-backed ancestor that was
                    // reparented under a hidden node), fall back to
                    // reading from the root pager VMO directly.
                    match vmo.read(copy_start, &mut tmp) {
                        Ok(()) => {}
                        Err(ZxError::SHOULD_WAIT) if !vmo.is_pager_backed() => {
                            // Clone can't resolve page through COW tree —
                            // read from pager root with offset translation.
                            let root_offset = copy_start + clone_to_root_offset;
                            pager_vmo.read(root_offset, &mut tmp)?;
                        }
                        Err(e) => return Err(e),
                    }
                    let mut dst = buf.add(buf_written);
                    dst.write_array(&tmp).map_err(|_| ZxError::ACCESS_DENIED)?;
                    buf_written += chunk_len;
                    vmo_offset = copy_end;
                }
            }
            return Ok(());
        }
        // Non-pager VMO: read all at once.
        let mut vmo_offset = offset as usize;
        buf.for_each_chunk_mut::<ZxError>(buf_size, |chunk| {
            vmo.read(vmo_offset, chunk)?;
            let n = chunk.len();
            vmo_offset += n;
            Ok(n)
        })
        .map_err(|e| {
            // InvalidPointer (unmapped) → NOT_FOUND
            // PermissionDenied (mapped, wrong perms) → ACCESS_DENIED
            // Both arrive as their ZxError equivalents from the
            // Error → ZxError conversion.
            if e == ZxError::INVALID_ARGS {
                ZxError::NOT_FOUND
            } else {
                e
            }
        })?;
        Ok(())
    }

    /// Ensure the pages covering `[start, end)` of `vmo` are supplied by
    /// its pager, requesting missing runs and blocking until supply.
    ///
    /// `vmo` may be pager-backed directly or a clone in a pager tree. No
    /// data is copied: a subsequent `vmo.read` finds the pages committed
    /// (or a zero marker, which reads as zeros).
    ///
    /// Used by the stream read paths. They are synchronous and cannot
    /// block, so without this an unsupplied page surfaces as
    /// `SHOULD_WAIT` and `Stream::read_at` reports it as end-of-stream —
    /// which made pkg-cache's FAR reader fail with "failed to fill whole
    /// buffer" on the `system_image` blob (#523 D2).
    ///
    /// This mirrors the demand loop in `sys_vmo_read`, which additionally
    /// copies each page to the user buffer as it arrives (early wake);
    /// streams ensure-then-read instead, so the loops are kept separate.
    pub(crate) async fn pager_ensure_range(
        &self,
        vmo: &Arc<VmObject>,
        start: usize,
        end: usize,
    ) -> ZxResult<()> {
        use zircon_object::task::ThreadState;
        use zircon_object::vm::PAGE_SIZE;
        if start >= end || (!vmo.is_pager_backed() && !vmo.is_in_pager_tree()) {
            return Ok(());
        }
        let (pager_vmo_opt, clone_to_root_offset) = if vmo.is_pager_backed() {
            (Some(vmo.clone()), 0usize)
        } else {
            match vmo.find_root_pager_vmo_with_offset() {
                Some((root, offset)) => (Some(root), offset),
                None => (None, 0),
            }
        };
        let Some(pager_vmo) = pager_vmo_opt else {
            return Ok(());
        };
        let start_page = start / PAGE_SIZE;
        let end_page = end.div_ceil(PAGE_SIZE);
        let root_page_off = clone_to_root_offset / PAGE_SIZE;
        let content_boundary = if vmo.is_unbounded() {
            vmo.content_size().div_ceil(PAGE_SIZE)
        } else {
            usize::MAX
        };
        for page_idx in start_page..end_page {
            if vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                || vmo.has_zero_marker(page_idx)
            {
                continue;
            }
            if page_idx >= content_boundary {
                continue;
            }
            let rp = page_idx + root_page_off;
            if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0 || pager_vmo.has_zero_marker(rp) {
                continue;
            }
            // Request the run of consecutive missing pages as one batch,
            // matching `sys_vmo_read`'s (and Fuchsia's LookupCursor's)
            // behaviour.
            let mut run_end = page_idx + 1;
            while run_end < end_page
                && vmo.committed_pages_in_range(run_end, run_end + 1) == 0
                && !vmo.has_zero_marker(run_end)
                && pager_vmo
                    .committed_pages_in_range(run_end + root_page_off, run_end + root_page_off + 1)
                    == 0
                && !pager_vmo.has_zero_marker(run_end + root_page_off)
            {
                run_end += 1;
            }
            let _ = pager_vmo.request_pages(rp * PAGE_SIZE, (run_end - page_idx) * PAGE_SIZE);
            loop {
                if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0
                    || pager_vmo.has_zero_marker(rp)
                    || vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                    || vmo.has_zero_marker(page_idx)
                {
                    break;
                }
                if pager_vmo.get_failed_page(rp).is_some() {
                    pager_vmo.clear_failed_page(rp);
                    let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                }
                let future = pager_vmo.wait_for_page(rp * PAGE_SIZE);
                pin_mut!(future);
                self.thread.set_blocking_state(ThreadState::BlockedPager);
                let result = self
                    .thread
                    .blocking_run_suspendable(
                        future,
                        ThreadState::BlockedPager,
                        Duration::from_nanos(u64::MAX),
                    )
                    .await;
                match result {
                    Ok(()) => break,
                    Err(ZxError::STOP) => return Err(ZxError::STOP),
                    Err(ZxError::OUT_OF_RANGE) => return Err(ZxError::OUT_OF_RANGE),
                    Err(ZxError::BAD_STATE) => return Err(ZxError::BAD_STATE),
                    Err(ZxError::SHOULD_WAIT) => {
                        let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                        continue;
                    }
                    Err(ZxError::CANCELED) => {
                        self.thread.wait_for_resume().await;
                        if self.thread.state() == ThreadState::Dying {
                            return Err(ZxError::STOP);
                        }
                        if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0 {
                            break;
                        }
                        pager_vmo.cancel_outstanding_requests_in_range(rp * PAGE_SIZE, PAGE_SIZE);
                        let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Write bytes to a VMO.
    pub async fn sys_vmo_write(
        &self,
        handle_value: HandleValue,
        buf: UserInPtr<u8>,
        offset: u64,
        buf_size: usize,
    ) -> ZxResult {
        info!(
            "vmo.write: handle={:#x?}, offset={:#x?}, buf=({:#x?}; {:#x?})",
            handle_value, offset, buf, buf_size,
        );
        let proc = self.thread.proc();
        let vmo = proc.get_object_with_rights::<VmObject>(handle_value, Rights::WRITE)?;
        // Check VMO bounds first.
        if offset as usize > vmo.len() || buf_size > vmo.len() - (offset as usize) {
            return Err(ZxError::OUT_OF_RANGE);
        }
        if buf_size > 0 && buf.is_null() {
            return Err(ZxError::NOT_FOUND);
        }
        // Kernel-space buffers are rejected for real user syscalls. The
        // kernel-mode test harness has no user address space and passes
        // kernel buffers by design, so the range check does not apply
        // there (the guarded copy still rejects unmapped pointers).
        if !self.thread.is_kernel_test() {
            if buf.as_addr() >= zircon_object::vm::KERNEL_ASPACE_BASE as usize {
                return Err(ZxError::NOT_FOUND);
            }
            match buf.as_addr().checked_add(buf_size) {
                Some(end) if end > zircon_object::vm::KERNEL_ASPACE_BASE as usize => {
                    return Err(ZxError::NOT_FOUND);
                }
                None => return Err(ZxError::NOT_FOUND),
                _ => {}
            }
        }
        // For clones in a pager tree, writing triggers COW resolution
        // which may need to demand-page parent pages from the pager.
        // Pre-commit those pages before the synchronous write.
        if !vmo.is_pager_backed() && vmo.is_in_pager_tree() && buf_size > 0 {
            use zircon_object::task::ThreadState;
            use zircon_object::vm::PAGE_SIZE;
            let (pager_vmo, clone_to_root_offset) = match vmo.find_root_pager_vmo_with_offset() {
                Some((root, off)) => (root, off),
                None => {
                    // Pager detached — fall through to synchronous
                    // write which will fail with BAD_STATE.
                    return self.sys_vmo_write_sync(&vmo, buf, offset, buf_size).await;
                }
            };
            let start = offset as usize;
            let end = start + buf_size;
            let start_page = start / PAGE_SIZE;
            let end_page = end.div_ceil(PAGE_SIZE);
            let root_page_off = clone_to_root_offset / PAGE_SIZE;

            // Send a batched request for all missing parent pages,
            // then wait for each page individually. This matches
            // Fuchsia's behavior where the kernel sends one batched
            // READ request covering the entire write range.
            {
                let mut run_start: Option<usize> = None;
                for page_idx in start_page..=end_page {
                    let needs_page = page_idx < end_page
                        && vmo.committed_pages_in_range(page_idx, page_idx + 1) == 0
                        && !vmo.has_zero_marker(page_idx)
                        && pager_vmo.committed_pages_in_range(
                            page_idx + root_page_off,
                            page_idx + root_page_off + 1,
                        ) == 0
                        && !pager_vmo.has_zero_marker(page_idx + root_page_off);
                    if needs_page && run_start.is_none() {
                        run_start = Some(page_idx);
                    }
                    if !needs_page {
                        if let Some(rs) = run_start.take() {
                            let rp_start = rs + root_page_off;
                            let run_len = page_idx - rs;
                            let _ =
                                pager_vmo.request_pages(rp_start * PAGE_SIZE, run_len * PAGE_SIZE);
                        }
                    }
                }
            }

            // Wait for each parent page individually.
            for page_idx in start_page..end_page {
                // Skip if clone already has a local page or zero marker.
                if vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                    || vmo.has_zero_marker(page_idx)
                {
                    continue;
                }
                let rp = page_idx + root_page_off;
                // Skip if root already has the page committed.
                if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0
                    || pager_vmo.has_zero_marker(rp)
                {
                    continue;
                }
                loop {
                    if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0
                        || pager_vmo.has_zero_marker(rp)
                        || vmo.committed_pages_in_range(page_idx, page_idx + 1) > 0
                        || vmo.has_zero_marker(page_idx)
                    {
                        break;
                    }
                    if pager_vmo.get_failed_page(rp).is_some() {
                        pager_vmo.clear_failed_page(rp);
                        let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                    }
                    let future = pager_vmo.wait_for_page(rp * PAGE_SIZE);
                    pin_mut!(future);
                    self.thread.set_blocking_state(ThreadState::BlockedPager);
                    let result = self
                        .thread
                        .blocking_run_suspendable(
                            future,
                            ThreadState::BlockedPager,
                            Duration::from_nanos(u64::MAX),
                        )
                        .await;
                    match result {
                        Ok(()) => break,
                        Err(ZxError::STOP) => return Err(ZxError::STOP),
                        Err(ZxError::BAD_STATE) => return Err(ZxError::BAD_STATE),
                        Err(ZxError::SHOULD_WAIT) => {
                            let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                            continue;
                        }
                        Err(ZxError::CANCELED) => {
                            self.thread.wait_for_resume().await;
                            if self.thread.state() == ThreadState::Dying {
                                return Err(ZxError::STOP);
                            }
                            if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0 {
                                break;
                            }
                            pager_vmo
                                .cancel_outstanding_requests_in_range(rp * PAGE_SIZE, PAGE_SIZE);
                            let _ = pager_vmo.request_pages(rp * PAGE_SIZE, PAGE_SIZE);
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        self.sys_vmo_write_sync(&vmo, buf, offset, buf_size).await
    }

    /// Synchronous VMO write helper (after pager pages are committed).
    async fn sys_vmo_write_sync(
        &self,
        vmo: &Arc<VmObject>,
        buf: UserInPtr<u8>,
        offset: u64,
        buf_size: usize,
    ) -> ZxResult {
        // Chunked VMO write: copy user data in page-sized chunks and
        // write each chunk to the VMO, avoiding a single huge kernel
        // allocation for the entire write.
        let mut vmo_offset = offset as usize;
        let mut any_written = false;
        let result = buf
            .for_each_chunk::<ZxError>(buf_size, |chunk| {
                vmo.write(vmo_offset, chunk)?;
                any_written = true;
                let n = chunk.len();
                vmo_offset += n;
                Ok(n)
            })
            .map_err(|e| {
                if e == ZxError::INVALID_ARGS {
                    ZxError::NOT_FOUND
                } else {
                    e
                }
            });
        // Set modified flag for pager-backed VMOs even on partial write.
        // A partial write still modifies at least one page.
        if any_written && (vmo.is_pager_backed() || vmo.was_pager_backed()) {
            vmo.set_modified();
        }
        result?;
        Ok(())
    }

    /// Add execute rights to a VMO.
    pub fn sys_vmo_replace_as_executable(
        &self,
        handle: HandleValue,
        vmex: HandleValue,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let proc = self.thread.proc();
        if vmex != INVALID_HANDLE {
            let res = proc.get_resource(vmex)?;
            if res.validate(ResourceKind::ROOT).is_err() {
                // Wrong kind → WRONG_TYPE; right kind wrong sub-base → OUT_OF_RANGE.
                res.validate(ResourceKind::SYSTEM)
                    .map_err(|_| ZxError::WRONG_TYPE)?;
                res.validate_ranged_resource(
                    ResourceKind::SYSTEM,
                    zircon_object::dev::ZX_RSRC_SYSTEM_VMEX_BASE,
                    1,
                )
                .map_err(|_| ZxError::OUT_OF_RANGE)?;
            }
        } else {
            self.enforce_basic_policy(PolicyCondition::AmbientMarkVMOExec)?;
        }
        let _ = proc.get_object_and_rights::<VmObject>(handle)?;
        // Replace: create new handle with EXECUTE, remove old handle.
        let new_handle = proc.dup_handle_operating_rights(handle, |handle_rights| {
            Ok(handle_rights | Rights::EXECUTE)
        })?;
        proc.remove_handle(handle)?;
        out.write(new_handle)?;
        Ok(())
    }

    /// Obtain the current size of a VMO object.
    pub fn sys_vmo_get_size(&self, handle: HandleValue, mut size: UserOutPtr<usize>) -> ZxResult {
        info!("vmo.get_size: handle={:?}", handle);
        let proc = self.thread.proc();
        let vmo = proc.get_object::<VmObject>(handle)?;
        size.write(vmo.len())?;
        Ok(())
    }

    /// Create a child of an existing VMO (new virtual memory object).
    pub fn sys_vmo_create_child(
        &self,
        handle_value: HandleValue,
        options: u32,
        offset: usize,
        size: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        let mut options = VmoCloneFlags::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        info!(
            "vmo_create_child: handle={:#x}, options={:?}, offset={:#x}, size={:#x}",
            handle_value, options, offset, size
        );
        // check options given
        let no_write = options.contains(VmoCloneFlags::NO_WRITE);
        if no_write {
            options.remove(VmoCloneFlags::NO_WRITE);
        }

        let resizable = options.contains(VmoCloneFlags::RESIZABLE);
        // NO_WRITE + RESIZABLE is not allowed for snapshot children.
        if no_write && resizable {
            return Err(ZxError::INVALID_ARGS);
        }
        let child_size = roundup_pages(size);
        if child_size < size {
            return Err(ZxError::OUT_OF_RANGE);
        }
        info!("size of child vmo: {:#x}", child_size);

        let proc = self.thread.proc();
        let (vmo, parent_rights) = proc.get_object_and_rights::<VmObject>(handle_value)?;
        if !parent_rights.contains(Rights::DUPLICATE | Rights::READ) {
            return Err(ZxError::ACCESS_DENIED);
        }
        // Discardable VMOs cannot have children.
        if vmo.is_discardable() {
            return Err(ZxError::NOT_SUPPORTED);
        }
        let child_vmo = if options.contains(VmoCloneFlags::REFERENCE) {
            // A reference child is a transparent alias that shares
            // pages with the parent. offset and size must both be 0.
            if offset != 0 || size != 0 {
                return Err(ZxError::INVALID_ARGS);
            }
            // Resizable REFERENCE requires a resizable parent AND
            // the parent handle must have RESIZE right.
            if resizable && (!vmo.is_resizable() || !parent_rights.contains(Rights::RESIZE)) {
                return Err(ZxError::ACCESS_DENIED);
            }
            let mut remaining = options - VmoCloneFlags::REFERENCE;
            if no_write {
                remaining -= VmoCloneFlags::NO_WRITE;
            }
            if resizable {
                remaining -= VmoCloneFlags::RESIZABLE;
            }
            if !remaining.is_empty() {
                return Err(ZxError::INVALID_ARGS);
            }
            // Implement as a slice over the entire VMO.
            vmo.create_reference_slice(0, vmo.len(), resizable)
        } else if options.contains(VmoCloneFlags::SLICE) {
            if options != VmoCloneFlags::SLICE {
                Err(ZxError::INVALID_ARGS)
            } else {
                vmo.create_slice(offset, child_size)
            }
        } else {
            if options.contains(VmoCloneFlags::SNAPSHOT) {
                // SNAPSHOT is not supported on pager-backed VMOs
                // or any VMO in a pager-backed clone tree.
                if vmo.is_in_pager_tree() {
                    return Err(ZxError::NOT_SUPPORTED);
                }
                // TODO: implement true ZX_VMO_CHILD_SNAPSHOT (full CoW
                // clone with immutable parent). Currently treated as
                // SNAPSHOT_AT_LEAST_ON_WRITE for non-pager VMOs.
                // Warn once, not per call: this is a known, expected
                // approximation, and callers may create tens of
                // thousands of snapshots (Bti.NoDelayedUnpin does
                // 20k). Every warn takes the console lock with
                // interrupts disabled, which floods the serial log
                // and starves cross-CPU TLB shootdowns on a slow
                // (CI) emulator.
                static SNAPSHOT_WARNED: core::sync::atomic::AtomicBool =
                    core::sync::atomic::AtomicBool::new(false);
                if !SNAPSHOT_WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
                    warn!(
                        "vmo.create_child: SNAPSHOT treated as \
                         SNAPSHOT_AT_LEAST_ON_WRITE (warning once)"
                    );
                }
            } else if !options.contains(VmoCloneFlags::SNAPSHOT_AT_LEAST_ON_WRITE)
                && !options.contains(VmoCloneFlags::SNAPSHOT_MODIFIED)
            {
                return Err(ZxError::NOT_SUPPORTED);
            }
            // If the VMO is a REFERENCE (transparent alias), create
            // the child on the parent VMO instead. This ensures the
            // COW tree is built on the real VMO, not the alias.
            // The child's parent_koid should point to the reference,
            // not the underlying parent (matching Fuchsia semantics).
            if vmo.is_reference() {
                if let Some(parent) = vmo.parent() {
                    // For SNAPSHOT_AT_LEAST_ON_WRITE through a reference,
                    // create a unidirectional child (no hidden node) so
                    // parent writes remain visible to the child.
                    // For SNAPSHOT (bidirectional), create a regular COW
                    // child with a hidden node.
                    // Ref: vm_cow_pages.cc:1894 — unidirectional path.
                    let use_unidirectional = (options
                        .contains(VmoCloneFlags::SNAPSHOT_AT_LEAST_ON_WRITE)
                        && parent.can_unidirectional_clone())
                        || (options.contains(VmoCloneFlags::SNAPSHOT_MODIFIED)
                            && !parent.has_parent()
                            && parent.can_unidirectional_clone());
                    let child = if use_unidirectional {
                        parent.create_child_unidirectional(offset, child_size, resizable)?
                    } else {
                        parent.create_child(resizable, offset, child_size)?
                    };
                    child.set_parent_ref(&vmo);
                    Ok(child)
                } else {
                    Err(ZxError::BAD_STATE)
                }
            } else if vmo.is_slice_vmo() {
                // Fuchsia requires unidirectional clones for slices
                // (see VmObjectPaged::CreateClone: require_unidirection = is_slice()).
                //
                // The logic mirrors Fuchsia's CreateCloneLocked:
                //   require_bidirectional = (Full → true, Modified → !!parent_,
                //                           OnWrite → false)
                //   unidirectional = !require_bidirectional && can_unidirectional_clone_locked()
                //   if require_bidirectional && require_unidirectional → NOT_SUPPORTED
                //   if !unidirectional && require_unidirectional → NOT_SUPPORTED
                //
                // For SNAPSHOT (Full): require_bidirectional = true,
                //   require_unidirectional = true → conflict → NOT_SUPPORTED.
                //
                // For SNAPSHOT_MODIFIED (Modified): require_bidirectional = !!parent_
                //   (cow_pages parent). If parent has cow_pages parent →
                //   require_bidirectional = true → conflict → NOT_SUPPORTED.
                //   If no cow_pages parent → require_bidirectional = false →
                //   check can_unidirectional_clone.
                //
                // For SNAPSHOT_AT_LEAST_ON_WRITE (OnWrite): require_bidirectional = false.
                //   Check can_unidirectional_clone on the parent.
                if options.contains(VmoCloneFlags::SNAPSHOT) {
                    // Full snapshot requires bidirectional, but slices
                    // require unidirectional → conflict.
                    return Err(ZxError::NOT_SUPPORTED);
                }
                let parent = vmo.parent().ok_or(ZxError::BAD_STATE)?;
                let end = offset
                    .checked_add(child_size)
                    .ok_or(ZxError::OUT_OF_RANGE)?;
                if end > vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                let adjusted_offset = offset
                    .checked_add(vmo.parent_offset())
                    .ok_or(ZxError::OUT_OF_RANGE)?;

                if options.contains(VmoCloneFlags::SNAPSHOT_MODIFIED) {
                    // require_bidirectional = !!parent_ (cow_pages parent).
                    // The parent's cow_pages parent exists if it has_parent()
                    // at the VMObjectPaged level. Use has_parent() on the
                    // VmObject as a proxy for whether the cow_pages parent
                    // exists. If require_bidirectional → conflict with
                    // require_unidirectional → NOT_SUPPORTED.
                    if parent.has_parent() {
                        return Err(ZxError::NOT_SUPPORTED);
                    }
                    // require_bidirectional = false, try unidirectional.
                    if !parent.can_unidirectional_clone() {
                        return Err(ZxError::NOT_SUPPORTED);
                    }
                    let child = parent.create_child_unidirectional(
                        adjusted_offset,
                        child_size,
                        resizable,
                    )?;
                    child.set_parent_ref(&vmo);
                    Ok(child)
                } else {
                    // SNAPSHOT_AT_LEAST_ON_WRITE: require_bidirectional = false.
                    // Check can_unidirectional_clone on the parent.
                    if !parent.can_unidirectional_clone() {
                        return Err(ZxError::NOT_SUPPORTED);
                    }
                    let child = parent.create_child_unidirectional(
                        adjusted_offset,
                        child_size,
                        resizable,
                    )?;
                    child.set_parent_ref(&vmo);
                    Ok(child)
                }
            } else if options.contains(VmoCloneFlags::SNAPSHOT_MODIFIED)
                && !vmo.has_parent()
                && vmo.has_pager()
            {
                // SNAPSHOT_MODIFIED on a root pager VMO: unidirectional.
                vmo.create_child_unidirectional(offset, child_size, resizable)
            } else if options.contains(VmoCloneFlags::SNAPSHOT_AT_LEAST_ON_WRITE)
                && vmo.can_unidirectional_clone()
            {
                // SNAPSHOT_AT_LEAST_ON_WRITE on a VMO that supports
                // unidirectional cloning: create without hidden node.
                // Ref: vm_cow_pages.cc:1894 — unidirectional path via
                // FindParentAndRangeForCloneLocked + CloneChildLocked.
                vmo.create_child_unidirectional(offset, child_size, resizable)
            } else {
                vmo.create_child(resizable, offset, child_size)
            }
        }?;
        // Per zx_vmo_create_child: "The content size of the VMO will
        // be initialized to the given (unrounded) size." Userspace
        // relies on this — e.g. Fuchsia's userboot creates per-file
        // bootfs VMOs via create_child(SNAPSHOT_AT_LEAST_ON_WRITE,
        // offset, file_size), and component_manager's BootfsSvc
        // reads the content size back to know each file's length.
        // Without it the child reports content_size 0 and streams
        // over it see immediate EOF.
        //
        // Exceptions: REFERENCE children alias the parent entirely
        // (a snapshotted content size would go stale on parent
        // resize — operations must read through), and slices of
        // physical/contiguous VMOs keep content size 0 (their size
        // semantics are the slice bounds, not a stream length).
        let is_reference = options.contains(VmoCloneFlags::REFERENCE);
        let is_physical_slice =
            options.contains(VmoCloneFlags::SLICE) && (vmo.is_physical() || vmo.is_contiguous());
        if !is_reference && !is_physical_slice {
            child_vmo.set_content_size(size)?;
        }
        // Mark as immutable if SNAPSHOT + NO_WRITE.
        if no_write && options.contains(VmoCloneFlags::SNAPSHOT) {
            child_vmo.set_immutable();
        }
        // generate rights
        let mut child_rights = parent_rights;
        child_rights.insert(Rights::GET_PROPERTY | Rights::SET_PROPERTY);
        // Grant RESIZE only if the child is resizable.
        if resizable {
            child_rights.insert(Rights::RESIZE);
        } else {
            child_rights.remove(Rights::RESIZE);
        }
        if no_write {
            child_rights.remove(Rights::WRITE);
        } else if options.contains(VmoCloneFlags::REFERENCE) {
            // Reference children inherit parent rights.
        } else if options.contains(VmoCloneFlags::SNAPSHOT)
            || options.contains(VmoCloneFlags::SNAPSHOT_AT_LEAST_ON_WRITE)
            || options.contains(VmoCloneFlags::SNAPSHOT_MODIFIED)
        {
            child_rights.remove(Rights::EXECUTE);
            child_rights.insert(Rights::WRITE);
        };
        info!(
            "parent_rights: {:?} child_rights: {:?}",
            parent_rights, child_rights
        );
        out.write(proc.add_handle(Handle::new(child_vmo, child_rights)))?;
        Ok(())
    }

    /// Create a VM object referring to a specific contiguous range of physical memory.
    pub fn sys_vmo_create_physical(
        &self,
        resource: HandleValue,
        paddr: PhysAddr,
        size: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "vmo.create_physical: handle={:#x?}, paddr={:#x?}, size={:#x}, out={:#x?}",
            resource, paddr, size, out
        );
        self.enforce_basic_policy(PolicyCondition::NewVMO)?;
        let proc = self.thread.proc();
        let rsrc = proc.get_resource(resource)?;
        // Validate kind (MMIO) — ROOT bypasses this check.
        rsrc.validate(ResourceKind::MMIO)
            .map_err(|_| ZxError::ACCESS_DENIED)?;
        if size == 0 || !page_aligned(size) || !page_aligned(paddr.0) {
            return Err(ZxError::INVALID_ARGS);
        }
        if paddr.0.overflowing_add(size).1 {
            return Err(ZxError::INVALID_ARGS);
        }
        // For non-root resources, validate that [paddr, paddr+size) fits
        // within the page-rounded bounds of the resource. Fuchsia's kernel
        // rounds the resource range to page boundaries for VMO creation
        // (unlike sys_resource_create which uses strict byte-level checks).
        // ROOT and ranged-root resources bypass range checks entirely.
        if !rsrc.is_ranged_root(ResourceKind::MMIO) {
            let rsrc_base = rsrc.addr();
            let rsrc_size = rsrc.len();
            let rsrc_page_base = rsrc_base & !(PAGE_SIZE - 1);
            let rsrc_page_end = rsrc_base
                .saturating_add(rsrc_size)
                .saturating_add(PAGE_SIZE - 1)
                & !(PAGE_SIZE - 1);
            if paddr.0 < rsrc_page_base || paddr.0 + size > rsrc_page_end {
                return Err(ZxError::OUT_OF_RANGE);
            }
        }
        let vmo = VmObject::new_physical(paddr, size / PAGE_SIZE);
        let handle_value = proc.add_handle(Handle::new(vmo, Rights::DEFAULT_VMO | Rights::EXECUTE));
        out.write(handle_value)?;
        Ok(())
    }

    /// Create a VM object referring to a specific contiguous range of physical frame.
    pub fn sys_vmo_create_contiguous(
        &self,
        bti: HandleValue,
        size: usize,
        align_log2: u32,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "vmo.create_contiguous: handle={:#x?}, size={:#x?}, align={}, out={:#x?}",
            bti, size, align_log2, out
        );
        if size == 0 || !page_aligned(size) {
            return Err(ZxError::INVALID_ARGS);
        }
        let align_log2 = if align_log2 == 0 {
            PAGE_SIZE_LOG2
        } else {
            align_log2 as usize
        };
        if align_log2 < PAGE_SIZE_LOG2 || align_log2 >= 8 * core::mem::size_of::<usize>() {
            return Err(ZxError::INVALID_ARGS);
        }
        self.enforce_basic_policy(PolicyCondition::NewVMO)?;
        let proc = self.thread.proc();
        let _bti = proc.get_object_with_rights::<BusTransactionInitiator>(bti, Rights::MAP)?;
        let vmo = VmObject::new_contiguous(pages(size), align_log2)?;
        let handle_value = proc.add_handle(Handle::new(vmo, Rights::DEFAULT_VMO));
        out.write(handle_value)?;
        Ok(())
    }

    /// Resize a VMO object.
    pub fn sys_vmo_set_size(&self, handle_value: HandleValue, size: usize) -> ZxResult {
        let proc = self.thread.proc();
        let (vmo, rights) = proc.get_object_and_rights::<VmObject>(handle_value)?;
        // Check resizability FIRST — non-resizable VMOs always return
        // UNAVAILABLE regardless of handle rights.
        if !vmo.is_resizable() {
            return Err(ZxError::UNAVAILABLE);
        }
        // Then check rights — need both WRITE and RESIZE.
        if !rights.contains(Rights::WRITE | Rights::RESIZE) {
            return Err(ZxError::ACCESS_DENIED);
        }
        info!(
            "vmo.set_size: handle={:#x}, size={:#x}, current_size={:#x}",
            handle_value,
            size,
            vmo.len(),
        );
        vmo.set_len(size)?;
        // Fuchsia's SetSize sets content_size to the unrounded request.
        vmo.set_content_size(size)?;
        Ok(())
    }

    /// Get the stream content size of a VMO.
    pub fn sys_vmo_get_stream_size(
        &self,
        handle: HandleValue,
        mut size: UserOutPtr<usize>,
    ) -> ZxResult {
        info!("vmo.get_stream_size: handle={:#x}", handle);
        let proc = self.thread.proc();
        let vmo = proc.get_object::<VmObject>(handle)?;
        size.write(vmo.content_size())?;
        Ok(())
    }

    /// Set the stream content size of a VMO.
    pub fn sys_vmo_set_stream_size(&self, handle: HandleValue, size: usize) -> ZxResult {
        info!(
            "vmo.set_stream_size: handle={:#x}, size={:#x}",
            handle, size
        );
        let proc = self.thread.proc();
        let vmo = proc.get_object_with_rights::<VmObject>(handle, Rights::WRITE)?;
        // Physical and contiguous VMOs don't support stream size.
        if !vmo.is_paged() || vmo.is_contiguous() {
            return Err(ZxError::NOT_SUPPORTED);
        }
        if size > vmo.len() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Zero [min(new, old), max(round_up_page(new), old)) — the union
        // of Fuchsia's tracked zero at the new-size page boundary and its
        // "untracked" zero of the rest, clamped to the old stream size.
        //
        // Clamping to the old stream size (not to vmo.len()) matters: for
        // an unbounded stream VMO vmo.len() is the enormous maximum size,
        // so zeroing to the end of the VMO walked hundreds of thousands of
        // pages and exhausted the heap (StreamTestCase.WriteShrinkRace/
        // ReadShrinkRace wedged inside the buddy allocator). The old
        // stream size bounds the range and matches
        // `VmoTestCase.ZeroRangeOnSetStreamSize`.
        let old_size = vmo.content_size();
        if size != old_size {
            let zero_start = size.min(old_size);
            let aligned_end = size
                .checked_add(PAGE_SIZE - 1)
                .ok_or(ZxError::OUT_OF_RANGE)?
                & !(PAGE_SIZE - 1);
            let zero_end = aligned_end.max(old_size).min(vmo.len());
            if zero_end > zero_start {
                vmo.zero(zero_start, zero_end - zero_start)?;
            }
            // For pager-backed VMOs with dirty tracking, update
            // dirty state when stream_size changes:
            // - Increase: [old_pages, new_pages) transitions from
            //   UNTRACKED → ZERO_DIRTY (newly tracked dirty zeros).
            // - Decrease: [new_pages, old_pages) transitions to
            //   UNTRACKED (absorbed back). Committed pages in this
            //   range are decommitted.
            // Matches Fuchsia where set_stream_size affects dirty
            // tracking on any pager-backed VMO, not just unbounded.
            if vmo.has_pager() || vmo.is_unbounded() {
                vmo.update_stream_size_dirty_tracking(old_size, size);
            }
            // Setting stream size on a pager-backed VMO modifies it.
            // Fuchsia sets the modified flag whenever stream_size
            // changes, regardless of the UNBOUNDED flag.
            if vmo.is_pager_backed() || vmo.is_in_pager_tree() {
                vmo.set_modified();
            }
        }
        vmo.set_content_size(size)
    }

    /// Perform an operation on a range of a VMO.
    ///
    /// Performs cache and memory operations against pages held by the VMO.
    /// Async wrapper for sys_vmo_op_range that demand-pages pager-backed
    /// VMOs on COMMIT. Other ops delegate to the sync version.
    pub async fn sys_vmo_op_range_async(
        &self,
        handle_value: HandleValue,
        op: u32,
        offset: usize,
        len: usize,
        buffer: UserOutPtr<u8>,
        buffer_size: usize,
    ) -> ZxResult {
        // ZX_VMO_OP_ZERO = 10: partial-page zeros on pager-backed VMOs
        // need demand-paging (read the page first, then zero in-place).
        // Also needs TRAP_DIRTY handling for pinned pages.
        if op == 10 {
            let proc = self.thread.proc();
            if let Ok(vmo) = proc.get_object::<VmObject>(handle_value) {
                if vmo.is_pager_backed() || vmo.is_in_pager_tree() {
                    // Pre-flight: demand-page partial-page boundaries.
                    self.preflight_zero_pager(&vmo, offset, len).await?;
                    // TRAP_DIRTY: pinned pages can't be decommitted by
                    // zero(), so they'll be zeroed in place (a "write").
                    // Request dirty for pinned clean pages before zero()
                    // writes to them. Non-pinned pages are decommitted
                    // by zero() (no write → no dirty request needed).
                    if vmo.is_trap_dirty() && vmo.has_pager() {
                        use zircon_object::vm::PAGE_SIZE;
                        let start_page = offset / PAGE_SIZE;
                        let end_page = (offset + len).div_ceil(PAGE_SIZE);
                        for pg in start_page..end_page {
                            if vmo.is_page_pinned(pg)
                                && vmo.committed_pages_in_range(pg, pg + 1) > 0
                                && !vmo.is_page_dirty(pg)
                            {
                                self.predirty_trap_dirty_pages_partial(
                                    &vmo,
                                    pg * PAGE_SIZE,
                                    PAGE_SIZE,
                                )
                                .await?;
                            }
                        }
                    }
                }
            }
        }
        // ZX_VMO_OP_COMMIT = 1, ZX_VMO_OP_PREFETCH = 14, ZX_VMO_OP_ALWAYS_NEED = 13
        // All trigger demand-paging for pager-backed VMOs (and clones).
        if op == 1 || op == 14 || op == 13 {
            let proc = self.thread.proc();
            let is_pager = proc
                .get_object::<VmObject>(handle_value)
                .is_ok_and(|v| v.is_pager_backed() || v.is_in_pager_tree());
            if is_pager {
                let (vmo, rights) = proc.get_object_and_rights::<VmObject>(handle_value)?;
                // COMMIT requires WRITE; PREFETCH/ALWAYS_NEED only require READ.
                let required = if op == 1 { Rights::WRITE } else { Rights::READ };
                if !rights.contains(required) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                if offset.checked_add(len).is_none() || offset + len > vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }

                // For clones, route requests to the root pager VMO
                // with proper offset translation.
                let (pager_vmo, clone_to_root_off) = if vmo.is_pager_backed() {
                    (vmo.clone(), 0usize)
                } else {
                    match vmo.find_root_pager_vmo_with_offset() {
                        Some((root, off)) => (root, off),
                        None => (vmo.clone(), 0),
                    }
                };
                let root_page_off = clone_to_root_off / PAGE_SIZE;
                let start = offset & !(PAGE_SIZE - 1);
                let end = (offset + len + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
                let start_page = start / PAGE_SIZE;
                let end_page = end / PAGE_SIZE;
                // Send separate requests per consecutive uncommitted run,
                // then wait page-by-page. Fuchsia splits requests around
                // already-committed pages.
                {
                    use zircon_object::task::ThreadState;
                    let mut p = start_page;
                    let mut commit_retries = 0;
                    let mut any_page_committed = false;
                    while p < end_page {
                        let rp = p + root_page_off;
                        if rp >= pager_vmo.len() / PAGE_SIZE {
                            break;
                        }
                        // Skip committed pages and zero-marker pages.
                        if pager_vmo.committed_pages_in_range(rp, rp + 1) > 0
                            || pager_vmo.has_zero_marker(rp)
                        {
                            p += 1;
                            continue;
                        }
                        // Pages with pending waiters (from overlapping
                        // commits): join the outstanding request as an
                        // overlap waiter and block until supplied.
                        // Matches Fuchsia where overlapping commits
                        // absorb into existing page requests.
                        if pager_vmo.has_page_waiter(rp) {
                            let future = pager_vmo.wait_for_page(rp * PAGE_SIZE);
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
                                Ok(()) => {
                                    any_page_committed = true;
                                }
                                Err(ZxError::STOP) => return Err(ZxError::STOP),
                                Err(ZxError::OUT_OF_RANGE) => {}
                                Err(ZxError::BAD_STATE) => return Err(ZxError::BAD_STATE),
                                // Pager errors (IO, etc.) from OP_FAIL
                                // must propagate to the overlapping
                                // commit. Without this, the thread
                                // ignores the failure and sends a new
                                // request for the next page, violating
                                // the invariant that FailPages terminates
                                // all concurrent commits.
                                Err(e) => return Err(e),
                            }
                            p += 1;
                            continue;
                        }
                        let run_start = p;
                        while p < end_page {
                            let rp2 = p + root_page_off;
                            if rp2 >= pager_vmo.len() / PAGE_SIZE
                                || pager_vmo.committed_pages_in_range(rp2, rp2 + 1) > 0
                                || pager_vmo.has_zero_marker(rp2)
                                || pager_vmo.has_page_waiter(rp2)
                            {
                                break;
                            }
                            p += 1;
                        }
                        let req_off = (run_start + root_page_off) * PAGE_SIZE;
                        let req_len = (p - run_start) * PAGE_SIZE;
                        match pager_vmo.request_pages(req_off, req_len) {
                            Ok(()) | Err(ZxError::SHOULD_WAIT) => {
                                for pg in run_start..p {
                                    let rpg = pg + root_page_off;
                                    if rpg >= pager_vmo.len() / PAGE_SIZE {
                                        break;
                                    }
                                    loop {
                                        if pager_vmo.committed_pages_in_range(rpg, rpg + 1) > 0 {
                                            any_page_committed = true;
                                            break;
                                        }
                                        if let Some(err) = pager_vmo.get_failed_page(rpg) {
                                            // OUT_OF_RANGE from resize:
                                            // the page was truncated away.
                                            // Break out and let the trim
                                            // logic handle it (same as
                                            // wait_for_page OUT_OF_RANGE).
                                            if err == ZxError::OUT_OF_RANGE {
                                                break;
                                            }
                                            // Other failures: only retry
                                            // if at least one prior page
                                            // was committed (partial
                                            // success). If ALL pages
                                            // failed, return error.
                                            if !any_page_committed || commit_retries >= 1 {
                                                return Err(err);
                                            }
                                            commit_retries += 1;
                                            pager_vmo.clear_failed_page(rpg);
                                            p = pg;
                                            break;
                                        }
                                        let future = pager_vmo.wait_for_page(rpg * PAGE_SIZE);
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
                                            Ok(()) => {
                                                any_page_committed = true;
                                                break;
                                            }
                                            Err(ZxError::STOP) => return Err(ZxError::STOP),
                                            Err(ZxError::OUT_OF_RANGE) => break,
                                            Err(ZxError::BAD_STATE) => {
                                                return Err(ZxError::BAD_STATE)
                                            }
                                            Err(ZxError::SHOULD_WAIT) => {
                                                let _ = pager_vmo
                                                    .request_pages(rpg * PAGE_SIZE, PAGE_SIZE);
                                                continue;
                                            }
                                            Err(ZxError::CANCELED) => {
                                                self.thread.wait_for_resume().await;
                                                if self.thread.state() == ThreadState::Dying {
                                                    return Err(ZxError::STOP);
                                                }
                                                if pager_vmo.committed_pages_in_range(rpg, rpg + 1)
                                                    > 0
                                                {
                                                    break;
                                                }
                                                pager_vmo.cancel_outstanding_requests_in_range(
                                                    rpg * PAGE_SIZE,
                                                    PAGE_SIZE,
                                                );
                                                let _ = pager_vmo
                                                    .request_pages(rpg * PAGE_SIZE, PAGE_SIZE);
                                                continue;
                                            }
                                            Err(e) => {
                                                if !any_page_committed || commit_retries >= 1 {
                                                    return Err(e);
                                                }
                                                commit_retries += 1;
                                                pager_vmo.clear_failed_page(rpg);
                                                p = pg; // reset to failing page
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                // For COMMIT (op=1), COW-fork pages into the clone's
                // local frames. PREFETCH/ALWAYS_NEED only ensure pages
                // are in the root — they don't create private copies.
                if op == 1 {
                    // For TRAP_DIRTY VMOs with zero-marker pages:
                    // COMMIT on zero intervals generates DIRTY requests.
                    // Fuchsia's TargetZeroContentSupplyDirty returns true
                    // for zero intervals on dirty-tracked VMOs — allocating
                    // them (even for read) creates new dirty pages that
                    // the pager must approve.
                    if pager_vmo.is_trap_dirty() && pager_vmo.has_pager() {
                        // Re-check VMO size — the VMO may have been
                        // resized while waiting for pages above.
                        let dirty_end = end_page.min(vmo.len() / PAGE_SIZE);
                        for pg in start_page..dirty_end {
                            // Use root_page_off (already computed above)
                            // which includes clone-to-root translation,
                            // not just slice offset.
                            let root_pg = pg + root_page_off;
                            if root_pg >= pager_vmo.len() / PAGE_SIZE {
                                break;
                            }
                            // Zero INTERVAL pages (from resize, state
                            // ZERO_DIRTY) need a DIRTY request on commit.
                            // Clean zero markers (from supply) do NOT.
                            // Matches Fuchsia's TargetZeroContentSupplyDirty
                            // which returns true for intervals but false
                            // for markers.
                            if pager_vmo.has_zero_marker(root_pg)
                                && pager_vmo.is_page_zero_dirty(root_pg)
                            {
                                let pg_off = root_pg * PAGE_SIZE;
                                match pager_vmo.request_dirty(pg_off, PAGE_SIZE) {
                                    Err(ZxError::SHOULD_WAIT) => {}
                                    Err(ZxError::NOT_FOUND) => {
                                        return Err(ZxError::BAD_STATE);
                                    }
                                    Err(e) => return Err(e),
                                    Ok(()) => {}
                                }
                                let future = pager_vmo.wait_for_dirty(pg_off);
                                futures::pin_mut!(future);
                                self.thread.set_blocking_state(
                                    zircon_object::task::ThreadState::BlockedPager,
                                );
                                self.thread
                                    .blocking_run::<_, (), _>(
                                        future,
                                        zircon_object::task::ThreadState::BlockedPager,
                                        core::time::Duration::from_nanos(u64::MAX),
                                        None,
                                    )
                                    .await?;
                            }
                        }
                    }
                    // Re-check VMO size after the pager loop — the VMO
                    // may have been resized while we were waiting for
                    // pages. Trim the commit range to the current size,
                    // matching Fuchsia's TrimRange in CommitRangeInternal.
                    let page_mask = PAGE_SIZE - 1;
                    let aligned_offset = offset & !page_mask;
                    let current_len = vmo.len();
                    let aligned_end = (offset + len + page_mask) & !page_mask;
                    let clamped_end = aligned_end.min(current_len);
                    if clamped_end > aligned_offset {
                        vmo.commit(aligned_offset, clamped_end - aligned_offset)?;
                    }
                }
                return Ok(());
            }
        }
        self.sys_vmo_op_range(handle_value, op, offset, len, buffer, buffer_size)
    }

    pub fn sys_vmo_op_range(
        &self,
        handle_value: HandleValue,
        op: u32,
        offset: usize,
        len: usize,
        _buffer: UserOutPtr<u8>,
        _buffer_size: usize,
    ) -> ZxResult {
        info!(
            "vmo.op_range: handle={:#x}, op={:#X}, offset={:#x}, len={:#x}, buffer_size={:#x}",
            handle_value, op, offset, len, _buffer_size,
        );
        let op = VmoOpType::try_from(op).or(Err(ZxError::INVALID_ARGS))?;
        let proc = self.thread.proc();
        let (vmo, rights) = proc.get_object_and_rights::<VmObject>(handle_value)?;
        // ALWAYS_NEED/DONT_NEED: silently succeed for non-pager VMOs
        // without checking range, matching Fuchsia's HintRange which
        // returns ZX_OK immediately when can_root_source_evict() is
        // false. Must be checked before the general range check below.
        if matches!(op, VmoOpType::AlwaysNeed | VmoOpType::DontNeed)
            && !vmo.is_pager_backed()
            && !vmo.is_in_pager_tree()
        {
            return Ok(());
        }
        // Check for offset+len overflow or beyond VMO size.
        if offset.checked_add(len).is_none() || offset + len > vmo.len() {
            return Err(ZxError::OUT_OF_RANGE);
        }
        match op {
            VmoOpType::Commit => {
                if !rights.contains(Rights::WRITE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                // Fuchsia rounds commit range to page boundaries.
                let page_mask = PAGE_SIZE - 1;
                let aligned_offset = offset & !page_mask;
                let aligned_end = (offset + len + page_mask) & !page_mask;
                let aligned_len = aligned_end - aligned_offset;
                vmo.commit(aligned_offset, aligned_len)?;
                Ok(())
            }
            VmoOpType::Decommit => {
                if !rights.contains(Rights::WRITE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                if !page_aligned(offset) || !page_aligned(len) {
                    return Err(ZxError::INVALID_ARGS);
                }
                vmo.decommit(offset, len)
            }
            VmoOpType::Zero => {
                if !rights.contains(Rights::WRITE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                // Resolve the pager VMO and page range before zeroing
                // so we can snapshot which pages already had zero
                // markers (those are true no-ops for dirty tracking).
                let pager_vmo = if vmo.has_pager() {
                    Some(vmo.clone())
                } else if vmo.is_slice_vmo() {
                    vmo.find_root_pager_vmo()
                } else {
                    None
                };
                let parent_offset = offset + vmo.get_slice_offset();
                let start_page = parent_offset / PAGE_SIZE;
                let end_page = (parent_offset + len).div_ceil(PAGE_SIZE);
                // Snapshot which pages had zero markers BEFORE zero().
                // Only these are true no-ops (already zero content).
                let pre_zero_markers: alloc::vec::Vec<bool> = if let Some(pv) = &pager_vmo {
                    (start_page..end_page)
                        .map(|pg| {
                            pv.has_zero_marker(pg)
                                && pv.committed_pages_in_range(pg, pg + 1) == 0
                                && pv.get_page_dirty_state(pg) == Some(PAGE_CLEAN)
                        })
                        .collect()
                } else {
                    alloc::vec::Vec::new()
                };

                let result = vmo.zero(offset, len);
                // OP_ZERO on pager-backed VMOs with unsupplied pages
                // inserts zero markers. Wake any threads blocked in
                // wait_for_page for those pages — the zero marker
                // acts as a "supply of zeros".
                if result.is_ok() {
                    let wake_vmo = if vmo.has_pager() || vmo.was_pager_backed() {
                        Some(vmo.clone())
                    } else if vmo.is_slice_vmo() {
                        vmo.find_root_pager_vmo()
                    } else {
                        None
                    };
                    if let Some(wv) = &wake_vmo {
                        wv.complete_pager_requests(parent_offset, len);
                    }
                }
                // OP_ZERO sets modified and marks pages dirty on the
                // pager-backed VMO (which may be the parent of a slice).
                // Only skip pages that had a clean zero marker BEFORE
                // the zero operation — those were already zero content.
                if result.is_ok() {
                    if let Some(pv) = pager_vmo {
                        let mut any_changed = false;
                        if !pv.is_trap_dirty() {
                            for (i, pg) in (start_page..end_page).enumerate() {
                                if i < pre_zero_markers.len() && pre_zero_markers[i] {
                                    continue; // was already a clean zero — no-op
                                }
                                pv.auto_mark_dirty(pg);
                                any_changed = true;
                            }
                        } else {
                            // TRAP_DIRTY: mark only changed pages as
                            // zero-dirty, not the entire range.
                            for (i, pg) in (start_page..end_page).enumerate() {
                                if i < pre_zero_markers.len() && pre_zero_markers[i] {
                                    continue;
                                }
                                pv.mark_pages_zero_dirty(pg, pg + 1);
                                any_changed = true;
                            }
                        }
                        if any_changed {
                            pv.set_modified();
                        }
                    }
                }
                result
            }
            VmoOpType::Lock | VmoOpType::TryLock => {
                if !vmo.is_discardable() {
                    return Err(ZxError::NOT_SUPPORTED);
                }
                if !rights.intersects(Rights::READ | Rights::WRITE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                // Lock/Unlock must cover the entire VMO.
                if offset != 0 || len != vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                if matches!(op, VmoOpType::Lock) && (_buffer_size < 32 || _buffer.is_null()) {
                    return Err(ZxError::INVALID_ARGS);
                }
                let is_try = matches!(op, VmoOpType::TryLock);
                vmo.lock_discardable_ext(is_try)?;
                // Write zx_vmo_lock_state_t to buffer (LOCK only, not TRY_LOCK):
                if matches!(op, VmoOpType::Lock) {
                    let mut buf = _buffer;
                    let mut state = [0u8; 32];
                    state[0..8].copy_from_slice(&(offset as u64).to_le_bytes());
                    state[8..16].copy_from_slice(&(len as u64).to_le_bytes());
                    if let Err(e) = buf.write_array(&state) {
                        // Undo the lock if the output write fails.
                        let _ = vmo.unlock_discardable();
                        return Err(e.into());
                    }
                }
                Ok(())
            }
            VmoOpType::Unlock => {
                if !vmo.is_discardable() {
                    return Err(ZxError::NOT_SUPPORTED);
                }
                if !rights.intersects(Rights::READ | Rights::WRITE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                // Unlock must cover the entire VMO.
                if offset != 0 || len != vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                vmo.unlock_discardable()
            }
            VmoOpType::CacheSync | VmoOpType::CacheClean | VmoOpType::CacheCleanInvalidate => {
                // Physical VMOs do not support kernel-managed cache ops.
                if vmo.is_physical() {
                    return Err(ZxError::NOT_SUPPORTED);
                }
                if !rights.contains(Rights::READ) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                if len == 0 {
                    return Err(ZxError::INVALID_ARGS);
                }
                if offset.checked_add(len).is_none() || offset + len > vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                Ok(())
            }
            VmoOpType::CacheInvalidate => {
                if vmo.is_physical() {
                    return Err(ZxError::NOT_SUPPORTED);
                }
                if !rights.contains(Rights::WRITE) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                if len == 0 {
                    return Err(ZxError::INVALID_ARGS);
                }
                if offset.checked_add(len).is_none() || offset + len > vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                Ok(())
            }
            VmoOpType::AlwaysNeed | VmoOpType::DontNeed => {
                // Hinting operations. Silently ignore for non-pager-backed
                // VMOs, matching Fuchsia's HintRange which returns ZX_OK
                // immediately when can_root_source_evict() is false. Hints
                // are best-effort and the kernel is free to ignore them.
                if !vmo.is_pager_backed() && !vmo.is_in_pager_tree() {
                    return Ok(());
                }
                if !rights.contains(Rights::READ) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                let end = offset.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
                if end > vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                // No-op: we don't implement eviction hints for pager VMOs
                // either, but we validate the range.
                Ok(())
            }
            VmoOpType::Prefetch => {
                // Prefetch: commit pages eagerly. For pager-backed VMOs
                // this triggers demand-paging via the async path in
                // sys_vmo_op_range_async (same as COMMIT).
                // For non-pager VMOs, commit pages synchronously.
                if !rights.contains(Rights::READ) {
                    return Err(ZxError::ACCESS_DENIED);
                }
                let end = offset.checked_add(len).ok_or(ZxError::OUT_OF_RANGE)?;
                if end > vmo.len() {
                    return Err(ZxError::OUT_OF_RANGE);
                }
                vmo.commit(offset, len)?;
                Ok(())
            }
        }
    }

    /// Set the caching policy for pages held by a VMO.
    pub fn sys_vmo_cache_policy(&self, handle_value: HandleValue, policy: u32) -> ZxResult {
        let proc = self.thread.proc();
        let vmo = proc.get_object_with_rights::<VmObject>(handle_value, Rights::MAP)?;
        let policy = CachePolicy::try_from(policy).or(Err(ZxError::INVALID_ARGS))?;
        (*vmo).set_cache_policy(policy)
    }

    /// Transfer data (pages) between two VMOs.
    ///
    /// Moves physical pages from `src_vmo` to `dst_vmo` (zero-copy transfer).
    /// Both offset values and the length must be page-aligned.
    /// `options` must be 0.
    pub fn sys_vmo_transfer_data(
        &self,
        dst_vmo: HandleValue,
        options: u32,
        offset: u64,
        length: u64,
        src_vmo: HandleValue,
        src_offset: u64,
    ) -> ZxResult {
        info!(
            "vmo.transfer_data: dst={:#x}, options={}, offset={:#x}, len={:#x}, src={:#x}, src_off={:#x}",
            dst_vmo, options, offset, length, src_vmo, src_offset
        );
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        // All offsets/length must be page-aligned.
        if !page_aligned(offset as usize)
            || !page_aligned(length as usize)
            || !page_aligned(src_offset as usize)
        {
            return Err(ZxError::INVALID_ARGS);
        }
        if length == 0 {
            return Ok(());
        }
        let proc = self.thread.proc();
        let dst = proc.get_object_with_rights::<VmObject>(dst_vmo, Rights::WRITE)?;
        // Source needs both READ and WRITE (pages are moved, not copied).
        let src = proc.get_object_with_rights::<VmObject>(src_vmo, Rights::READ | Rights::WRITE)?;
        // Range validation.
        if offset as usize + length as usize > dst.len()
            || src_offset as usize + length as usize > src.len()
        {
            return Err(ZxError::OUT_OF_RANGE);
        }
        // Physical, contiguous, and pager-backed VMOs cannot participate
        // in transfer_data.
        if src.is_physical()
            || dst.is_physical()
            || src.is_contiguous()
            || dst.is_contiguous()
            || src.is_pager_backed()
            || dst.is_pager_backed()
        {
            return Err(ZxError::NOT_SUPPORTED);
        }
        // Reject pinned pages in either transfer range.
        if src.has_pinned_pages(src_offset as usize, length as usize)
            || dst.has_pinned_pages(offset as usize, length as usize)
        {
            return Err(ZxError::BAD_STATE);
        }

        // Transfer data page-by-page via read/write.
        // Known limitations (follow-up work):
        // - Not zero-copy (copies through a kernel buffer)
        // - Source decommit fails on child VMOs (ignored below)
        // - No pin-count check (pinned pages should return BAD_STATE;
        //   requires adding a VMObjectTrait::is_pinned_in_range method)
        // - Aliasing via slice/reference children is not detected:
        //   Arc::ptr_eq only catches the exact same VmObject, not
        //   slice/reference children that share underlying pages.
        //   A complete fix needs VmObject::root_vmo_id() comparison.
        let same_vmo = Arc::ptr_eq(&src, &dst);
        if same_vmo {
            // Same-VMO transfer: read all source data first, then write
            // to the destination and decommit. This handles overlapping
            // ranges correctly.
            let len = length as usize;
            let mut buf = {
                let mut v = alloc::vec::Vec::new();
                v.try_reserve(len).map_err(|_| ZxError::INVALID_ARGS)?;
                v.resize(len, 0u8);
                v
            };
            src.read(src_offset as usize, &mut buf)?;
            dst.write(offset as usize, &buf)?;
            // Decommit source pages. For same-VMO, only decommit pages
            // that don't overlap with the destination range.
            let s_start = src_offset as usize;
            let s_end = s_start + len;
            let d_start = offset as usize;
            let d_end = d_start + len;
            // Non-overlapping part before destination range.
            if s_start < d_start {
                let _ = src.decommit(s_start, core::cmp::min(d_start, s_end) - s_start);
            }
            // Non-overlapping part after destination range.
            if s_end > d_end {
                let decommit_start = core::cmp::max(d_end, s_start);
                let _ = src.decommit(decommit_start, s_end - decommit_start);
            }
        } else {
            let mut buf = vec![0u8; PAGE_SIZE];
            let mut remaining = length as usize;
            let mut s_off = src_offset as usize;
            let mut d_off = offset as usize;
            while remaining > 0 {
                let chunk = core::cmp::min(remaining, PAGE_SIZE);
                src.read(s_off, &mut buf[..chunk])?;
                dst.write(d_off, &buf[..chunk])?;
                // Release the source page. Decommit frees the physical
                // frame for root VMOs. For COW children, decommit may
                // succeed but the page is still readable from the parent
                // chain. Zero the range to ensure the source reads as
                // zeros after transfer, matching Fuchsia's "move" semantics.
                // Decommit may fail for COW children (can't free
                // parent pages). That's expected — zero below
                // ensures the source reads as zeros regardless.
                let _ = src.decommit(s_off, chunk);
                src.zero(s_off, chunk)?;
                s_off += chunk;
                d_off += chunk;
                remaining -= chunk;
            }
        }
        Ok(())
    }
}

bitflags! {
    struct VmoCloneFlags: u32 {
        #[allow(clippy::identity_op)]
        const SNAPSHOT                   = 1 << 0;
        const RESIZABLE                  = 1 << 2;
        const SLICE                      = 1 << 3;
        const SNAPSHOT_AT_LEAST_ON_WRITE = 1 << 4;
        const NO_WRITE                   = 1 << 5;
        const REFERENCE                  = 1 << 6;
        const SNAPSHOT_MODIFIED          = 1 << 7;
    }
}

numeric_enum! {
    #[repr(u32)]
    /// VMO Opcodes (for vmo_op_range)
    pub enum VmoOpType {
        Commit = 1,
        Decommit = 2,
        Lock = 3,
        Unlock = 4,
        CacheSync = 6,
        CacheInvalidate = 7,
        CacheClean = 8,
        CacheCleanInvalidate = 9,
        Zero = 10,
        TryLock = 11,
        DontNeed = 12,
        AlwaysNeed = 13,
        Prefetch = 14,
    }
}
