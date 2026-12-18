//! # Debugging toolset for embedded devices
//!
//!
//! # Prerequisites
//!
//! - Udev rules
//!
//! # Examples
//!
//!
//! ## Halting the attached chip
//! ```no_run
//! # use probe_rs::Error;
//! use probe_rs::probe::{list::Lister, Probe};
//! use probe_rs::Permissions;
//!
//! // Get a list of all available debug probes.
//! let lister = Lister::new();
//!
//! let probes = lister.list_all();
//!
//! // Use the first probe found.
//! let mut probe = probes[0].open()?;
//!
//! // Attach to a chip.
//! let mut session = probe.attach("nrf52", Permissions::default())?;
//!
//! // Select a core.
//! let mut core = session.core(0)?;
//!
//! // Halt the attached core.
//! core.halt(std::time::Duration::from_millis(10))?;
//! # Ok::<(), Error>(())
//! ```
//!
//! ## Reading from RAM
//!
//! ```no_run
//! # use probe_rs::Error;
//! use probe_rs::{Session, SessionConfig, MemoryInterface};
//!
//! let session_config = SessionConfig::default();
//! let mut session = Session::auto_attach("nrf52", session_config)?;
//! let mut core = session.core(0)?;
//!
//! // Read a block of 50 32 bit words.
//! let mut buff = [0u32;50];
//! core.read_32(0x2000_0000, &mut buff)?;
//!
//! // Read a single 32 bit word.
//! let word = core.read_word_32(0x2000_0000)?;
//!
//! // Writing is just as simple.
//! let buff = [0u32;50];
//! core.write_32(0x2000_0000, &buff)?;
//!
//! // of course we can also write 8bit words.
//! let buff = [0u8;50];
//! core.write_8(0x2000_0000, &buff)?;
//!
//! # Ok::<(), Error>(())
//! ```
//!
//! probe-rs is built around 4 main interfaces: the [Probe],
//! [Target], [Session]  and [Core] structs.
//!
//! [Probe]: probe::Probe
#![warn(missing_docs)]
#![recursion_limit = "256"] // required by bitfield!
#![cfg_attr(probers_docsrs, feature(doc_cfg))] // Used for docs.rs

pub mod architecture;
pub mod config;
pub mod vendor;

mod core;
mod error;
pub mod flashing;
pub mod integration;
mod memory;
mod memory_port;
#[cfg(feature = "object")]
pub mod meta;
pub mod probe;
pub mod rtt;
pub mod semihosting;
mod session;

// TODO: Should this be public?
#[cfg(any(test, feature = "test"))]
pub mod test;

pub use crate::config::{CoreType, Endian, InstructionSet, Target, Xlen};
#[cfg(feature = "coredump")]
pub use crate::core::dump::{CoreDump, CoreDumpError};
pub use crate::core::registers::RegisterDataType;
pub use crate::core::registers::UnwindRule;
pub use crate::core::{
    Architecture, BreakpointCause, CommonCoreState, Core, CoreInformation, CoreInterface,
    CoreRegister, CoreRegisters, CoreState, CoreStatus, HaltReason, MemoryMappedRegister,
    RegisterId, RegisterRole, RegisterValue, SpecificCoreState, VectorCatchCondition,
};
pub use crate::error::{BreakpointError, Error};
pub use crate::memory::{MemoryInterface, Operation, OperationKind};
pub use crate::memory_port::MemoryAccessPort;
pub use crate::session::{Permissions, Session, SessionConfig};

#[doc = include_str!("../../README.md")]
#[cfg(doctest)]
pub struct ReadmeDoctests;

pub mod plugin;
