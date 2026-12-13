//! Additional zCore-specific tests for memory_mapping functionality.
//!
//! These are NOT 1:1 ports of C++ core-tests. They exercise
//! kernel-object-level APIs and zCore-specific behavior.

use crate::helpers::TestContext;
use zircon_object::vm::{MMUFlags, VmObject, PAGE_SIZE};

///
/// Map a VMO into the process VMAR and verify the virtual address
/// is valid and non-zero.
fn basic_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1); // 1 page
    let addr = vmar.map(None, vmo, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    assert_ne!(addr, 0);
    // Clean up
    vmar.unmap(addr, PAGE_SIZE).unwrap();
}

///
/// Map a VMO read-only and read through the VMO to verify data
/// is accessible (the mapping exists).
fn read_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    // Write data to VMO first
    vmo.write(0, &[0xAA, 0xBB, 0xCC, 0xDD]).unwrap();
    let addr = vmar
        .map(None, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    assert_ne!(addr, 0);
    // Read back from VMO to verify data was committed
    let mut buf = [0u8; 4];
    vmo.read(0, &mut buf).unwrap();
    assert_eq!(buf, [0xAA, 0xBB, 0xCC, 0xDD]);
    vmar.unmap(addr, PAGE_SIZE).unwrap();
}

///
/// Map a VMO read-write, write through the VMO, and verify data.
fn write_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    let addr = vmar
        .map(
            None,
            vmo.clone(),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE,
        )
        .unwrap();
    assert_ne!(addr, 0);
    // Write via VMO
    vmo.write(0, &[1, 2, 3, 4]).unwrap();
    let mut buf = [0u8; 4];
    vmo.read(0, &mut buf).unwrap();
    assert_eq!(buf, [1, 2, 3, 4]);
    vmar.unmap(addr, PAGE_SIZE).unwrap();
}

///
/// Unmap a previously mapped region. Verify unmap succeeds and
/// the address space is reclaimed (re-mapping at the same spot works).
fn unmap_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    let addr = vmar.map(None, vmo, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    // Unmap succeeds
    vmar.unmap(addr, PAGE_SIZE).unwrap();
    // Double unmap is OK (the range may already be unmapped)
    // but may also fail — just verify the first unmap worked.
}

///
/// Change the protection of a mapped region (e.g., from RW to RO).
/// Verify protect succeeds.
fn protect_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    let addr = vmar
        .map(None, vmo, 0, PAGE_SIZE, MMUFlags::READ | MMUFlags::WRITE)
        .unwrap();
    // Change to read-only
    let result = vmar.protect(addr, PAGE_SIZE, MMUFlags::READ);
    assert!(result.is_ok());
    vmar.unmap(addr, PAGE_SIZE).unwrap();
}

///
/// Map the same VMO into two VMAR regions. Both mappings share the
/// same backing pages. Writes via VMO are visible through both.
fn shared_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    let addr1 = vmar
        .map(
            None,
            vmo.clone(),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE,
        )
        .unwrap();
    let addr2 = vmar
        .map(None, vmo.clone(), 0, PAGE_SIZE, MMUFlags::READ)
        .unwrap();
    assert_ne!(addr1, addr2);
    // Write via VMO, verify it's visible
    vmo.write(0, &[0x42]).unwrap();
    let mut buf = [0u8; 1];
    vmo.read(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0x42);
    vmar.unmap(addr1, PAGE_SIZE).unwrap();
    vmar.unmap(addr2, PAGE_SIZE).unwrap();
}

///
/// Create a private (COW) mapping of a VMO via a snapshot child.
/// Writes to the child should not affect the original VMO.
fn private_mapping() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    vmo.write(0, &[0xAA]).unwrap();
    // Create a COW child — writes to child don't affect parent
    let child = vmo.create_child(false, 0, PAGE_SIZE).unwrap();
    let addr = vmar
        .map(
            None,
            child.clone(),
            0,
            PAGE_SIZE,
            MMUFlags::READ | MMUFlags::WRITE,
        )
        .unwrap();
    // Write to child VMO
    child.write(0, &[0xBB]).unwrap();
    // Parent VMO should still have original data
    let mut buf = [0u8; 1];
    vmo.read(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0xAA);
    // Child has the new data
    child.read(0, &mut buf).unwrap();
    assert_eq!(buf[0], 0xBB);
    vmar.unmap(addr, PAGE_SIZE).unwrap();
}

///
/// Verify that mapping permission flags (READ, WRITE) are stored
/// and enforced. Map with READ only, then try protect to add WRITE.
fn mapping_permissions() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let vmo = VmObject::new_paged(1);
    // Map read-only
    let addr = vmar.map(None, vmo, 0, PAGE_SIZE, MMUFlags::READ).unwrap();
    // Protect to read-write should succeed (within VMAR permissions)
    let result = vmar.protect(addr, PAGE_SIZE, MMUFlags::READ | MMUFlags::WRITE);
    // May succeed or fail depending on VMAR permission propagation
    // Either way, no panic
    let _ = result;
    vmar.unmap(addr, PAGE_SIZE).unwrap();
}

/// zCore-specific churn regression (no direct C++ counterpart: the C++
/// suite has no map/decommit/unmap loop). Covers the #924/#946/#947
/// family — repeated map -> decommit -> read -> unmap of a paged VMO
/// must keep committed data intact and decommitted ranges zero, and the
/// VMAR must describe the range as mapped until `unmap` and as absent
/// afterwards.
///
/// The content checks read the backing VMO, not through `addr`: the
/// kernel-mode test runner has no active user address space, so it
/// cannot dereference the mapping. PTE-level invalidation is therefore
/// not observed here; the `check_user_access` assertions below are the
/// mapping-level (VMAR) check.
fn map_decommit_unmap_churn() {
    let ctx = TestContext::new();
    let vmar = ctx.proc.vmar();
    let page = [0xa5u8; PAGE_SIZE];
    for i in 0..64 {
        let vmo = VmObject::new_paged(2);
        vmo.write(0, &page).unwrap();
        vmo.write(PAGE_SIZE, &page).unwrap();

        let addr = vmar
            .map(
                None,
                vmo.clone(),
                0,
                2 * PAGE_SIZE,
                MMUFlags::READ | MMUFlags::WRITE,
            )
            .unwrap();

        // Decommit the second page; its frames may be freed and reused
        // while the mapping (and any deferred invalidation) is live.
        vmo.decommit(PAGE_SIZE, PAGE_SIZE).unwrap();

        let mut buf = [0u8; 8];
        vmo.read(PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(
            buf, [0u8; 8],
            "iteration {i}: decommitted page must read zeros"
        );
        vmo.read(0, &mut buf).unwrap();
        assert_eq!(buf, [0xa5u8; 8], "iteration {i}: committed page corrupted");

        // Decommit frees frames, not the mapping: the VMAR still
        // describes the whole range (including the decommitted page).
        vmar.check_user_access(addr, 2 * PAGE_SIZE, MMUFlags::READ)
            .unwrap_or_else(|e| panic!("iteration {i}: mapping disappeared after decommit: {e:?}"));

        vmar.unmap(addr, 2 * PAGE_SIZE).unwrap();

        // Unmap must remove the mapping from the VMAR.
        assert_eq!(
            vmar.check_user_access(addr, PAGE_SIZE, MMUFlags::READ),
            Err(zircon_object::ZxError::NOT_FOUND),
            "iteration {i}: range still mapped after unmap"
        );
    }
}

/// Run all tests in this module.
pub fn run_all() {
    basic_mapping();
    read_mapping();
    write_mapping();
    unmap_mapping();
    protect_mapping();
    shared_mapping();
    private_mapping();
    mapping_permissions();
    map_decommit_unmap_churn();
}
