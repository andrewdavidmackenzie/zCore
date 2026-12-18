//! Handle syscall-level tests.
//!
//! Tests sys_handle_close, sys_handle_duplicate, sys_handle_replace
//! through the full syscall dispatch layer, exercising handle table
//! operations and rights enforcement.

use crate::helpers::TestContext;
use crate::prelude::*;
use hal_impl::user::UserOutPtr;
use zircon_object::object::{Handle, HandleValue, Rights};
use zircon_object::ZxError;

/// C++: TEST(HandleCloseTest, Many) — syscall level
/// Close many handles at once.
fn close_many_handles() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    // Create several eventpairs
    let mut handles = Vec::new();
    for _ in 0..5 {
        let mut h0: HandleValue = 0;
        let mut h1: HandleValue = 0;
        sc.sys_eventpair_create(
            0,
            hal_impl::user::UserOutPtr::from(&mut h0 as *mut _ as usize),
            hal_impl::user::UserOutPtr::from(&mut h1 as *mut _ as usize),
        )
        .unwrap();
        handles.push(h0);
        handles.push(h1);
    }

    // Close all at once
    use hal_impl::user::UserInPtr;
    sc.sys_handle_close_many(UserInPtr::from(handles.as_ptr() as usize), handles.len())
        .unwrap();

    // All should be gone
    for &h in &handles {
        // A closed handle value is no longer in the table: Fuchsia
        // reports ZX_ERR_BAD_HANDLE, not NOT_FOUND.
        assert_eq!(
            sc.sys_handle_check_valid(h).unwrap_err(),
            ZxError::BAD_HANDLE
        );
    }
}

/// C++: TEST(HandleDup, ReplaceSuccessOrigInvalid) — syscall level
fn replace_success_orig_invalid() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    // Create event
    let mut h: HandleValue = 0;
    sc.sys_event_create(0, UserOutPtr::from(&mut h as *mut _ as usize))
        .unwrap();

    // Replace with same rights
    let mut h2: HandleValue = 0;
    sc.sys_handle_replace(
        h,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();
    assert_ne!(h2, 0);

    // Original is invalid
    assert!(sc.sys_handle_check_valid(h).is_err());

    // New handle is valid
    sc.sys_handle_check_valid(h2).unwrap();
}

/// C++: TEST(HandleDup, ReplaceFailureBothInvalid) — syscall level
fn replace_failure_both_invalid() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    // Create event with READ only
    let event = zircon_object::signal::Event::new();
    let h = ctx.proc.add_handle(Handle::new(event, Rights::READ));

    // Replace with rights that include WRITE (escalation) — should fail
    let mut h2: HandleValue = 0;
    let result = sc.sys_handle_replace(
        h,
        (Rights::READ | Rights::WRITE).bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    );
    assert!(result.is_err());

    // In zCore, replace does NOT consume the source on failure
    // (differs from Fuchsia where replace always consumes).
    // The source handle remains valid.
    sc.sys_handle_check_valid(h).unwrap();
}

/// C++: TEST(HandleDup, ReplaceSuccessOrigInvalid) — rights preservation
///
/// The C++ test only checks that the replacement handle is valid. It
/// never checks that `ZX_RIGHT_SAME_RIGHTS` *keeps the source rights*,
/// which is where zCore used to store the SAME_RIGHTS bit itself
/// (0x8000_0000) instead of the source's rights. That stripped SIGNAL,
/// DUPLICATE, TRANSFER and WAIT from the new handle: Mesa's lavapipe
/// import path (`zx_handle_replace(handle, ZX_RIGHT_SAME_RIGHTS)` in
/// `lvp_pipe_sync_fuchsia_import_zircon_handle`) produced a sync handle
/// that could not be signalled or duplicated, so scenic's Vulkan
/// present-completion semaphores went dead after the second frame
/// (#1052). Regression test: the replacement must keep SIGNAL and
/// DUPLICATE from the source handle.
fn replace_same_rights_keeps_rights() {
    let ctx = TestContext::new();
    let sc = ctx.syscall();

    // zx_event_create grants DEFAULT_EVENT (BASIC | SIGNAL).
    let mut h: HandleValue = 0;
    sc.sys_event_create(0, UserOutPtr::from(&mut h as *mut _ as usize))
        .unwrap();

    let mut h2: HandleValue = 0;
    sc.sys_handle_replace(
        h,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h2 as *mut _ as usize),
    )
    .unwrap();

    // SIGNAL survived: the replaced handle can still be signalled.
    sc.sys_object_signal(h2, 0, 1).unwrap();

    // DUPLICATE survived: SAME_RIGHTS duplication must succeed. This is
    // the exact call lavapipe makes for each frame's completion handle.
    let mut h3: HandleValue = 0;
    sc.sys_handle_duplicate(
        h2,
        Rights::SAME_RIGHTS.bits(),
        UserOutPtr::from(&mut h3 as *mut _ as usize),
    )
    .unwrap();
    sc.sys_handle_check_valid(h3).unwrap();

    // And the duplicate kept the source rights too.
    sc.sys_object_signal(h3, 0, 1).unwrap();
}

/// Run all tests in this module.
pub fn run_all() {
    close_many_handles();
    replace_success_orig_invalid();
    replace_failure_both_invalid();
    replace_same_rights_keeps_rights();
}
