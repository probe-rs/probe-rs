    .global test_func
    .begin no-transform
test_func:
    movi    a2, 0           /* 0x00 */
    movi    a3, 128         /* 0x03 */
    movi    a4, 0           /* 0x06 */
    break   0, 0            /* 0x09 */
loop:
    addi    a2, a2, 1       /* 0x0c */
    bge     a3, a2, loop    /* 0x0f */

    movi    a4, 1           /* 0x12 */
    break   0, 0            /* 0x15 */
finish:
    j finish                /* 0x18 */
    .end no-transform
