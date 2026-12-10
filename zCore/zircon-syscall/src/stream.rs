use {super::*, bitflags::bitflags, zircon_object::vm::*};

impl Syscall<'_> {
    /// Create a stream from a VMO.    
    ///   
    /// Stream for reads and writes the data in an underlying VMO.  
    pub fn sys_stream_create(
        &self,
        options: u32,
        vmo_handle: HandleValue,
        seek: usize,
        mut out: UserOutPtr<HandleValue>,
    ) -> ZxResult {
        info!(
            "stream.create: options={:#x?}, vmo_handle={:#x?}, seek={:#x?}",
            options, vmo_handle, seek
        );
        bitflags! {
            struct CreateOptions: u32 {
                #[allow(clippy::identity_op)]
                const MODE_READ     = 1 << 0;
                const MODE_WRITE    = 1 << 1;
                const MODE_APPEND   = 1 << 2;
            }
        }
        let options = CreateOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        let mut rights = Rights::DEFAULT_STREAM;
        let mut vmo_rights = Rights::empty();
        if options.contains(CreateOptions::MODE_READ) {
            rights |= Rights::READ;
            vmo_rights |= Rights::READ;
        }
        if options.contains(CreateOptions::MODE_WRITE) {
            rights |= Rights::WRITE;
            vmo_rights |= Rights::WRITE;
        }
        if options.contains(CreateOptions::MODE_APPEND) {
            // APPEND requires the VMO to be writable but does not grant
            // the WRITE right on the stream handle unless MODE_WRITE is
            // also specified.
            vmo_rights |= Rights::WRITE;
        }
        let proc = self.thread.proc();
        let vmo = proc.get_object_with_rights::<VmObject>(vmo_handle, vmo_rights)?;
        // Fuchsia rejects contiguous and physical VMOs for streams.
        if !vmo.is_paged() || vmo.is_contiguous() {
            return Err(ZxError::WRONG_TYPE);
        }
        let stream = Stream::create(vmo, seek, options.bits());
        let handle = proc.add_handle(Handle::new(stream, rights));
        out.write(handle)?;
        Ok(())
    }

    /// Write data to a stream at the current seek offset.   
    pub async fn sys_stream_writev(
        &self,
        handle_value: HandleValue,
        options: u32,
        vector: UserInPtr<IoVecIn>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.write: stream={:#x?}, options={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, vector, vector_size,
        );
        bitflags! {
            struct WriteOptions: u32 {
                const APPEND = 1;
            }
        }
        let data = vector.read_iovecs(vector_size)?;
        let options = WriteOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?;
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::WRITE)?;
        let append = options.contains(WriteOptions::APPEND);
        let vmo_len = stream.vmo_len();
        let mut actual_count = 0;
        for io_vec in data.iter() {
            let capacity = io_vec.len();
            // Check write feasibility before copying user data.
            // Error priority depends on effective write mode:
            // - Append: OUT_OF_RANGE first (no room), then FILE_BIG
            // - Regular: FILE_BIG first (overflow), then OUT_OF_RANGE
            let effective_append = stream.is_append(append);
            let offset = stream.write_offset(append);
            let remaining = vmo_len.saturating_sub(offset);
            if effective_append {
                if remaining == 0 && capacity > 0 {
                    if actual_count > 0 {
                        break;
                    }
                    return Err(ZxError::OUT_OF_RANGE);
                }
                if capacity as u64 > i64::MAX as u64 {
                    if actual_count > 0 {
                        break;
                    }
                    return Err(ZxError::FILE_BIG);
                }
            } else {
                if capacity as u64 > i64::MAX as u64 {
                    if actual_count > 0 {
                        break;
                    }
                    return Err(ZxError::FILE_BIG);
                }
                if remaining == 0 && capacity > 0 {
                    if actual_count > 0 {
                        break;
                    }
                    return Err(ZxError::OUT_OF_RANGE);
                }
            }
            // Cap read to VMO size to avoid unbounded allocation.
            let read_len = capacity.min(vmo_len);
            let buf = io_vec.read_bytes(read_len).map_err(|_| {
                // A page fault during user buffer copy means the
                // address wasn't found. Fuchsia returns NOT_FOUND.
                ZxError::NOT_FOUND
            })?;
            // For pager-backed VMOs with TRAP_DIRTY, write data in
            // batches matching the dirty request granularity. This
            // ensures content_size advances between batches (matching
            // Fuchsia's ReadWriteInternal progress callback) and
            // supports partial writes when the pager fails a page.
            let write_off = stream.write_offset(append);
            let write_len = buf.len().min(vmo_len.saturating_sub(write_off));
            if write_len > 0 && stream.vmo().is_trap_dirty() {
                self.prefault_pager_write_pages(stream.vmo(), write_off, write_len)
                    .await?;
                let written = self
                    .stream_write_trap_dirty(&stream, &buf[..write_len], write_off, append)
                    .await?;
                actual_count += written;
            } else {
                if write_len > 0 {
                    self.prefault_pager_write_pages(stream.vmo(), write_off, write_len)
                        .await?;
                }
                actual_count += stream.write(&buf, append)?;
            }
        }
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Write data to a stream at the given offset.   
    pub async fn sys_stream_writev_at(
        &self,
        handle_value: HandleValue,
        options: u32,
        mut offset: usize,
        vector: UserInPtr<IoVecIn>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.write_at: stream={:#x?}, options={:#x?}, offset={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, offset, vector, vector_size,
        );
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let data = vector.read_iovecs(vector_size)?;
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::WRITE)?;
        let vmo_len = stream.vmo_len();
        let mut actual_count = 0;
        for io_vec in data.iter() {
            let capacity = io_vec.len();
            // FILE_BIG first (non-append write), then OUT_OF_RANGE.
            if capacity as u64 > i64::MAX as u64 {
                if actual_count > 0 {
                    break;
                }
                return Err(ZxError::FILE_BIG);
            }
            let remaining = vmo_len.saturating_sub(offset);
            if remaining == 0 && capacity > 0 {
                if actual_count > 0 {
                    break;
                }
                return Err(ZxError::OUT_OF_RANGE);
            }
            let read_len = capacity.min(vmo_len);
            let buf = io_vec
                .read_bytes(read_len)
                .map_err(|_| ZxError::NOT_FOUND)?;
            let write_len = buf.len().min(vmo_len.saturating_sub(offset));
            if write_len > 0 && stream.vmo().is_trap_dirty() {
                self.prefault_pager_write_pages(stream.vmo(), offset, write_len)
                    .await?;
                let written = self
                    .stream_write_trap_dirty(&stream, &buf[..write_len], offset, false)
                    .await?;
                actual_count += written;
                offset += written;
            } else {
                if write_len > 0 {
                    self.prefault_pager_write_pages(stream.vmo(), offset, write_len)
                        .await?;
                }
                let written = stream.write_at(&buf, offset)?;
                actual_count += written;
                offset += written;
            }
        }
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Read data from a stream at the current seek offset.   
    pub async fn sys_stream_readv(
        &self,
        handle_value: HandleValue,
        options: u32,
        vector: UserInPtr<IoVecOut>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.read: stream={:#x?}, options={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, vector, vector_size,
        );
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let data = vector.read_iovecs(vector_size)?;
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::READ)?;
        // Demand-page the range this read will consume. The stream read
        // path is synchronous, so an unsupplied pager page would surface
        // as SHOULD_WAIT (mapped to EOF by Stream::read_at) instead of
        // being waited for.
        let info = stream.get_info();
        let seek = info.seek as usize;
        let total: usize = data.iter().map(|v| v.len()).sum();
        // readv reads from the stream's current seek position.
        let to_read = total.min((info.content_size as usize).saturating_sub(seek));
        // A concurrent set_size may shrink the VMO between computing
        // this range and demanding it: OUT_OF_RANGE from the pager
        // means the pages are gone, which for a STREAM read is
        // end-of-stream, not an error (StreamTestCase.ReadShrinkRace).
        // Proceed — the read below observes the shrunk VMO and
        // reports EOF via Stream::read_at's OUT_OF_RANGE mapping.
        match self
            .pager_ensure_range(stream.vmo(), seek, seek + to_read)
            .await
        {
            Ok(()) | Err(ZxError::OUT_OF_RANGE) => {}
            Err(e) => return Err(e),
        }
        let mut actual_count = 0usize;
        for io_vec in data.iter() {
            // Read from stream in page-sized chunks and copy each
            // chunk to user space, avoiding per-iovec allocations.
            let iov_len = io_vec.len();
            let mut iov_offset = 0usize;
            let mut chunk_buf = [0u8; 4096];
            while iov_offset < iov_len {
                let n = (iov_len - iov_offset).min(chunk_buf.len());
                let read_n = match stream.read(&mut chunk_buf[..n]) {
                    Ok(n) => n,
                    // A page was evicted between the demand above and
                    // this read (concurrent decommit/reclaim). Demand
                    // it again and retry — never report EOF.
                    Err(ZxError::SHOULD_WAIT) => {
                        let pos = stream.get_info().seek as usize;
                        // actual_count is cumulative and already includes
                        // this iovec's progress; adding iov_offset counts
                        // it twice and can make remaining 0 while pages
                        // are still missing — an infinite retry loop
                        // (CodeRabbit review). Bound by the live content
                        // size so a shrink cannot demand past the end.
                        let remaining = total
                            .saturating_sub(actual_count)
                            .min((stream.get_info().content_size as usize).saturating_sub(pos));
                        // OUT_OF_RANGE here: the VMO was shrunk past
                        // this page — the retried read reports EOF.
                        match self
                            .pager_ensure_range(stream.vmo(), pos, pos + remaining)
                            .await
                        {
                            Ok(()) | Err(ZxError::OUT_OF_RANGE) => {}
                            Err(e) => return Err(e),
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if read_n == 0 {
                    break;
                }
                io_vec.write_at_offset(iov_offset, &chunk_buf[..read_n])?;
                actual_count += read_n;
                iov_offset += read_n;
            }
        }
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Read data from a stream at the given offset.   
    pub async fn sys_stream_readv_at(
        &self,
        handle_value: HandleValue,
        options: u32,
        mut offset: usize,
        vector: UserInPtr<IoVecOut>,
        vector_size: usize,
        mut actual_count_ptr: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.read_at: stream={:#x?}, options={:#x?}, offset={:#x?}, vector=({:#x?}; {:#x?})",
            handle_value, options, offset, vector, vector_size,
        );
        if options != 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let data = vector.read_iovecs(vector_size)?;
        let proc = self.thread.proc();
        let stream = proc.get_object_with_rights::<Stream>(handle_value, Rights::READ)?;
        // Demand-page the range this read will consume. The stream read
        // path is synchronous, so an unsupplied pager page would surface
        // as SHOULD_WAIT (mapped to EOF by Stream::read_at) instead of
        // being waited for.
        let info = stream.get_info();
        let total: usize = data.iter().map(|v| v.len()).sum();
        // readv_at reads at the caller's `offset`, independent of the
        // stream's seek position (CodeRabbit review). Demand exactly
        // that range, bounded by the current content size.
        let to_read = total.min((info.content_size as usize).saturating_sub(offset));
        // A concurrent set_size may shrink the VMO between computing
        // this range and demanding it: OUT_OF_RANGE from the pager
        // means the pages are gone, which for a STREAM read is
        // end-of-stream, not an error (StreamTestCase.ReadShrinkRace).
        // Proceed — the read below observes the shrunk VMO and
        // reports EOF via Stream::read_at's OUT_OF_RANGE mapping.
        match self
            .pager_ensure_range(stream.vmo(), offset, offset + to_read)
            .await
        {
            Ok(()) | Err(ZxError::OUT_OF_RANGE) => {}
            Err(e) => return Err(e),
        }
        let mut actual_count = 0usize;
        for io_vec in data.iter() {
            // Read from stream in page-sized chunks and copy each
            // chunk to user space, avoiding per-iovec allocations.
            let iov_len = io_vec.len();
            let mut iov_offset = 0usize;
            let mut chunk_buf = [0u8; 4096];
            while iov_offset < iov_len {
                let n = (iov_len - iov_offset).min(chunk_buf.len());
                let read_n = match stream.read_at(&mut chunk_buf[..n], offset) {
                    Ok(n) => n,
                    Err(ZxError::SHOULD_WAIT) => {
                        // See sys_stream_readv: actual_count already
                        // includes this iovec's progress.
                        let remaining = total
                            .saturating_sub(actual_count)
                            .min((stream.get_info().content_size as usize).saturating_sub(offset));
                        // OUT_OF_RANGE here: the VMO was shrunk past
                        // this page — the retried read reports EOF.
                        match self
                            .pager_ensure_range(stream.vmo(), offset, offset + remaining)
                            .await
                        {
                            Ok(()) | Err(ZxError::OUT_OF_RANGE) => {}
                            Err(e) => return Err(e),
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if read_n == 0 {
                    break;
                }
                io_vec.write_at_offset(iov_offset, &chunk_buf[..read_n])?;
                actual_count += read_n;
                iov_offset += read_n;
                offset += read_n;
            }
        }
        actual_count_ptr.write_if_not_null(actual_count)?;
        Ok(())
    }

    /// Modify the seek offset.  
    ///   
    /// Sets the seek offset of the stream to `offset` relative to `whence`.  
    pub fn sys_stream_seek(
        &self,
        handle_value: HandleValue,
        whence: usize,
        offset: isize,
        mut out_seek: UserOutPtr<usize>,
    ) -> ZxResult {
        info!(
            "stream.seek: stream={:#x?}, whence={:#x?}, offset={:#x?}",
            handle_value, whence, offset,
        );
        let proc = self.thread.proc();
        let (stream, rights) = proc.get_object_and_rights::<Stream>(handle_value)?;
        if !rights.contains(Rights::READ) && !rights.contains(Rights::WRITE) {
            return Err(ZxError::ACCESS_DENIED);
        }
        let whence = SeekOrigin::try_from(whence).map_err(|_| ZxError::INVALID_ARGS)?;
        let new_seek = stream.seek(whence, offset)?;
        out_seek.write_if_not_null(new_seek)?;
        Ok(())
    }

    /// Write data to a TRAP_DIRTY pager-backed stream in batches.
    ///
    /// Processes the write in `MAX_DIRTY_BATCH`-page chunks: for each
    /// batch, commits pages, sends dirty requests, waits for pager ack,
    /// writes data, and updates content_size. This matches Fuchsia's
    /// `ReadWriteInternal` progress callback behavior and supports
    /// partial writes when the pager fails a page via OP_FAIL.
    ///
    /// Returns the total number of bytes written (may be less than
    /// `buf.len()` on partial pager failure).
    async fn stream_write_trap_dirty(
        &self,
        stream: &alloc::sync::Arc<Stream>,
        buf: &[u8],
        offset: usize,
        append: bool,
    ) -> ZxResult<usize> {
        use hal::PAGE_SIZE;

        const MAX_DIRTY_BATCH: usize = 256;
        let batch_bytes = MAX_DIRTY_BATCH * PAGE_SIZE;

        let vmo = stream.vmo();
        let vmo_len = vmo.len();
        let mut written_total = 0usize;
        let mut cur_off = offset;

        while written_total < buf.len() {
            let remaining = buf.len() - written_total;
            let batch_len = remaining
                .min(batch_bytes)
                .min(vmo_len.saturating_sub(cur_off));
            if batch_len == 0 {
                break;
            }
            // 1. Commit pages for this batch.
            vmo.commit(cur_off, batch_len)?;
            // 2. Send dirty requests and wait for pager ack.
            //    predirty_trap_dirty_pages_partial returns the number
            //    of bytes from the start that were successfully
            //    dirtied. On full success, this equals batch_len.
            //    On partial success (pager failed a page mid-range),
            //    only the approved prefix is returned.
            let dirty_bytes = self
                .predirty_trap_dirty_pages_partial(vmo, cur_off, batch_len)
                .await?;
            if dirty_bytes == 0 {
                // Nothing dirtied — pager failed the first page.
                // Retry once (Fuchsia retries the failed page to give
                // the pager a second chance). If it fails again, stop.
                let retry_bytes = self
                    .predirty_trap_dirty_pages_partial(vmo, cur_off, PAGE_SIZE)
                    .await?;
                if retry_bytes == 0 {
                    if written_total > 0 {
                        break;
                    }
                    return Err(zircon_object::ZxError::NO_SPACE);
                }
                // Retry succeeded — write this page and continue.
                let buf_slice = &buf[written_total..written_total + retry_bytes];
                vmo.write(cur_off, buf_slice)?;
                let new_end = cur_off + retry_bytes;
                let old_cs = vmo.content_size();
                if new_end > old_cs {
                    vmo.set_content_size(new_end)?;
                }
                written_total += retry_bytes;
                cur_off += retry_bytes;
                continue;
            }
            // 3. Write only the approved portion.
            let buf_slice = &buf[written_total..written_total + dirty_bytes];
            vmo.write(cur_off, buf_slice)?;
            // 4. Update content_size to reflect this batch's progress.
            let new_end = cur_off + dirty_bytes;
            let old_cs = vmo.content_size();
            if new_end > old_cs {
                vmo.set_content_size(new_end)?;
            }
            written_total += dirty_bytes;
            cur_off += dirty_bytes;
            if dirty_bytes < batch_len {
                // Partial dirty — retry the next page.
                let next_page_len = PAGE_SIZE.min(batch_len - dirty_bytes);
                let retry_bytes = self
                    .predirty_trap_dirty_pages_partial(vmo, cur_off, next_page_len)
                    .await?;
                if retry_bytes == 0 {
                    // Retry also failed — stop with partial success.
                    break;
                }
                // Retry succeeded — write and continue.
                let buf_slice2 = &buf[written_total..written_total + retry_bytes];
                vmo.write(cur_off, buf_slice2)?;
                let new_end2 = cur_off + retry_bytes;
                let old_cs2 = vmo.content_size();
                if new_end2 > old_cs2 {
                    vmo.set_content_size(new_end2)?;
                }
                written_total += retry_bytes;
                cur_off += retry_bytes;
            }
        }
        // Update seek position for append or regular writes.
        if written_total > 0 {
            stream.advance_seek(written_total, append);
        }
        Ok(written_total)
    }
}
