//! petal VMO window test -- reproduces Scudo's heap mapping pattern.
//!
//! Scudo (Fuchsia's allocator) manages its heap as a **resizable VMO**
//! that it grows with `zx_vmo_set_size`, mapping each new window at
//! `vmo_offset = current VMO size` with `ZX_VM_ALLOW_FAULTS`, and
//! releasing pages with `ZX_VMO_OP_DECOMMIT` (and `zx_vmar_unmap` +
//! DECOMMIT for partial windows). A live chunk header reading as zero
//! (the Scudo "corrupted chunk header" crash) is what a wrong
//! offset/range in that pattern produces.
//!
//! This test runs exactly that pattern in one child VMAR, with
//! contiguous windows, and checks:
//!   1. a lazily-mapped window at vmo_offset 0 sees the VMO's page 0/1;
//!   2. after growing the VMO, a second window at vmo_offset = old size
//!      sees *fresh zero* pages, not page 0/1 again;
//!   3. writes through each window land on their own VMO pages
//!      (verified through `zx_vmo_read`, independent of the mapping);
//!   4. DECOMMIT of the second window zeroes exactly that range and
//!      leaves the first window's data intact;
//!   5. unmap + DECOMMIT of a sub-range behaves the same (Scudo's
//!      partial-window release).

#![no_std]
#![no_main]
#![allow(dead_code)]

extern crate petal;

use zx::sys::{
    zx_system_get_page_size, zx_vmar_allocate, zx_vmar_map, zx_vmar_unmap, zx_vmo_create,
    zx_vmo_op_range, zx_vmo_read, zx_vmo_set_size, zx_vmo_write, HandleValue, ZxStatus, ZX_OK,
    ZX_VM_ALLOW_FAULTS, ZX_VM_CAN_MAP_READ, ZX_VM_CAN_MAP_SPECIFIC, ZX_VM_CAN_MAP_WRITE,
    ZX_VM_PERM_READ, ZX_VM_PERM_WRITE, ZX_VM_SPECIFIC,
};

const ZX_VMO_RESIZABLE: u32 = 2;
const ZX_VMO_OP_DECOMMIT: u32 = 2;

fn fail(name: &[u8]) -> ! {
    zx::debug_write(b"vmo-window-test: FAIL - ");
    zx::debug_write(name);
    zx::debug_write(b"\n");
    zx::Process::exit(1);
}

fn check(status: ZxStatus, name: &[u8]) {
    if status != ZX_OK {
        // Print the status as hex before bailing out.
        let mut buf = *b"status=0x        \n";
        let v = status as u32;
        for i in 0..8 {
            let nib = (v >> (28 - i * 4)) & 0xf;
            buf[9 + i] = if nib < 10 {
                b'0' + nib as u8
            } else {
                b'a' + (nib - 10) as u8
            };
        }
        zx::debug_write(&buf);
        fail(name);
    }
}

fn expect_u8(got: u8, want: u8, name: &[u8]) {
    if got != want {
        zx::debug_write(b"vmo-window-test: got=");
        zx::debug_write(&[b'0' + (got & 0xf)]);
        zx::debug_write(b" want=");
        zx::debug_write(&[b'0' + (want & 0xf)]);
        zx::debug_write(b" at ");
        fail(name);
    }
}

unsafe fn rd(addr: usize) -> u8 {
    core::ptr::read_volatile(addr as *const u8)
}

unsafe fn wr(addr: usize, v: u8) {
    core::ptr::write_volatile(addr as *mut u8, v);
}

fn vmo_read_u8(vmo: HandleValue, off: usize) -> u8 {
    let mut b = [0u8; 1];
    check(zx_vmo_read(vmo, &mut b, off as u64), b"vmo_read");
    b[0]
}

#[no_mangle]
pub fn main() {
    zx::debug_write(b"vmo-window-test: starting\n");

    let bootstrap = match petal::Bootstrap::read() {
        Some(b) => b,
        None => fail(b"no bootstrap"),
    };
    let root_vmar = bootstrap.find(zircon_abi::processargs::PA_VMAR_ROOT);
    if root_vmar == 0 {
        fail(b"no root VMAR");
    }

    let page = zx_system_get_page_size() as usize;

    // One child VMAR, four pages, so the two windows are contiguous
    // exactly like Scudo's grown MemMap window.
    let mut child: HandleValue = 0;
    let mut base: usize = 0;
    check(
        zx_vmar_allocate(
            root_vmar,
            ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE | ZX_VM_CAN_MAP_SPECIFIC,
            0,
            page * 4,
            &mut child,
            &mut base,
        ),
        b"vmar_allocate",
    );

    // Resizable VMO, initially two pages, with distinct contents.
    let mut vmo: HandleValue = 0;
    check(
        zx_vmo_create((page * 2) as u64, ZX_VMO_RESIZABLE, &mut vmo),
        b"vmo_create",
    );
    check(zx_vmo_write(vmo, &[0xAA], 0), b"vmo_write p0");
    check(zx_vmo_write(vmo, &[0xBB], page as u64), b"vmo_write p1");

    // Window A: vmar offset 0, vmo offset 0, two pages, lazy.
    let mut a: usize = 0;
    check(
        unsafe {
            zx_vmar_map(
                child,
                ZX_VM_SPECIFIC | ZX_VM_ALLOW_FAULTS | ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
                0,
                vmo,
                0,
                page * 2,
                &mut a,
            )
        },
        b"map A",
    );
    expect_u8(unsafe { rd(a) }, 0xAA, b"A page0");
    expect_u8(unsafe { rd(a + page) }, 0xBB, b"A page1");

    unsafe {
        wr(a, 0xA1);
        wr(a + page, 0xB2);
    }

    // Grow the VMO and map window B at vmo_offset = old size, at the
    // next contiguous VMAR offset — Scudo's second window.
    check(
        zx_vmo_set_size(vmo, (page * 4) as u64),
        b"vmo_set_size grow",
    );
    let mut b: usize = 0;
    check(
        unsafe {
            zx_vmar_map(
                child,
                ZX_VM_SPECIFIC | ZX_VM_ALLOW_FAULTS | ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
                page * 2,
                vmo,
                page * 2,
                page * 2,
                &mut b,
            )
        },
        b"map B",
    );
    if b != base + page * 2 {
        fail(b"B not contiguous");
    }
    // The grown pages must be fresh zeros, not pages 0/1 again.
    expect_u8(unsafe { rd(b) }, 0x00, b"B page0 fresh");
    expect_u8(unsafe { rd(b + page) }, 0x00, b"B page1 fresh");

    unsafe {
        wr(b, 0xC3);
        wr(b + page, 0xD4);
    }

    // Independent check through the VMO: the writes landed on the
    // right VMO pages.
    expect_u8(vmo_read_u8(vmo, 0), 0xA1, b"vmo p0");
    expect_u8(vmo_read_u8(vmo, page), 0xB2, b"vmo p1");
    expect_u8(vmo_read_u8(vmo, page * 2), 0xC3, b"vmo p2");
    expect_u8(vmo_read_u8(vmo, page * 3), 0xD4, b"vmo p3");

    // DECOMMIT window B: exactly that range becomes zero, A is intact.
    check(
        zx_vmo_op_range(
            vmo,
            ZX_VMO_OP_DECOMMIT,
            (page * 2) as u64,
            (page * 2) as u64,
            &mut [],
        ),
        b"decommit B",
    );
    expect_u8(unsafe { rd(b) }, 0x00, b"B page0 zeroed");
    expect_u8(unsafe { rd(b + page) }, 0x00, b"B page1 zeroed");
    expect_u8(unsafe { rd(a) }, 0xA1, b"A page0 intact");
    expect_u8(unsafe { rd(a + page) }, 0xB2, b"A page1 intact");

    // B is usable again after the decommit.
    unsafe { wr(b, 0xE5) };
    expect_u8(vmo_read_u8(vmo, page * 2), 0xE5, b"vmo p2 rewritten");

    // Scudo's partial-window release: unmap one page, then decommit it.
    check(
        unsafe { zx_vmar_unmap(child, b + page, page) },
        b"unmap B page1",
    );
    check(
        zx_vmo_op_range(
            vmo,
            ZX_VMO_OP_DECOMMIT,
            (page * 3) as u64,
            page as u64,
            &mut [],
        ),
        b"decommit B page1",
    );
    // A must still be untouched by the partial release.
    expect_u8(unsafe { rd(a) }, 0xA1, b"A page0 intact 2");
    expect_u8(unsafe { rd(a + page) }, 0xB2, b"A page1 intact 2");

    zx::debug_write(b"vmo-window-test: PASS\n");
}
