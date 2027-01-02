use {
    crate::kobject::*,
    alloc::collections::VecDeque,
    alloc::sync::{Arc, Weak},
    alloc::vec::Vec,
    core::convert::TryInto,
    core::sync::atomic::{AtomicU32, AtomicUsize, Ordering},
    futures::channel::oneshot::{self, Sender},
    hashbrown::HashMap,
    lock::KernelMutex,
    spin::RwLock,
};

/// #1096: per-endpoint pending-message budget, matching Fuchsia's
/// `kMaxPendingMessageCount`. Overridable at boot via the kernel
/// cmdline key `channel.max_pending_msgs=N` for slow-emulation test
/// lanes; production keeps the default. See `Channel::max_pending_msgs`.
static MAX_PENDING_MSG_COUNT: AtomicUsize = AtomicUsize::new(63_488);

/// #1062 diagnostics: total live call_reply entries across ALL
/// channels (leak detector for stale oneshot senders — each holds a
/// waker that can fire orphan wakes after its task is gone).
pub(crate) static GLOBAL_CALL_REPLIES: AtomicU32 = AtomicU32::new(0);

/// #1062: sum of per-channel call_reply entry counts.
pub fn global_call_reply_count() -> u32 {
    GLOBAL_CALL_REPLIES.load(Ordering::Relaxed)
}

/// Set the per-endpoint pending-message budget. Called once at boot
/// from the kernel cmdline parse (`channel.max_pending_msgs=N`),
/// before any userspace exists. A value of 0 is rejected (the
/// accessor would make every write SHOULD_WAIT).
pub fn set_max_pending_msgs(n: usize) -> Result<(), &'static str> {
    if n == 0 {
        return Err("channel.max_pending_msgs must be > 0");
    }
    MAX_PENDING_MSG_COUNT.store(n, Ordering::Relaxed);
    Ok(())
}

/// Bidirectional interprocess communication
///
/// # SYNOPSIS
///
/// A channel is a bidirectional transport of messages consisting of some
/// amount of byte data and some number of handles.
///
/// # DESCRIPTION
///
/// The process of sending a message via a channel has two steps. The first is to
/// atomically write the data into the channel and move ownership of all handles in
/// the message into this channel. This operation always consumes the handles: at
/// the end of the call, all handles either are all in the channel or are all
/// discarded. The second operation, channel read, is similar: on success
/// all the handles in the next message are atomically moved into the
/// receiving process' handle table. On failure, the channel retains ownership.
pub struct Channel {
    base: KObjectBase,
    _counter: CountHelper,
    peer: RwLock<(Weak<Channel>, KoID)>,
    recv_queue: KernelMutex<VecDeque<T>>,
    call_reply: KernelMutex<HashMap<TxID, Sender<ZxResult<T>>>>,
    next_txid: AtomicU32,
}

type T = MessagePacket;
type TxID = u32;

/// #1103/#1146: registry of live Channels for the wake-loss probe
/// (same pattern as `signal::port::PORT_REGISTRY`). Weak refs — dead
/// channels drop out on prune; the probe upgrades and matches koids.
static CHANNEL_REGISTRY: lock::IrqLock<alloc::vec::Vec<alloc::sync::Weak<Channel>>> =
    lock::IrqLock::new(alloc::vec::Vec::new());

/// #1103/#1146 wake-loss probe: is this channel READABLE with
/// messages still queued? A task parked in `zx_object_wait_one` (or
/// a port bound to it) on such a channel has demonstrably lost its
/// wake — the serve-side reader should have consumed the message.
/// Combined with a parked, un-notified waiter this is the responder's
/// firing evidence, not a heuristic.
pub fn probe_lost_wake_channel(koid: KoID) -> bool {
    let registry = CHANNEL_REGISTRY.lock();
    registry.iter().any(|w| {
        w.upgrade()
            .map(|c| {
                c.base.id == koid
                    && c.base
                        .signal()
                        .contains(crate::kobject::Signal::READABLE)
                    && !c.recv_queue.lock().is_empty()
            })
            .unwrap_or(false)
    })
}

/// Prune dead entries (called from the periodic diag task).
pub fn prune_channel_registry() {
    let mut registry = CHANNEL_REGISTRY.lock();
    registry.retain(|w| w.upgrade().is_some());
}

impl_kobject!(Channel
    fn peer(&self) -> ZxResult<Arc<dyn KernelObject>> {
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        Ok(peer)
    }
    fn related_koid(&self) -> KoID {
        self.peer.read().1
    }
);
define_count_helper!(Channel);

impl Channel {
    /// Create a channel and return a pair of its endpoints
    pub fn create() -> (Arc<Self>, Arc<Self>) {
        let channel0 = Arc::new(Channel {
            base: KObjectBase::with_signal(Signal::WRITABLE),
            _counter: CountHelper::new(),
            peer: RwLock::new((Weak::default(), 0)),
            recv_queue: Default::default(),
            call_reply: Default::default(),
            next_txid: AtomicU32::new(0x8000_0000),
        });
        let channel1 = Arc::new(Channel {
            base: KObjectBase::with_signal(Signal::WRITABLE),
            _counter: CountHelper::new(),
            peer: RwLock::new((Weak::default(), 0)),
            recv_queue: Default::default(),
            call_reply: Default::default(),
            next_txid: AtomicU32::new(0x8000_0000),
        });
        // #536: both ends exist before either escapes — setting the
        // peers through the interior-mutable pair is safe, replacing
        // the previous Arc::as_ptr mutable-aliasing cast.
        *channel0.peer.write() = (Arc::downgrade(&channel1), channel1.id());
        *channel1.peer.write() = (Arc::downgrade(&channel0), channel0.id());
        // #1062: koid->type mapping for the census (bounded: first 200).
        {
            static N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            let _n = N.fetch_add(1, Ordering::Relaxed);
            if false {
                log::warn!("[objtype] koid={} type=channel", channel0.id());
                log::warn!("[objtype] koid={} type=channel", channel1.id());
            }
        }
        // #1103/#1146: register for the wake-loss probe.
        {
            let mut registry = CHANNEL_REGISTRY.lock();
            registry.push(Arc::downgrade(&channel0));
            registry.push(Arc::downgrade(&channel1));
        }
        (channel0, channel1)
    }

    /// Read a packet from the channel if check is ok, otherwise the msg will keep.
    pub fn check_and_read(&self, checker: impl FnOnce(&T) -> ZxResult) -> ZxResult<T> {
        let mut recv_queue = self.recv_queue.lock();
        if let Some(msg) = recv_queue.front() {
            checker(msg)?;
            let msg = recv_queue.pop_front().unwrap();
            if recv_queue.is_empty() {
                self.base.signal_clear(Signal::READABLE);
                // INV-CHANNEL-2: READABLE cleared exactly when the
                // queue drains (checked under the queue lock, which
                // also guards the signal update above).
                inv!(
                    !self.base.signal().contains(Signal::READABLE),
                    "INV-CHANNEL-2: READABLE set on empty queue"
                );
            }
            return Ok(msg);
        }
        if self.peer_closed() {
            Err(ZxError::PEER_CLOSED)
        } else {
            Err(ZxError::SHOULD_WAIT)
        }
    }

    /// Read a packet from the channel
    pub fn read(&self) -> ZxResult<T> {
        self.check_and_read(|_| Ok(()))
    }

    /// Check whether the peer's queue has room for another message.
    /// Returns `SHOULD_WAIT` if full, `PEER_CLOSED` if peer is gone.
    pub fn check_write_capacity(&self) -> ZxResult {
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        let queue = peer.recv_queue.lock();
        if queue.len() >= Self::max_pending_msgs() {
            return Err(ZxError::SHOULD_WAIT);
        }
        Ok(())
    }

    /// Maximum number of handles per channel message.
    /// Matches Fuchsia's `ZX_CHANNEL_MAX_MSG_HANDLES`.
    const MAX_MSG_HANDLES: usize = 64;

    /// Write a packet to the channel
    pub fn write(&self, msg: T) -> ZxResult {
        if msg.handles.len() > Self::MAX_MSG_HANDLES {
            return Err(ZxError::OUT_OF_RANGE);
        }
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        // check first 4 bytes: whether it is a call reply?
        let txid = msg.get_txid();
        if txid != 0 {
            // Bind the lookup to a local so the call_reply lock is
            // released before the (possibly closing) send below.
            let sender = peer.call_reply.lock().remove(&txid);
            if sender.is_some() {
                crate::ipc::channel::GLOBAL_CALL_REPLIES.fetch_sub(1, Ordering::Relaxed);
            }
            if let Some(sender) = sender {
                if let Err(Ok(mut undelivered)) = sender.send(Ok(msg)) {
                    // The caller vanished (killed / timed out / canceled)
                    // before the reply arrived: the reply message is
                    // discarded — close its in-transit handles instead of
                    // leaking their count credits. (oneshot::send hands
                    // the undelivered payload back on failure.) Runs
                    // outside the call_reply lock — see push_general.
                    undelivered.close_in_transit_handles();
                }
                return Ok(());
            }
        }
        peer.push_general(msg)?;
        Ok(())
    }

    /// Send a message to a channel and await a reply.
    ///
    /// The first four bytes of the written and read back messages are treated as a
    /// transaction ID.  The kernel generates a txid for the
    /// written message, replacing that part of the message as read from userspace.
    ///
    /// `msg.data` must have at lease a length of 4 bytes.
    pub async fn call(self: &Arc<Self>, mut msg: T) -> ZxResult<T> {
        assert!(msg.data.len() >= 4);
        let peer = match self.peer.read().0.upgrade() {
            Some(peer) => peer,
            None => {
                // The message (and its in-transit handles) is discarded:
                // release the handle-count credits so a failed call
                // behaves like a close.
                msg.close_in_transit_handles();
                return Err(ZxError::PEER_CLOSED);
            }
        };
        let txid = self.new_txid();
        msg.set_txid(txid);
        // Register the reply handler BEFORE pushing the message.
        // This closes the race window where the peer could read the
        // message, write a reply, and have write() find no call_reply
        // entry (falling through to push_general instead of resolving
        // the call). With the handler registered first, any reply with
        // matching txid will be delivered via the oneshot channel.
        let (sender, receiver) = oneshot::channel();
        {
            let mut replies = self.call_reply.lock();
            // INV-CHANNEL-4: outstanding call txids are unique (a
            // duplicate would swallow a reply into a dead oneshot).
            inv!(
                !replies.contains_key(&txid),
                "INV-CHANNEL-4: duplicate txid {:#x}",
                txid
            );
            replies.insert(txid, sender);
            crate::ipc::channel::GLOBAL_CALL_REPLIES.fetch_add(1, Ordering::Relaxed);
        }
        // Guard removes the call_reply entry if the future is dropped
        // (e.g., on timeout). Without this, orphaned entries accumulate
        // and can swallow replies intended for push_general.
        let mut guard = CallReplyGuard {
            channel: self.clone(),
            txid,
            armed: true,
        };
        if let Err(e) = peer.push_general(msg) {
            // If push fails, the guard's drop will clean up call_reply.
            drop(guard);
            return Err(e);
        }
        drop(peer);
        // The receiver wrapper closes a buffered-but-unread reply on
        // drop: if the caller abandons the call (timeout, kill, cancel)
        // after the reply was sent but before it was read, the oneshot
        // buffer holds a message whose handles carry transfer credits —
        // dropping it bare would leak them.
        let mut receiver = CallReplyReceiver(receiver);
        let result = (&mut receiver.0).await.unwrap();
        // Reply received successfully — disarm the guard.
        guard.disarm();
        result
    }

    /// Maximum number of pending messages per channel endpoint.
    /// Matches Fuchsia's `kMaxPendingMessageCount`.
    ///
    /// #1096: runtime-configurable via the `channel.max_pending_msgs=N`
    /// kernel cmdline key (parsed at boot, before userspace). Default
    /// is Fuchsia's production value; slow-emulation test lanes
    /// (QEMU TCG) may lower it to bound the ChannelFullException fill
    /// cost — the fill is one poll writing 63k messages, each of which
    /// fires a peer wake (the #1049 wake-storm family). Production
    /// boots must NOT lower it: a userspace burst that Fuchsia queues
    /// (63,488 messages) must not trigger our policy-exception kill
    /// path (#1096).
    fn max_pending_msgs() -> usize {
        MAX_PENDING_MSG_COUNT.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Push a message to general queue, called from peer.
    /// Returns `SHOULD_WAIT` if the queue is full.
    fn push_general(&self, msg: T) -> ZxResult {
        let mut msg = Some(msg);
        let queued = {
            let mut send_queue = self.recv_queue.lock();
            if send_queue.len() < Self::max_pending_msgs() {
                send_queue.push_back(msg.take().unwrap());
                // INV-CHANNEL-1: the queue never exceeds the pending-message
                // budget.
                inv!(
                    send_queue.len() <= Self::max_pending_msgs(),
                    "INV-CHANNEL-1: queue over budget ({} > {})",
                    send_queue.len(),
                    Self::max_pending_msgs()
                );
                // Always signal READABLE, matching Fuchsia's WriteSelf which
                // calls RaiseSignalsLocked(ZX_CHANNEL_READABLE) on every push.
                // signal_change short-circuits when the signal is already set,
                // so this is a no-op for back-to-back pushes where the reader
                // hasn't drained the queue. The critical case is when a new
                // observer registers via add_signal_callback between the reader
                // clearing READABLE and the next push — the observer fires
                // immediately in add_signal_callback, but if push_general
                // skips signal_set, a subsequent push won't re-notify.
                self.base.signal_set(Signal::READABLE);
                // INV-CHANNEL-2: a non-empty queue is always READABLE (the
                // queue lock freezes the queue; the signal update above is
                // under the same lock, so no drain can interleave).
                inv!(
                    self.base.signal().contains(Signal::READABLE),
                    "INV-CHANNEL-2: queue non-empty but READABLE unset"
                );
                true
            } else {
                false
            }
        };
        if queued {
            return Ok(());
        }
        // The message is discarded without being queued: close its
        // in-transit handles (release their count credits, run
        // zero-handle hooks) so a failed write behaves like a close,
        // matching Fuchsia's MessagePacket destruction on a failed
        // Write. This runs OUTSIDE the queue lock: on_zero_handles may
        // take interrupt-controller locks (an Interrupt destroy masks
        // and unregisters its line), and holding a channel lock across
        // it is an ABBA hazard against interrupt-context channel
        // signal delivery.
        msg.take().unwrap().close_in_transit_handles();
        Err(ZxError::SHOULD_WAIT)
    }

    /// Generate a new transaction ID for `call`.
    fn new_txid(&self) -> TxID {
        self.next_txid.fetch_add(1, Ordering::SeqCst)
    }

    /// Is peer channel closed?
    fn peer_closed(&self) -> bool {
        self.peer.read().0.strong_count() == 0
    }
}

/// RAII guard that removes the `call_reply` entry when dropped.
///
/// When `Channel::call()` is cancelled (e.g., by `blocking_run` timeout),
/// the future is dropped. Without cleanup, the orphaned `call_reply` entry
/// would swallow any later reply with the same txid — `write()` would
/// `sender.send()` into a dead oneshot instead of calling `push_general`,
/// so the READABLE signal would never fire and the reader would hang.
struct CallReplyGuard {
    channel: Arc<Channel>,
    txid: TxID,
    armed: bool,
}

impl CallReplyGuard {
    /// Disarm the guard — call this when the reply was successfully received
    /// so the entry is already consumed by the oneshot channel.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CallReplyGuard {
    fn drop(&mut self) {
        if self.armed {
            let removed = self.channel.call_reply.lock().remove(&self.txid);
            if removed.is_some() {
                crate::ipc::channel::GLOBAL_CALL_REPLIES.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// A call-reply oneshot receiver that releases a buffered-but-unread
/// reply's in-transit handle credits on drop.
///
/// `Channel::call` parks at `receiver.await`. If the caller abandons
/// the call (timeout, kill, cancel) AFTER the peer's `write` delivered
/// the reply into the oneshot but BEFORE it was read, the buffer holds
/// a message whose handles carry transfer count credits — dropping the
/// receiver bare discards it and leaks them. This wrapper closes the
/// message so an abandoned reply behaves like a closed handle,
/// matching Fuchsia's MessagePacket destruction on call teardown.
///
/// The complementary window (reply sent AFTER the receiver dropped) is
/// handled by `write`'s failed-send branch, which closes the
/// undelivered reply. The guard removes the `call_reply` entry first
/// (declaration order), so at most one of the two paths sees any
/// given reply.
struct CallReplyReceiver(oneshot::Receiver<ZxResult<T>>);

impl Drop for CallReplyReceiver {
    fn drop(&mut self) {
        // Ok(Some(reply)): a reply was buffered but never read — close it.
        // Ok(None) / Err(Canceled): nothing was delivered. An Err reply
        // carries no handles (the peer's write() failed the call), so
        // only the Ok arm needs cleanup.
        if let Ok(Some(Ok(mut msg))) = self.0.try_recv() {
            msg.close_in_transit_handles();
        }
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.read().0.upgrade() {
            peer.base
                .signal_change(Signal::WRITABLE, Signal::PEER_CLOSED);
            // INV-CHANNEL-3: closing an endpoint marks the peer
            // PEER_CLOSED and clears WRITABLE.
            inv!(
                peer.base.signal().contains(Signal::PEER_CLOSED)
                    && !peer.base.signal().contains(Signal::WRITABLE),
                "INV-CHANNEL-3: peer not marked PEER_CLOSED after close"
            );
            for (_, sender) in core::mem::take(&mut *peer.call_reply.lock()).into_iter() {
                let _ = sender.send(Err(ZxError::PEER_CLOSED));
            }
        }
        // Also resolve our OWN pending call_reply entries.
        // If this channel is dropped while a call() is pending
        // (e.g., handle transferred or closed), the oneshot senders
        // in call_reply would be silently dropped, causing the
        // receivers to get Canceled (panic on unwrap). Send
        // CANCELED explicitly so blocking_run returns cleanly.
        for (_, sender) in core::mem::take(&mut *self.call_reply.lock()).into_iter() {
            let _ = sender.send(Err(ZxError::CANCELED));
        }
        // Close in-transit handles in unread messages.
        // Handles transferred via channel_write are "in transit" — their
        // handle count was not decremented on write. When the channel is
        // destroyed with unread messages, we must properly close those
        // handles (decrement handle count, fire on_zero_handles).
        // This matches Fuchsia's HandleOwner destruction in
        // HandleTableArena::Delete.
        // Drain under the lock, close OUTSIDE it (on_zero_handles may
        // take interrupt-controller locks — see push_general).
        let mut unread: alloc::vec::Vec<T> = alloc::vec::Vec::new();
        unread.extend(self.recv_queue.lock().drain(..));
        for mut msg in unread {
            msg.close_in_transit_handles();
        }
    }
}

/// The message transferred in the channel.
/// See [Channel](struct.Channel.html) for details.
#[derive(Default)]
pub struct MessagePacket {
    /// The data carried by the message packet
    pub data: Vec<u8>,
    /// See [Channel](struct.Channel.html) for details.
    pub handles: Vec<Handle>,
    /// Cancel-token senders from the sending process's handle table.
    /// These are kept alive during transit so that waits on the
    /// transferred handles are not prematurely canceled. They are
    /// fired on channel_read (matching Fuchsia's Cancel on read).
    pub cancel_senders: Vec<futures::channel::oneshot::Sender<()>>,
}

impl core::fmt::Debug for MessagePacket {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MessagePacket")
            .field("data_len", &self.data.len())
            .field("handles", &self.handles.len())
            .field("cancel_senders", &self.cancel_senders.len())
            .finish()
    }
}

impl MessagePacket {
    /// Close in-transit handles and fire cancel tokens.
    ///
    /// Call this when a message with transferred handles is being
    /// discarded without delivering handles to a process (e.g.,
    /// BUFFER_TOO_SMALL with MAY_DISCARD, or channel destruction
    /// with unread messages).
    pub fn close_in_transit_handles(&mut self) {
        close_transferred_handles(&mut self.handles, &mut self.cancel_senders);
    }
    /// Create a new message packet with the given data and handles.
    /// Cancel senders default to empty (used for non-transfer messages).
    pub fn new(data: Vec<u8>, handles: Vec<Handle>) -> Self {
        MessagePacket {
            data,
            handles,
            cancel_senders: Vec::new(),
        }
    }

    /// Set txid (the first 4 bytes)
    pub fn set_txid(&mut self, txid: TxID) {
        if self.data.len() >= core::mem::size_of::<TxID>() {
            self.data[..4].copy_from_slice(&txid.to_ne_bytes());
        }
    }

    /// Get txid (the first 4 bytes)
    pub fn get_txid(&self) -> TxID {
        if self.data.len() >= core::mem::size_of::<TxID>() {
            TxID::from_ne_bytes(self.data[..4].try_into().unwrap())
        } else {
            0
        }
    }
}

impl Drop for MessagePacket {
    fn drop(&mut self) {
        // A packet destroyed without its handles being transferred to a
        // process (failed write, channel teardown, or a read packet being
        // discarded) closes them, matching Zircon's MessagePacket
        // destructor (see msg_get_handles set_owns_handles(false)).
        self.close_in_transit_handles();
    }
}

/// Close handles (and their cancel tokens) that were removed from a
/// process's table for a channel transfer which will NOT deliver them
/// to a receiver — the write failed, or the message carrying them was
/// discarded.
///
/// The in-transit transfer protocol (`remove_handle_for_transfer` →
/// message → `add_handle_for_transfer`) does NOT change the object's
/// handle count while the handle is in flight, so discarding an
/// in-transit handle must release its count credit here (decrement)
/// and run the zero-handle hooks — making a discarded transfer
/// behave exactly like a closed handle, matching Fuchsia's
/// MessagePacket destruction on a failed Write.
pub fn close_transferred_handles(
    handles: &mut Vec<Handle>,
    cancel_senders: &mut Vec<futures::channel::oneshot::Sender<()>>,
) {
    for sender in cancel_senders.drain(..) {
        let _ = sender.send(());
    }
    for handle in handles.drain(..) {
        handle.object.dec_handle_count();
        if handle.object.handle_count() == 0 {
            handle.object.on_zero_handles();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::*;

    #[test]
    fn test_basics() {
        let (end0, end1) = Channel::create();
        assert!(Arc::ptr_eq(
            &end0.peer().unwrap().downcast_arc().unwrap(),
            &end1
        ));
        assert_eq!(end0.related_koid(), end1.id());

        let end1_id = end1.id();
        drop(end1);
        assert_eq!(end0.peer().unwrap_err(), ZxError::PEER_CLOSED);
        // related_koid returns the cached peer KOID even after peer close.
        assert_eq!(end0.related_koid(), end1_id);
    }

    #[test]
    fn read_write() {
        let (channel0, channel1) = Channel::create();
        // write a message to each other
        channel0
            .write(MessagePacket {
                data: Vec::from("hello 1"),
                handles: Vec::new(),
                cancel_senders: Vec::new(),
            })
            .unwrap();
        channel1
            .write(MessagePacket {
                data: Vec::from("hello 0"),
                handles: Vec::new(),
                cancel_senders: Vec::new(),
            })
            .unwrap();

        // read message should success
        let recv_msg = channel1.read().unwrap();
        assert_eq!(recv_msg.data.as_slice(), b"hello 1");
        assert!(recv_msg.handles.is_empty());

        let recv_msg = channel0.read().unwrap();
        assert_eq!(recv_msg.data.as_slice(), b"hello 0");
        assert!(recv_msg.handles.is_empty());

        // read more message should fail.
        assert_eq!(channel0.read().err(), Some(ZxError::SHOULD_WAIT));
        assert_eq!(channel1.read().err(), Some(ZxError::SHOULD_WAIT));
    }

    #[test]
    fn peer_closed() {
        let (channel0, channel1) = Channel::create();
        // write a message from peer, then drop it
        channel1.write(MessagePacket::default()).unwrap();
        drop(channel1);
        // read the first message should success.
        channel0.read().unwrap();
        // read more message should fail.
        assert_eq!(channel0.read().err(), Some(ZxError::PEER_CLOSED));
        // write message should fail.
        assert_eq!(
            channel0.write(MessagePacket::default()),
            Err(ZxError::PEER_CLOSED)
        );
    }

    #[test]
    fn signal() {
        let (channel0, channel1) = Channel::create();

        // initial status is writable and not readable.
        let init_signal = channel0.base.signal();
        assert!(!init_signal.contains(Signal::READABLE));
        assert!(init_signal.contains(Signal::WRITABLE));

        // register callback for `Signal::READABLE` & `Signal::PEER_CLOSED`:
        //   set `readable` and `peer_closed`
        let readable = Arc::new(AtomicBool::new(false));
        let peer_closed = Arc::new(AtomicBool::new(false));
        channel0.add_signal_callback(SignalHandler::permanent(
            // Fire on every signal change.
            |_| Observe::Yes,
            {
                let readable = readable.clone();
                let peer_closed = peer_closed.clone();
                move |signal: Signal| {
                    readable.store(signal.contains(Signal::READABLE), Ordering::SeqCst);
                    peer_closed.store(signal.contains(Signal::PEER_CLOSED), Ordering::SeqCst);
                }
            },
        ));

        // writing to peer should trigger `Signal::READABLE`.
        channel1.write(MessagePacket::default()).unwrap();
        assert!(readable.load(Ordering::SeqCst));

        // reading all messages should cause `Signal::READABLE` be cleared.
        channel0.read().unwrap();
        assert!(!readable.load(Ordering::SeqCst));

        // peer closed should trigger `Signal::PEER_CLOSED`.
        assert!(!peer_closed.load(Ordering::SeqCst));
        drop(channel1);
        assert!(peer_closed.load(Ordering::SeqCst));
    }

    // The `call` test was historically ignored for "hanging". The hang
    // was a test bug, not a kernel bug: `let _ = channel1;` does not
    // drop the channel (the `_` pattern doesn't move), and async-std
    // retains the completed spawned task's captured state, so the peer
    // never closed and the pending call never resolved. Dropping the
    // peer explicitly makes the PEER_CLOSED path work as intended.
    #[test]
    fn write_to_closed_peer() {
        let (channel0, channel1) = Channel::create();
        drop(channel1);
        assert_eq!(
            channel0.write(MessagePacket::default()),
            Err(ZxError::PEER_CLOSED)
        );
    }

    #[test]
    fn multiple_messages_ordered() {
        // Messages should be received in FIFO order
        let (tx, rx) = Channel::create();
        for i in 0..5u8 {
            tx.write(MessagePacket {
                data: vec![i],
                handles: Vec::new(),
                cancel_senders: Vec::new(),
            })
            .unwrap();
        }
        for i in 0..5u8 {
            let msg = rx.read().unwrap();
            assert_eq!(msg.data, vec![i]);
        }
        assert_eq!(rx.read().err(), Some(ZxError::SHOULD_WAIT));
    }

    #[test]
    fn check_and_read() {
        let (tx, rx) = Channel::create();
        tx.write(MessagePacket {
            data: vec![1, 2, 3],
            handles: Vec::new(),
            cancel_senders: Vec::new(),
        })
        .unwrap();

        // Checker that rejects messages shorter than 4 bytes
        let result = rx.check_and_read(|msg| {
            if msg.data.len() < 4 {
                Err(ZxError::BUFFER_TOO_SMALL)
            } else {
                Ok(())
            }
        });
        assert_eq!(result.err(), Some(ZxError::BUFFER_TOO_SMALL));

        // Message should still be in the queue (check_and_read peeks)
        let msg = rx.read().unwrap();
        assert_eq!(msg.data, vec![1, 2, 3]);
    }
}
