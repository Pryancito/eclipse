# Context switch
#
#   void swtch(struct ContextData *old, struct ContextData *new);
# 
# Save current registers in old. Load from new.	

    .text
    .globl switch
    .balign 4
switch:
        sd ra, 0(a0)
        sd sp, 8(a0)
        sd s0, 16(a0)
        sd s1, 24(a0)
        sd s2, 32(a0)
        sd s3, 40(a0)
        sd s4, 48(a0)
        sd s5, 56(a0)
        sd s6, 64(a0)
        sd s7, 72(a0)
        sd s8, 80(a0)
        sd s9, 88(a0)
        sd s10, 96(a0)
        sd s11, 104(a0)

        csrr s11, satp
        sd s11, 112(a0)

        // Same satp as the one loaded (s11, read above): nothing to switch
        // and nothing gone stale, so no fence -- see the aarch64 switch for
        // why neither the shootdowns nor the lazy-TLB debt depend on it.
        // t0 is caller-saved.
        ld t0, 112(a1)
        beq t0, s11, 1f
        csrw satp, t0
        sfence.vma x0, x0
1:

        ld ra, 0(a1)
        ld sp, 8(a1)
        ld s0, 16(a1)
        ld s1, 24(a1)
        ld s2, 32(a1)
        ld s3, 40(a1)
        ld s4, 48(a1)
        ld s5, 56(a1)
        ld s6, 64(a1)
        ld s7, 72(a1)
        ld s8, 80(a1)
        ld s9, 88(a1)
        ld s10, 96(a1)
        ld s11, 104(a1)
        
        ret