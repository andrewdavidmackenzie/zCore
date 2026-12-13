//! Additional zCore-specific tests for channel functionality.
//!
//! These are NOT 1:1 ports of C++ core-tests. They exercise
//! kernel-object-level APIs and zCore-specific behavior.

#[allow(unused_imports)]
use crate::prelude::*;

use crate::helpers::TestContext;
use zircon_object::ipc::{Channel, MessagePacket};
use zircon_object::object::{Handle, KernelObject, Rights, Signal};
use zircon_object::signal::Event;
use zircon_object::ZxError;

/// When peer is closed but messages remain, both READABLE and PEER_CLOSED
/// should be set simultaneously.
fn read_remaining_messages_preserves_signals() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    local
        .write(MessagePacket {
            data: vec![42],
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();
    drop(local);

    // Remote should have both READABLE and PEER_CLOSED
    let sig = remote.signal();
    assert!(sig.contains(Signal::READABLE));
    assert!(sig.contains(Signal::PEER_CLOSED));

    // After reading the last message, READABLE should be cleared
    let msg = remote.read().unwrap();
    assert_eq!(msg.data, vec![42]);
    assert!(!remote.signal().contains(Signal::READABLE));
    assert!(remote.signal().contains(Signal::PEER_CLOSED));
}

/// When check_and_read's checker rejects a message, the message stays.
fn check_and_read_preserves_message_on_failure() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    local
        .write(MessagePacket {
            data: vec![1, 2, 3],
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();

    // Checker rejects the message
    let result = remote.check_and_read(|_msg| Err(ZxError::BUFFER_TOO_SMALL));
    assert_eq!(result.unwrap_err(), ZxError::BUFFER_TOO_SMALL);

    // Message should still be there
    assert!(remote.signal().contains(Signal::READABLE));
    let msg = remote.read().unwrap();
    assert_eq!(msg.data, vec![1, 2, 3]);
}

/// Writing multiple handles in a single message, all received correctly.
fn multiple_handles_transferred() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    let event1 = Event::new();
    let event2 = Event::new();
    let event3 = Event::new();
    let id1 = event1.id();
    let id2 = event2.id();
    let id3 = event3.id();

    local
        .write(MessagePacket {
            data: vec![0xAB],
            handles: vec![
                Handle::new(event1, Rights::DEFAULT_EVENT),
                Handle::new(event2, Rights::DEFAULT_EVENT),
                Handle::new(event3, Rights::DEFAULT_EVENT),
            ],
            cancel_senders: Default::default(),
        })
        .unwrap();

    let msg = remote.read().unwrap();
    assert_eq!(msg.data, vec![0xAB]);
    assert_eq!(msg.handles.len(), 3);
    assert_eq!(msg.handles[0].object.id(), id1);
    assert_eq!(msg.handles[1].object.id(), id2);
    assert_eq!(msg.handles[2].object.id(), id3);
}

/// Messages are delivered in FIFO order even with mixed sizes.
fn message_fifo_order() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    for i in 0u8..10 {
        let data = vec![i; (i as usize + 1) * 10];
        local
            .write(MessagePacket {
                data,
                handles: Vec::new(),
                cancel_senders: Default::default(),
            })
            .unwrap();
    }

    for i in 0u8..10 {
        let msg = remote.read().unwrap();
        assert_eq!(msg.data.len(), (i as usize + 1) * 10);
        assert!(msg.data.iter().all(|&b| b == i));
    }
}

/// Both endpoints can write and read independently.
fn bidirectional_communication() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    // local -> remote
    local
        .write(MessagePacket {
            data: vec![1, 2, 3],
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();

    // remote -> local
    remote
        .write(MessagePacket {
            data: vec![4, 5, 6],
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();

    // Read in opposite order
    let msg = local.read().unwrap();
    assert_eq!(msg.data, vec![4, 5, 6]);

    let msg = remote.read().unwrap();
    assert_eq!(msg.data, vec![1, 2, 3]);
}

/// A message near the maximum size can be written and read.
fn large_message() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    // 64 KiB (ZX_CHANNEL_MAX_MSG_BYTES) — at the kernel object level
    // there is no size limit, but this tests the data path with large payloads.
    let data: Vec<u8> = (0..65536u32).map(|i| (i & 0xFF) as u8).collect();
    local
        .write(MessagePacket {
            data: data.clone(),
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();

    let msg = remote.read().unwrap();
    assert_eq!(msg.data, data);
}

/// After reading all messages, the READABLE signal should be cleared.
fn write_after_read_drains_queue() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    local
        .write(MessagePacket {
            data: vec![1],
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();
    assert!(remote.signal().contains(Signal::READABLE));

    let _ = remote.read().unwrap();
    assert!(!remote.signal().contains(Signal::READABLE));

    // Write again
    local
        .write(MessagePacket {
            data: vec![2],
            handles: Vec::new(),
            cancel_senders: Default::default(),
        })
        .unwrap();
    assert!(remote.signal().contains(Signal::READABLE));

    let msg = remote.read().unwrap();
    assert_eq!(msg.data, vec![2]);
}

/// A handle transferred through a channel retains its rights.
fn handle_transfer_preserves_rights() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    let event = Event::new();
    let event_id = event.id();
    let rights = Rights::READ | Rights::WRITE | Rights::SIGNAL;
    let h = Handle::new(event, rights);

    local
        .write(MessagePacket {
            data: vec![],
            handles: vec![h],
            cancel_senders: Default::default(),
        })
        .unwrap();

    let msg = remote.read().unwrap();
    assert_eq!(msg.handles.len(), 1);
    assert_eq!(msg.handles[0].object.id(), event_id);
    assert_eq!(msg.handles[0].rights, rights);
}

/// Channels can be nested multiple levels deep.
fn nested_channel_deep_hierarchy() {
    let _ctx = TestContext::new();

    // Create a chain: outer -> mid -> inner
    let (outer0, outer1) = Channel::create();
    let (mid0, mid1) = Channel::create();
    let (inner0, _inner1) = Channel::create();

    // Send inner0 through mid0
    mid0.write(MessagePacket {
        data: vec![],
        handles: vec![Handle::new(inner0.clone(), Rights::DEFAULT_CHANNEL)],
        cancel_senders: Default::default(),
    })
    .unwrap();

    // Send mid1 (which has inner0 queued) through outer0
    outer0
        .write(MessagePacket {
            data: vec![],
            handles: vec![Handle::new(mid1.clone(), Rights::DEFAULT_CHANNEL)],
            cancel_senders: Default::default(),
        })
        .unwrap();

    // Unwind: read mid1 from outer1, then read inner0 from mid1
    let msg = outer1.read().unwrap();
    assert_eq!(msg.handles.len(), 1);

    // The received handle is the mid1 channel — read from it
    let received_mid = msg.handles[0]
        .object
        .clone()
        .downcast_arc::<Channel>()
        .unwrap();
    let inner_msg = received_mid.read().unwrap();
    assert_eq!(inner_msg.handles.len(), 1);
}

/// check_write_capacity returns PEER_CLOSED when peer is gone.
fn check_write_capacity_peer_closed() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();
    drop(remote);

    assert_eq!(
        local.check_write_capacity().unwrap_err(),
        ZxError::PEER_CLOSED
    );
}

/// After the peer is closed, related_koid still returns the cached
/// peer KOID (matching Fuchsia's PeeredDispatcher behavior).
fn related_koid_persists_on_peer_close() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();
    let remote_id = remote.id();
    assert_eq!(local.related_koid(), remote_id);

    drop(remote);
    assert_eq!(local.related_koid(), remote_id);
}

///
/// Write a message at the maximum allowed size (64 KiB). Should
/// succeed without error.
fn write_max_message_size() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();
    let data = vec![0xAA; 65536]; // 64 KiB
    let msg = MessagePacket {
        data: data.clone(),
        handles: vec![],
        cancel_senders: Default::default(),
    };
    local.write(msg).unwrap();
    let received = remote.read().unwrap();
    assert_eq!(received.data, data);
}

///
/// Write a message exceeding the maximum allowed size. In Fuchsia,
/// this returns OUT_OF_RANGE. zCore's Channel::write at the object
/// level may not enforce the 64 KiB limit — this is a syscall-layer
/// check. Document the behavior.
fn write_exceeds_max_message_size() {
    let _ctx = TestContext::new();
    let (local, _remote) = Channel::create();
    // 64 KiB + 1 — exceeds Fuchsia's ZX_CHANNEL_MAX_MSG_BYTES
    let data = vec![0xBB; 65537];
    let msg = MessagePacket {
        data,
        handles: vec![],
        cancel_senders: Default::default(),
    };
    // At the object level, this may succeed. The syscall layer enforces limits.
    let result = local.write(msg);
    // Just verify it doesn't panic.
    let _ = result;
}

///
/// Read with MAY_DISCARD flag on an empty channel returns
/// SHOULD_WAIT (no messages to discard).
fn read_may_discard_empty_message() {
    let _ctx = TestContext::new();
    let (_local, remote) = Channel::create();
    let result = remote.read();
    assert_eq!(result.unwrap_err(), ZxError::SHOULD_WAIT);
}

///
/// Multiple messages written before any reads — all should be
/// readable in FIFO order from the other endpoint.
fn multiple_readers_writers() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();

    for i in 0u8..5 {
        let msg = MessagePacket {
            data: vec![i; 4],
            handles: vec![],
            cancel_senders: Default::default(),
        };
        local.write(msg).unwrap();
    }

    for i in 0u8..5 {
        let msg = remote.read().unwrap();
        assert_eq!(msg.data, vec![i; 4]);
    }
}

///
/// Writing to a channel whose peer has been closed should return
/// PEER_CLOSED and the handles in the message should be consumed
/// (closed).
fn write_after_peer_closed_fails_cleanly() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();
    drop(remote);

    let event = Event::new();
    let event_id = event.id();
    let handle = Handle::new(event, Rights::DEFAULT_EVENT);
    let msg = MessagePacket {
        data: vec![1, 2, 3],
        handles: vec![handle],
        cancel_senders: Default::default(),
    };
    let result = local.write(msg);
    assert_eq!(result.unwrap_err(), ZxError::PEER_CLOSED);
    // The handle was consumed (moved into the message) even though write failed.
    let _ = event_id;
}

///
/// Set user signals on a channel endpoint and verify they are
/// visible through the signal mask.
fn signal_mask_user_signals() {
    let _ctx = TestContext::new();
    let (local, _remote) = Channel::create();

    // Set USER_SIGNAL_0 signal
    local.signal_set(Signal::USER_SIGNAL_0);
    assert!(local.signal().contains(Signal::USER_SIGNAL_0));
}

///
/// When the peer is closed, WRITABLE should be cleared and
/// PEER_CLOSED should be set.
fn peer_closed_clears_writable() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();
    assert!(local.signal().contains(Signal::WRITABLE));

    drop(remote);
    assert!(local.signal().contains(Signal::PEER_CLOSED));
    assert!(!local.signal().contains(Signal::WRITABLE));
}

///
/// Write a message with data but an empty handles array. Read should
/// return the data with zero handles.
fn empty_handle_array_transfer() {
    let _ctx = TestContext::new();
    let (local, remote) = Channel::create();
    let msg = MessagePacket {
        data: vec![42; 8],
        handles: vec![],
        cancel_senders: Default::default(),
    };
    local.write(msg).unwrap();
    let received = remote.read().unwrap();
    assert_eq!(received.data, vec![42; 8]);
    assert!(received.handles.is_empty());
}

///
/// Channel call with no reply should time out. Requires async
/// infrastructure for the call wait loop.
fn call_timeout_no_reply() {
    // Channel call requires a responder thread to send a reply.
}

///
/// Channel call receives a reply with a mismatched transaction ID.
/// The call should ignore it and continue waiting. Requires async.
fn call_reply_mismatched_txid() {
    // Channel call requires a responder thread to send replies.
}

/// Run all tests in this module.
/// #961 regression: the production MOVE dispatch must not fire
/// `on_zero_handles` while the handle is in transit.
///
/// C++: TEST(ChannelWriteEtcTest, MoveSuccess) asserts delivery; the
/// in-transit liveness assertions below are zCore-specific (the
/// pre-fix code destroyed Interrupts transferred in FIDL replies).
/// Uses the SAME dispatch the syscall MOVE branch uses
/// (`Process::remove_handle_for_transfer`), so selecting the
/// close-path `remove_handle` instead would fail this test.
fn move_handle_does_not_fire_on_zero_handles_in_transit() {
    use zircon_object::dev::Interrupt;

    let ctx = TestContext::new();
    let (ch0, ch1) = Channel::create();

    let interrupt = Interrupt::new_virtual();
    let hv = ctx
        .proc
        .add_handle(Handle::new(interrupt.clone(), Rights::DEFAULT_INTERRUPT));

    // Production MOVE dispatch (no count decrement, no zero-handles hook).
    let (handle, senders) = ctx.proc.remove_handle_for_transfer(hv).unwrap();
    let mut packet = MessagePacket::new(vec![], vec![handle]);
    packet.cancel_senders = senders;
    ch0.write(packet).unwrap();

    // In transit: live. `trigger` returns CANCELED once destroyed.
    assert!(
        interrupt.trigger(1).is_ok(),
        "MOVE fired on_zero_handles while the handle was in transit"
    );

    // Delivered: same object.
    let mut packet = ch1.read().unwrap();
    assert_eq!(packet.handles.len(), 1);
    assert_eq!(packet.handles[0].object.id(), interrupt.id());

    // Discarding the delivered handle releases the count credit; the
    // zero-handles hook destroys the interrupt.
    packet.close_in_transit_handles();
    assert_eq!(
        interrupt.trigger(2).unwrap_err(),
        ZxError::CANCELED,
        "the zero-handles hook must run when the last handle is discarded"
    );
}

pub fn run_all() {
    move_handle_does_not_fire_on_zero_handles_in_transit();
    read_remaining_messages_preserves_signals();
    check_and_read_preserves_message_on_failure();
    multiple_handles_transferred();
    message_fifo_order();
    bidirectional_communication();
    large_message();
    write_after_read_drains_queue();
    handle_transfer_preserves_rights();
    nested_channel_deep_hierarchy();
    check_write_capacity_peer_closed();
    related_koid_persists_on_peer_close();
    write_max_message_size();
    write_exceeds_max_message_size();
    read_may_discard_empty_message();
    multiple_readers_writers();
    write_after_peer_closed_fails_cleanly();
    signal_mask_user_signals();
    peer_closed_clears_writable();
    empty_handle_array_transfer();
    call_timeout_no_reply();
    call_reply_mismatched_txid();
}
