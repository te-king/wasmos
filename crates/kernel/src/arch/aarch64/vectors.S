// EL1 vector table. Each of the 16 entries occupies exactly 128 bytes.
// The slot identifies both the exception class and the interrupted EL.
.section .text$vectors,"xr"
.balign 2048
.globl arm_vectors
arm_vectors:
.set slot, 0
.rept 16
    stp x0, x1, [sp, #-16]!
    mov x0, #slot
    b 2f
    .balign 128
    .set slot, slot + 1
.endr

// x0 = slot. The C ABI preserves x19-x29. Save every other GPR and
// the complete NEON state (including the high halves of v8-v15).
2:
    stp x2, x3, [sp, #-16]!
    stp x4, x5, [sp, #-16]!
    stp x6, x7, [sp, #-16]!
    stp x8, x9, [sp, #-16]!
    stp x10, x11, [sp, #-16]!
    stp x12, x13, [sp, #-16]!
    stp x14, x15, [sp, #-16]!
    stp x16, x17, [sp, #-16]!
    stp x18, x30, [sp, #-16]!
    mrs x1, elr_el1
    mrs x2, spsr_el1
    mrs x3, fpcr
    mrs x4, fpsr
    stp x1, x2, [sp, #-16]!
    stp x3, x4, [sp, #-16]!
    msr fpcr, xzr
    msr fpsr, xzr
    sub sp, sp, #512
    stp q0, q1, [sp, #0]
    stp q2, q3, [sp, #32]
    stp q4, q5, [sp, #64]
    stp q6, q7, [sp, #96]
    stp q8, q9, [sp, #128]
    stp q10, q11, [sp, #160]
    stp q12, q13, [sp, #192]
    stp q14, q15, [sp, #224]
    stp q16, q17, [sp, #256]
    stp q18, q19, [sp, #288]
    stp q20, q21, [sp, #320]
    stp q22, q23, [sp, #352]
    stp q24, q25, [sp, #384]
    stp q26, q27, [sp, #416]
    stp q28, q29, [sp, #448]
    stp q30, q31, [sp, #480]

    bl {dispatch}

    ldp q0, q1, [sp, #0]
    ldp q2, q3, [sp, #32]
    ldp q4, q5, [sp, #64]
    ldp q6, q7, [sp, #96]
    ldp q8, q9, [sp, #128]
    ldp q10, q11, [sp, #160]
    ldp q12, q13, [sp, #192]
    ldp q14, q15, [sp, #224]
    ldp q16, q17, [sp, #256]
    ldp q18, q19, [sp, #288]
    ldp q20, q21, [sp, #320]
    ldp q22, q23, [sp, #352]
    ldp q24, q25, [sp, #384]
    ldp q26, q27, [sp, #416]
    ldp q28, q29, [sp, #448]
    ldp q30, q31, [sp, #480]
    add sp, sp, #512
    ldp x3, x4, [sp], #16
    msr fpcr, x3
    msr fpsr, x4
    ldp x1, x2, [sp], #16
    // The handler returns the resume address, advancing past a test BRK.
    msr elr_el1, x0
    msr spsr_el1, x2
    ldp x18, x30, [sp], #16
    ldp x16, x17, [sp], #16
    ldp x14, x15, [sp], #16
    ldp x12, x13, [sp], #16
    ldp x10, x11, [sp], #16
    ldp x8, x9, [sp], #16
    ldp x6, x7, [sp], #16
    ldp x4, x5, [sp], #16
    ldp x2, x3, [sp], #16
    ldp x0, x1, [sp], #16
    eret
.text
