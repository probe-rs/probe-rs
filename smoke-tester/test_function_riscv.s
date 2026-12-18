    .global test_func
    .option norvc
test_func:
    li      a0, 0           /* 0x00 */
    li      a1, 128         /* 0x04 */
    li      a2, 0           /* 0x08 */
    ebreak                  /* 0x0c */
loop:
    addi    a0, a0, 1       /* 0x10 */
    bge     a1, a0, loop    /* 0x14 */

    li      a2, 1           /* 0x18 */
    ebreak                  /* 0x1c */
finish:
    j finish                /* 0x20 */
