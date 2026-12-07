//! x86_64 I/O Port Bitmap (IOPB) management.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicU8, Ordering};
use x86_64::structures::gdt::Descriptor;
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

const IOPB_SIZE: usize = 8192;

#[repr(C)]
pub struct TssWithIopb {
    pub tss: TaskStateSegment,
    /// #967: dedicated, 8-byte-aligned per-CPU IrqLock-depth slot.
    ///
    /// The old slot (TSS.rsp2, gs:0x14) was 4 mod 8: every `lock
    /// inc/dec` on it was an 8-byte RMW at a misaligned address,
    /// which emulators cannot execute as an inline host atomic —
    /// each one took the exclusive-step slow path
    /// (`cpu_exec_step_atomic` → `start_exclusive`), and under load
    /// two CPUs demanding exclusivity concurrently deadlocked the
    /// whole machine (the deterministic core-tests full-suite hang
    /// at Threads.DebugRegistersWatchpointSyscallPanicRepro). This
    /// field sits right after the TSS at a naturally aligned offset.
    pub depth: u64,
    iopb: [u8; IOPB_SIZE],
    terminator: u8,
}

/// The per-CPU IrqLock-depth slot's offset from the kernel GS base
/// (the TSS): `PER_CPU_TSS` is `TssWithIopb`, `depth` follows the
/// TSS. Tied to the struct layout by the static assert below.
pub const PER_CPU_DEPTH_OFFSET: usize = core::mem::size_of::<TaskStateSegment>();

const _: () = assert!(PER_CPU_DEPTH_OFFSET.is_multiple_of(8));
const _: () = assert!(core::mem::size_of::<TaskStateSegment>() == 0x68);

static mut PER_CPU_TSS: [Option<&'static mut TssWithIopb>; 64] = {
    const NONE: Option<&'static mut TssWithIopb> = None;
    [NONE; 64]
};

#[allow(clippy::declare_interior_mutable_const)]
static GLOBAL_IOPB: [AtomicU8; IOPB_SIZE] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const DENY_ALL: AtomicU8 = AtomicU8::new(0xFF);
    [DENY_ALL; IOPB_SIZE]
};

pub fn create_tss_with_iopb(cpu_id: u8, trap_stack_top: u64) -> &'static TssWithIopb {
    let ext = Box::leak(Box::new(TssWithIopb {
        tss: TaskStateSegment::new(),
        depth: 0,
        iopb: [0xFF; IOPB_SIZE],
        terminator: 0xFF,
    }));
    ext.tss.privilege_stack_table[0] = VirtAddr::new(trap_stack_top);
    // The IOPB starts after the dedicated depth slot (#967).
    ext.tss.iomap_base =
        (core::mem::size_of::<TaskStateSegment>() + core::mem::size_of::<u64>()) as u16;
    for i in 0..IOPB_SIZE {
        ext.iopb[i] = GLOBAL_IOPB[i].load(Ordering::Relaxed);
    }
    let ptr: *const TssWithIopb = ext;
    unsafe { PER_CPU_TSS[cpu_id as usize] = Some(ext) }
    unsafe { &*ptr }
}

pub fn make_tss_descriptor(ext: &'static TssWithIopb) -> Descriptor {
    let iomap: &'static [u8] =
        unsafe { core::slice::from_raw_parts(ext.iopb.as_ptr(), IOPB_SIZE + 1) };
    Descriptor::tss_segment_with_iomap(&ext.tss, iomap).expect("invalid IOPB layout")
}

pub fn ioports_allow(port: u16, count: u32) {
    for i in 0..count {
        let p = port as u32 + i;
        if p >= 65536 {
            break;
        }
        GLOBAL_IOPB[(p / 8) as usize].fetch_and(!(1 << (p % 8) as u8), Ordering::Relaxed);
    }
    sync_iopb_to_all_cpus();
}

pub fn ioports_deny(port: u16, count: u32) {
    for i in 0..count {
        let p = port as u32 + i;
        if p >= 65536 {
            break;
        }
        GLOBAL_IOPB[(p / 8) as usize].fetch_or(1 << (p % 8) as u8, Ordering::Relaxed);
    }
    sync_iopb_to_all_cpus();
}

fn sync_iopb_to_all_cpus() {
    unsafe {
        for entry in PER_CPU_TSS.iter_mut().flatten() {
            for i in 0..IOPB_SIZE {
                entry.iopb[i] = GLOBAL_IOPB[i].load(Ordering::Relaxed);
            }
        }
    }
}
