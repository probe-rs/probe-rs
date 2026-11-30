Added `mepc`, `mcause`, `mstatus` and `mscratch` to the RISC-V core registers, so stack unwinding can go through trap handlers. Stack unwinding also restores `fcsr` where the debug info saves it.
