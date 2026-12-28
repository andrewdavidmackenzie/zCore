// Bare-metal panic handler.

use core::fmt::Write;
use core::panic::PanicInfo;

/// Minimal writer that goes directly to the early console,
/// bypassing the log framework (which may not be initialized).
struct PanicWriter;

impl Write for PanicWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        crate::hal_fn::console::console_write_early(s);
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let cpu_id = crate::cpu::cpu_id();
    let _ = writeln!(PanicWriter, "\npanic cpu={}\n{}", cpu_id, info);
    dump_stack_scan(&mut PanicWriter);
    loop {
        core::hint::spin_loop();
    }
}

/// Read the current stack pointer (arch-specific).
#[inline(always)]
fn stack_pointer() -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        let sp: usize;
        // SAFETY: reads this CPU's stack pointer into a register.
        unsafe {
            core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags))
        };
        sp
    }
    #[cfg(target_arch = "riscv64")]
    {
        let sp: usize;
        // SAFETY: reads this CPU's stack pointer into a register.
        unsafe { core::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack)) };
        sp
    }
    #[cfg(target_arch = "x86_64")]
    {
        let sp: usize;
        // SAFETY: reads this CPU's stack pointer into a register.
        unsafe {
            core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags))
        };
        sp
    }
}

/// Best-effort stack trace for a panic: scan the words above SP and
/// print those that fall in the kernel text range.
///
/// The kernel is built without a maintained frame-pointer chain and
/// CFI unwinding is not available in `no_std`, so this is a return-
/// address scan, not a precise unwind. Symbolize the printed addresses
/// offline against the kernel ELF:
///
/// ```text
/// llvm-addr2line -e target/<model>/release/kernel -f -C <addr>...
/// ```
///
/// This matters most for allocator tripwires (e.g. a double free), where
/// the failing operation is deep in drop glue.
fn dump_stack_scan(w: &mut PanicWriter) {
    extern "C" {
        fn stext();
        fn etext();
    }
    const WORDS: usize = 128;
    let sp = stack_pointer();
    let text_start = stext as *const () as usize;
    let text_end = etext as *const () as usize;
    let _ = writeln!(
        w,
        "=== stack scan (up to {} words from sp={:#x}; return addresses in kernel text) ===",
        WORDS, sp
    );
    let mut found = 0;
    for i in 0..WORDS {
        // SAFETY: reads this CPU's own stack, one word at a time,
        // staying within the scan window above SP. Values are only
        // inspected as integers.
        let word = unsafe {
            core::ptr::read_volatile((sp + i * core::mem::size_of::<usize>()) as *const usize)
        };
        if word >= text_start && word < text_end {
            found += 1;
            let _ = writeln!(w, "  [{:3}] {:#x}", i, word);
        }
    }
    if found == 0 {
        let _ = writeln!(w, "  <no kernel text addresses in the scan window>");
    }
}
