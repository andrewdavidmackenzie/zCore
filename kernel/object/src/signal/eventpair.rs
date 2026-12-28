use crate::kobject::*;
use alloc::sync::{Arc, Weak};
use spin::RwLock;

/// Mutually signalable pair of events for concurrent programming
///
/// ## SYNOPSIS
///
/// Event Pairs are linked pairs of user-signalable objects. The 8 signal
/// bits reserved for userspace (`ZX_USER_SIGNAL_0` through
/// `ZX_USER_SIGNAL_7`) may be set or cleared on the local or opposing
/// endpoint of an Event Pair.
pub struct EventPair {
    base: KObjectBase,
    _counter: CountHelper,
    peer: RwLock<(Weak<EventPair>, KoID)>,
}

impl_kobject!(EventPair
    fn allowed_signals(&self) -> Signal {
        Signal::USER_ALL | Signal::SIGNALED
    }
    fn peer(&self) -> ZxResult<Arc<dyn KernelObject>> {
        let peer = self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)?;
        Ok(peer)
    }
    fn related_koid(&self) -> KoID {
        self.peer.read().1
    }
);
define_count_helper!(EventPair);

impl EventPair {
    /// Create a pair of event.
    pub fn create() -> (Arc<Self>, Arc<Self>) {
        let event0 = Arc::new(EventPair {
            base: KObjectBase::default(),
            _counter: CountHelper::new(),
            peer: RwLock::new((Weak::default(), 0)),
        });
        let event1 = Arc::new(EventPair {
            base: KObjectBase::default(),
            _counter: CountHelper::new(),
            peer: RwLock::new((Weak::default(), 0)),
        });
        // #536: both ends exist before either escapes — setting the
        // peers through the interior-mutable pair is safe, replacing
        // the previous Arc::as_ptr mutable-aliasing cast.
        *event0.peer.write() = (Arc::downgrade(&event1), event1.id());
        *event1.peer.write() = (Arc::downgrade(&event0), event0.id());
        (event0, event1)
    }

    /// Get the peer event.
    pub fn peer(&self) -> ZxResult<Arc<Self>> {
        self.peer.read().0.upgrade().ok_or(ZxError::PEER_CLOSED)
    }
}

impl Drop for EventPair {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.read().0.upgrade() {
            peer.base.signal_set(Signal::PEER_CLOSED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_allowed_signals() {
        let (event0, event1) = EventPair::create();
        assert!(Signal::verify_user_signal(
            event0.allowed_signals(),
            (Signal::USER_SIGNAL_5 | Signal::SIGNALED).bits()
        )
        .is_ok());
        assert_eq!(event0.allowed_signals(), event1.allowed_signals());

        event0.peer().unwrap();
    }

    #[test]
    fn peer_closed() {
        let (event0, event1) = EventPair::create();
        assert!(Arc::ptr_eq(&event0.peer().unwrap(), &event1));
        assert_eq!(event0.related_koid(), event1.id());

        let event1_id = event1.id();
        drop(event1);
        assert_eq!(event0.signal(), Signal::PEER_CLOSED);
        assert_eq!(event0.peer().err(), Some(ZxError::PEER_CLOSED));
        // related_koid returns the cached peer KOID even after peer close,
        // matching Fuchsia's PeeredDispatcher behavior.
        assert_eq!(event0.related_koid(), event1_id);
    }

    #[test]
    fn signal_peer() {
        let (ep0, ep1) = EventPair::create();

        // Signal USER_SIGNAL_0 on ep1 via ep0's peer.
        ep0.peer()
            .unwrap()
            .signal_change(Signal::empty(), Signal::USER_SIGNAL_0);
        assert!(ep1.signal().contains(Signal::USER_SIGNAL_0));

        // Clear USER_SIGNAL_0 on ep1 via ep0's peer.
        ep0.peer()
            .unwrap()
            .signal_change(Signal::USER_SIGNAL_0, Signal::empty());
        assert!(!ep1.signal().contains(Signal::USER_SIGNAL_0));
    }

    #[test]
    fn signal_peer_bidirectional() {
        let (ep0, ep1) = EventPair::create();

        // Signal from ep1 side to ep0.
        ep1.peer()
            .unwrap()
            .signal_change(Signal::empty(), Signal::SIGNALED);
        assert!(ep0.signal().contains(Signal::SIGNALED));

        // ep1 itself should NOT have SIGNALED (it was set on ep0).
        assert!(!ep1.signal().contains(Signal::SIGNALED));

        // Clear it.
        ep1.peer()
            .unwrap()
            .signal_change(Signal::SIGNALED, Signal::empty());
        assert!(!ep0.signal().contains(Signal::SIGNALED));
    }
}
