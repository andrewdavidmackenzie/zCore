use super::Io;
use core::ops::{BitAnd, BitOr, Not};

// Memory-mapped I/O (MMIO).
/// Memory-mapped I/O.
#[repr(transparent)]
pub struct Mmio<T>(T);

impl<T> Mmio<T> {
    /// # Safety
    ///
    /// This function is unsafe because `base_addr` may be an arbitrary address.
    pub unsafe fn from_base_as<'a, R>(base_addr: usize) -> &'a mut R {
        assert_eq!(base_addr % core::mem::size_of::<T>(), 0);
        &mut *(base_addr as *mut R)
    }

    /// # Safety
    ///
    /// This function is unsafe because `base_addr` may be an arbitrary address.
    pub unsafe fn from_base<'a>(base_addr: usize) -> &'a mut Self {
        Self::from_base_as(base_addr)
    }

    /// Offset this register cell by `offset` cells.
    ///
    /// # Safety
    ///
    /// - `offset` must stay within the device's mapped MMIO region:
    ///   the offset is not bounds-checked, so a wrong constant reads
    ///   or writes adjacent memory (use [`RegBlock`] for checked
    ///   access).
    /// - The caller must uphold the `'a` lifetime and the exclusivity
    ///   of the returned reference.
    pub unsafe fn add<'a>(&self, offset: usize) -> &'a mut Self {
        Self::from_base((&self.0 as *const T).add(offset) as _)
    }
}

impl<T> Io for Mmio<T>
where
    T: Copy + BitAnd<Output = T> + BitOr<Output = T> + Not<Output = T>,
{
    type Value = T;

    fn read(&self) -> T {
        #[allow(clippy::let_and_return)]
        unsafe {
            let val = core::ptr::read_volatile(&self.0 as *const _);
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence i,r");
            val
        }
    }

    fn write(&mut self, value: T) {
        unsafe {
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence w,o");
            core::ptr::write_volatile(&mut self.0 as *mut _, value)
        };
    }
}

/// A validated MMIO register block (#926).
///
/// Construction is the unsafe boundary: the caller must prove that
/// `[base, base + len)` is a mapped, device-owned MMIO region —
/// typically the board probe that maps it with these exact bounds
/// (see e.g. `hal-impl`'s `vm.rs`). Every access through the block
/// is then safe AND bounds-checked: a wrong register-offset constant
/// panics instead of silently touching adjacent memory, and the
/// EFFECTIVE address (`base + offset`) is verified to suit the access
/// width — an unaligned base is fine for the widths it supports
/// (e.g. 32-bit registers at `base = 0x1004`), but a misaligned
/// access panics rather than causing undefined behavior.
///
/// The block is a plain value describing a region (it does not own
/// the mapping), so it is `Copy` and automatically `Send`/`Sync`.
#[derive(Clone, Copy, Debug)]
pub struct RegBlock {
    base: usize,
    len: usize,
}

impl RegBlock {
    /// The empty block: every access fails the bounds check. Useful
    /// as a static placeholder before board initialization.
    pub const EMPTY: RegBlock = RegBlock { base: 0, len: 0 };

    /// # Safety
    ///
    /// - `base + len` must not wrap around `usize`.
    /// - `[base, base + len)` must be mapped as device memory for
    ///   this device for the lifetime of every block derived from it.
    pub unsafe fn new(base: usize, len: usize) -> Self {
        assert!(
            base.checked_add(len).is_some(),
            "RegBlock: region [base={:#x}, +{:#x}) overflows the address space",
            base,
            len
        );
        RegBlock { base, len }
    }

    /// Bounds- and alignment-check an access of `width` bytes at
    /// `offset`, returning the register's effective address. The
    /// ALIGNMENT check is on the effective address (`base + offset`),
    /// not just the offset: a caller may legitimately hold a
    /// sub-region at an unaligned base (e.g. `base = 0x1004` for
    /// 32-bit registers), and the volatile access is only sound when
    /// the final address suits the access width.
    fn check(&self, offset: usize, width: usize, align: usize) -> usize {
        let end = offset.checked_add(width).unwrap_or_else(|| {
            panic!(
                "RegBlock: offset {:#x} + width {:#x} overflows",
                offset, width
            )
        });
        assert!(
            end <= self.len,
            "RegBlock: access at {:#x}..{:#x} is out of range (region len {:#x})",
            offset,
            end,
            self.len
        );
        let addr = self.base + offset;
        assert!(
            addr.is_multiple_of(align),
            "RegBlock: effective address {:#x} (base {:#x} + offset {:#x}) is not {}-byte aligned",
            addr,
            self.base,
            offset,
            align
        );
        addr
    }

    /// Read a 16-bit register at `offset` (in bytes) from the block's base.
    pub fn read16(&self, offset: usize) -> u16 {
        let ptr = self.check(offset, 2, 2) as *const u16;
        unsafe {
            let val = core::ptr::read_volatile(ptr);
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence i,r", options(nostack, preserves_flags));
            val
        }
    }

    /// Write a 16-bit register at `offset` (in bytes) from the block's base.
    pub fn write16(&self, offset: usize, value: u16) {
        let ptr = self.check(offset, 2, 2) as *mut u16;
        unsafe {
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence w,o", options(nostack, preserves_flags));
            core::ptr::write_volatile(ptr, value);
        }
    }

    /// Read a 32-bit register at `offset` (in bytes) from the block's base.
    pub fn read32(&self, offset: usize) -> u32 {
        let ptr = self.check(offset, 4, 4) as *const u32;
        unsafe {
            let val = core::ptr::read_volatile(ptr);
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence i,r", options(nostack, preserves_flags));
            val
        }
    }

    /// Write a 32-bit register at `offset` (in bytes) from the block's base.
    pub fn write32(&self, offset: usize, value: u32) {
        let ptr = self.check(offset, 4, 4) as *mut u32;
        unsafe {
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence w,o", options(nostack, preserves_flags));
            core::ptr::write_volatile(ptr, value);
        }
    }

    /// Read a 64-bit register at `offset` (in bytes) from the block's base.
    pub fn read64(&self, offset: usize) -> u64 {
        let ptr = self.check(offset, 8, 8) as *const u64;
        unsafe {
            let val = core::ptr::read_volatile(ptr);
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence i,r", options(nostack, preserves_flags));
            val
        }
    }

    /// Write a 64-bit register at `offset` (in bytes) from the block's base.
    pub fn write64(&self, offset: usize, value: u64) {
        let ptr = self.check(offset, 8, 8) as *mut u64;
        unsafe {
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            core::arch::asm!("fence w,o", options(nostack, preserves_flags));
            core::ptr::write_volatile(ptr, value);
        }
    }
}
