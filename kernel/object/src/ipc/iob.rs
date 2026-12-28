//! IOBuffer (I/O Buffer) — shared-memory IPC primitive.
//!
//! An IOBuffer is a peered kernel object that encapsulates one or more
//! memory regions for high-throughput, low-latency point-to-point IPC.
//! Each IOBuffer has two endpoints (like Channel/Socket) with
//! per-region, per-endpoint access control.

use {
    crate::kobject::*,
    crate::vm::VmObject,
    alloc::sync::{Arc, Weak},
    alloc::vec::Vec,
    lock::KernelMutex,
};

/// Maximum number of regions per IOBuffer.
pub const IOB_MAX_REGIONS: usize = 64;

/// IOB discipline types.
pub const IOB_DISCIPLINE_NONE: u32 = 0;
/// ID allocator discipline: thread-safe atomic ID assignment.
pub const IOB_DISCIPLINE_ID_ALLOCATOR: u32 = 1;
pub const IOB_DISCIPLINE_MEDIATED_WRITE_RING_BUFFER: u32 = 2;

/// Region access bits (zircon/syscalls/iob.h).
pub const ZX_IOB_ACCESS_EP0_CAN_MAP_READ: u64 = 1 << 0;
pub const ZX_IOB_ACCESS_EP0_CAN_MAP_WRITE: u64 = 1 << 1;
pub const ZX_IOB_ACCESS_EP0_CAN_MEDIATED_READ: u64 = 1 << 2;
pub const ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE: u64 = 1 << 3;
pub const ZX_IOB_ACCESS_EP1_CAN_MAP_READ: u64 = 1 << 4;
pub const ZX_IOB_ACCESS_EP1_CAN_MAP_WRITE: u64 = 1 << 5;
pub const ZX_IOB_ACCESS_EP1_CAN_MEDIATED_READ: u64 = 1 << 6;
pub const ZX_IOB_ACCESS_EP1_CAN_MEDIATED_WRITE: u64 = 1 << 7;

/// Per-region ID allocator state.
struct IdAllocator {
    /// Next ID to allocate.
    next_id: u32,
    /// Blob data keyed by allocated IDs (id → blob bytes).
    blobs: alloc::collections::BTreeMap<u32, Vec<u8>>,
}

impl IdAllocator {
    fn new() -> Self {
        Self {
            next_id: 1,
            blobs: alloc::collections::BTreeMap::new(),
        }
    }

    fn allocate(&mut self, blob: Vec<u8>) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.blobs.insert(id, blob);
        id
    }
}

/// A single memory region within an IOBuffer.
pub struct IoBufferRegion {
    /// Backing VMO for this region.
    vmo: Arc<VmObject>,
    /// Size in bytes.
    size: usize,
    /// Access flags (which endpoint can map read/write).
    access: u64,
    /// Discipline type for this region.
    discipline: u32,
    /// ID allocator state (only for ID_ALLOCATOR discipline).
    /// Shared between endpoints via Arc.
    id_allocator: Option<Arc<KernelMutex<IdAllocator>>>,
    /// Shared region backing a MEDIATED_WRITE_RING_BUFFER region
    /// (holds the ring state + strobe signal).
    shared_region: Option<Arc<IoBufferSharedRegion>>,
    /// The write tag recorded in each ring record
    /// (`zx_iob_discipline_mediated_write_ring_buffer_t::tag`).
    tag: u64,
}

impl IoBufferRegion {
    /// Create a new IOBuffer region with no discipline.
    pub fn new(vmo: Arc<VmObject>, size: usize, access: u64) -> Self {
        Self {
            vmo,
            size,
            access,
            discipline: IOB_DISCIPLINE_NONE,
            id_allocator: None,
            shared_region: None,
            tag: 0,
        }
    }

    /// Create a new IOBuffer region with ID allocator discipline.
    pub fn new_with_id_allocator(vmo: Arc<VmObject>, size: usize, access: u64) -> Self {
        Self {
            vmo,
            size,
            access,
            discipline: IOB_DISCIPLINE_ID_ALLOCATOR,
            id_allocator: Some(Arc::new(KernelMutex::new(IdAllocator::new()))),
            shared_region: None,
            tag: 0,
        }
    }

    /// Create a new IOBuffer region with an explicit discipline type
    /// (e.g. `ZX_IOB_DISCIPLINE_TYPE_MEDIATED_WRITE_RING_BUFFER`).
    ///
    /// The mediated ring-buffer discipline is accepted at creation
    /// time; its kernel-mediated operations are not yet implemented —
    /// mapped read/write access works, mediated writes return
    /// NOT_SUPPORTED.
    pub fn new_with_discipline(
        vmo: Arc<VmObject>,
        size: usize,
        access: u64,
        discipline: u64,
    ) -> Self {
        Self {
            vmo,
            size,
            access,
            discipline: discipline as u32,
            id_allocator: None,
            shared_region: None,
            tag: 0,
        }
    }

    /// Create a MEDIATED_WRITE_RING_BUFFER region backed by a shared
    /// region (`zx_iob_create_shared_region`). Mediated writes append
    /// `[tag][len][data]` records to the shared region's ring.
    pub fn new_with_ring_buffer(
        vmo: Arc<VmObject>,
        size: usize,
        access: u64,
        shared_region: Arc<IoBufferSharedRegion>,
        tag: u64,
    ) -> Self {
        Self {
            vmo,
            size,
            access,
            discipline: IOB_DISCIPLINE_MEDIATED_WRITE_RING_BUFFER,
            id_allocator: None,
            shared_region: Some(shared_region),
            tag,
        }
    }

    /// Get the discipline type.
    pub fn discipline(&self) -> u32 {
        self.discipline
    }

    /// Allocate an ID in this region (must be ID_ALLOCATOR discipline).
    pub fn allocate_id(&self, blob: Vec<u8>) -> ZxResult<u32> {
        let allocator = self.id_allocator.as_ref().ok_or(ZxError::WRONG_TYPE)?;
        Ok(allocator.lock().allocate(blob))
    }
}

/// Inner mutable state of an IoBuffer endpoint.
struct IoBufferInner {
    /// Memory regions shared between the two endpoints.
    regions: Vec<IoBufferRegion>,
}

/// An IOBuffer endpoint. Always created in pairs (ep0, ep1).
///
/// IOBuffers provide shared-memory IPC with configurable per-region
/// access control. Regions are backed by VMOs that can be mapped
/// into the process address space via `zx_vmar_map_iob`.
pub struct IoBuffer {
    base: KObjectBase,
    _counter: CountHelper,
    /// Weak reference to the peer endpoint (interior mutable for init).
    peer: KernelMutex<Weak<IoBuffer>>,
    /// Which endpoint this is (0 or 1).
    endpoint_index: u32,
    /// Shared state (regions are shared between endpoints).
    inner: KernelMutex<IoBufferInner>,
}

impl_kobject!(IoBuffer
    fn peer(&self) -> ZxResult<Arc<dyn KernelObject>> {
        let peer = self.peer.lock().upgrade().ok_or(ZxError::PEER_CLOSED)?;
        Ok(peer)
    }
    fn related_koid(&self) -> KoID {
        self.peer.lock().upgrade().map(|p| p.id()).unwrap_or(0)
    }
);
define_count_helper!(IoBuffer);

impl IoBuffer {
    /// Create an IOBuffer pair with the given regions.
    ///
    /// Returns `(ep0, ep1)`. Both endpoints share the same set of
    /// memory regions, with access controlled by per-region flags.
    pub fn create(regions: Vec<IoBufferRegion>) -> ZxResult<(Arc<Self>, Arc<Self>)> {
        if regions.len() > IOB_MAX_REGIONS {
            return Err(ZxError::OUT_OF_RANGE);
        }

        // Build region list for ep1 (shares VMOs, ID allocators and
        // shared regions).
        let shared_regions: Vec<IoBufferRegion> = regions
            .iter()
            .map(|r| IoBufferRegion {
                vmo: r.vmo.clone(),
                size: r.size,
                access: r.access,
                discipline: r.discipline,
                id_allocator: r.id_allocator.clone(),
                shared_region: r.shared_region.clone(),
                tag: r.tag,
            })
            .collect();

        let ep0 = Arc::new(IoBuffer {
            base: KObjectBase::with_signal(Signal::WRITABLE),
            _counter: CountHelper::new(),
            peer: KernelMutex::new(Weak::default()),
            endpoint_index: 0,
            inner: KernelMutex::new(IoBufferInner { regions }),
        });

        let ep1 = Arc::new(IoBuffer {
            base: KObjectBase::with_signal(Signal::WRITABLE),
            _counter: CountHelper::new(),
            peer: KernelMutex::new(Arc::downgrade(&ep0)),
            endpoint_index: 1,
            inner: KernelMutex::new(IoBufferInner {
                regions: shared_regions,
            }),
        });

        // Set ep0's peer to ep1 via interior mutability.
        *ep0.peer.lock() = Arc::downgrade(&ep1);

        Ok((ep0, ep1))
    }

    /// Get the endpoint index (0 or 1).
    pub fn endpoint_index(&self) -> u32 {
        self.endpoint_index
    }

    /// Get the number of regions.
    pub fn region_count(&self) -> usize {
        self.inner.lock().regions.len()
    }

    /// Get a region's VMO and size by index.
    pub fn get_region(&self, index: usize) -> ZxResult<(Arc<VmObject>, usize, u64)> {
        let inner = self.inner.lock();
        let region = inner.regions.get(index).ok_or(ZxError::OUT_OF_RANGE)?;
        Ok((region.vmo.clone(), region.size, region.access))
    }

    /// Perform a mediated write (`zx_iob_writev`) into a region.
    ///
    /// Only MEDIATED_WRITE_RING_BUFFER regions support mediated
    /// writes: the data is appended to the backing shared region's
    /// ring as a `[tag][len][data]` record (the peer consumes it from
    /// its mapping; the kernel never reads `tail` except for the
    /// space check).
    pub fn write_region(&self, region_index: usize, data: &[u8]) -> ZxResult {
        let (shared_region, tag) = {
            let inner = self.inner.lock();
            let region = inner
                .regions
                .get(region_index)
                .ok_or(ZxError::OUT_OF_RANGE)?;
            if region.discipline != IOB_DISCIPLINE_MEDIATED_WRITE_RING_BUFFER {
                return Err(ZxError::WRONG_TYPE);
            }
            let can_write = if self.endpoint_index == 0 {
                region.access & ZX_IOB_ACCESS_EP0_CAN_MEDIATED_WRITE != 0
            } else {
                region.access & ZX_IOB_ACCESS_EP1_CAN_MEDIATED_WRITE != 0
            };
            if !can_write {
                return Err(ZxError::ACCESS_DENIED);
            }
            (
                region.shared_region.clone().ok_or(ZxError::WRONG_TYPE)?,
                region.tag,
            )
        };
        // The endpoint lock is released before the ring append —
        // multiple writers on different endpoints of the same shared
        // region must not deadlock.
        shared_region.write(tag, data)
    }

    /// Allocate an ID from a region with ID allocator discipline.
    ///
    /// The blob data is stored alongside the allocated ID.
    pub fn allocate_id(&self, region_index: usize, blob: Vec<u8>) -> ZxResult<u32> {
        let inner = self.inner.lock();
        let region = inner
            .regions
            .get(region_index)
            .ok_or(ZxError::OUT_OF_RANGE)?;
        region.allocate_id(blob)
    }

    /// Check if the peer endpoint is closed.
    pub fn peer_closed(&self) -> bool {
        self.peer.lock().upgrade().is_none()
    }
}

/// A shared memory region that can be referenced by multiple IOBuffer pairs.
///
/// Created via `zx_iob_create_shared_region`. The backing VMO can be
/// referenced when creating IOBuffer pairs with `ZX_IOB_REGION_TYPE_SHARED`.
///
/// Layout (MEDIATED_WRITE_RING_BUFFER consumers):
/// ```text
///   page 0:  head: u64, tail: u64   (never wrap; modulo arithmetic)
///   page 1+: the ring proper — records of [tag: u64][len: u64][data]
///            padded to 8-byte multiples, wrapping within the ring
/// ```
pub struct IoBufferSharedRegion {
    base: KObjectBase,
    /// Backing VMO for this shared region.
    vmo: Arc<VmObject>,
    /// Size in bytes (page-aligned).
    size: usize,
    /// Serializes mediated writers (ring appends). The kernel is the
    /// only writer of `head`; consumers own `tail`.
    ///
    /// Lock-order note (AGENTS.md rule 2, CodeRabbit review): this
    /// guard spans `vmo.read`/`vmo.write` (VMO inner locks) and the
    /// `signal_set`/`signal_clear` strobe. It is an object-private
    /// serializer, not a lockgraph-level lock: nothing acquires it
    /// from the VMO or signal paths, so no reverse edge exists — the
    /// span is safe by construction. The strobe MUST stay inside the
    /// critical section: releasing earlier would let a later writer
    /// interleave between this writer's head advance and its
    /// notification, reordering wakeups against ring state.
    write_lock: KernelMutex<()>,
}

/// Ring-record header: tag + length, both u64.
const RING_HEADER_SIZE: usize = 16;
/// A whole record (header + data) must fit in 16 bits and 64 KiB.
const MAX_MESSAGE_SIZE: usize = (1 << 16) - 1 - RING_HEADER_SIZE;

impl_kobject!(IoBufferSharedRegion);

impl IoBufferSharedRegion {
    /// Create a new shared region backed by a VMO.
    pub fn create(size: usize) -> ZxResult<Arc<Self>> {
        if size == 0 || !size.is_multiple_of(crate::vm::PAGE_SIZE) {
            return Err(ZxError::INVALID_ARGS);
        }
        let pages = size / crate::vm::PAGE_SIZE;
        let vmo = VmObject::new_paged(pages);
        vmo.set_name("iob-shared-region");
        Ok(Arc::new(Self {
            base: KObjectBase::new(),
            vmo,
            size,
            write_lock: KernelMutex::new(()),
        }))
    }

    /// Get the backing VMO.
    pub fn vmo(&self) -> &Arc<VmObject> {
        &self.vmo
    }

    /// Get the size in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Append one `[tag][len][data]` record to the ring
    /// (kernel-mediated write, `zx_iob_writev`).
    ///
    /// Mirrors Fuchsia's `IoBufferSharedRegionDispatcher::write`:
    /// monotonic `head`/`tail` indices (never wrap — the record is
    /// placed at `head % buffer_size`, splitting across the ring end
    /// as needed), `head` advanced only after the full record is
    /// written, and the `ZX_IOB_SHARED_REGION_UPDATED` signal strobed
    /// so `wait_async` consumers wake per record.
    pub fn write(&self, tag: u64, data: &[u8]) -> ZxResult {
        if data.len() > MAX_MESSAGE_SIZE {
            return Err(ZxError::INVALID_ARGS);
        }
        let message_size = data.len();
        let rounded = (message_size + RING_HEADER_SIZE).next_multiple_of(8);
        let buffer_size = self.size - crate::vm::PAGE_SIZE;
        if rounded > buffer_size {
            return Err(ZxError::NO_SPACE);
        }
        let _guard = self.write_lock.lock();
        // Header page: head at 0, tail at 8. Uncommitted pages read
        // as zeros — both start at 0.
        let mut hdr = [0u8; RING_HEADER_SIZE];
        self.vmo
            .read(0, &mut hdr)
            .map_err(|_| ZxError::IO_DATA_INTEGRITY)?;
        let head = u64::from_le_bytes(hdr[0..8].try_into().unwrap()) as usize;
        let tail = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) as usize;
        if tail > head || usize::MAX - head < rounded || !head.is_multiple_of(8) {
            return Err(ZxError::IO_DATA_INTEGRITY);
        }
        if head - tail > buffer_size - rounded {
            return Err(ZxError::NO_SPACE);
        }
        // Build the record: [tag][len][data] zero-padded to 8 bytes.
        let mut record = alloc::vec![0u8; rounded];
        record[0..8].copy_from_slice(&tag.to_le_bytes());
        record[8..16].copy_from_slice(&(message_size as u64).to_le_bytes());
        record[RING_HEADER_SIZE..RING_HEADER_SIZE + message_size].copy_from_slice(data);
        // Place at head % buffer_size, splitting across the ring end.
        let start = crate::vm::PAGE_SIZE + head % buffer_size;
        if start + rounded <= self.size {
            self.vmo.write(start, &record)?;
        } else {
            let first = self.size - start;
            self.vmo.write(start, &record[..first])?;
            self.vmo.write(crate::vm::PAGE_SIZE, &record[first..])?;
        }
        // Advance head after the record is fully visible.
        hdr[0..8].copy_from_slice(&((head + rounded) as u64).to_le_bytes());
        self.vmo.write(0, &hdr[0..8])?;
        // Strobe ZX_IOB_SHARED_REGION_UPDATED: assert then de-assert,
        // so each write edge-notifies `wait_async` observers (port
        // packets are queued persistently; the transient signal state
        // matches Fuchsia's strobe semantics).
        self.base.signal_set(Signal::SIGNALED);
        self.base.signal_clear(Signal::SIGNALED);
        Ok(())
    }
}

impl Drop for IoBuffer {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.lock().upgrade() {
            peer.base
                .signal_change(Signal::WRITABLE, Signal::PEER_CLOSED);
        }
    }
}
