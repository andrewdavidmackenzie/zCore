//! Additional zCore-specific tests for syscall_handle functionality.
//!
//! These are NOT 1:1 ports of C++ core-tests. They exercise
//! kernel-object-level APIs and zCore-specific behavior.

use crate::helpers::TestContext;
use hal_impl::user::UserOutPtr;
use zircon_object::ipc::Channel;
use zircon_object::object::{Handle, HandleValue, KernelObject, Rights};
use zircon_object::ZxError;

fn close_via_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    let h = ctx
        .proc
        .add_handle(Handle::new(ch, Rights::DEFAULT_CHANNEL));

    // Close via syscall
    sc.sys_handle_close(h).unwrap();

    // Handle should be gone
    assert!(ctx.proc.get_object::<Channel>(h).is_err());
}

/// Closing handle 0 (INVALID_HANDLE) is OK in Fuchsia.
fn close_invalid_handle() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    // Closing ZX_HANDLE_INVALID (0) should succeed
    sc.sys_handle_close(0).unwrap();
}

fn duplicate_via_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    // Include DUPLICATE right so we can duplicate the handle
    let h = ctx.proc.add_handle(Handle::new(
        ch.clone(),
        Rights::DEFAULT_CHANNEL | Rights::DUPLICATE,
    ));

    // Duplicate with same rights
    let mut h2: HandleValue = 0;
    sc.sys_handle_duplicate(
        h,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();
    assert_ne!(h2, 0);
    assert_ne!(h, h2);

    // Both handles resolve to the same object
    let obj1 = ctx.proc.get_object::<Channel>(h).unwrap();
    let obj2 = ctx.proc.get_object::<Channel>(h2).unwrap();
    assert_eq!(obj1.id(), obj2.id());
}

fn duplicate_reduced_rights() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    // Include DUPLICATE right so we can duplicate
    let h = ctx
        .proc
        .add_handle(Handle::new(ch, Rights::DEFAULT_CHANNEL | Rights::DUPLICATE));

    // Duplicate with READ only
    let mut h2: HandleValue = 0;
    sc.sys_handle_duplicate(
        h,
        Rights::READ.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();
    assert_ne!(h2, 0);

    // Check the new handle has reduced rights
    let (_, rights) = ctx.proc.get_object_and_rights::<Channel>(h2).unwrap();
    assert_eq!(rights, Rights::READ);
}

fn replace_via_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    let ch_id = ch.id();
    let h = ctx
        .proc
        .add_handle(Handle::new(ch, Rights::DEFAULT_CHANNEL));

    // Replace with READ rights
    let mut h2: HandleValue = 0;
    sc.sys_handle_replace(
        h,
        Rights::READ.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();
    assert_ne!(h2, 0);

    // Original handle is gone
    assert!(ctx.proc.get_object::<Channel>(h).is_err());

    // New handle works and has reduced rights
    let (obj, rights) = ctx.proc.get_object_and_rights::<Channel>(h2).unwrap();
    assert_eq!(obj.id(), ch_id);
    assert_eq!(rights, Rights::READ);
}

/// Cannot escalate rights via duplicate.
fn duplicate_expanded_rights_fails() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    // Add with READ only
    let h = ctx.proc.add_handle(Handle::new(ch, Rights::READ));

    // Try to duplicate with READ | WRITE — should fail
    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_duplicate(
        h,
        (Rights::READ | Rights::WRITE).bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert_eq!(result.unwrap_err(), ZxError::ACCESS_DENIED);
}

/// Handle must have DUPLICATE right to be duplicated.
fn duplicate_requires_duplicate_right() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    // Add without DUPLICATE right
    let h = ctx.proc.add_handle(Handle::new(
        ch,
        Rights::READ | Rights::WRITE, // no DUPLICATE
    ));

    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_duplicate(
        h,
        Rights::READ.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert_eq!(result.unwrap_err(), ZxError::ACCESS_DENIED);
}

/// Closing a non-existent (but non-zero) handle fails.
fn close_bad_handle_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    // A non-zero, non-existent handle should fail
    let result = sc.sys_handle_close(0xDEAD_BEEF);
    assert!(result.is_err());
}

/// Duplicating a non-existent handle fails.
fn duplicate_invalid_handle_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_duplicate(
        0xDEAD_BEEF,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert!(result.is_err());
    assert_eq!(h2, 0, "output handle should not be written on failure");
}

/// Duplicating with SAME_RIGHTS preserves the original rights.
fn duplicate_same_rights_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    let original_rights = Rights::READ | Rights::WRITE | Rights::DUPLICATE;
    let h = ctx.proc.add_handle(Handle::new(ch, original_rights));

    let mut h2: HandleValue = 0;
    sc.sys_handle_duplicate(
        h,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();
    assert_ne!(h2, 0);

    // New handle should have the same rights as the original
    let (_, rights) = ctx.proc.get_object_and_rights::<Channel>(h2).unwrap();
    assert_eq!(rights, original_rights);
}

/// Replacing a non-existent handle fails.
fn replace_bad_handle_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_replace(
        0xDEAD_BEEF,
        Rights::READ.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert!(result.is_err());
}

/// Replace with rights that exceed the original handle's rights fails.
fn replace_invalid_rights_syscall() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let (ch, _) = Channel::create();
    // Only READ right
    let h = ctx.proc.add_handle(Handle::new(ch, Rights::READ));

    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_replace(
        h,
        (Rights::READ | Rights::WRITE).bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert!(result.is_err());
}

/// Regression test for #1052: `zx_handle_replace(h, ZX_RIGHT_SAME_RIGHTS)`
/// must keep the source handle's rights.
///
/// zCore used to store the requested mask verbatim, so the replacement
/// handle's rights were the `SAME_RIGHTS` bit itself (0x8000_0000) with
/// none of the real rights set: it lost SIGNAL, DUPLICATE, TRANSFER and
/// WAIT. Mesa lavapipe does exactly this replace on every imported
/// Vulkan external semaphore
/// (`lvp_pipe_sync_fuchsia_import_zircon_handle`), then duplicates the
/// handle with `SAME_RIGHTS` on every present
/// (`lvp_pipe_sync_fuchsia_signal_many_with_fence`) to signal the
/// frame-completion event. The duplicate failed with ACCESS_DENIED, the
/// signaller signalled stack poison, and scenic stopped presenting after
/// the second frame (black framebuffer).
///
/// This is zCore-specific: the C++ suite's
/// `HandleDup.ReplaceSuccessOrigInvalid` only asserts the replacement
/// handle is valid, never that its rights match the source.
fn replace_same_rights_keeps_rights() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let event = zircon_object::signal::Event::new();
    let original_rights = Rights::DEFAULT_EVENT;
    let h = ctx.proc.add_handle(Handle::new(event, original_rights));

    let mut h2: HandleValue = 0;
    sc.sys_handle_replace(
        h,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();

    // Rights are preserved, not replaced by the SAME_RIGHTS bit.
    let (_, rights) = ctx
        .proc
        .get_object_and_rights::<zircon_object::signal::Event>(h2)
        .unwrap();
    assert_eq!(rights, original_rights);

    // SIGNAL survived: a user signal can still be set (1 << 24 is
    // ZX_USER_SIGNAL_0; ZX_EVENT_SIGNALED is not user-settable).
    sc.sys_object_signal(h2, 0, 1 << 24).unwrap();

    // DUPLICATE survived: SAME_RIGHTS duplication succeeds. This is the
    // exact call lavapipe makes for each frame's completion handle.
    let mut h3: HandleValue = 0;
    sc.sys_handle_duplicate(
        h2,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h3 as *mut _ as usize),
    )
    .unwrap();
    let (_, dup_rights) = ctx
        .proc
        .get_object_and_rights::<zircon_object::signal::Event>(h3)
        .unwrap();
    assert_eq!(dup_rights, original_rights);
}

/// A mask mixing SAME_RIGHTS with a real right is not the sentinel.
///
/// Fuchsia compares with ==, so `ZX_RIGHT_SAME_RIGHTS | ZX_RIGHT_READ`
/// is an explicit-rights request - and INVALID_ARGS, because the source
/// handle's rights cannot contain the SAME_RIGHTS bit. This pins the
/// duplicate/replace consistency (both used to accept any mask with the
/// bit set).
fn replace_mixed_rights_mask_fails() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    let event = zircon_object::signal::Event::new();
    let h = ctx
        .proc
        .add_handle(Handle::new(event, Rights::DEFAULT_EVENT));

    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_replace(
        h,
        (Rights::SAME_RIGHTS | Rights::READ).bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert!(result.is_err());

    // And the same for duplicate.
    let result = sc.sys_handle_duplicate(
        h,
        (Rights::SAME_RIGHTS | Rights::READ).bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert!(result.is_err());

    // The source survives both failures (replace consumes the source
    // only after the rights check passes).
    ctx.proc
        .get_object::<zircon_object::signal::Event>(h)
        .unwrap();
}

/// Run all tests in this module.
pub fn run_all() {
    close_via_syscall();
    close_invalid_handle();
    duplicate_via_syscall();
    duplicate_reduced_rights();
    replace_via_syscall();
    duplicate_expanded_rights_fails();
    duplicate_requires_duplicate_right();
    close_bad_handle_syscall();
    duplicate_invalid_handle_syscall();
    duplicate_same_rights_syscall();
    replace_bad_handle_syscall();
    replace_invalid_rights_syscall();
    replace_same_rights_keeps_rights();
    replace_mixed_rights_mask_fails();
}
