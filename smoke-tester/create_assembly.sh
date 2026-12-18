arm-none-eabi-as test_function_arm.s -o test_arm.o
arm-none-eabi-objcopy test_arm.o -O binary test_arm.bin

mv test_arm.bin src/tests/
xtensa-esp32s3-elf-as test_function_xtensa.s -o test_xtensa.o
xtensa-esp32s3-elf-objcopy test_xtensa.o -O binary test_xtensa.bin

mv test_xtensa.bin src/tests/

riscv32-esp-elf-as -march=rv32i test_function_riscv.s -o test_riscv.o
riscv32-esp-elf-objcopy test_riscv.o -O binary test_riscv.bin

mv test_riscv.bin src/tests/
