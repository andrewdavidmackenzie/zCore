.section .text

.global __alltraps
__alltraps:
    # x30 and x0 are saved in __vectors
    # x0 is trap num now
    # skip __reversed
    str     x29, [sp, #-16]!
    stp     x27, x28, [sp, #-16]!
    stp     x25, x26, [sp, #-16]!
    stp     x23, x24, [sp, #-16]!
    stp     x21, x22, [sp, #-16]!
    stp     x19, x20, [sp, #-16]!
    stp     x17, x18, [sp, #-16]!
    stp     x15, x16, [sp, #-16]!
    stp     x13, x14, [sp, #-16]!
    stp     x11, x12, [sp, #-16]!
    stp     x9, x10, [sp, #-16]!
    stp     x7, x8, [sp, #-16]!
    stp     x5, x6, [sp, #-16]!
    stp     x3, x4, [sp, #-16]!
    stp     x1, x2, [sp, #-16]!

    # skip tpidr and sp
    add     sp, sp, #-16

    # read spsr and elr
    mrs     x2, spsr_el1
    mrs     x1, elr_el1
    stp     x1, x2, [sp, #-16]!

    # save trap num
    str     x0, [sp, #-16]!

    # check source is 2
    mov     x1, #0x3
    and     x1, x1, x0
    cmp     x1, #2
    beq     trap_from_user

trap_from_kernel:
    # read tpidr and sp
    mrs     x2, tpidr_el1
    add     x1, sp, #38*8
    stp     x1, x2, [sp, #32]

    # Save FPU/SIMD registers (q0-q31, FPCR, FPSR) on the stack.
    # The Rust trap handler may use NEON/FP instructions, which would
    # clobber the interrupted code's FP state without this save.
    # 32 Q-regs * 16 bytes + FPCR(4) + FPSR(4) + 8 padding = 528
    sub     sp, sp, #528
    stp     q0,  q1,  [sp, #0]
    stp     q2,  q3,  [sp, #32]
    stp     q4,  q5,  [sp, #64]
    stp     q6,  q7,  [sp, #96]
    stp     q8,  q9,  [sp, #128]
    stp     q10, q11, [sp, #160]
    stp     q12, q13, [sp, #192]
    stp     q14, q15, [sp, #224]
    stp     q16, q17, [sp, #256]
    stp     q18, q19, [sp, #288]
    stp     q20, q21, [sp, #320]
    stp     q22, q23, [sp, #352]
    stp     q24, q25, [sp, #384]
    stp     q26, q27, [sp, #416]
    stp     q28, q29, [sp, #448]
    stp     q30, q31, [sp, #480]
    mrs     x3, fpcr
    mrs     x4, fpsr
    add     x5, sp, #512
    str     w3, [x5]
    str     w4, [x5, #4]

    # go to rust
    # x0 = trap frame pointer (above FPU save area)
    add     x0, sp, #528
    bl      trap_handler

    # Restore FPU/SIMD registers
    ldp     q0,  q1,  [sp, #0]
    ldp     q2,  q3,  [sp, #32]
    ldp     q4,  q5,  [sp, #64]
    ldp     q6,  q7,  [sp, #96]
    ldp     q8,  q9,  [sp, #128]
    ldp     q10, q11, [sp, #160]
    ldp     q12, q13, [sp, #192]
    ldp     q14, q15, [sp, #224]
    ldp     q16, q17, [sp, #256]
    ldp     q18, q19, [sp, #288]
    ldp     q20, q21, [sp, #320]
    ldp     q22, q23, [sp, #352]
    ldp     q24, q25, [sp, #384]
    ldp     q26, q27, [sp, #416]
    ldp     q28, q29, [sp, #448]
    ldp     q30, q31, [sp, #480]
    add     x5, sp, #512
    ldr     w3, [x5]
    ldr     w4, [x5, #4]
    msr     fpcr, x3
    msr     fpsr, x4
    add     sp, sp, #528

    # load tpidr
    ldr     x1, [sp, #40]
    msr     tpidr_el1, x1
    # go to trap_return
    b       trap_return

trap_from_user:
    # Save the FPU/SIMD state (q0-q31, FPCR, FPSR) into the
    # UserContext.fpu area above the GPR frame ([sp+0x130,
    # sp+0x340)). sp still points at the GPR frame base here. The
    # kernel's Rust code uses NEON (auto-vectorized memcpy/zeroing),
    # and trap_return only restores GPRs — without this save, user
    # code resumes with kernel register garbage in q0-q31 (#523:
    # scudo's vectorized BatchGroup init stored a kernel RegBlock
    # base/len into its heap). Mirrors what trap_from_kernel has
    # always done for its own frame.
    stp     q0,  q1,  [sp, #0x130]
    stp     q2,  q3,  [sp, #0x150]
    stp     q4,  q5,  [sp, #0x170]
    stp     q6,  q7,  [sp, #0x190]
    stp     q8,  q9,  [sp, #0x1b0]
    stp     q10, q11, [sp, #0x1d0]
    stp     q12, q13, [sp, #0x1f0]
    stp     q14, q15, [sp, #0x210]
    stp     q16, q17, [sp, #0x230]
    stp     q18, q19, [sp, #0x250]
    stp     q20, q21, [sp, #0x270]
    stp     q22, q23, [sp, #0x290]
    stp     q24, q25, [sp, #0x2b0]
    stp     q26, q27, [sp, #0x2d0]
    stp     q28, q29, [sp, #0x2f0]
    stp     q30, q31, [sp, #0x310]
    mrs     x1, fpcr
    mrs     x2, fpsr
    str     w1, [sp, #0x330]
    str     w2, [sp, #0x338]

    # read tpidr and sp
    mrs     x2, tpidr_el0
    mrs     x1, sp_el0
    stp     x1, x2, [sp, #32]
    # read sp
    ldr     x2, [sp, #8]
    mov     sp, x2

    # load callee-saved registers
    ldp     x19, x20, [sp], #16
    ldp     x21, x22, [sp], #16
    ldp     x23, x24, [sp], #16
    ldp     x25, x26, [sp], #16
    ldp     x27, x28, [sp], #16
    ldp     x29, x30, [sp], #16

    ret

.macro HANDLER source kind
    .align 7
    # sp is set to SP_EL1 upon trap
    stp     lr, x0, [sp, #-16]!
    mov     x0, #\source
    movk    x0, #\kind, lsl #16
    b       __alltraps
.endm

.global __vectors
.align 11
__vectors:
    HANDLER 0 0
    HANDLER 0 1
    HANDLER 0 2
    HANDLER 0 3
    HANDLER 1 0
    HANDLER 1 1
    HANDLER 1 2
    HANDLER 1 3
    HANDLER 2 0
    HANDLER 2 1
    HANDLER 2 2
    HANDLER 2 3
    HANDLER 3 0
    HANDLER 3 1
    HANDLER 3 2
    HANDLER 3 3

.global run_user
run_user:
    # x0 points to TrapFrame
    # #1082: mask interrupts for the ENTIRE user-state restore
    # sequence. SP_EL1 enters the UserContext Box (a kernel-heap
    # allocation) at `mov sp, x0` below and stays inside it until
    # trap_return's own daifset. An IRQ taken in that window entered
    # the current-EL vector and pushed its frame + the 528-byte FPU
    # save + the ENTIRE Rust handler call stack BELOW the Box —
    # into the kernel heap, corrupting buddy free-list nodes and
    # live objects (x86_64's equivalent swapgs/trap dance is
    # cli-bracketed; aarch64 was missing it). eret restores the
    # user's DAIF from SPSR, so user mode runs unmasked exactly as
    # before; the "back from user" path is already auto-masked at
    # exception entry.
    msr     daifset, #0xf
    # save callee-saved registers x19-x29
    stp     x29, x30, [sp, #-16]!
    stp     x27, x28, [sp, #-16]!
    stp     x25, x26, [sp, #-16]!
    stp     x23, x24, [sp, #-16]!
    stp     x21, x22, [sp, #-16]!
    stp     x19, x20, [sp, #-16]!

    # save kernel sp to TrapFrame
    mov     x1, sp
    mov     sp, x0
    str     x1, [sp, #8]

    # load sp and tpidr
    ldp     x1, x2, [sp, #32]
    msr     sp_el0, x1
    msr     tpidr_el0, x2

    # Restore the FPU/SIMD state from the UserContext.fpu area
    # ([sp+0x130, sp+0x340)) — the counterpart of the save in
    # trap_from_user. Must happen before the GPR pops below move sp.
    ldp     q0,  q1,  [sp, #0x130]
    ldp     q2,  q3,  [sp, #0x150]
    ldp     q4,  q5,  [sp, #0x170]
    ldp     q6,  q7,  [sp, #0x190]
    ldp     q8,  q9,  [sp, #0x1b0]
    ldp     q10, q11, [sp, #0x1d0]
    ldp     q12, q13, [sp, #0x1f0]
    ldp     q14, q15, [sp, #0x210]
    ldp     q16, q17, [sp, #0x230]
    ldp     q18, q19, [sp, #0x250]
    ldp     q20, q21, [sp, #0x270]
    ldp     q22, q23, [sp, #0x290]
    ldp     q24, q25, [sp, #0x2b0]
    ldp     q26, q27, [sp, #0x2d0]
    ldp     q28, q29, [sp, #0x2f0]
    ldp     q30, q31, [sp, #0x310]
    ldr     w1, [sp, #0x330]
    ldr     w2, [sp, #0x338]
    msr     fpcr, x1
    msr     fpsr, x2

trap_return:
    # sp points to TrapFrame
    #
    # Mask interrupts for the whole return sequence. ELR_EL1/SPSR_EL1 are
    # live registers shared with nested trap handling: once the user PC is
    # written below, an IRQ taken before the final `eret` runs the nested
    # trap's own trap_return, which overwrites ELR_EL1 with the
    # *interrupted kernel* PC (an address inside this very sequence) —
    # and the outer `eret` then returns to EL0 at that kernel address,
    # faulting with an instruction abort and killing the process (seen as
    # a random `FatalPageFault` at `trap_return+0xc` on a user thread).
    # `eret` restores PSTATE from SPSR_EL1, so the masking is undone for
    # both user and kernel returns.
    msr     daifset, #0xf

    # skip trap num, don't restore
    add     sp, sp, #16

    # elr and spsr
    ldp     x1, x2, [sp], #16
    msr     elr_el1, x1
    msr     spsr_el1, x2

    # skip sp and tpidr
    add     sp, sp, #16

    # general purpose registers
    ldp     x1, x2, [sp], #16
    ldp     x3, x4, [sp], #16
    ldp     x5, x6, [sp], #16
    ldp     x7, x8, [sp], #16
    ldp     x9, x10, [sp], #16
    ldp     x11, x12, [sp], #16
    ldp     x13, x14, [sp], #16
    ldp     x15, x16, [sp], #16
    ldp     x17, x18, [sp], #16
    ldp     x19, x20, [sp], #16
    ldp     x21, x22, [sp], #16
    ldp     x23, x24, [sp], #16
    ldp     x25, x26, [sp], #16
    ldp     x27, x28, [sp], #16
    ldr     x29, [sp], #16
    ldp     lr, x0, [sp], #16

    # return
    eret