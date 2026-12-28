// use crate::dap_types2 as debugserver_types;
use crate::cmd::dap_server::DebuggerError;
use crate::util::style::{ReplAddress, ReplDim};
use num_traits::Num;
use parse_int::parse;
use probe_rs_rpc::rtt_config::DataFormat;
use serde::{Deserialize, Serialize};
use std::fmt::Display;
use std::str::FromStr;

// Convert the MSDAP `debugProtocol.json` file into Rust types.
// Regenerate with `cargo xtask update-dap-schema`.
#[path = "debugProtocol.rs"]
mod debug_protocol;
pub use debug_protocol::*;

/// Memory addresses come in as strings, but we want to use them as u64s.
pub struct MemoryAddress(pub u64);

impl FromStr for MemoryAddress {
    type Err = DebuggerError;
    /// Convert either a decimal or hexadecimal string into a `MemoryAddress(u64)`.
    fn from_str(string_address: &str) -> Result<Self, Self::Err> {
        let address = parse_int::parse(string_address).map_err(|error| {
            DebuggerError::UserMessage(format!(
                "Invalid memory address: {string_address:?}: {error:?}"
            ))
        })?;
        Ok(MemoryAddress(address))
    }
}

/// Arguments for custom [`RttWindowOpenedArguments`] request, so that VSCode can confirm once a specific RTT channel's window has opened.
/// `probe-rs-debugger` will delay polling RTT channels until the data window has opened. This ensure no RTT data is lost on the client.
#[derive(Clone, PartialEq, Eq, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RttWindowOpenedArguments {
    /// The RTT channel number.
    pub channel_number: u32,
    pub window_is_open: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RttChannelEventBody {
    pub channel_number: u32,
    pub channel_name: String,
    pub data_format: DataFormat,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptKind {
    Rtt,
}

#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePromptEventBody {
    pub prompt_kind: PromptKind,
    pub prompt_name: String,
    pub prompt_handle: u32,
}

#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RttDataEventBody {
    pub channel_number: u32,
    /// RTT output
    pub data: String,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageSeverity {
    Information,
    Warning,
    Error,
}

#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
pub struct ShowMessageEventBody {
    pub severity: MessageSeverity,
    pub message: String,
}

impl TryFrom<&serde_json::Value> for ReadMemoryArguments {
    fn try_from(arguments: &serde_json::Value) -> Result<Self, Self::Error> {
        let count = get_int_argument(Some(arguments), "count", 1)?;
        let memory_reference = get_string_argument(Some(arguments), "memory_reference", 0)?;
        Ok(ReadMemoryArguments {
            count,
            memory_reference,
            offset: None,
        })
    }

    type Error = DebuggerError;
}

impl TryFrom<&serde_json::Value> for WriteMemoryArguments {
    type Error = DebuggerError;
    fn try_from(arguments: &serde_json::Value) -> Result<Self, Self::Error> {
        let memory_reference = get_string_argument(Some(arguments), "memory_reference", 0)?;
        let data = get_string_argument(Some(arguments), "data", 1)?;
        Ok(WriteMemoryArguments {
            data,
            memory_reference,
            offset: None,
            allow_partial: Some(false),
        })
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name.as_deref().unwrap_or(""))
    }
}

impl DisassembledInstruction {
    /// Formats the instruction for the REPL, with optional ANSI styling.
    pub fn styled(&self, colorize: bool) -> StyledInstruction<'_> {
        StyledInstruction {
            instruction: self,
            colorize,
        }
    }
}

impl Display for DisassembledInstruction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.styled(false).fmt(f)
    }
}

/// A [`DisassembledInstruction`] rendered as a line of a disassembly listing.
pub struct StyledInstruction<'a> {
    instruction: &'a DisassembledInstruction,
    colorize: bool,
}

impl Display for StyledInstruction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let instruction = self.instruction;
        let location = if let (Some(file), Some(line), Some(column)) = (
            instruction.location.as_ref().map(|s| s.to_string()),
            instruction.line,
            instruction.column,
        ) {
            format!("<{file}:{line}:{column}>")
        } else {
            String::new()
        };

        writeln!(
            f,
            "{} : [{:<12}] {:<40}  {}",
            ReplAddress::new(&instruction.address).colorize(self.colorize),
            instruction.instruction_bytes.as_deref().unwrap_or(""),
            instruction.instruction,
            ReplDim::new(location).colorize(self.colorize),
        )
    }
}

// SECTION: For various helper functions

/// Parse the argument at the given index.
///
/// Note: The function accepts an `Option` for `arguments` because this makes
/// the usage easier if no arguments are present.
pub fn get_int_argument<T: Num>(
    arguments: Option<&serde_json::Value>,
    argument_name: &str,
    index: usize,
) -> Result<T, DebuggerError>
where
    <T as Num>::FromStrRadixErr: std::error::Error,
    <T as Num>::FromStrRadixErr: Send,
    <T as Num>::FromStrRadixErr: Sync,
    <T as Num>::FromStrRadixErr: 'static,
{
    match arguments {
        Some(serde_json::Value::Array(arguments)) => {
            if arguments.len() <= index {
                return Err(DebuggerError::MissingArgument {
                    argument_name: argument_name.to_string(),
                });
            }
            if let Some(index_str) = arguments[index].as_str() {
                parse::<T>(index_str).map_err(|e| DebuggerError::ArgumentParseError {
                    argument_index: index,
                    argument: argument_name.to_string(),
                    source: e.into(),
                })
            } else {
                Err(DebuggerError::ArgumentParseError {
                    argument_index: index,
                    argument: argument_name.to_string(),
                    source: anyhow::anyhow!("Could not parse str at index: {index}"),
                })
            }
        }
        _ => Err(DebuggerError::MissingArgument {
            argument_name: argument_name.to_string(),
        }),
    }
}

fn get_string_argument(
    arguments: Option<&serde_json::Value>,
    argument_name: &str,
    index: usize,
) -> Result<String, DebuggerError> {
    match arguments {
        Some(serde_json::Value::Array(arguments)) => {
            if arguments.len() <= index {
                return Err(DebuggerError::MissingArgument {
                    argument_name: argument_name.to_string(),
                });
            }
            // Convert this to a Rust string.
            if let Some(index_str) = arguments[index].as_str() {
                Ok(index_str.to_string())
            } else {
                Err(DebuggerError::ArgumentParseError {
                    argument_index: index,
                    argument: argument_name.to_string(),
                    source: anyhow::anyhow!("Could not parse str at index: {index}"),
                })
            }
        }
        _ => Err(DebuggerError::MissingArgument {
            argument_name: argument_name.to_string(),
        }),
    }
}

impl Display for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut formatted = self.format.clone();

        if let Some(args) = &self.variables {
            for (key, value) in args {
                formatted = formatted.replace(&format!("{{{key}}}"), value);
            }
        }

        f.write_str(&formatted)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Test code")]
mod test {
    use crate::cmd::dap_server::debug_adapter::dap::dap_types::MemoryAddress;
    use std::str::FromStr;

    #[test]
    fn memory_address() {
        assert!(MemoryAddress::from_str("").is_err());
        assert!(MemoryAddress::from_str("0x").is_err());
        assert!(MemoryAddress::from_str("0X").is_err());
        assert_eq!(MemoryAddress::from_str("0").unwrap().0, 0);
        assert_eq!(MemoryAddress::from_str("0x40001000").unwrap().0, 0x40001000);
        assert_eq!(MemoryAddress::from_str("0X40001000").unwrap().0, 0x40001000);
        assert_eq!(MemoryAddress::from_str("1073745920").unwrap().0, 0x40001000);
    }
}
