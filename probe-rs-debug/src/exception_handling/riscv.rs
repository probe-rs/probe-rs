use std::ops::ControlFlow;

use crate::{
    DebugError, DebugInfo, DebugRegisters, StackFrame,
    exception_handling::{ExceptionInfo, ExceptionInterface, stub_fingerprint::riscv_fingerprint},
    get_object_reference, unwind_pc_without_debuginfo,
};

use probe_rs::{
    InstructionSet, MemoryInterface, RegisterRole, RegisterValue,
    architecture::riscv::registers::DWARF_CSR_BASE,
};

const MEPC_DWARF_ID: u16 = DWARF_CSR_BASE + 0x341;
const MCAUSE_DWARF_ID: u16 = DWARF_CSR_BASE + 0x342;

const STACK_OVERFLOW: &str = "Stack overflow";

/// Whether `mcause` is the reserved exception code 14, which esp-riscv-rt's stubs write when the
/// stack pointer is below the stack at a trap. They move the stack pointer to the top of the stack
/// before they build their frame.
///
/// The stubs that save no state leave `mcause` in the CSR, where a later trap on the exception path
/// replaces it. The overflow then goes unnoticed, and the unwind continues from the top of the
/// stack.
fn is_stack_overflow(mcause: u32) -> bool {
    mcause & (1 << 31) == 0 && mcause & 0xFFF == 14
}

/// The trap frame that an assembly stub pushes between a trap and the Rust handler. The stubs
/// carry no unwind information, so the interrupted frame has to be recovered from `mepc` and the
/// trap frame instead. The layout is known for the stubs in [`KNOWN_STUBS`] only.
struct TrapStub {
    /// The bytes between the stack pointer of the stub's frame and the trap frame.
    frame_offset: u64,
    /// The registers in the trap frame, in the order they appear on the stack, identified by
    /// DWARF number. The DWARF number of a RISC-V general purpose register is its `x` number.
    registers: &'static [u16],
    /// The size of the trap frame in words, which can be more than the registers it holds.
    frame_words: u64,
    /// The words of the trap frame that hold the state of the trap, if the stub saves it. A stub
    /// that runs its handler with interrupts enabled must, because a nested trap overwrites the
    /// CSRs.
    saved_state: Option<SavedState>,
}

/// Where a trap frame holds the state of its trap, as word indices.
struct SavedState {
    mepc: usize,
    mcause: usize,
    /// The interrupted stack pointer, which is the end of the frame.
    sp: usize,
}

impl TrapStub {
    /// Whether `frame`, read at `frame_address`, agrees with itself.
    ///
    /// A stack pointer that an earlier unwind got wrong leads here with memory that holds
    /// something else.
    /// Reading it anyway would turn that into a confident, wrong frame. A frame that saves no
    /// state has nothing to check.
    fn holds_its_frame(&self, frame: &[u32], frame_address: u64, debug_info: &DebugInfo) -> bool {
        let Some(saved) = &self.saved_state else {
            return true;
        };
        let frame_end = frame_address + self.frame_words * 4;
        u64::from(frame[saved.sp]) == frame_end
            && debug_info
                .find_symbol(u64::from(frame[saved.mepc]))
                .is_some()
    }
}

/// The RV32I stubs of riscv-rt: `ra`, `t0` to `t6` and `a0` to `a7`. esp-riscv-rt uses them from
/// 0.13 on.
///
/// A supervisor-mode build of riscv-rt has the same code up to the call, so it matches too, but
/// the state of its trap is in `sepc` and `scause`, which are not read.
const RISCV_RT: TrapStub = TrapStub {
    frame_offset: 0,
    registers: &[
        1, // ra
        5, 6, 7, 28, 29, 30, 31, // t0-t6
        10, 11, 12, 13, 14, 15, 16, 17, // a0-a7
    ],
    frame_words: 16,
    saved_state: None,
};

/// The RV32E stubs of riscv-rt, which only have `t0` to `t2` and `a0` to `a5` to save.
const RISCV_RT_RV32E: TrapStub = TrapStub {
    frame_offset: 0,
    registers: &[
        1, // ra
        5, 6, 7, // t0-t2
        10, 11, 12, 13, 14, 15, // a0-a5
    ],
    frame_words: 10,
    saved_state: None,
};

/// The trap frame of esp-riscv-rt up to 0.12: all general purpose registers, the interrupted
/// stack pointer and the trap CSRs. The stub overwrites `s0` before it calls the handler, so the
/// callee-saved registers have to come from the frame too.
const fn esp_riscv_rt(frame_offset: u64) -> TrapStub {
    TrapStub {
        frame_offset,
        registers: &[
            1, // ra
            5, 6, 7, 28, 29, 30, 31, // t0-t6
            10, 11, 12, 13, 14, 15, 16, 17, // a0-a7
            8, 9, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, // s0-s11
            3,  // gp
            4,  // tp
        ],
        frame_words: 40,
        saved_state: Some(SavedState {
            mepc: 31,
            mcause: 33,
            sp: 30,
        }),
    }
}

/// esp-riscv-rt 0.1 to 0.7 call the handler right after the frame, unless both
/// `direct-vectoring` and `interrupt-preemption` are enabled.
const ESP_RISCV_RT_0_1: TrapStub = esp_riscv_rt(0);
/// esp-riscv-rt 0.8.0 and 0.9.0, and 0.4.0 to 0.7.0 with `direct-vectoring` and
/// `interrupt-preemption`, push 4 bytes for the interrupt priority below the frame.
const ESP_RISCV_RT_0_8: TrapStub = esp_riscv_rt(4);
/// esp-riscv-rt 0.9.1 to 0.12.0 push 16 bytes for the interrupt priority below the frame.
const ESP_RISCV_RT_0_9_1: TrapStub = esp_riscv_rt(16);

/// A released trap stub, recognised by its code.
struct KnownStub {
    /// Where the code comes from.
    origin: &'static str,
    /// The [`riscv_fingerprint`] at the call that the stub's frame returns from.
    fingerprint: u64,
    layout: &'static TrapStub,
}

/// The released trap stubs, from builds of each version of riscv-rt (0.11.0 to 0.18.0) and
/// esp-riscv-rt (0.1.0 to 0.15.0) for `riscv32imc`, `riscv32imac` and `riscv32emc`, with the
/// features that change their assembly. esp-riscv-rt uses the riscv-rt stubs from 0.13 on.
///
/// To add one, take the fingerprint at the frame's program counter in a firmware that uses it,
/// or at the call in the crate's object file: the masked fields are the same before linking.
const KNOWN_STUBS: &[KnownStub] = &[
    KnownStub {
        origin: "riscv-rt 0.11.0 and 0.12.1 to 0.18.0 default trap stub (RV32I, without compressed instructions), calling `_start_trap_rust`",
        fingerprint: 0xf9e4_cfe7_b0f2_b472,
        layout: &RISCV_RT,
    },
    KnownStub {
        origin: "riscv-rt 0.11.0 default trap stub (with compressed instructions), calling `_start_trap_rust`",
        fingerprint: 0xe662_3d58_3a8a_e519,
        layout: &RISCV_RT,
    },
    KnownStub {
        origin: "riscv-rt 0.13.0 to 0.18.0 `_continue_interrupt_trap` (RV32I), calling the interrupt handler",
        fingerprint: 0x6ac9_a5a6_4718_1a03,
        layout: &RISCV_RT,
    },
    KnownStub {
        origin: "riscv-rt 0.16.0 to 0.18.0 `_default_start_trap` (RV32E), calling `_start_trap_rust`",
        fingerprint: 0x798c_4ed2_c41b_4657,
        layout: &RISCV_RT_RV32E,
    },
    KnownStub {
        origin: "riscv-rt 0.16.0 to 0.18.0 `_continue_interrupt_trap` (RV32E), calling the interrupt handler",
        fingerprint: 0xfbbe_fb4d_2eeb_e6b3,
        layout: &RISCV_RT_RV32E,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.1.0 to 0.7.0 default trap stub, calling `_start_trap_rust_hal`",
        fingerprint: 0xb6f8_374c_d690_a839,
        layout: &ESP_RISCV_RT_0_1,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.6.0 to 0.7.0 `_start_trap` with `fix-sp`",
        fingerprint: 0xe02c_2745_9124_bd9c,
        layout: &ESP_RISCV_RT_0_1,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.4.0 to 0.7.0 `_start_trap_direct` with `direct-vectoring`",
        fingerprint: 0xe647_7c3f_10be_767c,
        layout: &ESP_RISCV_RT_0_1,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.8.0 to 0.9.0 `_start_trap_direct`, and 0.4.0 to 0.7.0 with `direct-vectoring` and `interrupt-preemption`, calling `_handle_priority`",
        fingerprint: 0x502e_c98f_2146_0fbd,
        layout: &ESP_RISCV_RT_0_8,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.8.0 to 0.9.0 `_start_trap_direct`, and 0.4.0 to 0.7.0 with `direct-vectoring` and `interrupt-preemption`, calling the handler",
        fingerprint: 0x19b9_a6bc_2d3e_ac7f,
        layout: &ESP_RISCV_RT_0_8,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.8.0 to 0.9.0 `_start_trap_direct`, and 0.4.0 to 0.7.0 with `direct-vectoring` and `interrupt-preemption`, calling `_restore_priority`",
        fingerprint: 0xc553_116e_01ad_c439,
        layout: &ESP_RISCV_RT_0_8,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.9.1 to 0.12.0 `_start_trap_direct`, calling `_handle_priority`",
        fingerprint: 0xee52_5bfe_b006_63ad,
        layout: &ESP_RISCV_RT_0_9_1,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.9.1 to 0.12.0 `_start_trap_direct`, calling the handler",
        fingerprint: 0x66ea_dcd2_5bd7_f267,
        layout: &ESP_RISCV_RT_0_9_1,
    },
    KnownStub {
        origin: "esp-riscv-rt 0.9.1 to 0.12.0 `_start_trap_direct`, calling `_restore_priority`",
        fingerprint: 0x1c19_2ab5_71ee_9a11,
        layout: &ESP_RISCV_RT_0_9_1,
    },
];

/// The layout of the trap stub that the frame at `pc` is in, if it is a known one.
fn known_stub(debug_info: &DebugInfo, pc: u64) -> Option<&'static KnownStub> {
    let fingerprint = riscv_fingerprint(debug_info, pc)?;
    KNOWN_STUBS
        .iter()
        .find(|stub| stub.fingerprint == fingerprint)
}

/// Decodes `mcause` into a human readable description.
fn exception_description(mcause: u64) -> String {
    // Espressif cores pack the previous privilege level and interrupt level into the upper bits
    // of `mcause`, so the cause code cannot be recovered by masking off the interrupt bit alone.
    let code = mcause & 0xFFF;

    if mcause & (1 << 31) != 0 {
        let interrupt = match code {
            3 => "Machine software interrupt",
            7 => "Machine timer interrupt",
            11 => "Machine external interrupt",
            _ => return format!("Interrupt {code}"),
        };
        return interrupt.to_string();
    }

    let exception = match code {
        0 => "Instruction address misaligned",
        1 => "Instruction access fault",
        2 => "Illegal instruction",
        3 => "Breakpoint",
        4 => "Load address misaligned",
        5 => "Load access fault",
        6 => "Store/AMO address misaligned",
        7 => "Store/AMO access fault",
        8 => "Environment call from U-mode",
        9 => "Environment call from S-mode",
        11 => "Environment call from M-mode",
        12 => "Instruction page fault",
        13 => "Load page fault",
        15 => "Store/AMO page fault",
        _ => return format!("Exception {code}"),
    };
    format!("Exception <Cause: {exception}>")
}

pub struct RiscvExceptionHandler;

impl RiscvExceptionHandler {
    fn unwind_registers(
        &self,
        memory: &mut dyn MemoryInterface,
        unwind_registers: &mut DebugRegisters,
    ) -> Result<(), DebugError> {
        let ra = unwind_registers.get_register_value_by_role(&RegisterRole::ReturnAddress)?;
        if ra == 0 {
            return Ok(());
        }

        // Current register values.
        let sp = unwind_registers.get_register_value_by_role(&RegisterRole::StackPointer)?;

        if sp < 8 {
            // Stack pointer is too low, cannot unwind.
            return Err(DebugError::Other(
                "Stack pointer is too low to unwind".to_string(),
            ));
        }

        // The callee saved the frame pointer of the current frame at the bottom of its own frame.
        // The frame pointer is the address above the current frame, which is the stack pointer of
        // the caller.
        let caller_sp = memory.read_word_32(sp - 8)? as u64;

        // Without frame pointers, the word at `sp - 8` is not a stack pointer.
        if !caller_sp.is_multiple_of(4) {
            return Err(DebugError::Other(
                "Stack pointer of the caller is not aligned".to_string(),
            ));
        }

        if caller_sp <= sp {
            // The stack grows down, so the stack pointer of the caller must be above.
            return Err(DebugError::Other(
                "Stack pointer of the caller is not above the current stack pointer".to_string(),
            ));
        }

        // TODO: use an architecture-appropriate value?
        if caller_sp - sp > 0x1000_0000 {
            // Stack pointer is too far away from the current stack pointer.
            return Err(DebugError::Other(
                "Stack pointer is too far away to unwind".to_string(),
            ));
        }

        // The current frame stored the return address and the frame pointer of the caller at the
        // top of its own frame.
        let mut stack_frame = [0; 2];
        memory.read_32(caller_sp - 8, &mut stack_frame)?;

        let [caller_fp, return_addr] = stack_frame;

        // TODO: unwind other registers as well.
        let regs_from_current_frame = [
            (RegisterRole::ReturnAddress, return_addr),
            (RegisterRole::StackPointer, caller_sp as u32),
            (RegisterRole::FramePointer, caller_fp),
        ];

        for (role, value) in regs_from_current_frame {
            let reg = unwind_registers.get_register_mut_by_role(&role).unwrap();
            reg.value = Some(RegisterValue::from(value));
        }

        Ok(())
    }
}

impl RiscvExceptionHandler {
    /// The interrupted program counter and `mcause` of the trap whose frame is `trap_frame`, or
    /// `None` if they are unknown.
    fn trap_pc_and_cause(
        &self,
        stub: &TrapStub,
        trap_frame: &[u32],
        stackframe_registers: &DebugRegisters,
    ) -> Result<Option<(RegisterValue, u32)>, DebugError> {
        let (trap_pc, raw_exception) = match &stub.saved_state {
            Some(saved) => (
                RegisterValue::U32(trap_frame[saved.mepc]),
                trap_frame[saved.mcause],
            ),
            None => {
                let Some(mepc) = stackframe_registers
                    .get_register_by_dwarf_id(MEPC_DWARF_ID)
                    .and_then(|mepc| mepc.value)
                else {
                    tracing::debug!("UNWIND: Reached a trap stub, but mepc was not captured.");
                    return Ok(None);
                };
                (mepc, self.raw_exception(stackframe_registers)?)
            }
        };
        if trap_pc.is_zero() {
            return Ok(None);
        }
        Ok(Some((trap_pc, raw_exception)))
    }

    /// The trap that the frame in `stackframe_registers` returns to, if it is in a stub with the
    /// layout `stub` and its frame is intact.
    fn trap_frame_details(
        &self,
        stub: &TrapStub,
        memory: &mut dyn MemoryInterface,
        stackframe_registers: &DebugRegisters,
        debug_info: &DebugInfo,
    ) -> Result<Option<ExceptionInfo>, DebugError> {
        let address_size = stackframe_registers.get_address_size_bytes();
        if address_size != 4 {
            tracing::debug!(
                "UNWIND: Trap frame recovery is only implemented for 32-bit RISC-V cores."
            );
            return Ok(None);
        }

        let mut registers = stackframe_registers.clone();
        let stack_pointer = registers.get_register_value_by_role(&RegisterRole::StackPointer)?;

        let frame_address = stack_pointer + stub.frame_offset;
        let mut trap_frame = vec![0u32; stub.frame_words as usize];
        memory.read_32(frame_address, &mut trap_frame)?;
        if !stub.holds_its_frame(&trap_frame, frame_address, debug_info) {
            tracing::debug!(
                "UNWIND: Reached a trap stub, but {frame_address:#010x} does not hold its trap frame."
            );
            return Ok(None);
        }

        let Some((trap_pc, raw_exception)) =
            self.trap_pc_and_cause(stub, &trap_frame, stackframe_registers)?
        else {
            return Ok(None);
        };

        for (&dwarf_id, &value) in stub.registers.iter().zip(trap_frame.iter()) {
            let Some(register_id) = registers
                .get_register_by_dwarf_id(dwarf_id)
                .map(|register| register.core_register.id)
            else {
                continue;
            };
            // `unwrap`: the register was just found by the same key.
            #[expect(clippy::unwrap_used, reason = "the register was just looked up")]
            let register = registers.get_register_mut(register_id).unwrap();
            register.value = Some(RegisterValue::U32(value));
        }

        // The stub moves the stack pointer to the top of the stack before it builds its frame on a
        // stack overflow, so the interrupted stack pointer is lost, and so is every frame below
        // this one.
        let (description, source_location, stack_pointer, program_counter) =
            if is_stack_overflow(raw_exception) {
                let trap_address = trap_pc.try_into()?;
                (
                    match debug_info.innermost_function_name(trap_address) {
                        Some(function) => format!("{STACK_OVERFLOW} in {function}"),
                        None => STACK_OVERFLOW.to_string(),
                    },
                    debug_info.get_source_location(trap_address),
                    None,
                    None,
                )
            } else {
                // The stub reserves the trap frame before it calls into Rust, and we only ever reach
                // this frame through that call, so the interrupted stack pointer is above the frame.
                let interrupted_stack_pointer =
                    frame_address + stub.frame_words * address_size as u64;
                (
                    exception_description(raw_exception.into()),
                    None,
                    Some(registers.address_to_register_value(interrupted_stack_pointer)),
                    Some(trap_pc),
                )
            };
        registers
            .get_register_mut_by_role(&RegisterRole::StackPointer)?
            .value = stack_pointer;
        registers
            .get_register_mut_by_role(&RegisterRole::ProgramCounter)?
            .value = program_counter;

        Ok(Some(ExceptionInfo {
            raw_exception,
            description: description.clone(),
            handler_frame: StackFrame {
                id: get_object_reference(),
                function_name: description,
                source_location,
                registers,
                pc: trap_pc,
                frame_base: None,
                is_inlined: false,
                local_variables: None,
                canonical_frame_address: None,
            },
        }))
    }
}

impl ExceptionInterface for RiscvExceptionHandler {
    fn exception_details(
        &self,
        memory: &mut dyn MemoryInterface,
        stackframe_registers: &DebugRegisters,
        debug_info: &DebugInfo,
    ) -> Result<Option<ExceptionInfo>, DebugError> {
        // RISC-V has no architectural marker for "this frame returns from a trap": mcause, mstatus
        // and mepc all keep their values for the whole handler and beyond. The only reliable signal
        // is the trap stub itself.
        let frame_pc =
            stackframe_registers.get_register_value_by_role(&RegisterRole::ProgramCounter)?;
        let Some(known) = known_stub(debug_info, frame_pc) else {
            return Ok(None);
        };
        tracing::debug!("UNWIND: Reached a trap stub: {}.", known.origin);
        self.trap_frame_details(known.layout, memory, stackframe_registers, debug_info)
    }

    fn raw_exception(&self, stackframe_registers: &DebugRegisters) -> Result<u32, DebugError> {
        let mcause = stackframe_registers
            .get_register_by_dwarf_id(MCAUSE_DWARF_ID)
            .and_then(|mcause| mcause.value)
            .ok_or_else(|| DebugError::Other("mcause was not captured".to_string()))?;

        let mcause: u64 = mcause.try_into()?;
        Ok(mcause as u32)
    }

    fn exception_description(
        &self,
        raw_exception: u32,
        _memory: &mut dyn MemoryInterface,
    ) -> Result<String, DebugError> {
        Ok(exception_description(raw_exception.into()))
    }

    fn unwind_without_debuginfo(
        &self,
        unwind_registers: &mut DebugRegisters,
        frame_pc: u64,
        _stack_frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
        memory: &mut dyn MemoryInterface,
    ) -> ControlFlow<Option<DebugError>> {
        // The return address must be unwound first, because the program counter of the calling
        // frame comes from it.
        // TODO: this should be automatically handled by the caller.
        if let Err(error) = self.unwind_registers(memory, unwind_registers) {
            return ControlFlow::Break(Some(error));
        }

        // Use the default method to unwind PC.
        unwind_pc_without_debuginfo(unwind_registers, frame_pc, instruction_set)
    }
}

#[cfg(test)]
mod test {
    use std::path::PathBuf;

    use probe_rs::{
        CoreRegisters, RegisterRole, RegisterValue,
        architecture::riscv::registers::{RISCV_CORE_REGISTERS, RISCV_RV32E_CORE_REGISTERS},
        test::MockMemory,
    };

    use super::{
        ESP_RISCV_RT_0_1, ESP_RISCV_RT_0_8, ESP_RISCV_RT_0_9_1, KNOWN_STUBS, KnownStub,
        MCAUSE_DWARF_ID, MEPC_DWARF_ID, RISCV_RT, RISCV_RT_RV32E, RiscvExceptionHandler, TrapStub,
        exception_description, known_stub,
    };
    use crate::{
        DebugInfo, DebugRegisters,
        exception_handling::{
            ExceptionInfo, ExceptionInterface, stub_fingerprint::test::released_stubs,
        },
    };

    /// Where `_start_trap_direct` calls the handler, in the ESP32-C6 firmware built with esp-hal
    /// 1.0.0-beta.1.
    const DIRECT_STUB_PC: u32 = 0x4080_035a;
    const DIRECT_STUB_SP: u32 = 0x4087_0000;

    /// The direct stub's frame at [`DIRECT_STUB_SP`], with `frame` in its words, or `None` if the
    /// handler refuses it.
    fn direct_trap_frame(frame: &[u32; 40]) -> Option<ExceptionInfo> {
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/debug-unwind-tests/esp32c6_1.86.0/firmware.elf");
        let debug_info = DebugInfo::from_file(elf).unwrap();

        let mut registers = DebugRegisters::from_core_registers(&RISCV_CORE_REGISTERS, |_| None);
        for (role, value) in [
            (RegisterRole::ProgramCounter, DIRECT_STUB_PC),
            (RegisterRole::StackPointer, DIRECT_STUB_SP),
        ] {
            registers.get_register_mut_by_role(&role).unwrap().value =
                Some(RegisterValue::U32(value));
        }

        let mut memory = MockMemory::new();
        // The stub pushed 16 bytes for the interrupt priority below its trap frame.
        memory.add_word_range(DIRECT_STUB_SP as u64 + 16, frame);

        RiscvExceptionHandler
            .exception_details(&mut memory, &registers, &debug_info)
            .unwrap()
    }

    #[test]
    fn a_direct_trap_frame_that_does_not_end_at_its_saved_stack_pointer_is_refused() {
        let mut frame = [0u32; 40];
        // The interrupted program counter is in `exception_level_b`.
        frame[31] = 0x4200_be24;
        frame[30] = DIRECT_STUB_SP + 16 + 40 * 4 + 16;

        assert!(direct_trap_frame(&frame).is_none());
    }

    #[test]
    fn a_direct_trap_frame_whose_saved_pc_is_not_code_is_refused() {
        let mut frame = [0u32; 40];
        frame[31] = 0x10;
        frame[30] = DIRECT_STUB_SP + 16 + 40 * 4;

        assert!(direct_trap_frame(&frame).is_none());
    }

    /// The stack pointer of a stub's frame in the layout tests.
    const STUB_SP: u32 = 0x4087_0000;
    /// An interrupted program counter in `exception_level_b` of the ESP32-C6 1.86.0 firmware.
    const INTERRUPTED_PC: u32 = 0x4200_be24;

    /// What the handler makes of a frame in a stub with the layout `stub`: the stub's stack
    /// pointer is [`STUB_SP`], `frame` is at the layout's offset above it, and `csrs` are the
    /// `mepc` and `mcause` of the core.
    fn layout_trap_frame(
        stub: &TrapStub,
        core_registers: &'static CoreRegisters,
        frame: &[u32],
        csrs: (u32, u32),
    ) -> Option<ExceptionInfo> {
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/debug-unwind-tests/esp32c6_1.86.0/firmware.elf");
        let debug_info = DebugInfo::from_file(elf).unwrap();

        let mut registers = DebugRegisters::from_core_registers(core_registers, |_| None);
        registers
            .get_register_mut_by_role(&RegisterRole::StackPointer)
            .unwrap()
            .value = Some(RegisterValue::U32(STUB_SP));
        for (dwarf_id, value) in [(MEPC_DWARF_ID, csrs.0), (MCAUSE_DWARF_ID, csrs.1)] {
            let id = registers
                .get_register_by_dwarf_id(dwarf_id)
                .unwrap()
                .core_register
                .id;
            registers.get_register_mut(id).unwrap().value = Some(RegisterValue::U32(value));
        }

        let mut memory = MockMemory::new();
        memory.add_word_range(STUB_SP as u64 + stub.frame_offset, frame);

        RiscvExceptionHandler
            .trap_frame_details(stub, &mut memory, &registers, &debug_info)
            .unwrap()
    }

    fn register(info: &ExceptionInfo, dwarf_id: u16) -> Option<RegisterValue> {
        info.handler_frame
            .registers
            .get_register_by_dwarf_id(dwarf_id)
            .unwrap()
            .value
    }

    /// An esp-riscv-rt frame that saved the state of its trap, at `offset` above the stub's
    /// stack pointer.
    fn esp_riscv_rt_frame(offset: u32, mcause: u32) -> [u32; 40] {
        let mut frame = [0u32; 40];
        frame[16] = 0x5050_5050; // s0
        frame[30] = STUB_SP + offset + 40 * 4;
        frame[31] = INTERRUPTED_PC;
        frame[33] = mcause;
        frame
    }

    #[test]
    fn esp_riscv_rt_frames_are_read_at_their_offset() {
        for (stub, offset) in [(&ESP_RISCV_RT_0_1, 0), (&ESP_RISCV_RT_0_8, 4)] {
            let info = layout_trap_frame(
                stub,
                &RISCV_CORE_REGISTERS,
                &esp_riscv_rt_frame(offset, 0x8000_0007),
                (0, 0),
            )
            .unwrap_or_else(|| panic!("the frame at offset {offset} is refused"));

            assert_eq!(info.raw_exception, 0x8000_0007, "offset {offset}");
            assert_eq!(
                info.handler_frame.pc,
                RegisterValue::U32(INTERRUPTED_PC),
                "offset {offset}"
            );
            assert_eq!(
                register(&info, 2),
                Some(RegisterValue::U32(STUB_SP + offset + 40 * 4)),
                "sp at offset {offset}"
            );
            assert_eq!(
                register(&info, 8),
                Some(RegisterValue::U32(0x5050_5050)),
                "s0 at offset {offset}"
            );
        }
    }

    #[test]
    fn an_rv32e_frame_is_ten_words() {
        // ra, t0-t2, a0-a5.
        let frame = [1, 5, 6, 7, 10, 11, 12, 13, 14, 15];
        let info = layout_trap_frame(
            &RISCV_RT_RV32E,
            &RISCV_RV32E_CORE_REGISTERS,
            &frame,
            (INTERRUPTED_PC, 11),
        )
        .unwrap();

        assert_eq!(info.handler_frame.pc, RegisterValue::U32(INTERRUPTED_PC));
        assert_eq!(register(&info, 2), Some(RegisterValue::U32(STUB_SP + 40)));
        for dwarf_id in frame {
            assert_eq!(
                register(&info, dwarf_id as u16),
                Some(RegisterValue::U32(dwarf_id)),
                "x{dwarf_id}"
            );
        }
    }

    #[test]
    fn a_stack_overflow_stops_the_unwind() {
        // esp-riscv-rt 0.10.0 to 0.12.0 (and older versions with `fix-sp`), and esp-riscv-rt 0.13
        // on with riscv-rt's stub.
        let saved = esp_riscv_rt_frame(16, 14);
        for (stub, frame, csrs) in [
            (&ESP_RISCV_RT_0_9_1, &saved[..], (0, 0)),
            (&RISCV_RT, &[0; 16][..], (INTERRUPTED_PC, 14)),
        ] {
            let info = layout_trap_frame(stub, &RISCV_CORE_REGISTERS, frame, csrs).unwrap();

            assert_eq!(info.description, "Stack overflow in exception_level_b");
            assert_eq!(info.handler_frame.pc, RegisterValue::U32(INTERRUPTED_PC));
            assert_eq!(register(&info, 2), None, "sp");
            assert!(
                info.handler_frame
                    .registers
                    .get_program_counter()
                    .unwrap()
                    .value
                    .is_none(),
                "the unwind continues"
            );
        }
    }

    /// The trap stub that the frame at `pc` in a fixture's firmware is in.
    fn fixture_stub(firmware: &str, pc: u64) -> Option<&'static KnownStub> {
        let elf = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/debug-unwind-tests/{firmware}/firmware.elf"));
        known_stub(&DebugInfo::from_file(elf).unwrap(), pc)
    }

    #[test]
    fn the_trap_stubs_of_the_fixtures_are_recognised_wherever_they_are_linked() {
        // The C3 and C6 link the same stubs at different addresses.
        for (firmware, pc, fingerprint) in [
            ("esp32c3_1.86.0", 0x4038_035a, 0x66ea_dcd2_5bd7_f267),
            ("esp32c6_1.86.0", 0x4080_035a, 0x66ea_dcd2_5bd7_f267),
            ("esp32c6_1.86.0", 0x4080_0352, 0xee52_5bfe_b006_63ad),
            ("esp32c6_1.86.0", 0x4080_0360, 0x1c19_2ab5_71ee_9a11),
            ("esp32c3_1.98.0", 0x4038_0596, 0xf9e4_cfe7_b0f2_b472),
            ("esp32c6_1.98.0", 0x4080_0596, 0xf9e4_cfe7_b0f2_b472),
            ("esp32c3_1.98.0", 0x4038_062e, 0x6ac9_a5a6_4718_1a03),
            ("esp32c6_1.98.0", 0x4080_062e, 0x6ac9_a5a6_4718_1a03),
        ] {
            let found = fixture_stub(firmware, pc).map(|stub| stub.fingerprint);
            assert_eq!(found, Some(fingerprint), "{firmware} {pc:#x}");
        }
    }

    #[test]
    fn every_known_stub_is_a_released_one() {
        let released: Vec<u64> = released_stubs()
            .map(|(fingerprint, _)| fingerprint)
            .collect();
        for stub in KNOWN_STUBS {
            assert!(
                released.contains(&stub.fingerprint),
                "no code for {}",
                stub.origin
            );
        }
        assert_eq!(released.len(), KNOWN_STUBS.len());
    }

    #[test]
    fn every_fingerprint_names_one_stub() {
        for (index, stub) in KNOWN_STUBS.iter().enumerate() {
            assert!(
                KNOWN_STUBS[index + 1..]
                    .iter()
                    .all(|other| other.fingerprint != stub.fingerprint),
                "{} is listed twice",
                stub.origin
            );
        }
    }

    #[test]
    fn a_frame_elsewhere_in_a_stub_or_in_rust_code_is_not_a_known_stub() {
        for (pc, place) in [
            // Before the stub has stored its frame.
            (0x4080_0300, "inside `_start_trap_direct`"),
            // Inside the Rust handler that the stub calls.
            (0x4080_0490, "`_start_trap_rust_hal`"),
        ] {
            assert!(fixture_stub("esp32c6_1.86.0", pc).is_none(), "{place}");
        }
    }

    #[test]
    fn mcause_upper_bits_do_not_affect_the_cause() {
        // Espressif cores pack the previous privilege and interrupt level above the cause code.
        assert_eq!(
            exception_description(0x3800_0005),
            "Exception <Cause: Load access fault>"
        );
        assert_eq!(
            exception_description(0x8000_0007),
            "Machine timer interrupt"
        );
    }
}
