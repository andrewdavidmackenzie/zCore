pub use self::port_packet::*;
// Port::inner uses InterruptSpinLock (not KernelMutex) because
use core::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// #1062 diagnostics: global port packet counters. queued/dequeued
/// deltas over time separate a frozen producer from lost delivery:
/// if queued advances but dequeued stalls, packets pile up with no
/// waiter taking them; if both stall, producers froze first.
pub(crate) static PORT_PACKETS_QUEUED: AtomicU64 = AtomicU64::new(0);
pub(crate) static PORT_PACKETS_DEQUEUED: AtomicU64 = AtomicU64::new(0);
const PORT_COUNTER_LOG_INTERVAL: u64 = 100_000;

/// #1062 diagnostics: registry of all live Ports, for the periodic
/// port-state dump. Weak refs — dead ports drop out naturally.
static PORT_REGISTRY: IrqLock<alloc::vec::Vec<alloc::sync::Weak<Port>>> =
    IrqLock::new(alloc::vec::Vec::new());

/// #1062 diagnostics: spawn the periodic port dumper. Call once at
/// boot. Every 30 s, logs every port that has queued packets or many
/// signal callbacks: koid, queue depth, READABLE state, callback
/// count. Cross-referenced with the stranded-task dump's wait_obj,
/// this answers for each victim port: packets queued but unconsumed?
/// signal asserted but no wake? callbacks piled up (leak)?
pub fn spawn_port_diag_task() {
    hal_impl::thread::spawn(async move {
        loop {
            hal_impl::thread::sleep_until(
                hal_impl::timer::timer_now() + core::time::Duration::from_secs(30),
            )
            .await;
            executor::lost_wake_sweep_once();
            crate::ipc::prune_channel_registry();
            let top = crate::kobject::CALLBACK_CENSUS.top5();
            let mut top_str = alloc::string::String::new();
            for (i, (koid, count)) in top.iter().enumerate() {
                if i > 0 {
                    top_str.push(' ');
                }
                use core::fmt::Write;
                let _ = write!(top_str, "{koid}:{count}");
            }
            warn!(
                "[leakdiag] signal_callbacks={} call_replies={} top=[{}]",
                crate::kobject::global_signal_callback_count(),
                crate::ipc::global_call_reply_count(),
                top_str
            );
            let mut registry = PORT_REGISTRY.lock();
            registry.retain(|w| w.upgrade().is_some());
            for w in registry.iter() {
                let Some(port) = w.upgrade() else { continue };
                // #1062: packet source-koid census for queued packets —
                // the zombie object feeding the dispatcher storm gets
                // named by the dominant source. One lock covers count
                // and census.
                let (q, sources) = {
                    let inner = port.inner.lock();
                    let mut counts: alloc::collections::BTreeMap<KoID, usize> =
                        alloc::collections::BTreeMap::new();
                    for pkt in inner.queue.iter() {
                        *counts.entry(pkt.source_koid).or_insert(0) += 1;
                    }
                    (inner.queue.len(), counts)
                };
                let cbs = port.base.signal_callback_count();
                if q == 0 && cbs < 20 {
                    continue;
                }
                let readable = port
                    .base
                    .signal()
                    .contains(crate::kobject::Signal::READABLE);
                // Top-4 sources, compact.
                let mut src_str = alloc::string::String::new();
                let mut entries: alloc::vec::Vec<_> = sources.into_iter().collect();
                entries.sort_by_key(|(_, c)| core::cmp::Reverse(*c));
                for (i, (koid, count)) in entries.iter().take(4).enumerate() {
                    if i > 0 {
                        src_str.push(' ');
                    }
                    use core::fmt::Write;
                    let _ = write!(src_str, "{koid}:{count}");
                }
                warn!(
                    "[portdiag] koid={} queue={} readable={} callbacks={} pushes={} sources=[{}]",
                    port.base.id,
                    q,
                    readable,
                    cbs,
                    port.push_count.load(core::sync::atomic::Ordering::Relaxed),
                    src_str
                );
            }
        }
    });
}
/// #1103/#1146 wake-loss probe for the executor responder, port part.
/// Two evidence classes, both demonstrated (not heuristic) losses:
///
/// (a) **waiter-side loss**: the port is READABLE with packets still
///     queued — a task parked in `zx_port_wait` on it lost its
///     `wait_signal(READABLE)` wake (the oneshot fired into a stale
///     or recycled waker slot, or was lost at registration).
///
/// (b) **push-side loss**: a live LEVEL-triggered subscription whose
///     source object is CURRENTLY signalled with the watched signal,
///     but no packet for `(source, key)` is queued. The delivery
///     callback never pushed (lost registration / lost transition
///     callback). Re-delivers the exact packet the lost callback
///     would have pushed — atomically with the queue check, under
///     the port lock, mirroring `push_if_not_cancelled`'s pattern —
///     so a racing healthy delivery cannot double-deliver. EDGE
///     subscriptions are excluded: a signalled source with no packet
///     is their normal post-delivery steady state.
///
/// Returns true when the responder should also re-arm the waiter's
/// waker slot (heals a lost port-side oneshot on top of a healed push).
///
/// Lock order: registry → port.inner (same as the periodic diag dump).
pub fn probe_lost_wake_port(koid: KoID) -> bool {
    let registry = PORT_REGISTRY.lock();
    for w in registry.iter() {
        let Some(p) = w.upgrade() else { continue };
        if p.base.id != koid {
            continue;
        }
        let mut inner = p.inner.lock();
        // (a) waiter-side loss.
        if p.base.signal().contains(crate::kobject::Signal::READABLE) && !inner.queue.is_empty() {
            return true;
        }
        // (b) push-side loss: re-deliver under the same lock hold so
        // the check-then-push is atomic against healthy deliveries.
        // Two phases to satisfy the borrow checker: find the first
        // candidate (immutable borrow ends), then push — the lock is
        // held throughout, so nothing can change in between.
        let mut candidate: Option<(KoID, u64, Signal, u32, bool, Arc<AtomicBool>)> = None;
        for ((source_koid, key), entry) in inner.async_subscriptions.iter() {
            if entry.edge {
                continue;
            }
            let Some(source) = entry.source.upgrade() else {
                continue;
            };
            let current = source.signal();
            if (current & entry.signal).is_empty() {
                continue;
            }
            let already_queued = inner
                .queue
                .iter()
                .any(|qp| qp.source_koid == *source_koid && qp.packet.key == *key);
            if already_queued {
                continue;
            }
            // Retire-by-flag: the oldest generation (a late healthy
            // callback firing later must not push a duplicate).
            let Some(retire_flag) = entry.flags.first().cloned() else {
                continue;
            };
            candidate = Some((
                *source_koid,
                *key,
                entry.signal,
                current.bits(),
                entry.timestamp,
                retire_flag,
            ));
            break;
        }
        if let Some((source_koid, key, signal, observed_bits, timestamp, retire_flag)) = candidate {
            // Re-deliver what the lost callback would have pushed.
            // #1103: bounded by construction — a re-delivered packet
            // is indistinguishable from a healthy one and the
            // subscription generation is retired below exactly as a
            // healthy delivery would retire it.
            let ts = if timestamp {
                hal_impl::timer::timer_now().as_nanos() as u64
            } else {
                0
            };
            let pkt = PortPacketRepr {
                key,
                status: ZxError::OK,
                data: PayloadRepr::Signal(PacketSignal {
                    trigger: signal,
                    observed: Signal::from_bits_truncate(observed_bits),
                    count: 1,
                    timestamp: ts,
                    _reserved1: 0,
                }),
            };
            log::warn!(
                "[wake-respond] re-delivering lost packet: port={} src={} key={:#x}",
                koid,
                source_koid,
                key
            );
            inner.queue.push_back(QueuedPacket {
                packet: pkt.into(),
                source_koid,
            });
            p.push_count.fetch_add(1, AtomicOrdering::Relaxed);
            PORT_PACKETS_QUEUED.fetch_add(1, AtomicOrdering::Relaxed);
            p.base.signal_set(crate::kobject::Signal::READABLE);
            // Retire this subscription generation exactly like a
            // healthy delivery would (its packet is now queued; a
            // late healthy callback firing later must not push a
            // duplicate).
            retire_flag.store(true, core::sync::atomic::Ordering::Relaxed);
            return true;
        }
        // Only (b)-less, (a)-less ports get here: no evidence.
        return false;
    }
    false
}

// port.push is called from signal callbacks which fire in timer
// interrupt context via signal_set → callback chain.
use crate::kobject::*;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use bitflags::bitflags;
use core::sync::atomic::AtomicBool;
use lock::IrqLock;

#[path = "port_packet.rs"]
mod port_packet;

const MAX_ALLOCATED_PACKET_COUNT: usize = 16 * 1024;
/// Per-port packet limit. Fuchsia uses 4096 (kMaxAllocatedPacketCountPerPort).
const MAX_ALLOCATED_PACKET_COUNT_PER_PORT: usize = MAX_ALLOCATED_PACKET_COUNT / 4;

/// Signaling and mailbox primitive
///
/// ## SYNOPSIS
///
/// Ports allow threads to wait for packets to be delivered from various
/// events. These events include explicit queueing on the port,
/// asynchronous waits on other handles bound to the port, and
/// asynchronous message delivery from IPC transports.
pub struct Port {
    base: KObjectBase,
    options: PortOptions,
    inner: IrqLock<PortInner>,
    /// #1062 diagnostics: total packets ever pushed to this port.
    /// [portdiag] prints it so push deltas across the freeze show
    /// which ports still receive packets and which producers died.
    push_count: AtomicU64,
}

impl_kobject!(Port);

/// A queued packet with optional source-tracking for signal packets.
/// The `source_koid` allows `port_cancel` to remove already-queued
/// packets that match a `(source, key)` pair.
struct QueuedPacket {
    packet: PortPacket,
    /// Source object koid for signal packets; 0 for user packets.
    source_koid: KoID,
}

#[derive(Default)]
struct PortInner {
    queue: VecDeque<QueuedPacket>,
    interrupt_queue: VecDeque<PortInterruptPacket>,
    interrupt_grave: BTreeSet<u64>,
    interrupt_pid: u64,
    /// Cancellation flags for signal callbacks registered by wait_async.
    /// Keyed by (source_koid, key). When port_cancel is called, the flag
    /// is set to true and the callback will remove itself on next invocation.
    /// #1062: the entry also carries the source object and the
    /// registration ids of the callbacks on it, so cancellation can
    /// WITHDRAW them directly — the old design left them registered
    /// until a signal change polled the predicate, leaking one
    /// observer per wait_async at dispatcher rates (~500/s observed:
    /// 310k accumulated callbacks in a 600s KVM boot, holding stale
    /// wakers that fire orphan wakes and starve the wake machinery).
    async_subscriptions: BTreeMap<(KoID, u64), PortSubscriptionEntry>,
}

/// One wait_async binding's cancellation state.
struct PortSubscriptionEntry {
    /// Cancellation flags (one per registered callback generation).
    flags: Vec<Arc<AtomicBool>>,
    /// The source object (weak — the object outliving the port is
    /// fine; the entry is inert when it's gone).
    source: Weak<dyn crate::kobject::KernelObject>,
    /// Registration ids of the callbacks this binding placed on the
    /// source object.
    callback_ids: Vec<u64>,
    /// #1103/#1146: the watched signal set, the trigger mode and the
    /// timestamp option — recorded so the wake-loss probe can tell a
    /// LOST PUSH (source signalled, subscription live, no packet
    /// queued) from a delivered one, and re-deliver the exact packet
    /// the lost callback would have pushed.
    signal: Signal,
    edge: bool,
    timestamp: bool,
}

#[derive(Debug)]
struct PortInterruptPacket {
    timestamp: i64,
    key: u64,
    pid: u64,
}

impl From<PortInterruptPacket> for PacketInterrupt {
    fn from(packet: PortInterruptPacket) -> Self {
        PacketInterrupt {
            timestamp: packet.timestamp,
            _reserved0: 0,
            _reserved1: 0,
            _reserved2: 0,
        }
    }
}

impl Port {
    /// Create a new `Port`.
    pub fn new(options: u32) -> ZxResult<Arc<Self>> {
        let port = Arc::new(Port {
            base: KObjectBase::default(),
            options: PortOptions::from_bits(options).ok_or(ZxError::INVALID_ARGS)?,
            inner: IrqLock::default(),
            push_count: AtomicU64::new(0),
        });
        // #1062: register for the periodic port-state dump.
        PORT_REGISTRY
            .lock()
            .push(alloc::sync::Arc::downgrade(&port));
        {
            static N: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            let _n = N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if false {
                log::warn!("[objtype] koid={} type=port", port.base.id);
            }
        }
        Ok(port)
    }

    /// Register an async signal subscription for cancellation tracking.
    ///
    /// Returns a shared cancellation flag. When the flag is set to `true`,
    /// the signal callback will remove itself on its next invocation.
    /// #1103/#1146: also records the watched signal/trigger mode for
    /// the wake-loss probe (lost-push detection and re-delivery).
    pub fn register_async(
        &self,
        source_koid: KoID,
        key: u64,
        source: &Arc<dyn crate::kobject::KernelObject>,
        signal: Signal,
        edge: bool,
        timestamp: bool,
    ) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut inner = self.inner.lock();
        inner
            .async_subscriptions
            .entry((source_koid, key))
            .or_insert_with(|| PortSubscriptionEntry {
                flags: Vec::new(),
                source: Arc::downgrade(source),
                callback_ids: Vec::new(),
                signal,
                edge,
                timestamp,
            })
            .flags
            .push(flag.clone());
        flag
    }

    /// #1062: record the registration id of a callback this binding
    /// placed on its source object, so cancellation can withdraw it.
    pub fn record_async_callback(&self, source_koid: KoID, key: u64, callback_id: u64) {
        let mut inner = self.inner.lock();
        if let Some(entry) = inner.async_subscriptions.get_mut(&(source_koid, key)) {
            entry.callback_ids.push(callback_id);
        }
    }

    /// Cancel async signal subscriptions only (no queue drain).
    ///
    /// Used internally after one-shot signal delivery to clean up the
    /// subscription entry without removing the just-queued packet.
    pub fn cancel_async(&self, source_koid: KoID, key: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        #[cfg(feature = "invariant-checks")]
        let had_entry = inner.async_subscriptions.contains_key(&(source_koid, key));
        if let Some(entry) = inner.async_subscriptions.remove(&(source_koid, key)) {
            // #1062: withdraw our callbacks from the source object —
            // they would otherwise sit registered until a signal
            // change polled their predicate (the observer leak).
            if let Some(source) = entry.source.upgrade() {
                for id in &entry.callback_ids {
                    source.remove_signal_callback(*id);
                }
            }
            for flag in entry.flags {
                flag.store(true, core::sync::atomic::Ordering::Relaxed);
            }
            // INV-PORT-2: a successful cancel removes the subscription
            // entry entirely — a stale entry would swallow later
            // re-registrations' cancels.
            inv!(had_entry);
            inv!(
                !inner.async_subscriptions.contains_key(&(source_koid, key)),
                "INV-PORT-2: cancel left the subscription entry behind"
            );
            Ok(())
        } else {
            inv!(!had_entry);
            Err(ZxError::NOT_FOUND)
        }
    }

    /// Retire the single subscription identified by `token`, leaving
    /// any other subscriptions for the same (source, key) — e.g. a
    /// fresh re-arm by a consumer that already dequeued the packet —
    /// intact.
    ///
    /// Called after one-shot delivery: key-wide `cancel_async` there
    /// would race with a consumer that re-armed the same source and
    /// key between the packet's enqueue and this cleanup, silently
    /// cancelling the new subscription.
    pub fn retire_async(&self, source_koid: KoID, key: u64, token: &Arc<AtomicBool>) {
        let mut inner = self.inner.lock();
        let mut remove_entry = false;
        if let Some(entry) = inner.async_subscriptions.get_mut(&(source_koid, key)) {
            entry.flags.retain(|f| !Arc::ptr_eq(f, token));
            remove_entry = entry.flags.is_empty();
        }
        if remove_entry {
            if let Some(entry) = inner.async_subscriptions.remove(&(source_koid, key)) {
                // #1062: the one-shot callback already fired (that's
                // what retire means) so it was consumed from the
                // object's list; withdrawing by id is a harmless
                // no-op that also covers deferred/edge registrations.
                if let Some(source) = entry.source.upgrade() {
                    for id in &entry.callback_ids {
                        source.remove_signal_callback(*id);
                    }
                }
            }
        }
    }

    /// Cancel async signal subscriptions AND drain queued signal packets.
    ///
    /// This is the full cancel used by `zx_port_cancel` — it removes
    /// pending callbacks AND already-queued packets matching `(source, key)`.
    ///
    /// Returns `Ok(())` if anything matched, `Err(NOT_FOUND)` otherwise.
    pub fn cancel_async_and_drain(&self, source_koid: KoID, key: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        let mut found = false;
        // Cancel pending subscription callbacks. #1062: also withdraw
        // the object-side callbacks (the observer leak — see
        // PortSubscriptionEntry).
        if let Some(entry) = inner.async_subscriptions.remove(&(source_koid, key)) {
            if let Some(source) = entry.source.upgrade() {
                for id in &entry.callback_ids {
                    source.remove_signal_callback(*id);
                }
            }
            for flag in entry.flags {
                flag.store(true, core::sync::atomic::Ordering::Relaxed);
            }
            found = true;
        }
        // Remove already-queued signal packets matching (source, key).
        let before = inner.queue.len();
        inner
            .queue
            .retain(|qp| !(qp.source_koid == source_koid && qp.packet.key == key));
        if inner.queue.len() < before {
            found = true;
        }
        // Clear READABLE while still holding the inner lock to prevent
        // a race with concurrent push_with_source.
        let has_interrupt = self.can_bind_to_interrupt() && !inner.interrupt_queue.is_empty();
        if inner.queue.is_empty() && !has_interrupt {
            self.base.signal_clear(Signal::READABLE);
        }
        drop(inner);
        if found {
            Ok(())
        } else {
            Err(ZxError::NOT_FOUND)
        }
    }

    /// Cancel all async waits matching the given key, regardless of source.
    pub fn cancel_by_key(&self, key: u64) -> ZxResult {
        let mut inner = self.inner.lock();
        let mut found = false;
        let matching: alloc::vec::Vec<_> = inner
            .async_subscriptions
            .keys()
            .filter(|(_, k)| *k == key)
            .cloned()
            .collect();
        if !matching.is_empty() {
            found = true;
        }
        for compound_key in matching {
            if let Some(entry) = inner.async_subscriptions.remove(&compound_key) {
                if let Some(source) = entry.source.upgrade() {
                    for id in &entry.callback_ids {
                        source.remove_signal_callback(*id);
                    }
                }
                for flag in entry.flags {
                    flag.store(true, core::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        // Remove ALL queued packets matching the key, including user packets.
        // Fuchsia's port_cancel_key removes both async-wait and user packets.
        let before = inner.queue.len();
        inner.queue.retain(|qp| qp.packet.key != key);
        if inner.queue.len() < before {
            found = true;
        }
        // Clear READABLE while still holding the inner lock.
        let has_interrupt = self.can_bind_to_interrupt() && !inner.interrupt_queue.is_empty();
        if inner.queue.is_empty() && !has_interrupt {
            self.base.signal_clear(Signal::READABLE);
        }
        drop(inner);
        if found {
            Ok(())
        } else {
            Err(ZxError::NOT_FOUND)
        }
    }

    /// Push a `packet` into the port.
    pub fn push(&self, packet: impl Into<PortPacket>) {
        self.push_with_source(packet, 0);
    }

    /// Push a signal packet with source tracking for cancellation.
    pub fn push_with_source(&self, packet: impl Into<PortPacket>, source_koid: KoID) {
        let mut inner = self.inner.lock();
        inner.queue.push_back(QueuedPacket {
            packet: packet.into(),
            source_koid,
        });
        self.push_count.fetch_add(1, AtomicOrdering::Relaxed);
        let n = PORT_PACKETS_QUEUED.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        if n.is_multiple_of(PORT_COUNTER_LOG_INTERVAL) {
            let d = PORT_PACKETS_DEQUEUED.load(AtomicOrdering::Relaxed);
            warn!("[port#] queued={n} dequeued={d} inflight={}", n - d);
        }
        // INV-PORT-1: kernel-sourced packets count against the same
        // per-port budget (our push path does not enforce the limit
        // itself — the assert documents the spec; firing means a
        // divergence from Fuchsia's accounting).
        inv!(
            inner.queue.len() <= MAX_ALLOCATED_PACKET_COUNT_PER_PORT,
            "INV-PORT-1: port queue over budget via push_with_source ({} > {})",
            inner.queue.len(),
            MAX_ALLOCATED_PACKET_COUNT_PER_PORT
        );
        // Signal READABLE while still holding the port inner lock to
        // prevent a TOCTOU race: without this, a concurrent `wait()`
        // could dequeue the packet and `signal_clear(READABLE)` between
        // our `drop(inner)` and `signal_set`, leaving READABLE set on
        // an empty queue. The next `push()` would then be a no-op
        // (READABLE already set → callbacks don't fire → waiters hang).
        self.base.signal_set(Signal::READABLE);
        drop(inner);
    }

    /// Atomically check a cancellation flag and push a signal packet.
    ///
    /// Returns `true` if the packet was enqueued (flag was not set),
    /// `false` if the subscription was already cancelled. This prevents
    /// the TOCTOU race where `cancel_by_key` / `cancel_async_and_drain`
    /// removes the subscription and drains the queue, but the signal
    /// callback pushes a packet after the drain because it checked the
    /// `cancelled` flag outside the port lock.
    pub fn push_if_not_cancelled(
        &self,
        packet: impl Into<PortPacket>,
        source_koid: KoID,
        cancelled: &AtomicBool,
    ) -> bool {
        let mut inner = self.inner.lock();
        if cancelled.load(core::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        inner.queue.push_back(QueuedPacket {
            packet: packet.into(),
            source_koid,
        });
        self.push_count.fetch_add(1, AtomicOrdering::Relaxed);
        PORT_PACKETS_QUEUED.fetch_add(1, AtomicOrdering::Relaxed);
        self.base.signal_set(Signal::READABLE);
        drop(inner);
        true
    }

    /// Push a `User` type `packet` into the port.
    ///
    /// Returns `SHOULD_WAIT` when the per-port packet limit is exceeded.
    /// In Fuchsia, exceeding this limit also generates a policy exception
    /// (`ZX_EXCP_POLICY_CODE_PORT_TOO_MANY_PACKETS`).
    pub fn push_user(&self, packet: impl Into<PortPacket>) -> ZxResult<()> {
        let mut packet = packet.into();
        packet.type_ = PacketType::User;
        // Hold the lock across the limit check and enqueue to prevent
        // concurrent calls from exceeding the per-port limit.
        let mut inner = self.inner.lock();
        if inner.queue.len() >= MAX_ALLOCATED_PACKET_COUNT_PER_PORT {
            return Err(ZxError::SHOULD_WAIT);
        }
        inner.queue.push_back(QueuedPacket {
            packet,
            source_koid: 0,
        });
        // INV-PORT-1: queued packets stay within the per-port limit
        // (Fuchsia: kMaxAllocatedPacketCountPerPort).
        inv!(
            inner.queue.len() <= MAX_ALLOCATED_PACKET_COUNT_PER_PORT,
            "INV-PORT-1: port queue over budget ({} > {})",
            inner.queue.len(),
            MAX_ALLOCATED_PACKET_COUNT_PER_PORT
        );
        // Signal READABLE while still holding the port inner lock —
        // see push_with_source for rationale on the TOCTOU fix.
        self.base.signal_set(Signal::READABLE);
        drop(inner);
        Ok(())
    }

    /// Non-blocking variant of [`Self::push_interrupt`] for callers that
    /// must never spin on the port lock (e.g. the executor-loop deferred
    /// interrupt drain).  Returns `None` if the lock is contended; the
    /// caller retries on the next pass.
    pub(crate) fn try_push_interrupt(&self, timestamp: i64, key: u64) -> Option<u64> {
        let mut inner = self.inner.try_lock()?;
        inner.interrupt_pid += 1;
        let pid = inner.interrupt_pid;
        inner.interrupt_queue.push_back(PortInterruptPacket {
            timestamp,
            key,
            pid,
        });
        inner.interrupt_grave.insert(pid);
        self.base.signal_set(Signal::READABLE);
        drop(inner);
        Some(pid)
    }

    /// Push an `InterruptPacket` into the port.
    pub(crate) fn push_interrupt(&self, timestamp: i64, key: u64) -> u64 {
        let mut inner = self.inner.lock();
        inner.interrupt_pid += 1;
        let pid = inner.interrupt_pid;
        inner.interrupt_queue.push_back(PortInterruptPacket {
            timestamp,
            key,
            pid,
        });
        inner.interrupt_grave.insert(pid);
        // Signal READABLE while still holding the port inner lock —
        // see push_with_source for rationale on the TOCTOU fix.
        self.base.signal_set(Signal::READABLE);
        drop(inner);
        pid
    }

    /// Remove an `InterruptPacket` from the port.
    /// Return whether the packet is in the port
    pub(crate) fn remove_interrupt(&self, pid: u64) -> bool {
        let mut inner = self.inner.lock();
        inner.interrupt_grave.remove(&pid)
    }

    /// Check whether an interrupt packet is still queued (not yet consumed).
    pub(crate) fn is_interrupt_packet_queued(&self, pid: u64) -> bool {
        let inner = self.inner.lock();
        inner.interrupt_grave.contains(&pid)
    }

    /// Asynchronous wait until at least one packet is available, then take out the earliest
    /// (in FIFO order) available packet.
    pub async fn wait(self: &Arc<Self>) -> PortPacket {
        let object = self.clone() as Arc<dyn KernelObject>;
        loop {
            object.wait_signal(Signal::READABLE).await;
            let mut inner = self.inner.lock();
            if self.can_bind_to_interrupt() {
                while let Some(packet) = inner.interrupt_queue.pop_front() {
                    let in_queue = inner.interrupt_grave.remove(&packet.pid);
                    if inner.queue.is_empty() && inner.interrupt_queue.is_empty() {
                        self.base.signal_clear(Signal::READABLE);
                    }
                    if !in_queue {
                        continue;
                    }
                    return PortPacketRepr {
                        key: packet.key,
                        status: ZxError::OK,
                        data: PayloadRepr::Interrupt(packet.into()),
                    }
                    .into();
                }
            }
            if let Some(qp) = inner.queue.pop_front() {
                PORT_PACKETS_DEQUEUED.fetch_add(1, AtomicOrdering::Relaxed);
                let remaining = inner.queue.len();
                if inner.queue.is_empty()
                    && (inner.interrupt_queue.is_empty() || !self.can_bind_to_interrupt())
                {
                    self.base.signal_clear(Signal::READABLE);
                }
                trace!(
                    "port.wait: dequeued type={:#x} key={:#x} rem={} data={:?}",
                    qp.packet.type_ as u32,
                    qp.packet.key,
                    remaining,
                    PortPacketRepr::from(&qp.packet).data
                );
                return qp.packet;
            }
            trace!("port.wait: READABLE signaled but queue empty, retrying");
        }
    }

    /// Remove queued page request (READ) packets matching the given
    /// key and page range. Called by `complete_pager_requests` to
    /// drain resolved requests from the port so they don't confuse
    /// the pager's `WaitForPageRead`.
    pub fn remove_page_read_packets(&self, key: u64, start_page: usize, end_page: usize) {
        use crate::vm::PAGE_SIZE;
        let mut inner = self.inner.lock();
        inner.queue.retain(|qp| {
            if qp.packet.type_ as u32 != PacketType::PageRequest as u32 || qp.packet.key != key {
                return true;
            }
            // SAFETY: `type_ == PacketType::PageRequest` (checked
            // above) selects `page_request` as the union's active
            // field.
            let req = unsafe { &qp.packet.data.page_request };
            if req.command != ZX_PAGER_VMO_READ {
                return true;
            }
            let pkt_start = req.offset as usize / PAGE_SIZE;
            let pkt_end = pkt_start + (req.length as usize).max(PAGE_SIZE) / PAGE_SIZE;
            // Remove if the packet's range overlaps the resolved range.
            !(pkt_start >= start_page && pkt_end <= end_page)
        });
        if inner.queue.is_empty() && inner.interrupt_queue.is_empty() {
            self.base.signal_clear(Signal::READABLE);
        }
    }

    /// Get the number of packets in queue.
    #[allow(dead_code)]
    fn len(&self) -> usize {
        self.inner.lock().queue.len()
    }

    /// Check whether the port can be bound to an interrupt.
    pub fn can_bind_to_interrupt(&self) -> bool {
        self.options.contains(PortOptions::BIND_TO_INTERUPT)
    }
}

bitflags! {
    /// If you need this port to be bound to an interrupt, pass **BIND_TO_INTERRUPT** to *options*,
    /// otherwise it should be **0**.
    pub struct PortOptions: u32 {
        #[allow(clippy::identity_op)]
        /// Allow this port to be bound to an interrupt.
        const BIND_TO_INTERUPT         = 1 << 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new() {
        assert!(Port::new(0).is_ok());
        assert!(Port::new(1).is_ok());
        assert_eq!(Port::new(2).unwrap_err(), ZxError::INVALID_ARGS);
    }

    #[test]
    fn cancel_async() {
        let port = Port::new(0).unwrap();
        let source = DummyObject::new();
        let source_koid = source.id();
        let key = 42u64;

        // Register an async subscription and get the cancel flag.
        let cancel_flag = port.register_async(
            source_koid,
            key,
            &(source.clone() as Arc<dyn crate::kobject::KernelObject>),
            crate::kobject::Signal::USER_ALL,
            false,
            false,
        );
        assert!(!cancel_flag.load(core::sync::atomic::Ordering::Relaxed));

        // Cancelling a matching subscription should succeed and set the flag.
        assert!(port.cancel_async(source_koid, key).is_ok());
        assert!(cancel_flag.load(core::sync::atomic::Ordering::Relaxed));

        // Cancelling again (no remaining subscription) should return NOT_FOUND.
        assert_eq!(
            port.cancel_async(source_koid, key).err(),
            Some(ZxError::NOT_FOUND)
        );

        // Cancelling with a nonexistent koid should return NOT_FOUND.
        assert_eq!(
            port.cancel_async(source_koid + 9999, key).err(),
            Some(ZxError::NOT_FOUND)
        );
    }

    #[test]
    fn cancel_async_multiple_flags() {
        let port = Port::new(0).unwrap();
        let source = DummyObject::new();
        let source_koid = source.id();
        let key = 7u64;

        // Register multiple subscriptions on the same (koid, key).
        let flag1 = port.register_async(
            source_koid,
            key,
            &(source.clone() as Arc<dyn crate::kobject::KernelObject>),
            crate::kobject::Signal::USER_ALL,
            false,
            false,
        );
        let flag2 = port.register_async(
            source_koid,
            key,
            &(source.clone() as Arc<dyn crate::kobject::KernelObject>),
            crate::kobject::Signal::USER_ALL,
            false,
            false,
        );

        // Both should start unset.
        assert!(!flag1.load(core::sync::atomic::Ordering::Relaxed));
        assert!(!flag2.load(core::sync::atomic::Ordering::Relaxed));

        // A single cancel should set all flags for that (koid, key).
        assert!(port.cancel_async(source_koid, key).is_ok());
        assert!(flag1.load(core::sync::atomic::Ordering::Relaxed));
        assert!(flag2.load(core::sync::atomic::Ordering::Relaxed));
    }
}
