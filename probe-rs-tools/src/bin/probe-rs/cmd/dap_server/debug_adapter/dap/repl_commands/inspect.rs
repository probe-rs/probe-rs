use std::{fmt::Write as _, ops::Range, path::Path, str::FromStr};

use linkme::distributed_slice;
use probe_rs_debug::{ObjectRef, VariableName};

use crate::cmd::dap_server::{
    DebuggerError,
    backend::rpc::RpcBackend,
    debug_adapter::dap::{
        adapter::DebugAdapter,
        dap_types::{EvaluateArguments, MemoryAddress},
        repl_commands::{EvalResponse, EvalResult, REPL_COMMANDS, ReplCommand, async_fn},
        repl_commands_helpers::{PrintTree, ensure_halted, get_local_variable, memory_read_async},
        repl_types::{GdbFormat, GdbNuf, ReplCommandArgs},
    },
    server::core_data::CoreData,
};

const DEFAULT_TREE_DEPTH: usize = 3;
const DEFAULT_TREE_WIDTH: usize = 32;

#[distributed_slice(REPL_COMMANDS)]
static PRINT: ReplCommand = ReplCommand {
    command: "p",
    // Strictly speaking, gdb refers to this as an expression, but we only support variables.
    help_text: "Print a local variable. Use /d and /w to expand children as a tree.",
    requires_target_halted: true,
    sub_commands: &[],
    args: &[
        ReplCommandArgs::Optional("/f (f=format[n|v])"),
        ReplCommandArgs::Optional("/d<depth>"),
        ReplCommandArgs::Optional("/w<width>"),
        ReplCommandArgs::Required("<local variable name>"),
    ],
    handler: async_fn!(print_variables),
};

#[distributed_slice(REPL_COMMANDS)]
static EXAMINE: ReplCommand = ReplCommand {
    command: "x",
    help_text: "Examine Memory, using format specifications, at the specified address.",
    // Only the forms that take the address from a register need a halted target.
    requires_target_halted: false,
    sub_commands: &[],
    args: &[
        ReplCommandArgs::Optional("/Nuf (N=count, u=unit[b|h|w|g], f=format[t|x|i])"),
        ReplCommandArgs::Optional("address (hex)"),
    ],
    handler: async_fn!(examine_memory),
};

#[distributed_slice(REPL_COMMANDS)]
static DUMP: ReplCommand = ReplCommand {
    command: "dump",
    help_text: "Create a core dump at a target location. Specify memory ranges to dump, or leave blank to dump all RAM and the flash data that variables point at.",
    requires_target_halted: true,
    sub_commands: &[],
    args: &[
        ReplCommandArgs::Optional("memory start address"),
        ReplCommandArgs::Optional("memory size in bytes"),
        ReplCommandArgs::Optional("path (default: ./coredump)"),
    ],
    handler: async_fn!(dump_core),
};

struct PrintCommandArgs {
    gdb_nuf: GdbNuf,
    print_tree: PrintTree,
    variable_name: VariableName,
}

fn parse_print_args(command_arguments: &str) -> Result<PrintCommandArgs, DebuggerError> {
    let mut gdb_nuf = GdbNuf {
        format_specifier: GdbFormat::Native,
        ..Default::default()
    };
    let mut depth = None;
    let mut width = None;
    // If no variable name is provided, use the root of the local scope, and print all it's children.
    let mut variable_name = VariableName::LocalScopeRoot;

    for input_argument in command_arguments.split_whitespace() {
        let Some(spec) = input_argument.strip_prefix('/') else {
            variable_name = VariableName::Named(input_argument.to_string());
            continue;
        };

        if let Some(depth_spec) = spec.strip_prefix('d') {
            depth = Some(parse_tree_limit(depth_spec, 'd')?);
            continue;
        }
        if let Some(width_spec) = spec.strip_prefix('w') {
            width = Some(parse_tree_limit(width_spec, 'w')?);
            continue;
        }

        gdb_nuf = GdbNuf::from_str(spec)?;
        gdb_nuf
            .check_supported_formats(&[GdbFormat::Native, GdbFormat::DapReference])
            .map_err(|error| DebuggerError::UserMessage(format!(
                "Format specifier : {}, is not valid here.\nPlease select one of the supported formats:\n{error}", gdb_nuf.format_specifier,
            )))?;
    }

    let print_tree = match (depth, width) {
        (None, None) => PrintTree { depth: 0, width: 0 },
        (depth, width) => PrintTree {
            depth: depth.unwrap_or(DEFAULT_TREE_DEPTH),
            width: width.unwrap_or(DEFAULT_TREE_WIDTH),
        },
    };

    Ok(PrintCommandArgs {
        gdb_nuf,
        print_tree,
        variable_name,
    })
}

fn parse_tree_limit(value: &str, flag: char) -> Result<usize, DebuggerError> {
    value.parse::<usize>().map_err(|_| {
        DebuggerError::UserMessage(format!(
            "The /{flag} specifier must be a number, for example /{flag}3."
        ))
    })
}

async fn print_variables<'a>(
    backend: &'a mut RpcBackend,
    core_data: &'a mut CoreData,
    command_arguments: &'a str,
    evaluate_arguments: &'a EvaluateArguments,
    adapter: &'a mut DebugAdapter,
) -> EvalResult {
    let args = parse_print_args(command_arguments)?;
    get_local_variable(
        backend,
        evaluate_arguments,
        core_data,
        args.variable_name,
        args.gdb_nuf,
        args.print_tree,
        adapter.supports_ansi_styling,
    )
    .await
}

async fn examine_memory<'a>(
    backend: &'a mut RpcBackend,
    core_data: &'a mut CoreData,
    command_arguments: &'a str,
    request_arguments: &'a EvaluateArguments,
    adapter: &'a mut DebugAdapter,
) -> EvalResult {
    let core_index = core_data.core_index;
    let input_arguments = command_arguments.split_whitespace();
    let mut gdb_nuf = GdbNuf {
        ..Default::default()
    };
    // Sequence of evaluations will be:
    // 1. Specified address
    // 2. Frame address
    // 3. Program counter
    let mut input_address = None;

    for input_argument in input_arguments {
        if let Ok(MemoryAddress(addr)) = MemoryAddress::try_from(input_argument) {
            input_address = Some(addr);
        } else if input_argument.starts_with('/') {
            let Some(gdb_nuf_string) = input_argument.strip_prefix('/') else {
                return Err(DebuggerError::UserMessage(
                    "The '/' specifier must be followed by a valid gdb 'Nuf' format specifier."
                        .to_string(),
                ));
            };

            gdb_nuf = GdbNuf::from_str(gdb_nuf_string)?;
            gdb_nuf
                .check_supported_formats(&[
                    GdbFormat::Binary,
                    GdbFormat::Hex,
                    GdbFormat::Instruction,
                ])
                .map_err(|error| {
                    DebuggerError::UserMessage(format!(
                        "Format specifier : {}, is not valid here.\nPlease select one of the supported formats:\n{error}", gdb_nuf.format_specifier
                    ))
                })?;
        } else if let Some(reg) = input_argument.strip_prefix('$') {
            let id = {
                let regs = backend.core_metadata[core_index].registers;
                regs.all_registers()
                    .find(|r| {
                        std::iter::once(r.name().to_string())
                            .chain(r.roles.iter().map(|role| role.to_string()))
                            .any(|name| name.eq_ignore_ascii_case(reg))
                    })
                    .map(|r| r.id())
            };
            let Some(id) = id else {
                return Err(DebuggerError::UserMessage(format!(
                    "Undefined register ${reg:?}."
                )));
            };
            ensure_halted(backend, core_index).await?;
            let value = backend.read_core_reg(core_index, id).await?;
            input_address = Some(
                value
                    .try_into()
                    .map_err(|e| DebuggerError::UserMessage(format!("{e:?}")))?,
            );
        } else {
            return Err(DebuggerError::UserMessage(
                "Invalid parameters. See the `help` command for more information.".to_string(),
            ));
        }
    }
    let input_address = if let Some(input_address) = input_address {
        input_address
    } else {
        // No address was specified, so we'll use the frame address, if available.
        ensure_halted(backend, core_index).await?;
        let frame_id = request_arguments.frame_id.map(ObjectRef::from);

        if let Some(frame_pc) = frame_id
            .and_then(|frame_id| {
                core_data
                    .stack_frames
                    .iter()
                    .find(|stack_frame| stack_frame.id == frame_id)
            })
            .map(|stack_frame| stack_frame.pc)
        {
            frame_pc
                .try_into()
                .map_err(|e| DebuggerError::UserMessage(format!("{e:?}")))?
        } else {
            let pc_id = backend.program_counter_id(core_index).await?;
            let pc = backend.read_core_reg(core_index, pc_id).await?;
            pc.try_into()
                .map_err(|e| DebuggerError::UserMessage(format!("{e:?}")))?
        }
    };

    memory_read_async(
        backend,
        core_index,
        input_address,
        gdb_nuf,
        adapter.supports_ansi_styling,
    )
    .await
}

async fn dump_core<'a>(
    backend: &'a mut RpcBackend,
    core_data: &'a mut CoreData,
    command_arguments: &'a str,
    _evaluate_arguments: &'a EvaluateArguments,
    _adapter: &'a mut DebugAdapter,
) -> EvalResult {
    let core_index = core_data.core_index;
    let mut args = command_arguments.split_whitespace().collect::<Vec<_>>();

    // If we get an odd number of arguments, treat all n * 2 args at the start as memory blocks
    // and the last argument as the path tho store the coredump at.
    let location = Path::new(
        if args.len() % 2 != 0 {
            args.pop()
        } else {
            None
        }
        .unwrap_or("./coredump"),
    );

    let (dump, skipped) = if args.is_empty() {
        backend
            .dump_core_default(core_index)
            .await
            .map_err(DebuggerError::from)?
    } else {
        let ranges = parse_dump_ranges(&args)?;
        let dump = backend
            .dump_core(core_index, ranges)
            .await
            .map_err(DebuggerError::from)?;
        (dump, Vec::new())
    };

    dump.store(location)?;

    Ok(EvalResponse::Message(dump_message(
        &dump.data, &skipped, location,
    )))
}

/// Parses `start size` pairs into memory ranges.
fn parse_dump_ranges(args: &[&str]) -> Result<Vec<Range<u64>>, DebuggerError> {
    args.chunks(2)
        .map(|c| {
            let &[start, size] = c else {
                unreachable!("This should never be reached as there cannot be an odd number of arguments. Please report this as a bug.");
            };

            let start = parse_int::parse::<u64>(start)
                .map_err(|e| DebuggerError::UserMessage(e.to_string()))?;
            let size = parse_int::parse::<u64>(size)
                .map_err(|e| DebuggerError::UserMessage(e.to_string()))?;

            Ok::<_, DebuggerError>(start..start + size)
        })
        .collect()
}

/// The `dump` command's reply: the dumped ranges, then each range that was left out.
fn dump_message(
    data: &[(Range<u64>, Vec<u8>)],
    skipped: &[(Range<u64>, String)],
    location: &Path,
) -> String {
    let mut range_string = String::new();
    for (memory_range, _) in data {
        if !range_string.is_empty() {
            range_string.push_str(", ");
        }
        #[expect(clippy::unwrap_used, reason = "Writing to a string never fails")]
        write!(&mut range_string, "{memory_range:#X?}").unwrap();
    }
    range_string = if !range_string.is_empty() {
        format!("(Includes memory ranges: {range_string})")
    } else if skipped.is_empty() {
        "(No memory ranges specified)".to_string()
    } else {
        "(No memory ranges could be read)".to_string()
    };

    let mut message = format!("Core dump {range_string} successfully stored at {location:?}.");
    for (memory_range, reason) in skipped {
        #[expect(clippy::unwrap_used, reason = "Writing to a string never fails")]
        write!(&mut message, "\nLeft out {memory_range:#X?}: {reason}.").unwrap();
    }

    message
}

#[cfg(test)]
mod test {
    use super::{DEFAULT_TREE_DEPTH, DEFAULT_TREE_WIDTH, dump_message, parse_print_args};
    use crate::cmd::dap_server::DebuggerError;
    use crate::cmd::dap_server::debug_adapter::dap::repl_types::GdbFormat;
    use probe_rs_debug::VariableName;

    #[test]
    fn parse_print_args_defaults_do_not_expand() {
        let args = parse_print_args("foo").unwrap();
        assert_eq!(args.print_tree.depth, 0);
        assert_eq!(args.print_tree.width, 0);
        assert_eq!(args.variable_name, VariableName::Named("foo".into()));
        assert!(matches!(args.gdb_nuf.format_specifier, GdbFormat::Native));
    }

    #[test]
    fn parse_print_args_fills_omitted_tree_limit() {
        let by_depth = parse_print_args("/d2 foo").unwrap();
        assert_eq!(by_depth.print_tree.depth, 2);
        assert_eq!(by_depth.print_tree.width, DEFAULT_TREE_WIDTH);

        let by_width = parse_print_args("/w4 foo").unwrap();
        assert_eq!(by_width.print_tree.depth, DEFAULT_TREE_DEPTH);
        assert_eq!(by_width.print_tree.width, 4);
    }

    #[test]
    fn parse_print_args_tree_limits_and_dap_format() {
        let args = parse_print_args("/v /d1 /w4 bar").unwrap();
        assert_eq!(args.print_tree.depth, 1);
        assert_eq!(args.print_tree.width, 4);
        assert_eq!(args.variable_name, VariableName::Named("bar".into()));
        assert!(matches!(
            args.gdb_nuf.format_specifier,
            GdbFormat::DapReference
        ));
    }

    #[test]
    fn parse_print_args_rejects_non_numeric_depth() {
        let Err(error) = parse_print_args("/d foo") else {
            panic!("expected an error");
        };
        assert!(matches!(error, DebuggerError::UserMessage(message) if message.contains("/d")));
    }

    #[test]
    fn dump_message_lists_ranges_that_were_left_out() {
        let skipped = vec![(0x6000_0000..0x8000_0000, "larger than 16 MiB".to_string())];

        let message = dump_message(&[], &skipped, std::path::Path::new("core"));

        assert_eq!(
            message,
            "Core dump (No memory ranges could be read) successfully stored at \"core\".\n\
             Left out 0x60000000..0x80000000: larger than 16 MiB."
        );
    }
}
