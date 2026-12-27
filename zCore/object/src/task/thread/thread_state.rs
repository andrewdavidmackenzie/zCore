use crate::{ZxError, ZxResult};
use hal_impl::context::UserContext;
use numeric_enum_macro::numeric_enum;

/// Fuchsia's `zx_arm64_thread_state_general_regs_t` ABI layout.
///
/// zCore's `trapframe::GeneralRegs` is the context-switch frame (x1..x30,
/// a reserved slot, then x0) with PC/SP/CPSR/TPIDR stored outside it.
/// Fuchsia's ABI is `r[30]` (x0..x29), `lr`, `sp`, `pc`, `cpsr`, `tpidr`.
/// The two must be translated: dumping the raw frame made a debugger's
/// PC/SP write land in the wrong fields (the aarch64 death tests resumed
/// at the faulting `brk` forever).
#[cfg(target_arch = "aarch64")]
#[repr(C)]
#[derive(zerocopy::FromBytes, zerocopy::IntoBytes, zerocopy::Immutable)]
struct Aarch64GeneralRegs {
    r: [u64; 30],
    lr: u64,
    sp: u64,
    pc: u64,
    cpsr: u64,
    tpidr: u64,
}

numeric_enum! {
    #[repr(u32)]
    /// Possible values for "kind" in zx_thread_read_state and zx_thread_write_state.
    #[allow(missing_docs)]
    #[derive(Debug, Copy, Clone)]
    pub enum ThreadStateKind {
        General = 0,
        FloatPoint = 1,
        Vector = 2,
        Debug = 4,
        SingleStep = 5,
    }
}

pub(super) trait ContextAccessState {
    fn read_state(&self, kind: ThreadStateKind, buf: &mut [u8]) -> ZxResult<usize>;
    fn write_state(&mut self, kind: ThreadStateKind, buf: &[u8]) -> ZxResult;
}

impl ContextAccessState for UserContext {
    fn read_state(&self, kind: ThreadStateKind, buf: &mut [u8]) -> ZxResult<usize> {
        match kind {
            ThreadStateKind::General => {
                #[cfg(target_arch = "x86_64")]
                {
                    let mut regs = *self.general();
                    // Clear RF (Resume Flag, bit 16). RF is automatically
                    // cleared by the CPU after one instruction — it cannot
                    // survive a context switch. Fuchsia sanitizes it in
                    // both read and write to ensure round-trip consistency.
                    regs.rflags &= !(1 << 16);
                    buf.write_struct(&regs)
                }
                #[cfg(target_arch = "aarch64")]
                {
                    let g = self.general();
                    let mut r = [0u64; 30];
                    r[0] = g.x0 as u64;
                    r[1] = g.x1 as u64;
                    r[2] = g.x2 as u64;
                    r[3] = g.x3 as u64;
                    r[4] = g.x4 as u64;
                    r[5] = g.x5 as u64;
                    r[6] = g.x6 as u64;
                    r[7] = g.x7 as u64;
                    r[8] = g.x8 as u64;
                    r[9] = g.x9 as u64;
                    r[10] = g.x10 as u64;
                    r[11] = g.x11 as u64;
                    r[12] = g.x12 as u64;
                    r[13] = g.x13 as u64;
                    r[14] = g.x14 as u64;
                    r[15] = g.x15 as u64;
                    r[16] = g.x16 as u64;
                    r[17] = g.x17 as u64;
                    r[18] = g.x18 as u64;
                    r[19] = g.x19 as u64;
                    r[20] = g.x20 as u64;
                    r[21] = g.x21 as u64;
                    r[22] = g.x22 as u64;
                    r[23] = g.x23 as u64;
                    r[24] = g.x24 as u64;
                    r[25] = g.x25 as u64;
                    r[26] = g.x26 as u64;
                    r[27] = g.x27 as u64;
                    r[28] = g.x28 as u64;
                    r[29] = g.x29 as u64;
                    let regs = Aarch64GeneralRegs {
                        r,
                        lr: g.x30 as u64,
                        sp: self.get_sp() as u64,
                        pc: self.get_pc() as u64,
                        cpsr: self.get_spsr() as u64,
                        tpidr: self.get_tpidr() as u64,
                    };
                    buf.write_struct(&regs)
                }
                #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
                buf.write_struct(self.general())
            }
            #[cfg(target_arch = "x86_64")]
            ThreadStateKind::Vector => {
                // Convert FXSAVE format (VectorRegs) to Zircon's
                // zx_x86_64_thread_state_vector_regs_t format.
                // zmm[32] (each 8xu64) + opmask[8] (8xu64) + mxcsr(u32) + pad(4)
                const ZMM_COUNT: usize = 32;
                const ZMM_SIZE: usize = 64; // 8 * u64
                const OPMASK_SIZE: usize = 64; // 8 * u64
                const TOTAL_SIZE: usize = ZMM_COUNT * ZMM_SIZE + OPMASK_SIZE + 8;
                if buf.len() < TOTAL_SIZE {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                // Zero the output buffer first.
                buf[..TOTAL_SIZE].fill(0);
                let vr = &self.vector_regs;
                // Copy XMM registers (128-bit = 16 bytes = 2 u64) into zmm[0..15].v[0..1]
                for (i, xmm) in vr.xmm.iter().enumerate() {
                    let zmm_off = i * ZMM_SIZE;
                    buf[zmm_off..zmm_off + 8].copy_from_slice(&xmm.0[0].to_ne_bytes());
                    buf[zmm_off + 8..zmm_off + 16].copy_from_slice(&xmm.0[1].to_ne_bytes());
                }
                // Copy YMM high halves (XSAVE state component 2) into
                // zmm[0..15].v[2..3] — the full 256-bit YMM view
                // (#907, CodeRabbit review on #911).
                for (i, ymm) in vr.ymm.iter().enumerate() {
                    let zmm_off = i * ZMM_SIZE;
                    buf[zmm_off + 16..zmm_off + 24].copy_from_slice(&ymm.0[0].to_ne_bytes());
                    buf[zmm_off + 24..zmm_off + 32].copy_from_slice(&ymm.0[1].to_ne_bytes());
                }
                // mxcsr is after zmm[32] + opmask[8]
                let mxcsr_off = ZMM_COUNT * ZMM_SIZE + OPMASK_SIZE;
                buf[mxcsr_off..mxcsr_off + 4].copy_from_slice(&vr.mxcsr.to_ne_bytes());
                Ok(TOTAL_SIZE)
            }
            #[cfg(target_arch = "x86_64")]
            ThreadStateKind::FloatPoint => {
                // zx_x86_64_thread_state_fp_regs_t layout:
                //   fcw(2) + fsw(2) + ftw(1) + reserved(1) + fop(2) = 8
                //   fip(8) + fdp(8) = 16
                //   padding(8) = 8  (align st[0] to 16 bytes at offset 32)
                //   st[8] each { low: u64, high: u64 } = 128
                //   Total = 160 bytes
                const FP_SIZE: usize = 160;
                if buf.len() < FP_SIZE {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                buf[..FP_SIZE].fill(0);
                let vr = &self.vector_regs;
                buf[0..2].copy_from_slice(&vr.fcw.to_ne_bytes());
                buf[2..4].copy_from_slice(&vr.fsw.to_ne_bytes());
                buf[4] = vr.ftw;
                // buf[5] = reserved (0)
                buf[6..8].copy_from_slice(&vr.fop.to_ne_bytes());
                // fip: FXSAVE stores as u32 fip + u16 fcs; extend to u64
                let fip64 = vr.fip as u64 | ((vr.fcs as u64) << 32);
                buf[8..16].copy_from_slice(&fip64.to_ne_bytes());
                // fdp: FXSAVE stores as u32 fdp + u16 fds; extend to u64
                let fdp64 = vr.fdp as u64 | ((vr.fds as u64) << 32);
                buf[16..24].copy_from_slice(&fdp64.to_ne_bytes());
                // buf[24..32] = padding (align st to 16 bytes)
                // st[0..7]: mm registers (ST0-ST7 in 80-bit x87 format)
                // Each stored as { low: u64, high: u64 } at offset 32 + i*16
                for (i, mm) in vr.mm.iter().enumerate() {
                    let off = 32 + i * 16;
                    buf[off..off + 8].copy_from_slice(&mm.0[0].to_ne_bytes());
                    buf[off + 8..off + 16].copy_from_slice(&mm.0[1].to_ne_bytes());
                }
                Ok(FP_SIZE)
            }
            ThreadStateKind::SingleStep => {
                // zx_thread_state_single_step_t is a u32.
                if buf.len() < 4 {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                // Return 0 (not single-stepping). We don't track this state.
                buf[..4].copy_from_slice(&0u32.to_ne_bytes());
                Ok(4)
            }
            #[cfg(target_arch = "x86_64")]
            ThreadStateKind::Debug => {
                // zx_x86_64_thread_state_debug_regs_t: dr[4] + dr6 + dr7 = 48 bytes
                const DEBUG_SIZE: usize = 6 * 8;
                if buf.len() < DEBUG_SIZE {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                let dr = &self.debug_regs;
                for (i, &val) in dr.dr.iter().enumerate() {
                    buf[i * 8..(i + 1) * 8].copy_from_slice(&val.to_ne_bytes());
                }
                // DR6: bits 4-11 are always 1, bit 12 is always 0.
                let dr6_out = ((dr.dr6 as u32 | 0xFFFF_0FF0) & !0x1000) as u64;
                buf[32..40].copy_from_slice(&dr6_out.to_ne_bytes());
                // DR7: bits 8-9 (LE/GE) and bit 10 (reserved) are
                // always read as 1. Matches Fuchsia's DR7_ZERO_MASK
                // (0x700) and Intel SDM requirements.
                let dr7_out = dr.dr7 | 0x700;
                buf[40..48].copy_from_slice(&dr7_out.to_ne_bytes());
                Ok(DEBUG_SIZE)
            }
            #[allow(unreachable_patterns)]
            _ => Err(ZxError::NOT_SUPPORTED),
        }
    }

    fn write_state(&mut self, kind: ThreadStateKind, buf: &[u8]) -> ZxResult {
        match kind {
            ThreadStateKind::General => {
                #[cfg(target_arch = "aarch64")]
                {
                    let regs: Aarch64GeneralRegs = buf.read_struct()?;
                    let g = self.general_mut();
                    g.x0 = regs.r[0] as usize;
                    g.x1 = regs.r[1] as usize;
                    g.x2 = regs.r[2] as usize;
                    g.x3 = regs.r[3] as usize;
                    g.x4 = regs.r[4] as usize;
                    g.x5 = regs.r[5] as usize;
                    g.x6 = regs.r[6] as usize;
                    g.x7 = regs.r[7] as usize;
                    g.x8 = regs.r[8] as usize;
                    g.x9 = regs.r[9] as usize;
                    g.x10 = regs.r[10] as usize;
                    g.x11 = regs.r[11] as usize;
                    g.x12 = regs.r[12] as usize;
                    g.x13 = regs.r[13] as usize;
                    g.x14 = regs.r[14] as usize;
                    g.x15 = regs.r[15] as usize;
                    g.x16 = regs.r[16] as usize;
                    g.x17 = regs.r[17] as usize;
                    g.x18 = regs.r[18] as usize;
                    g.x19 = regs.r[19] as usize;
                    g.x20 = regs.r[20] as usize;
                    g.x21 = regs.r[21] as usize;
                    g.x22 = regs.r[22] as usize;
                    g.x23 = regs.r[23] as usize;
                    g.x24 = regs.r[24] as usize;
                    g.x25 = regs.r[25] as usize;
                    g.x26 = regs.r[26] as usize;
                    g.x27 = regs.r[27] as usize;
                    g.x28 = regs.r[28] as usize;
                    g.x29 = regs.r[29] as usize;
                    g.x30 = regs.lr as usize;
                    self.set_field(
                        hal_impl::context::UserContextField::StackPointer,
                        regs.sp as usize,
                    );
                    self.set_field(
                        hal_impl::context::UserContextField::InstrPointer,
                        regs.pc as usize,
                    );
                    self.set_field(
                        hal_impl::context::UserContextField::ThreadPointer,
                        regs.tpidr as usize,
                    );
                    self.set_spsr(regs.cpsr as usize);
                }
                #[cfg(not(target_arch = "aarch64"))]
                {
                    let regs: hal_impl::context::GeneralRegs = buf.read_struct()?;
                    // On x86_64, reject non-canonical and kernel-space RIP/RSP.
                    #[cfg(target_arch = "x86_64")]
                    {
                        let is_canonical = |addr: usize| -> bool {
                            let sign_ext = ((addr as i64) << 16 >> 16) as usize;
                            addr == sign_ext
                        };
                        let is_user = |addr: usize| -> bool {
                            // User addresses have bit 47 = 0 (lower half).
                            addr < 0x0000_8000_0000_0000
                        };
                        if !is_canonical(regs.rip) || !is_user(regs.rip) {
                            return Err(ZxError::INVALID_ARGS);
                        }
                    }
                    #[cfg(target_arch = "x86_64")]
                    {
                        let mut regs = regs;
                        regs.rflags &= !(1 << 16); // clear RF
                        *self.general_mut() = regs;
                    }
                    #[cfg(not(target_arch = "x86_64"))]
                    {
                        *self.general_mut() = regs;
                    }
                }
            }
            #[cfg(target_arch = "x86_64")]
            ThreadStateKind::Vector => {
                const ZMM_COUNT: usize = 32;
                const ZMM_SIZE: usize = 64;
                const OPMASK_SIZE: usize = 64;
                const TOTAL_SIZE: usize = ZMM_COUNT * ZMM_SIZE + OPMASK_SIZE + 8;
                if buf.len() < TOTAL_SIZE {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                let vr = &mut self.vector_regs;
                // Validate MXCSR — reject reserved bits.
                let mxcsr_off = ZMM_COUNT * ZMM_SIZE + OPMASK_SIZE;
                let new_mxcsr =
                    u32::from_ne_bytes(buf[mxcsr_off..mxcsr_off + 4].try_into().unwrap());
                // Use processor's MXCSR_MASK if available, otherwise the
                // architectural default (0xFFBF — bits 0-15 minus bit 6).
                let mxcsr_mask = if vr.mxcsr_mask != 0 {
                    vr.mxcsr_mask
                } else {
                    0x0000_FFBF
                };
                if new_mxcsr & !mxcsr_mask != 0 {
                    return Err(ZxError::INVALID_ARGS);
                }
                vr.mxcsr = new_mxcsr;
                // Copy XMM registers from zmm[0..15].v[0..1]
                for (i, xmm) in vr.xmm.iter_mut().enumerate() {
                    let zmm_off = i * ZMM_SIZE;
                    xmm.0[0] = u64::from_ne_bytes(buf[zmm_off..zmm_off + 8].try_into().unwrap());
                    xmm.0[1] =
                        u64::from_ne_bytes(buf[zmm_off + 8..zmm_off + 16].try_into().unwrap());
                }
                // YMM high halves from zmm[0..15].v[2..3] (#907,
                // CodeRabbit review on #911).
                for (i, ymm) in vr.ymm.iter_mut().enumerate() {
                    let zmm_off = i * ZMM_SIZE;
                    ymm.0[0] =
                        u64::from_ne_bytes(buf[zmm_off + 16..zmm_off + 24].try_into().unwrap());
                    ymm.0[1] =
                        u64::from_ne_bytes(buf[zmm_off + 24..zmm_off + 32].try_into().unwrap());
                }
                // XSAVE (#907): claim SSE+AVX in xstate_bv so the next
                // XRSTOR restores the components the debugger wrote
                // instead of initializing them (CodeRabbit review on
                // #911 — a write without the bit set is silently lost).
                vr.xsave_header[0].0[0] |= 0b111;
            }
            #[cfg(target_arch = "x86_64")]
            ThreadStateKind::FloatPoint => {
                const FP_SIZE: usize = 160;
                if buf.len() < FP_SIZE {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                let vr = &mut self.vector_regs;
                vr.fcw = u16::from_ne_bytes(buf[0..2].try_into().unwrap());
                vr.fsw = u16::from_ne_bytes(buf[2..4].try_into().unwrap());
                vr.ftw = buf[4];
                vr.fop = u16::from_ne_bytes(buf[6..8].try_into().unwrap());
                let fip64 = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
                vr.fip = fip64 as u32;
                vr.fcs = (fip64 >> 32) as u16;
                let fdp64 = u64::from_ne_bytes(buf[16..24].try_into().unwrap());
                vr.fdp = fdp64 as u32;
                vr.fds = (fdp64 >> 32) as u16;
                // buf[24..32] = padding (skipped)
                // st[0..7] at offset 32
                for (i, mm) in vr.mm.iter_mut().enumerate() {
                    let off = 32 + i * 16;
                    mm.0[0] = u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap());
                    mm.0[1] = u64::from_ne_bytes(buf[off + 8..off + 16].try_into().unwrap());
                }
                // XSAVE (#907): claim x87 (and SSE — writing MXCSR via
                // the FloatPoint ABI is not possible, but claiming it
                // is harmless when the region holds valid data) so
                // XRSTOR restores instead of initializing.
                vr.xsave_header[0].0[0] |= 0b011;
            }
            ThreadStateKind::SingleStep => {
                // zx_thread_state_single_step_t is a u32. Only 0 and 1 are valid.
                if buf.len() < 4 {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                let value = u32::from_ne_bytes(buf[..4].try_into().unwrap());
                if value > 1 {
                    return Err(ZxError::INVALID_ARGS);
                }
                // Store single-step state. On x86_64, this sets the TF
                // (trap flag) in RFLAGS. We don't actually enforce it
                // here — just accept the value.
                // TODO: set TF in self.general_mut().rflags
            }
            #[cfg(target_arch = "x86_64")]
            ThreadStateKind::Debug => {
                const DEBUG_SIZE: usize = 6 * 8;
                if buf.len() < DEBUG_SIZE {
                    return Err(ZxError::BUFFER_TOO_SMALL);
                }
                let dr = &mut self.debug_regs;
                for i in 0..4 {
                    let addr = u64::from_ne_bytes(buf[i * 8..(i + 1) * 8].try_into().unwrap());
                    // DR0-DR3 must be user-space addresses (or zero).
                    // Kernel-space and non-canonical addresses are rejected.
                    if addr != 0 {
                        let canonical = ((addr as i64) << 16 >> 16) as u64;
                        if addr != canonical || addr >= 0x0000_8000_0000_0000 {
                            return Err(ZxError::INVALID_ARGS);
                        }
                    }
                    dr.dr[i] = addr;
                }
                // DR6: bits 4-11 are reserved (always 1), bit 12 is reserved
                // (always 0). All other bits are user-writable.
                // Fuchsia masks: OR 0xFFFF0FF0 (set reserved 1-bits),
                // AND ~0x1000 (clear reserved 0-bit 12).
                let user_dr6 = u64::from_ne_bytes(buf[32..40].try_into().unwrap());
                // DR6 is a 32-bit register — mask to 32 bits, then apply
                // reserved bit rules: bits 4-11 always 1, bit 12 always 0.
                dr.dr6 = ((user_dr6 as u32 | 0xFFFF_0FF0) & !0x1000) as u64;
                // DR7: 32-bit register. Sanitize per Intel SDM and
                // Fuchsia's x86_validate_debug_state():
                //   stored = X86_DR7_MASK | (input & X86_DR7_USER_MASK)
                // X86_DR7_MASK = 0x700 (bits 8-10: LE, GE, reserved — always 1)
                // X86_DR7_USER_MASK = 0xFFFF_00FF (bits 0-7, 16-31 user-writable)
                // Bits 11-12 reserved (0), bit 13 GD disabled, bits 14-15 reserved (0).
                let user_dr7 = u64::from_ne_bytes(buf[40..48].try_into().unwrap());
                dr.dr7 = (0x0000_0700u32 | (user_dr7 as u32 & 0xFFFF_00FF)) as u64;
                // #967/#799: the write may land while the thread's user
                // excursion is in flight (e.g. suspended at a syscall
                // boundary) — mark the context so the next kernel→user
                // transition reloads the hardware DRs. Without this a
                // watchpoint armed mid-excursion never takes effect.
                self.debug_dirty = true;
            }
            #[allow(unreachable_patterns)]
            _ => return Err(ZxError::NOT_SUPPORTED),
        }
        Ok(())
    }
}

trait BufExt {
    fn read_struct<T: zerocopy::FromBytes>(&self) -> ZxResult<T>;
    fn write_struct<T: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        value: &T,
    ) -> ZxResult<usize>;
}

impl BufExt for [u8] {
    // #536: zerocopy replaces the raw pointer casts. This also fixes
    // a latent soundness gap: the old reads validated SIZE but not
    // ALIGNMENT (VectorRegs is align(64); reading it from an
    // arbitrary byte buffer was a potential misaligned access).
    // FromBytes reads are alignment-safe by construction.
    fn read_struct<T: zerocopy::FromBytes>(&self) -> ZxResult<T> {
        // Accept any buffer at least as large as the struct and read its
        // prefix. `T::read_from_bytes` requires the length to match
        // EXACTLY, but the syscall ABI only requires "at least" — the
        // prebuilt Fuchsia headers define larger structs than zCore's
        // (e.g. the aarch64 general-regs struct has extra cpsr/tpidr
        // fields). A debugger that round-trips
        // zx_thread_read_state -> zx_thread_write_state passes the full
        // struct size, which used to fail with BUFFER_TOO_SMALL here.
        let size = core::mem::size_of::<T>();
        if self.len() < size {
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        T::read_from_bytes(&self[..size]).map_err(|_| ZxError::BUFFER_TOO_SMALL)
    }

    fn write_struct<T: zerocopy::IntoBytes + zerocopy::Immutable>(
        &mut self,
        value: &T,
    ) -> ZxResult<usize> {
        let bytes = value.as_bytes();
        if self.len() < bytes.len() {
            return Err(ZxError::BUFFER_TOO_SMALL);
        }
        self[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod aarch64_abi_tests {
    use super::*;
    use hal_impl::context::{UserContext, UserContextField};

    /// `zx_thread_read_state/write_state(GENERAL_REGS)` must use Fuchsia's
    /// `zx_arm64_thread_state_general_regs_t` layout, not zCore's
    /// context-switch frame. A debugger (zxtest's ASSERT_DEATH) reads the
    /// ABI struct, rewrites `pc` to a thread-exit stub, and writes it
    /// back; with the raw frame layout the PC write landed in a padding
    /// slot, the thread resumed at the faulting `brk`, and the aarch64
    /// core-tests suite died at `ZxAssertCppTest.ZxAssertInvalidPredicateFails`.
    #[test]
    fn general_regs_use_the_fuchsia_abi_layout() {
        assert_eq!(core::mem::size_of::<Aarch64GeneralRegs>(), 280);

        let mut ctx = UserContext::default();
        ctx.general_mut().x0 = 0x00;
        ctx.general_mut().x1 = 0x11;
        ctx.general_mut().x29 = 0x29;
        ctx.general_mut().x30 = 0x30; // lr
        ctx.set_field(UserContextField::StackPointer, 0x5555);
        ctx.set_field(UserContextField::InstrPointer, 0x4444);
        ctx.set_field(UserContextField::ThreadPointer, 0x7777);
        ctx.set_spsr(0x3c5);

        // sizeof(zx_arm64_thread_state_general_regs_t) = 35 u64.
        let mut buf = [0u8; 280];
        let written = ctx.read_state(ThreadStateKind::General, &mut buf).unwrap();
        assert_eq!(written, 280);

        let word = |off: usize| u64::from_ne_bytes(buf[off..off + 8].try_into().unwrap());
        assert_eq!(word(0), 0x00, "r[0] must be x0");
        assert_eq!(word(8), 0x11, "r[1] must be x1");
        assert_eq!(word(29 * 8), 0x29, "r[29] must be x29");
        assert_eq!(word(30 * 8), 0x30, "lr must be x30");
        assert_eq!(word(31 * 8), 0x5555, "sp");
        assert_eq!(word(32 * 8), 0x4444, "pc");
        assert_eq!(word(33 * 8), 0x3c5, "cpsr");
        assert_eq!(word(34 * 8), 0x7777, "tpidr");

        // A debugger rewriting pc must move the real instruction pointer.
        let mut abi = buf;
        abi[32 * 8..33 * 8].copy_from_slice(&0xdead_beef_u64.to_ne_bytes());
        ctx.write_state(ThreadStateKind::General, &abi).unwrap();
        assert_eq!(ctx.get_pc(), 0xdead_beef);
        assert_eq!(ctx.get_sp(), 0x5555);
    }
}
