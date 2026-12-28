use {
    crate::kobject::*,
    alloc::sync::{Arc, Weak},
    bitflags::bitflags,
    lock::KernelMutex,
    spin::RwLock,
};

use super::mbuf::MBufChain;
use hal_impl::user::{UserInPtr, UserOutPtr};

/// Bidirectional streaming IPC transport.
///
/// # SYNOPSIS
///
/// Sockets are a bidirectional stream transport.
/// Unlike channels, sockets only move data (not handles).
pub struct Socket {
    base: KObjectBase,
    peer: RwLock<(Weak<Socket>, KoID)>,
    flags: SocketFlags, // constant value
    inner: KernelMutex<SocketInner>,
}

#[derive(Default)]
struct SocketInner {
    /// Buffered payload: a chain of fixed-size mbuf nodes (#901).
    data: MBufChain,
    read_threshold: usize,
    write_threshold: usize,
    read_disabled: bool,
    /// True if writes were disabled via `shutdown` (permanent, cannot
    /// be re-enabled via `set_disposition`).
    write_shutdown: bool,
}

const SOCKET_SIZE: usize = 128 * 2048;

impl_kobject!(Socket
    fn peer(&self) -> ZxResult<Arc<dyn KernelObject>> {
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        Ok(peer)
    }
    fn related_koid(&self) -> KoID {
        self.peer.read().1
    }
);

bitflags! {
    /// Signals that waitable kernel objects expose to applications.
    #[derive(Default)]
    pub struct SocketFlags: u32 {
        #[allow(clippy::identity_op)]
        // These options can be passed to socket_shutdown().
        /// Via this option to `socket_shutdown()`, one end of the socket can be closed for writing.
        const SHUTDOWN_WRITE                = 1;
        /// Via this option to `socket_shutdown()`, one end of the socket can be closed for reading.
        const SHUTDOWN_READ                 = 1 << 1;
        /// Valid flags of `socket_shutdown()`.
        const SHUTDOWN_MASK                 = Self::SHUTDOWN_WRITE.bits | Self::SHUTDOWN_READ.bits;

        // These can be passed to socket_create().
        // const STREAM                     = 0; // Don't use contains
        /// Create a datagram socket. See [`read`] and [`write`] for details.
        ///
        /// [`read`]: struct.Socket.html#method.read
        /// [`write`]: struct.Socket.html#method.write
        const DATAGRAM                      = 1;
        /// Valid flags of `socket_create()`.
        const CREATE_MASK                   = Self::DATAGRAM.bits;

        // These can be passed to socket_read().
        /// Leave the message in the socket.
        const SOCKET_PEEK                   = 1 << 3;
    }
}

impl Socket {
    /// Create a socket.
    pub fn create(flags: u32) -> ZxResult<(Arc<Self>, Arc<Self>)> {
        let flags = SocketFlags::from_bits(flags).ok_or(ZxError::INVALID_ARGS)?;
        if !(flags - SocketFlags::CREATE_MASK).is_empty() {
            return Err(ZxError::INVALID_ARGS);
        }
        let starting_signals: Signal = Signal::WRITABLE;
        let end0 = Arc::new(Socket {
            base: KObjectBase::with_signal(starting_signals),
            peer: RwLock::new((Weak::default(), 0)),
            flags,
            inner: Default::default(),
        });
        let end1 = Arc::new(Socket {
            base: KObjectBase::with_signal(starting_signals),
            peer: RwLock::new((Weak::default(), 0)),
            flags,
            inner: Default::default(),
        });
        // #536: both ends exist before either escapes — setting the
        // peers through the interior-mutable pair is safe, replacing
        // the previous Arc::as_ptr mutable-aliasing cast.
        *end0.peer.write() = (Arc::downgrade(&end1), end1.id());
        *end1.peer.write() = (Arc::downgrade(&end0), end0.id());
        Ok((end0, end1))
    }

    /// Write data to the socket. If successful, the number of bytes actually written are returned.
    ///
    /// A **SOCKET_STREAM**(default) socket write can be short if the socket does not have
    /// enough space for all of *data*.
    /// Otherwise, if the socket was already full, the call returns **ZxError::SHOULD_WAIT**.
    ///
    ///
    /// A **SOCKET_DATAGRAM** socket write is never short. If the socket has
    /// insufficient space for *data*, it writes nothing and returns
    /// **ZxError::SHOULD_WAIT**. Attempting to write a packet larger than the datagram socket's
    /// capacity will fail with **ZxError::OUT_OF_RANGE**.
    /// Lock both endpoints of a socket pair in a consistent order.
    ///
    /// Operations that inspect both endpoints (write/read threshold
    /// updates, get_info) hold both `inner` locks at once, and
    /// concurrent operations on opposite endpoints (e.g. one task
    /// writing from X while another reads at X) would form an ABBA
    /// cycle without a shared acquisition order. Lock the
    /// lower-addressed endpoint first — the same sorted-order pattern
    /// used by futex requeue and zcore-ramfs `lock_multiple`.
    fn lock_endpoint_pair<'a>(
        a: &'a Socket,
        b: &'a Socket,
    ) -> (
        lock::KernelMutexGuard<'a, SocketInner>,
        lock::KernelMutexGuard<'a, SocketInner>,
    ) {
        let a_first = (a as *const Socket as usize) < (b as *const Socket as usize);
        if a_first {
            let a_guard = a.inner.lock();
            let b_guard = b.inner.lock();
            (a_guard, b_guard)
        } else {
            let b_guard = b.inner.lock();
            let a_guard = a.inner.lock();
            (a_guard, b_guard)
        }
    }

    /// Bound a write request per Zircon's `MBufChain` semantics (#471).
    ///
    /// Returns the number of bytes the caller should read from user
    /// memory for a write of `len` bytes, or an error if the request
    /// can never succeed:
    ///
    /// - Stream: capped at `SOCKET_SIZE` — a larger write is a *short
    ///   write*, never an error (`MBufChain::write_stream`'s
    ///   `len = min(MAX_SIZE - size, len)`).
    /// - Datagram: `OUT_OF_RANGE` before any data is read — a datagram
    ///   larger than the buffer can never fit
    ///   (`MBufChain::write_datagram`'s `len > MAX_SIZE` check).
    pub fn bound_write_len(&self, len: usize) -> ZxResult<usize> {
        if self.flags.contains(SocketFlags::DATAGRAM) {
            if len > SOCKET_SIZE {
                return Err(ZxError::OUT_OF_RANGE);
            }
            Ok(len)
        } else {
            Ok(len.min(SOCKET_SIZE))
        }
    }

    /// Bound a read request: the socket can never hold more than
    /// `SOCKET_SIZE` bytes, so a larger read buffer is wasted
    /// allocation (#471).
    pub fn bound_read_len(&self, len: usize) -> usize {
        len.min(SOCKET_SIZE)
    }

    pub fn write(&self, data: &[u8]) -> ZxResult<usize> {
        if self.base.signal().contains(Signal::SOCKET_WRITE_DISABLED) {
            return Err(ZxError::BAD_STATE);
        }
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        let actual_count = peer.write_data(data)?;
        self.post_write_signals(&peer, actual_count);
        Ok(actual_count)
    }

    /// Write `len` bytes from user memory directly into the socket's
    /// buffer chain — no count-sized intermediate kernel allocation
    /// (#901 step 2). `src` advances by the bytes actually copied.
    ///
    /// On a user-memory fault the chain is rolled back to its
    /// pre-write state (zCore's contract, stricter than Zircon's
    /// partial tail commit — see MBufChain::append_with) and
    /// INVALID_ARGS is returned.
    pub fn write_from_user(&self, mut src: UserInPtr<u8>, len: usize) -> ZxResult<usize> {
        if self.base.signal().contains(Signal::SOCKET_WRITE_DISABLED) {
            return Err(ZxError::BAD_STATE);
        }
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        let actual_count = peer.write_data_from_user(&mut src, len)?;
        self.post_write_signals(&peer, actual_count);
        Ok(actual_count)
    }

    /// Post-write signal updates on the writing endpoint — shared by
    /// `write` and `write_from_user` so the signal logic lives in ONE
    /// place (the lesson from the reverted first attempt at this).
    fn post_write_signals(&self, peer: &Socket, actual_count: usize) {
        if actual_count > 0 {
            let mut clear = Signal::empty();
            let (peer_inner, inner) = Socket::lock_endpoint_pair(peer, self);
            let peer_rest_size = SOCKET_SIZE - peer_inner.data.len();
            if peer_rest_size == 0 {
                clear |= Signal::WRITABLE;
            }
            if inner.write_threshold > 0 && peer_rest_size < inner.write_threshold {
                clear |= Signal::SOCKET_WRITE_THRESHOLD;
            }
            self.base.signal_clear(clear);
        }
    }

    fn write_data(&self, data: &[u8]) -> ZxResult<usize> {
        let curr_size = self.inner.lock().data.len();
        let was_empty = curr_size == 0;
        let rest_size = SOCKET_SIZE - curr_size;
        if rest_size == 0 {
            return Err(ZxError::SHOULD_WAIT);
        }
        let actual_count = if self.flags.contains(SocketFlags::DATAGRAM) {
            if data.len() > SOCKET_SIZE {
                return Err(ZxError::OUT_OF_RANGE);
            }
            // Datagrams are all-or-nothing: if the full datagram doesn't
            // fit in the remaining capacity, return SHOULD_WAIT.
            if data.len() > rest_size {
                return Err(ZxError::SHOULD_WAIT);
            }
            self.write_datagram(data)?
        } else {
            let write_size = data.len().min(rest_size);
            self.write_stream(&data[..write_size])?
        };
        self.post_data_signals(was_empty, actual_count);
        Ok(actual_count)
    }

    /// The user-memory variant of `write_data`: same checks, same
    /// signal tail, the bytes come straight from user pages into the
    /// mbuf nodes. On fault the chain rolls back (nothing written).
    fn write_data_from_user(&self, src: &mut UserInPtr<u8>, len: usize) -> ZxResult<usize> {
        let curr_size = self.inner.lock().data.len();
        let was_empty = curr_size == 0;
        let rest_size = SOCKET_SIZE - curr_size;
        if rest_size == 0 {
            return Err(ZxError::SHOULD_WAIT);
        }
        let actual_count = if self.flags.contains(SocketFlags::DATAGRAM) {
            if len > SOCKET_SIZE {
                return Err(ZxError::OUT_OF_RANGE);
            }
            // Datagrams are all-or-nothing (see write_data).
            if len > rest_size {
                return Err(ZxError::SHOULD_WAIT);
            }
            if len == 0 {
                return Err(ZxError::INVALID_ARGS);
            }
            let mut inner = self.inner.lock();
            inner
                .data
                .write_datagram_with(len, |dst| src.read_into(dst))
                .map_err(|_| ZxError::INVALID_ARGS)?;
            len
        } else {
            let write_size = len.min(rest_size);
            let mut inner = self.inner.lock();
            inner
                .data
                .write_stream_with(write_size, |dst| src.read_into(dst))
                .map_err(|_| ZxError::INVALID_ARGS)?;
            write_size
        };
        self.post_data_signals(was_empty, actual_count);
        Ok(actual_count)
    }

    /// Post-write signal updates on the receiving endpoint — shared
    /// by `write_data` and `write_data_from_user`.
    fn post_data_signals(&self, was_empty: bool, actual_count: usize) {
        if actual_count > 0 {
            let mut set = Signal::empty();
            if was_empty {
                set |= Signal::READABLE;
            }
            let inner = self.inner.lock();
            if inner.read_threshold > 0 && inner.data.len() >= inner.read_threshold {
                set |= Signal::SOCKET_READ_THRESHOLD;
            }
            self.base.signal_set(set);
        }
    }

    fn write_datagram(&self, data: &[u8]) -> ZxResult<usize> {
        if data.is_empty() {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut inner = self.inner.lock();
        let actual_count = data.len();
        inner.data.write_datagram(data);
        // INV-SOCKET-1: datagrams are all-or-nothing — the write
        // either fully lands or fails (checked by the caller), and
        // the datagram-length accounting always matches the buffered
        // bytes.
        #[cfg(feature = "invariant-checks")]
        {
            let accounted = inner.data.datagram_bytes_accounted();
            assert_eq!(
                accounted,
                inner.data.len(),
                "INV-SOCKET-1: datagram accounting {} != buffered {}",
                accounted,
                inner.data.len()
            );
            assert_eq!(
                inner.data.last_datagram_len().unwrap(),
                actual_count,
                "INV-SOCKET-1: partial datagram queued"
            );
        }
        Ok(actual_count)
    }

    fn write_stream(&self, data: &[u8]) -> ZxResult<usize> {
        let actual_count = data.len();
        let mut inner = self.inner.lock();
        inner.data.write_stream(data);
        Ok(actual_count)
    }

    /// Read data from the socket. If successful, the number of bytes actually read are returned.
    ///
    /// If the socket was created with **SOCKET_DATAGRAM**, this method reads
    /// only the first available datagram in the socket (if one is present).
    /// If *data* is too small for the datagram, then the read will be
    /// truncated, and any remaining bytes in the datagram will be discarded.
    ///
    /// If `peek` is true, leave the message in the socket. Otherwise consume the message.
    pub fn read(&self, peek: bool, data: &mut [u8]) -> ZxResult<usize> {
        let curr_size = self.inner.lock().data.len();
        if curr_size == 0 {
            let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
            let inner = self.inner.lock();
            if inner.read_disabled {
                return Err(ZxError::BAD_STATE);
            }
            // If the peer has disabled writes (via set_disposition),
            // no more data will arrive — return BAD_STATE instead of
            // SHOULD_WAIT so the caller doesn't wait indefinitely.
            if peer.base.signal().contains(Signal::SOCKET_WRITE_DISABLED) {
                return Err(ZxError::BAD_STATE);
            }
            return Err(ZxError::SHOULD_WAIT);
        }
        let was_full = curr_size == SOCKET_SIZE;
        let actual_count = if self.flags.contains(SocketFlags::DATAGRAM) {
            self.read_datagram(data, peek)?
        } else {
            self.read_stream(data, peek)?
        };
        self.post_read_signals(was_full, peek, actual_count);
        Ok(actual_count)
    }

    /// Read directly from the socket's buffer chain into user memory
    /// — no count-sized intermediate kernel allocation (#901 step 2).
    /// `dst` advances by the bytes actually copied.
    ///
    /// Fault semantics (Zircon): for stream reads the successfully
    /// copied prefix is consumed; for datagram reads the whole
    /// datagram is discarded even on fault. The signal updates run
    /// on the ACTUAL consumed amount (keeping signals consistent —
    /// what StreamReadToPartialBadBuffer asserts) before
    /// INVALID_ARGS propagates.
    pub fn read_to_user(&self, peek: bool, mut dst: UserOutPtr<u8>, len: usize) -> ZxResult<usize> {
        let curr_size = self.inner.lock().data.len();
        if curr_size == 0 {
            let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
            let inner = self.inner.lock();
            if inner.read_disabled {
                return Err(ZxError::BAD_STATE);
            }
            if peer.base.signal().contains(Signal::SOCKET_WRITE_DISABLED) {
                return Err(ZxError::BAD_STATE);
            }
            return Err(ZxError::SHOULD_WAIT);
        }
        let was_full = curr_size == SOCKET_SIZE;
        let (actual_count, consumed, fault) = if self.flags.contains(SocketFlags::DATAGRAM) {
            if len == 0 {
                return Ok(0);
            }
            let mut inner = self.inner.lock();
            inner
                .data
                .read_datagram_with(len, |src| dst.write_bytes(src), !peek)
        } else {
            let mut inner = self.inner.lock();
            inner
                .data
                .read_stream_with(len, |src| dst.write_bytes(src), !peek)
        };
        // Signal updates guard on the CONSUMED count: a faulted
        // datagram read discards the whole datagram with
        // actual_count == 0, but the socket state changed — READABLE
        // must clear on empty and the peer's WRITABLE must reflect
        // the freed space (CodeRabbit review on #910).
        self.post_read_signals(was_full, peek, consumed);
        if fault.is_some() {
            return Err(ZxError::INVALID_ARGS);
        }
        Ok(actual_count)
    }

    /// Post-read signal updates — shared by `read` and `read_to_user`.
    /// `count` is the number of bytes that left the socket (for
    /// `read`, the copied count — equal to what left it on every
    /// non-fault path; for `read_to_user`, the consumed count).
    fn post_read_signals(&self, was_full: bool, peek: bool, count: usize) {
        if !peek && count > 0 {
            if let Some(peer) = self.peer.read().0.upgrade() {
                // Hold both endpoint locks in a consistent order (see
                // lock_endpoint_pair) — the peer's write-threshold
                // update reads both sides.
                let (inner, peer_inner) = Socket::lock_endpoint_pair(self, &peer);
                let mut clear = Signal::empty();
                if inner.read_threshold > 0 && inner.data.len() < inner.read_threshold {
                    clear |= Signal::SOCKET_READ_THRESHOLD;
                }
                if inner.data.is_empty() {
                    clear |= Signal::READABLE;
                }
                self.base.signal_clear(clear);
                let mut set = Signal::empty();
                if peer_inner.write_threshold > 0
                    && SOCKET_SIZE - inner.data.len() >= peer_inner.write_threshold
                {
                    set |= Signal::SOCKET_WRITE_THRESHOLD;
                }
                if was_full {
                    set |= Signal::WRITABLE;
                }
                peer.base.signal_set(set);
            } else {
                // Peer closed — no cross-endpoint updates needed.
                let inner = self.inner.lock();
                let mut clear = Signal::empty();
                if inner.read_threshold > 0 && inner.data.len() < inner.read_threshold {
                    clear |= Signal::SOCKET_READ_THRESHOLD;
                }
                if inner.data.is_empty() {
                    clear |= Signal::READABLE;
                }
                self.base.signal_clear(clear);
            }
        }
    }

    fn read_datagram(&self, data: &mut [u8], peek: bool) -> ZxResult<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let mut inner = self.inner.lock();
        Ok(inner.data.read_datagram(data, !peek))
    }

    fn read_stream(&self, data: &mut [u8], peek: bool) -> ZxResult<usize> {
        let mut inner = self.inner.lock();
        Ok(inner.data.read_stream(data, !peek))
    }

    /// Get information of the socket.
    pub fn get_info(&self) -> SocketInfo {
        if let Some(peer) = self.peer.read().0.upgrade() {
            // Hold both endpoint locks in a consistent order (see
            // lock_endpoint_pair).
            let (inner, peer_inner) = Socket::lock_endpoint_pair(self, &peer);
            let self_size = inner.data.len();
            let rx_buf_available = if self.flags.contains(SocketFlags::DATAGRAM) {
                inner.data.front_datagram_len().unwrap_or(0)
            } else {
                self_size
            };
            SocketInfo {
                options: self.flags.bits() as _,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: self_size as _,
                rx_buf_available: rx_buf_available as _,
                tx_buf_max: SOCKET_SIZE as u64,
                tx_buf_size: peer_inner.data.len() as u64,
            }
        } else {
            let inner = self.inner.lock();
            let self_size = inner.data.len();
            let rx_buf_available = if self.flags.contains(SocketFlags::DATAGRAM) {
                inner.data.front_datagram_len().unwrap_or(0)
            } else {
                self_size
            };
            SocketInfo {
                options: self.flags.bits() as _,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: self_size as _,
                rx_buf_available: rx_buf_available as _,
                tx_buf_max: 0,
                tx_buf_size: 0,
            }
        }
    }

    /// Prevent reading or writing.
    pub fn shutdown(&self, read: bool, write: bool) -> ZxResult {
        self.shutdown_self(read, write)?;
        if let Some(peer) = self.peer.read().0.upgrade() {
            peer.shutdown_self(!read, !write)?;
        }
        Ok(())
    }

    fn shutdown_self(&self, read: bool, write: bool) -> ZxResult {
        let mut set = Signal::empty();
        let mut clear = Signal::empty();
        let mut inner = self.inner.lock();
        if read {
            inner.read_disabled = true;
            set |= Signal::SOCKET_PEER_WRITE_DISABLED;
        }
        if write {
            clear |= Signal::WRITABLE;
            set |= Signal::SOCKET_WRITE_DISABLED;
            inner.write_shutdown = true;
        }
        self.base.signal_change(clear, set);
        Ok(())
    }

    /// Set the read threshold of the socket.
    ///
    /// When the bytes queued on the socket (available for reading) is equal to
    /// or greater than this value, the **SOCKET_READ_THRESHOLD** signal is asserted.
    /// Read threshold signalling is disabled by default (and when set, writing
    /// a value of 0 for this property disables it).
    pub fn set_read_threshold(&self, threshold: usize) -> ZxResult {
        if threshold > SOCKET_SIZE {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut inner = self.inner.lock();
        inner.read_threshold = threshold;
        if threshold == 0 {
            self.base.signal_clear(Signal::SOCKET_READ_THRESHOLD);
        } else if inner.data.len() >= threshold {
            self.base.signal_set(Signal::SOCKET_READ_THRESHOLD);
        } else {
            self.base.signal_clear(Signal::SOCKET_READ_THRESHOLD);
        }
        Ok(())
    }

    /// Set the write threshold of the socket.
    ///
    /// When the space available for writing on the socket is equal to or
    /// greater than this value, the **SOCKET_WRITE_THRESHOLD** signal is asserted.
    /// Write threshold signalling is disabled by default (and when set, writing a
    /// value of 0 for this property disables it).
    pub fn set_write_threshold(&self, threshold: usize) -> ZxResult {
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        if threshold > SOCKET_SIZE {
            return Err(ZxError::INVALID_ARGS);
        }
        self.inner.lock().write_threshold = threshold;
        if threshold == 0 {
            self.base.signal_clear(Signal::SOCKET_WRITE_THRESHOLD);
        } else if SOCKET_SIZE - peer.inner.lock().data.len() >= threshold {
            self.base.signal_set(Signal::SOCKET_WRITE_THRESHOLD);
        } else {
            self.base.signal_clear(Signal::SOCKET_WRITE_THRESHOLD);
        }
        Ok(())
    }

    /// Get the read and write thresholds of the socket.
    pub fn get_rx_tx_threshold(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.read_threshold, inner.write_threshold)
    }

    /// Set the write disposition of the socket and/or its peer.
    ///
    /// `disposition` controls writes to THIS socket endpoint.
    /// `disposition_peer` controls writes to the PEER socket endpoint.
    ///
    /// Values:
    /// - 0 = no change
    /// - `ZX_SOCKET_DISPOSITION_WRITE_DISABLED` (1) = disable writes
    /// - `ZX_SOCKET_DISPOSITION_WRITE_ENABLED` (2) = re-enable writes
    pub fn set_disposition(&self, disposition: u32, disposition_peer: u32) -> ZxResult {
        const WRITE_DISABLED: u32 = 1;
        const WRITE_ENABLED: u32 = 2;

        if disposition > 2 || disposition_peer > 2 {
            return Err(ZxError::INVALID_ARGS);
        }

        let peer = self.peer.read().0.upgrade();

        // When trying to re-enable peer writes, check if local has
        // buffered data first — this takes priority over PEER_CLOSED.
        // Validate disposition_peer BEFORE applying any changes,
        // so local signals aren't modified if the peer check would fail.
        if disposition_peer == WRITE_ENABLED {
            if !self.inner.lock().data.is_empty() {
                return Err(ZxError::BAD_STATE);
            }
            if let Some(ref peer) = peer {
                if peer.inner.lock().write_shutdown {
                    return Err(ZxError::BAD_STATE);
                }
            }
        }

        // disposition_peer requires the peer to be alive.
        // Local disposition changes work even when peer is closed.
        if disposition_peer != 0 && peer.is_none() {
            return Err(ZxError::PEER_CLOSED);
        }

        // Apply local disposition: controls writes to THIS endpoint.
        // When disabled: set WRITE_DISABLED and clear WRITABLE on self,
        // set PEER_WRITE_DISABLED on peer.
        match disposition {
            WRITE_DISABLED => {
                self.base
                    .signal_change(Signal::WRITABLE, Signal::SOCKET_WRITE_DISABLED);
                if let Some(ref peer) = peer {
                    peer.base.signal_set(Signal::SOCKET_PEER_WRITE_DISABLED);
                }
                // INV-SOCKET-2: disabling writes clears WRITABLE and
                // sets the disable markers on both endpoints.
                inv!(
                    self.base.signal().contains(Signal::SOCKET_WRITE_DISABLED)
                        && !self.base.signal().contains(Signal::WRITABLE),
                    "INV-SOCKET-2: WRITE_DISABLED without signal state"
                );
            }
            WRITE_ENABLED => {
                // Can only re-enable writes if:
                // 1. Not shut down permanently via shutdown()
                // 2. The peer has no buffered data from us (data we wrote
                //    before the disable must be consumed before re-enabling)
                if self.inner.lock().write_shutdown {
                    return Err(ZxError::BAD_STATE);
                }
                if let Some(ref peer) = peer {
                    if !peer.inner.lock().data.is_empty() {
                        return Err(ZxError::BAD_STATE);
                    }
                    peer.base.signal_clear(Signal::SOCKET_PEER_WRITE_DISABLED);
                }
                self.base
                    .signal_change(Signal::SOCKET_WRITE_DISABLED, Signal::WRITABLE);
                // INV-SOCKET-2: re-enabling writes restores WRITABLE
                // and clears the disable marker.
                inv!(
                    self.base.signal().contains(Signal::WRITABLE)
                        && !self.base.signal().contains(Signal::SOCKET_WRITE_DISABLED),
                    "INV-SOCKET-2: WRITE_ENABLED without signal state"
                );
            }
            0 => {}
            _ => return Err(ZxError::INVALID_ARGS),
        }

        // Apply peer disposition: controls writes to the PEER endpoint.
        // When disabled: set WRITE_DISABLED and clear WRITABLE on peer,
        // set PEER_WRITE_DISABLED on self.
        if let Some(ref peer) = peer {
            match disposition_peer {
                WRITE_DISABLED => {
                    peer.base
                        .signal_change(Signal::WRITABLE, Signal::SOCKET_WRITE_DISABLED);
                    self.base.signal_set(Signal::SOCKET_PEER_WRITE_DISABLED);
                }
                WRITE_ENABLED => {
                    if peer.inner.lock().write_shutdown {
                        return Err(ZxError::BAD_STATE);
                    }
                    // Can't re-enable peer writes if local has buffered
                    // data (written by peer before disable).
                    if !self.inner.lock().data.is_empty() {
                        return Err(ZxError::BAD_STATE);
                    }
                    peer.base
                        .signal_change(Signal::SOCKET_WRITE_DISABLED, Signal::WRITABLE);
                    self.base.signal_clear(Signal::SOCKET_PEER_WRITE_DISABLED);
                }
                0 => {}
                _ => return Err(ZxError::INVALID_ARGS),
            }
        }

        Ok(())
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.read().0.upgrade() {
            peer.signal_change(Signal::WRITABLE, Signal::PEER_CLOSED);
        }
    }
}

/// The information of a socket
#[repr(C)]
#[derive(Debug, Eq, PartialEq)]
pub struct SocketInfo {
    options: u32,
    padding1: u32,
    rx_buf_max: u64,
    rx_buf_size: u64,
    rx_buf_available: u64,
    tx_buf_max: u64,
    tx_buf_size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basics() {
        assert_eq!(Socket::create(1 << 10).unwrap_err(), ZxError::INVALID_ARGS);
        assert_eq!(
            Socket::create(SocketFlags::SOCKET_PEEK.bits).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        let (end0, end1) = Socket::create(1).unwrap();
        assert!(Arc::ptr_eq(
            &end0.peer().unwrap().downcast_arc().unwrap(),
            &end1
        ));
        assert_eq!(end0.related_koid(), end1.id());

        let end1_id = end1.id();
        drop(end1);
        assert_eq!(end0.peer().unwrap_err(), ZxError::PEER_CLOSED);
        assert_eq!(end0.related_koid(), end1_id);
    }

    #[test]
    fn test_stream() {
        let (end0, end1) = Socket::create(0).unwrap();

        // empty read & write
        assert_eq!(
            end0.read(false, &mut [0; 10]).unwrap_err(),
            ZxError::SHOULD_WAIT
        );
        assert_eq!(end0.write(&[]).unwrap(), 0);

        assert_eq!(end0.write(&[1, 2, 3]), Ok(3));
        let mut buf = [0u8; 4];
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        buf = [0; 4];
        // can read again
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        assert_eq!(
            end0.get_info(),
            SocketInfo {
                options: 0,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 0,
                rx_buf_available: 0,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 3,
            }
        );

        // use a small buffer now
        let mut buf = [0u8; 2];
        assert_eq!(end1.read(true, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        // consume
        assert_eq!(end1.read(false, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        assert_eq!(end1.read(false, &mut buf).unwrap(), 1);
        assert_eq!(buf, [3, 2]);

        end1.write(&[111, 233, 222]).unwrap();
        assert_eq!(
            end0.get_info(),
            SocketInfo {
                options: 0,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 3,
                rx_buf_available: 3,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 0,
            }
        );

        // write much data
        assert_eq!(end0.write(&[0; SOCKET_SIZE * 2]).unwrap(), SOCKET_SIZE);
        assert_eq!(end0.write(&[0; 1]).unwrap_err(), ZxError::SHOULD_WAIT);
        assert!(!end0.signal().contains(Signal::WRITABLE));
        end1.read(false, &mut [0; 1]).unwrap();
        assert!(end0.signal().contains(Signal::WRITABLE));
    }

    #[test]
    fn test_datagram() {
        let (end0, end1) = Socket::create(1).unwrap();

        // empty read & write
        assert_eq!(
            end0.read(false, &mut [0; 10]).unwrap_err(),
            ZxError::SHOULD_WAIT
        );
        assert_eq!(end0.write(&[]).unwrap_err(), ZxError::INVALID_ARGS);

        assert_eq!(end0.write(&[1, 2, 3]), Ok(3));
        assert_eq!(end0.write(&[4, 5, 6, 7]), Ok(4));

        let mut buf = [0u8; 4];
        assert_eq!(end1.read(true, &mut []).unwrap(), 0);
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        buf = [0; 4];
        // can read again
        assert_eq!(end1.read(true, &mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3, 0]);
        assert_eq!(
            end0.get_info(),
            SocketInfo {
                options: SocketFlags::DATAGRAM.bits,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 0,
                rx_buf_available: 0,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 7,
            }
        );
        assert_eq!(
            end1.get_info(),
            SocketInfo {
                options: SocketFlags::DATAGRAM.bits,
                padding1: 0,
                rx_buf_max: SOCKET_SIZE as _,
                rx_buf_size: 7,
                rx_buf_available: 3,
                tx_buf_max: SOCKET_SIZE as _,
                tx_buf_size: 0,
            }
        );

        // use a small buffer now
        let mut buf = [0u8; 2];
        assert_eq!(end1.read(true, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        // consume
        assert_eq!(end1.read(false, &mut buf).unwrap(), 2);
        assert_eq!(buf, [1, 2]);
        assert_eq!(end1.read(false, &mut buf).unwrap(), 2);
        assert_eq!(buf, [4, 5]);

        // write much data
        let (end0, end1) = Socket::create(1).unwrap();
        assert_eq!(
            end0.write(&[0; SOCKET_SIZE * 2]).unwrap_err(),
            ZxError::OUT_OF_RANGE
        );
        assert_eq!(end0.write(&[0; SOCKET_SIZE]).unwrap(), SOCKET_SIZE);
        assert!(!end0.signal().contains(Signal::WRITABLE));
        end1.read(false, &mut [0; 1]).unwrap();
        assert!(end0.signal().contains(Signal::WRITABLE));
    }

    #[test]
    fn test_threshold() {
        let (end0, end1) = Socket::create(0).unwrap();
        assert_eq!(end0.get_rx_tx_threshold(), (0, 0));

        // write
        assert_eq!(
            end0.set_write_threshold(SOCKET_SIZE * 2).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        // have space when setting threshold
        assert!(end0.set_write_threshold(10).is_ok());
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        assert_eq!(end0.get_rx_tx_threshold(), (0, 10));
        end0.write(&[0; SOCKET_SIZE - 9]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        // no space when setting threshold
        assert!(end0.set_write_threshold(20).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        end1.read(false, &mut [0; 10]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        end1.read(false, &mut [0; 1]).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        // disable threshold
        assert!(end0.set_write_threshold(0).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));

        // read
        assert_eq!(
            end0.set_read_threshold(SOCKET_SIZE * 2).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        // have data when setting threshold
        end1.write(&[0; 10]).unwrap();
        assert!(end0.set_read_threshold(10).is_ok());
        assert!(end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        assert_eq!(end0.get_rx_tx_threshold(), (10, 0));
        end0.read(false, &mut [0; 1]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        // no data when setting threshold
        end0.read(false, &mut [0; 10]).unwrap();
        assert!(end0.set_read_threshold(20).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_WRITE_THRESHOLD));
        end1.write(&[0; 10]).unwrap();
        assert!(!end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        end1.write(&[0; 10]).unwrap();
        assert!(end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
        // disable threshold
        assert!(end0.set_read_threshold(0).is_ok());
        assert!(!end0.signal().contains(Signal::SOCKET_READ_THRESHOLD));
    }

    #[test]
    fn test_shutdown() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[0; 10]).unwrap();

        assert!(end1.shutdown(true, false).is_ok());
        assert_eq!(end0.write(&[0; 1]).unwrap_err(), ZxError::BAD_STATE);
        assert!(!end0.signal().contains(Signal::WRITABLE));
        // buffered data can be read
        assert!(end1.signal().contains(Signal::READABLE));
        assert_eq!(end1.read(false, &mut [0; 20]).unwrap(), 10);
        // no more data
        assert!(!end1.signal().contains(Signal::READABLE));
        assert_eq!(
            end1.read(false, &mut [0; 20]).unwrap_err(),
            ZxError::BAD_STATE
        );
        // the opposite direction is still okay
        assert_eq!(end1.write(&[0; 1]).unwrap(), 1);
        assert_eq!(end0.read(false, &mut [0; 10]).unwrap(), 1);
    }

    #[test]
    fn test_drop() {
        let (end0, end1) = Socket::create(0).unwrap();
        end0.write(&[0; 10]).unwrap();

        drop(end0);
        assert!(!end1.signal().contains(Signal::WRITABLE));
        assert!(end1.signal().contains(Signal::PEER_CLOSED));
        assert_eq!(end1.write(&[0; 1]).unwrap_err(), ZxError::PEER_CLOSED);
        // buffered data can be read
        assert!(end1.signal().contains(Signal::READABLE));
        assert_eq!(end1.read(false, &mut [0; 20]).unwrap(), 10);
        // no more data
        assert!(!end1.signal().contains(Signal::READABLE));
        assert_eq!(
            end1.read(false, &mut [0; 20]).unwrap_err(),
            ZxError::PEER_CLOSED
        );
    }
}
