//! Objects for Kernel Debuglog.
use {
    super::*,
    crate::kobject::*,
    alloc::{
        sync::{Arc, Weak},
        vec::Vec,
    },
    core::sync::atomic::{AtomicBool, AtomicU64, Ordering},
    lock::IrqLock,
};

/// Global sequence counter for debuglog records.
static DLOG_SEQUENCE: AtomicU64 = AtomicU64::new(0);

static DLOG: spin::Lazy<IrqLock<DlogBuffer>> = spin::Lazy::new(|| {
    IrqLock::new(DlogBuffer {
        buf: Vec::with_capacity(0x1000),
    })
});

/// Readable debuglog handles (created with ZX_LOG_FLAG_READABLE) that
/// must be signalled when a record is appended. `ZX_LOG_READABLE` is the
/// ordinary READABLE signal on the object.
static READERS: IrqLock<Vec<Weak<DebugLog>>> = IrqLock::new(Vec::new());

/// A record was appended since the last task-context drain. IRQ/task
/// writers only set this flag; the executor loop's deferred drain does
/// the signal_set (the waker chain is not IRQ-safe, #523/#943).
static READABLE_PENDING: AtomicBool = AtomicBool::new(false);

/// Debuglog - Kernel debuglog
///
/// ## SYNOPSIS
///
/// Debuglog objects allow userspace to read and write to kernel debug logs.
pub struct DebugLog {
    base: KObjectBase,
    flags: u32,
    read_offset: IrqLock<usize>,
}

struct DlogBuffer {
    /// Append only buffer
    buf: Vec<u8>,
}

impl_kobject!(DebugLog);

impl DebugLog {
    /// Create a new `DebugLog`.
    pub fn create(flags: u32) -> Arc<Self> {
        // ZX_LOG_FLAG_READABLE
        const FLAG_READABLE: u32 = 0x4000_0000;
        let dlog = Arc::new(DebugLog {
            base: KObjectBase::new(),
            flags,
            read_offset: Default::default(),
        });
        if flags & FLAG_READABLE != 0 {
            {
                let mut readers = READERS.lock();
                readers.retain(|w| w.strong_count() > 0);
                readers.push(Arc::downgrade(&dlog));
            }
            // Records may already be buffered: make the first drain
            // signal this reader so it shows the backlog.
            READABLE_PENDING.store(true, Ordering::Release);
        }
        dlog
    }

    /// Read a log record into `buf`. Returns the number of bytes userspace
    /// should see (`DLOG_MAX_LEN` on success, 0 when no records remain).
    pub fn read(&self, buf: &mut [u8]) -> usize {
        let mut offset = self.read_offset.lock();
        // Hold the log lock across the empty check and the signal clear so
        // it is serialised with the drain's signal_set: otherwise a writer
        // appending in between would have its wake cleared.
        let mut dlog = DLOG.lock();
        let (wire_size, user_size) = dlog.read_at(*offset, buf);
        *offset += wire_size;
        if user_size == 0 {
            self.base.signal_clear(Signal::READABLE);
        }
        user_size
    }

    /// Write a log.
    pub fn write(&self, severity: Severity, flags: u32, tid: u64, pid: u64, data: &str) {
        DLOG.lock()
            .write(severity, flags | self.flags, tid, pid, data.as_bytes());
    }
}

/// Signal every readable debuglog handle that new records are available.
///
/// MUST run in task context: `signal_set` walks the waker chain (spin
/// mutexes + possible IPI), which is not safe from IRQ context
/// (#523/#943). Called once per executor-loop iteration by the kernel's
/// deferred-drain hook; the work is gated on `READABLE_PENDING`.
pub fn drain_readable() {
    if !READABLE_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let readers: Vec<Arc<DebugLog>> = {
        let mut slots = READERS.lock();
        slots.retain(|w| w.strong_count() > 0);
        slots.iter().filter_map(|w| w.upgrade()).collect()
    };
    // Serialise with `read`'s clear (both hold DLOG).
    let _dlog = DLOG.lock();
    for reader in readers {
        reader.base.signal_set(Signal::READABLE);
    }
}

/// Fuchsia's `zx_log_record_t` layout (40 bytes).
///
/// ```c
/// typedef struct zx_log_record {
///     uint64_t sequence;
///     uint8_t padding1[4];
///     uint16_t datalen;
///     uint8_t severity;
///     uint8_t flags;
///     zx_instant_boot_t timestamp;
///     uint64_t pid;
///     uint64_t tid;
///     char data[];
/// } zx_log_record_t;
/// ```
#[repr(C)]
#[derive(Debug)]
struct DlogHeader {
    sequence: u64,
    padding1: [u8; 4],
    datalen: u16,
    severity: Severity,
    flags: u8,
    timestamp: u64,
    pid: u64,
    tid: u64,
}

/// Log entry severity. Used for coarse filtering of log messages.
#[allow(missing_docs)]
#[repr(u8)]
#[derive(Debug)]
pub enum Severity {
    Trace = 0x10,
    Debug = 0x20,
    Info = 0x30,
    Warning = 0x40,
    Error = 0x50,
    Fatal = 0x60,
}

const HEADER_SIZE: usize = core::mem::size_of::<DlogHeader>();

/// Maximum total record size (header + data), matching Fuchsia's
/// `ZX_LOG_RECORD_MAX`.
pub const DLOG_MAX_LEN: usize = 256;

/// Maximum data payload per record, matching Fuchsia's
/// `ZX_LOG_RECORD_DATA_MAX = ZX_LOG_RECORD_MAX - sizeof(zx_log_record_t)`.
pub const DLOG_MAX_DATA: usize = DLOG_MAX_LEN - HEADER_SIZE;

impl DlogBuffer {
    /// Read one record at offset. Copies the header and data payload into
    /// `buf` (which must be at least `DLOG_MAX_LEN` bytes), zero-filling the
    /// remainder. Returns `(wire_size, user_size)` where `wire_size` is the
    /// number of bytes consumed from the internal buffer (for offset
    /// advancement) and `user_size` is `DLOG_MAX_LEN` (what userspace sees).
    fn read_at(&mut self, offset: usize, buf: &mut [u8]) -> (usize, usize) {
        assert!(buf.len() >= DLOG_MAX_LEN);
        if offset >= self.buf.len() {
            return (0, 0);
        }
        // Read the header.
        let header_end = offset + HEADER_SIZE;
        buf[..HEADER_SIZE].copy_from_slice(&self.buf[offset..header_end]);
        // Read datalen from the copied header bytes at offset 12 (u16 LE).
        // Avoids an unsafe misaligned cast to DlogHeader.
        let datalen = u16::from_ne_bytes([buf[12], buf[13]]) as usize;
        let wire_size = HEADER_SIZE + align_up_4(datalen);
        // Copy data payload.
        let data_end = (offset + HEADER_SIZE + datalen).min(self.buf.len());
        let actual_data = data_end - (offset + HEADER_SIZE);
        buf[HEADER_SIZE..HEADER_SIZE + actual_data]
            .copy_from_slice(&self.buf[offset + HEADER_SIZE..data_end]);
        // Zero-fill remainder of buffer up to DLOG_MAX_LEN.
        for b in &mut buf[HEADER_SIZE + actual_data..DLOG_MAX_LEN] {
            *b = 0;
        }
        (wire_size, DLOG_MAX_LEN)
    }

    fn write(&mut self, severity: Severity, flags: u32, tid: u64, pid: u64, data: &[u8]) {
        // Wake readable debuglog handles from task context (see
        // READABLE_PENDING): writers run in IRQ and task context.
        READABLE_PENDING.store(true, Ordering::Release);
        let datalen = data.len().min(DLOG_MAX_DATA);
        let wire_size = HEADER_SIZE + align_up_4(datalen);
        let sequence = DLOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let header = DlogHeader {
            sequence,
            padding1: [0; 4],
            datalen: datalen as u16,
            severity,
            flags: flags as u8,
            timestamp: hal_impl::timer::timer_now().as_nanos() as u64,
            pid,
            tid,
        };
        // Serialize header fields to bytes in native byte order.
        self.buf.extend_from_slice(&header.sequence.to_ne_bytes());
        self.buf.extend_from_slice(&header.padding1);
        self.buf.extend_from_slice(&header.datalen.to_ne_bytes());
        self.buf.push(header.severity as u8);
        self.buf.push(header.flags);
        self.buf.extend_from_slice(&header.timestamp.to_ne_bytes());
        self.buf.extend_from_slice(&header.pid.to_ne_bytes());
        self.buf.extend_from_slice(&header.tid.to_ne_bytes());
        self.buf.extend_from_slice(&data[..datalen]);
        // Pad to 4-byte alignment.
        let padding = wire_size - HEADER_SIZE - datalen;
        if padding > 0 {
            self.buf.extend_from_slice(&[0u8; 3][..padding]);
        }
    }
}

fn align_up_4(x: usize) -> usize {
    (x + 3) & !3
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ZX_LOG_READABLE is the object's READABLE signal. A writer only
    /// flags pending records; the task-context drain signals readers; a
    /// reader that has consumed everything clears the signal (otherwise
    /// a console's wait loop would spin on a permanently-readable log).
    #[test]
    #[serial_test::serial]
    fn readable_signal_tracks_records_and_clears_when_drained() {
        let reader = DebugLog::create(0x4000_0000);
        // Start from an empty backlog (the harness/test runner may have
        // logged through the shared buffer).
        drain_readable();
        let mut buf = [0u8; DLOG_MAX_LEN];
        while reader.read(&mut buf) != 0 {}
        assert!(!reader.base.signal().contains(Signal::READABLE));

        let writer = DebugLog::create(0);
        writer.write(Severity::Info, 0, 1, 1, "hello");
        // Writers only set the pending flag.
        assert!(!reader.base.signal().contains(Signal::READABLE));
        drain_readable();
        assert!(reader.base.signal().contains(Signal::READABLE));

        assert!(reader.read(&mut buf) != 0);
        assert_eq!(reader.read(&mut buf), 0);
        assert!(!reader.base.signal().contains(Signal::READABLE));
    }
}
