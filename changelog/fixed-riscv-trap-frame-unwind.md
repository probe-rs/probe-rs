Stack unwinding now goes through RISC-V trap handlers to the interrupted function, and restores `fcsr` where the debug info saves it.
