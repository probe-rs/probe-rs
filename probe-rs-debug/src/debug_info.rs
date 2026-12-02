use super::{
    DebugError, VariableCache,
    function_die::{Die, FunctionDie},
    unit_info::{LineSequences, UnitInfo},
    variable::*,
};
use crate::{SourceLocation, VerifiedBreakpoint, stack_frame::StackFrameInfo, unit_info::RangeExt};
use gimli::{DebugInfoOffset, RunTimeEndian};
use object::read::{
    Object, ObjectSection, ObjectSymbol, ObjectSymbolTable, SymbolMap, SymbolMapEntry,
};
use object::{SectionKind, SymbolKind, SymbolScope};
use probe_rs::{Endian, MemoryInterface};
use std::{
    borrow, cmp::Ordering, num::NonZeroU64, ops::Range, path::Path, str::from_utf8, sync::Arc,
};
use typed_path::{TypedPath, TypedPathBuf};

mod stack_frame;
mod unwind;

use unwind::FdeIndex;
pub use unwind::{get_unwind_info, unwind_pc_without_debuginfo, unwind_program_counter_register};

pub(crate) type GimliReader = gimli::EndianReader<RunTimeEndian, std::sync::Arc<[u8]>>;
pub(crate) type GimliReaderOffset =
    <gimli::EndianReader<RunTimeEndian, Arc<[u8]>> as gimli::Reader>::Offset;

pub(crate) type GimliAttribute = gimli::Attribute<GimliReader>;

pub(crate) type DwarfReader = gimli::read::EndianArcSlice<RunTimeEndian>;

/// Debug information which is parsed from DWARF debugging information.
pub struct DebugInfo {
    pub(crate) dwarf: gimli::Dwarf<DwarfReader>,
    pub(crate) frame_section: gimli::DebugFrame<DwarfReader>,
    pub(crate) fde_index: FdeIndex,

    pub(crate) unit_infos: Vec<UnitInfo>,
    pub(crate) endianness: gimli::RunTimeEndian,

    /// The ELF symbol table, the fallback for frames without DWARF.
    symbols: SymbolMap<SymbolEntry>,
    /// The ELF code sections. The exception handlers read assembly stubs from here, because a
    /// coredump does not usually contain the program.
    code: Vec<CodeSection>,

    /// True for an ARM ELF file, where the symbol value of a Thumb function has bit 0 set.
    thumb_symbols: bool,
}

/// An ELF symbol, which names a function for a frame without DWARF.
#[derive(Debug, Clone)]
struct SymbolEntry {
    address: u64,
    size: u64,
    name: String,
}

impl SymbolMapEntry for SymbolEntry {
    fn address(&self) -> u64 {
        self.address
    }

    fn size(&self) -> u64 {
        self.size
    }
}

/// A section of the ELF file that holds machine code.
struct CodeSection {
    address: u64,
    data: Vec<u8>,
}

/// The code sections of `object`.
fn code_sections(object: &object::File<'_>) -> Vec<CodeSection> {
    object
        .sections()
        .filter(|section| section.kind() == SectionKind::Text)
        .filter_map(|section| {
            Some(CodeSection {
                address: section.address(),
                data: section.data().ok()?.to_vec(),
            })
        })
        .collect()
}

/// The symbols of `object` that can name a function.
///
/// This picks symbols like [`Object::symbol_map`] does, but leaves out assembler labels
/// (`.Lpcrel_hi2`, `.HandleException`) and ELF mapping symbols (`$x`, `$d`). Such a symbol must
/// not hide a function at the same address, nor cut the size of an unsized function before it.
fn symbol_map(object: &object::File<'_>) -> SymbolMap<SymbolEntry> {
    let mut candidates: Vec<Candidate<'_>> = object
        .symbol_table()
        .or_else(|| object.dynamic_symbol_table())
        .map(|table| {
            table
                .symbols()
                .filter_map(|symbol| candidate(&symbol))
                .collect()
        })
        .unwrap_or_default();
    // The end of a section bounds the size of an unsized symbol in it.
    candidates.extend(object.sections().map(|section| Candidate {
        address: section.address().saturating_add(section.size()),
        priority: u32::MAX,
        later_first: 0,
        size: 0,
        name: "",
    }));
    candidates.sort_unstable();
    candidates.dedup_by_key(|candidate| candidate.address);

    SymbolMap::new(sized_symbols(candidates))
}

/// A symbol that may name a function, or the end of a section. The fields are in sort order.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Candidate<'data> {
    address: u64,
    /// Lower is better: a known kind, then a known size, then a wider visibility.
    priority: u32,
    /// Lower for a later entry in the table, because an earlier one is likely less specific.
    later_first: usize,
    size: u64,
    /// Empty for the end of a section.
    name: &'data str,
}

/// `symbol` as a [`Candidate`], unless it cannot name a function.
fn candidate<'data>(symbol: &impl ObjectSymbol<'data>) -> Option<Candidate<'data>> {
    let name = symbol.name().ok().filter(|name| !marks_a_place(name))?;
    if !symbol.is_definition() {
        return None;
    }
    let kind = match symbol.kind() {
        SymbolKind::Text | SymbolKind::Data => 0,
        SymbolKind::Unknown => 1,
        _ => return None,
    };
    let scope = match symbol.scope() {
        SymbolScope::Dynamic => 0,
        SymbolScope::Linkage => 1,
        SymbolScope::Compilation => 2,
        SymbolScope::Unknown => 3,
    };
    Some(Candidate {
        address: symbol.address(),
        priority: (kind * 2 + u32::from(symbol.size() == 0)) * 4 + scope,
        later_first: usize::MAX - symbol.index().0,
        size: symbol.size(),
        name,
    })
}

/// Whether `name` is not a name, or only marks a place in the code: an assembler label or an ELF
/// mapping symbol.
fn marks_a_place(name: &str) -> bool {
    name.is_empty() || name.starts_with(['.', '$'])
}

/// The symbols among `candidates`, sorted by address. An unsized symbol ends where the next
/// candidate starts.
fn sized_symbols(candidates: Vec<Candidate<'_>>) -> Vec<SymbolEntry> {
    let mut symbols = Vec::with_capacity(candidates.len());
    let mut next_address = u64::MAX;
    for candidate in candidates.into_iter().rev() {
        if !candidate.name.is_empty() {
            symbols.push(SymbolEntry {
                address: candidate.address,
                size: if candidate.size == 0 {
                    next_address.saturating_sub(candidate.address)
                } else {
                    candidate.size
                },
                name: candidate.name.to_string(),
            });
        }
        next_address = candidate.address;
    }
    symbols
}

impl DebugInfo {
    /// Read debug info directly from an ELF file.
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<DebugInfo, DebugError> {
        let data = std::fs::read(path.as_ref())?;

        let mut this = DebugInfo::from_raw(&data)?;
        let object = object::File::parse(&*data)?;
        this.symbols = symbol_map(&object);
        this.code = code_sections(&object);
        Ok(this)
    }

    /// Parse debug information directly from a buffer containing an ELF file.
    pub fn from_raw(data: &[u8]) -> Result<Self, DebugError> {
        let object = object::File::parse(data)?;

        let endianness = if object.is_little_endian() {
            RunTimeEndian::Little
        } else {
            RunTimeEndian::Big
        };

        // Load a section and return as `Cow<[u8]>`.
        let load_section = |id: gimli::SectionId| -> Result<DwarfReader, gimli::Error> {
            let data = object
                .section_by_name(id.name())
                .and_then(|section| section.uncompressed_data().ok())
                .unwrap_or_else(|| borrow::Cow::Borrowed(&[][..]));

            Ok(gimli::read::EndianArcSlice::new(
                Arc::from(&*data),
                endianness,
            ))
        };

        // Load all of the sections.
        let dwarf_cow = gimli::Dwarf::load(&load_section)?;

        use gimli::Section;
        let mut frame_section = gimli::DebugFrame::load(load_section)?;

        let mut unit_infos = Vec::new();

        let mut iter = dwarf_cow.units();

        while let Ok(Some(header)) = iter.next() {
            if let Ok(unit) = dwarf_cow.unit(header) {
                // The DWARF V5 standard, section 2.4 specifies that the address size
                // for the object file (or the target architecture default) will be used for
                // DWARF debugging information.
                // The following line is a workaround for instances where the address size of the
                // CIE (Common Information Entry) is not correctly set.
                // The frame section address size is only used for CIE versions before 4.
                frame_section.set_address_size(unit.encoding().address_size);

                unit_infos.push(UnitInfo::new(unit, &dwarf_cow));
            };
        }

        Ok(DebugInfo {
            dwarf: dwarf_cow,
            fde_index: FdeIndex::new(&frame_section),
            frame_section,
            unit_infos,
            endianness,
            symbols: SymbolMap::new(Vec::new()),
            code: Vec::new(),
            thumb_symbols: object.architecture() == object::Architecture::Arm,
        })
    }

    pub(crate) fn call_site_value(
        &self,
        return_pc: u64,
        location: &gimli::Expression<GimliReader>,
    ) -> Option<(&UnitInfo, gimli::Expression<GimliReader>)> {
        self.unit_infos.iter().find_map(|unit| {
            unit.call_site_value(return_pc, location)
                .map(|expression| (unit, expression))
        })
    }

    /// Create a [`DebugInfo`] that contains no debug information, for a target of the given
    /// endianness.
    ///
    /// Unwinding with this still yields a backtrace: when the unwinder finds no unwind info for a
    /// frame it falls back to the architecture's calling convention (for example the Xtensa window
    /// save area). The resulting frames carry a program counter but no name or source location.
    pub fn empty(endian: Endian) -> Self {
        let endianness = match endian {
            Endian::Little => RunTimeEndian::Little,
            Endian::Big => RunTimeEndian::Big,
        };
        let load_section = |_id: gimli::SectionId| -> Result<DwarfReader, gimli::Error> {
            Ok(gimli::read::EndianArcSlice::new(
                Arc::from(&[][..]),
                endianness,
            ))
        };

        use gimli::Section;
        let load = || -> Result<Self, gimli::Error> {
            Ok(DebugInfo {
                dwarf: gimli::Dwarf::load(&load_section)?,
                frame_section: gimli::DebugFrame::load(load_section)?,
                fde_index: FdeIndex::default(),
                unit_infos: Vec::new(),
                endianness,
                symbols: SymbolMap::new(Vec::new()),
                code: Vec::new(),
                thumb_symbols: false,
            })
        };

        load().expect("loading empty DWARF sections cannot fail")
    }

    /// Try get the [`SourceLocation`] for a given address.
    pub fn get_source_location(&self, address: u64) -> Option<SourceLocation> {
        for unit_info in &self.unit_infos {
            let unit = &unit_info.unit;

            let mut ranges = match self.dwarf.unit_ranges(unit) {
                Ok(ranges) => ranges,
                Err(error) => {
                    tracing::warn!(
                        "No valid source code ranges found for unit {:?}: {:?}",
                        unit.dwo_name(),
                        error
                    );
                    continue;
                }
            };

            if !ranges.contains(address) {
                continue;
            }

            let line_sequences = unit_info.line_sequences()?;
            if let Some(location) = self.line_program_source_location(unit, line_sequences, address)
            {
                return Some(location);
            }
        }
        None
    }

    /// Look up the [`SourceLocation`] of `address` in the line program of `unit`.
    fn line_program_source_location(
        &self,
        unit: &gimli::read::Unit<DwarfReader>,
        line_sequences: Result<&LineSequences, gimli::Error>,
        address: u64,
    ) -> Option<SourceLocation> {
        let (program, sequences) = match line_sequences {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(
                    "No valid source code ranges found for address {}: {:?}",
                    address,
                    error
                );
                return None;
            }
        };

        let target_seq = sequences
            .iter()
            .find(|seq| seq.start <= address && address < seq.end)?;

        let mut previous_row: Option<gimli::LineRow> = None;

        let mut rows = program.resume_from(target_seq);

        while let Ok(Some((_, row))) = rows.next_row() {
            let matching_row = match row.address().cmp(&address) {
                // The address is after the current row, so we use the previous row data.
                //
                // (If we don't do this, you get the artificial effect where the debugger
                // steps to the top of the file when it is stepping out of a function.)
                Ordering::Greater => previous_row,
                Ordering::Less => None,
                Ordering::Equal => Some(*row),
            };
            if let Some(location) =
                matching_row.and_then(|row| self.row_source_location(unit, &row, address))
            {
                return Some(location);
            }
            previous_row = Some(*row);
        }
        None
    }

    fn row_source_location(
        &self,
        unit: &gimli::read::Unit<DwarfReader>,
        row: &gimli::LineRow,
        address: u64,
    ) -> Option<SourceLocation> {
        let path = self.get_path(unit, row.file_index())?;
        tracing::debug!("{:#010x} - {:?}", address, row.isa());

        Some(SourceLocation {
            line: row.line().map(NonZeroU64::get),
            column: Some(row.column().into()),
            path,
            address: Some(row.address()),
        })
    }

    /// We do not actually resolve the children of `[VariableName::StaticScope]` automatically,
    /// and only create the necessary header in the `VariableCache`.
    /// This allows us to resolve the `[VariableName::StaticScope]` on demand/lazily, when a user requests it from the debug client.
    /// This saves a lot of overhead when a user only wants to see the `[VariableName::LocalScope]` or `
    /// [VariableName::Registers]` while stepping through code (the most common use cases)
    pub fn create_static_scope_cache(&self) -> VariableCache {
        VariableCache::new_static_cache()
    }

    fn unit_info_at(&self, header_offset: DebugInfoOffset) -> Result<&UnitInfo, DebugError> {
        self.unit_infos
            .iter()
            .find(|unit_info| {
                unit_info
                    .unit
                    .header
                    .offset()
                    .to_debug_info_offset(&unit_info.unit)
                    == Some(header_offset)
            })
            .ok_or_else(|| {
                DebugError::Other("Failed to find unit info for offset lookup.".to_string())
            })
    }

    /// This effects the on-demand expansion of lazy/deferred load of all the 'child' `Variable`s for a given 'parent'.
    #[tracing::instrument(level = "trace", skip_all, fields(parent_variable = ?parent_variable.variable_key()))]
    pub fn cache_deferred_variables(
        &self,
        cache: &mut VariableCache,
        memory: &mut dyn MemoryInterface,
        parent_variable: &mut Variable,
        frame_info: &StackFrameInfo<'_>,
    ) -> Result<(), DebugError> {
        if !parent_variable.is_valid() {
            // Do nothing. The parent_variable.get_value() will already report back the debug_error value.
            return Ok(());
        }

        // Only attempt this part if we have not yet resolved the referenced children.
        if cache.has_children(parent_variable) {
            return Ok(());
        }

        match parent_variable.variable_node_type {
            VariableNodeType::PointerTarget(header_offset, type_offset) => {
                let unit_info = self.unit_info_at(header_offset)?;
                unit_info.resolve_pointer_target(
                    self,
                    type_offset,
                    parent_variable,
                    memory,
                    cache,
                    frame_info,
                )?;
            }
            VariableNodeType::TypeOffset(header_offset, unit_offset)
            | VariableNodeType::DirectLookup(header_offset, unit_offset) => {
                let unit_info = self.unit_info_at(header_offset)?;

                // Find the parent node
                let mut type_tree = unit_info.unit.entries_tree(Some(unit_offset))?;
                let parent_node = type_tree.root()?;

                unit_info.process_tree(
                    self,
                    parent_node,
                    parent_variable,
                    memory,
                    cache,
                    frame_info,
                )?;

                // Members are in the cache. `process_struct` can rewrite them now.
                let mut type_tree = unit_info.unit.entries_tree(Some(unit_offset))?;
                unit_info.process_struct(
                    self,
                    type_tree.root()?.entry(),
                    parent_variable,
                    memory,
                    cache,
                    frame_info,
                )?;
            }
            VariableNodeType::UnitsLookup => {
                if self.unit_infos.is_empty() {
                    // No unit infos
                    return Err(DebugError::Other("Missing unit infos".to_string()));
                }

                // Look up static variables from all units
                for unit_info in self.unit_infos.iter() {
                    // Only process statics for this unit header.
                    // Navigate the current unit from the header down.
                    unit_info.collect_static_variables(
                        self,
                        unit_info.unit.header.root_offset(),
                        parent_variable.variable_key(),
                        memory,
                        cache,
                        frame_info,
                    )?;
                }
            }
            _ => {
                // Do nothing. These have already been recursed to their maximum.
            }
        }
        Ok(())
    }

    /// The name of the symbol that covers `address`, if a symbol table is available.
    pub(crate) fn find_symbol(&self, address: u64) -> Option<String> {
        // A Thumb function covers `value..value + size`, with bit 0 set in `value`. Setting bit 0
        // of `address` keeps it in the same instruction, also for an ARM-state function.
        let address = if self.thumb_symbols {
            address | 1
        } else {
            address
        };
        self.symbols
            .containing(address)
            .map(|symbol| symbol.name.clone())
    }

    /// The start address of the symbol that covers `address`, if a symbol table is available.
    pub(crate) fn symbol_start(&self, address: u64) -> Option<u64> {
        self.symbols
            .containing(address)
            .map(|symbol| symbol.address)
    }

    /// The program bytes at `range`, if a code section of the ELF file holds all of them.
    pub(crate) fn code(&self, range: Range<u64>) -> Option<&[u8]> {
        self.code.iter().find_map(|section| {
            let start = usize::try_from(range.start.checked_sub(section.address)?).ok()?;
            let end = usize::try_from(range.end.checked_sub(section.address)?).ok()?;
            section.data.get(start..end)
        })
    }

    /// Find the program counter where a breakpoint should be set,
    /// given a source file, a line and optionally a column.
    // TODO: Move (and fix) this to the [`InstructionSequence::for_source_location`] method.
    #[tracing::instrument(skip_all)]
    pub fn get_breakpoint_location(
        &self,
        path: TypedPath,
        line: u64,
        column: Option<u64>,
    ) -> Result<VerifiedBreakpoint, DebugError> {
        tracing::debug!(
            "Looking for breakpoint location for {}:{}:{}",
            path.display(),
            line,
            column
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".to_owned())
        );
        VerifiedBreakpoint::for_source_location(self, path, line, column)
    }

    /// Get the path for an entry in a line program header, using the compilation unit's directory and file entries.
    // TODO: Determine if it is necessary to navigate the include directories to find the file absolute path for C files.
    pub(crate) fn get_path(
        &self,
        unit: &gimli::read::Unit<DwarfReader>,
        file_index: u64,
    ) -> Option<TypedPathBuf> {
        let line_program = unit.line_program.as_ref()?;
        let header = line_program.header();
        let Some(file_entry) = header.file(file_index) else {
            tracing::warn!(
                "Unable to extract file entry for file_index {:?}.",
                file_index
            );
            return None;
        };
        let file_name_attr_string = self.dwarf.attr_string(unit, file_entry.path_name()).ok()?;
        let name_path = from_utf8(&file_name_attr_string).ok()?;

        let dir_name_attr_string = file_entry
            .directory(header)
            .and_then(|dir| self.dwarf.attr_string(unit, dir).ok());

        let dir_path = dir_name_attr_string.and_then(|dir_name| {
            from_utf8(&dir_name)
                .ok()
                .map(|p| TypedPath::derive(p).to_path_buf())
        });

        let mut combined_path = match dir_path {
            Some(dir_path) => dir_path.join(name_path),
            None => TypedPath::derive(name_path).to_path_buf(),
        };

        if combined_path.is_relative() {
            let comp_dir = unit
                .comp_dir
                .as_ref()
                .map(|dir| from_utf8(dir))
                .transpose()
                .ok()?
                .map(TypedPath::derive);
            if let Some(comp_dir) = comp_dir {
                combined_path = comp_dir.join(&combined_path);
            }
        }

        Some(combined_path)
    }

    // Return the compilation unit that contains the given address
    pub(crate) fn compile_unit_info(&self, address: u64) -> Result<&UnitInfo, DebugError> {
        self.unit_infos
            .iter()
            .find(|unit_info| {
                self.dwarf
                    .unit_ranges(&unit_info.unit)
                    .is_ok_and(|mut ranges| ranges.contains(address))
            })
            .ok_or_else(|| DebugError::WarnAndContinue {
                message: format!(
                    "No debug information available for the instruction at {address:#010x}. Please consider using instruction level stepping."
                ),
            })
    }

    /// Search across all compilation units, and retrieve the DIEs for the function containing the given address.
    /// This is distinct from [`UnitInfo::get_function_dies`] in that it will search all compilation units.
    /// - The first entry in the vector will be the outermost function containing the address.
    /// - If the address is inlined, the innermost function will be the last entry in the vector.
    pub(crate) fn get_function_dies(
        &self,
        address: u64,
    ) -> Result<(&UnitInfo, Vec<FunctionDie<'_>>), DebugError> {
        for unit_info in &self.unit_infos {
            let function_dies = unit_info.get_function_dies(self, address)?;

            if !function_dies.is_empty() {
                return Ok((unit_info, function_dies));
            }
        }
        Err(DebugError::Other(format!(
            "No function DIE's at address {address:#x}."
        )))
    }

    /// Look up the DIE reference for the given attribute, returning both the resolved DIE
    /// and the compilation unit it belongs to.
    ///
    /// The resolved unit can differ from `unit_info` when the reference crosses a compilation
    /// unit boundary (`DW_FORM_ref_addr`). Callers that subsequently follow *unit-relative*
    /// references (e.g. `DW_AT_specification`) from the resolved DIE must use the returned unit,
    /// not the unit the reference originated from.
    pub(crate) fn resolve_die_reference_with_unit_info<'debug_info, 'unit_info>(
        &'debug_info self,
        attribute: gimli::DwAt,
        die: &Die,
        unit_info: &'unit_info UnitInfo,
    ) -> Option<(&'debug_info UnitInfo, Die)>
    where
        'unit_info: 'debug_info,
    {
        let attr = die.attr(attribute)?;

        self.resolve_die_reference_with_unit(attr, unit_info).ok()
    }

    /// The program binary's (and core's) endianness.
    pub fn endianness(&self) -> RunTimeEndian {
        self.endianness
    }

    /// Returns the UnitInfo and DIE for the given attribute.
    pub(crate) fn resolve_die_reference_with_unit<'debug_info, 'unit_info>(
        &'debug_info self,
        attr: &gimli::Attribute<GimliReader>,
        unit_info: &'unit_info UnitInfo,
    ) -> Result<(&'debug_info UnitInfo, Die), DebugError>
    where
        'unit_info: 'debug_info,
    {
        match attr.value() {
            gimli::AttributeValue::UnitRef(unit_ref) => {
                Ok((unit_info, unit_info.unit.entry(unit_ref)?))
            }
            gimli::AttributeValue::DebugInfoRef(offset) => self.entry_at_debug_info_offset(offset),
            other_attribute_value => Err(DebugError::Other(format!(
                "Unimplemented attribute value {other_attribute_value:?}"
            ))),
        }
    }

    /// Returns the UnitInfo and DIE at the given offset into the debug info.
    pub(crate) fn entry_at_debug_info_offset(
        &self,
        offset: gimli::DebugInfoOffset,
    ) -> Result<(&UnitInfo, Die), DebugError> {
        for unit_info in &self.unit_infos {
            let Some(unit_offset) = offset.to_unit_offset(&unit_info.unit.header) else {
                continue;
            };

            let entry = unit_info.unit.entry(unit_offset).map_err(|error| {
                DebugError::Other(format!(
                    "Error reading DIE at debug info offset {:#x} : {}",
                    offset.0, error
                ))
            })?;
            return Ok((unit_info, entry));
        }

        Err(DebugError::Other(format!(
            "Unable to find unit info for debug info offset {:#x}",
            offset.0
        )))
    }
}

/// Returns `true` if `full_path` matches `partial_path`.
///
/// When `partial_path` is absolute, the comparison is normalized equality.
/// When `partial_path` is relative the function additionally accepts a suffix match at
/// a component boundary, so that a caller can supply just a filename (`main.rs`) or a partial
/// sub-path (`src/main.rs`) and still resolve to the correct compilation unit.
///
/// If one of the paths is a Windows path, both are normalized to lowercase before comparison.
///
/// Separators are normalized to `/` before comparison so that cross-OS paths (e.g. DWARF info
/// embedded by a Windows compiler, inspected on Linux) are handled correctly.
pub(crate) fn path_matches(full_path: TypedPath, partial_path: TypedPath) -> bool {
    let ignore_case = full_path.is_windows() || partial_path.is_windows();
    let normalize_path = |path: TypedPath| {
        let string = path.normalize().to_string_lossy().replace('\\', "/");

        if ignore_case {
            string.to_lowercase()
        } else {
            string
        }
    };

    let full_str = normalize_path(full_path);
    let partial_str = normalize_path(partial_path);

    match full_str.strip_suffix(&partial_str) {
        Some("") => true,
        Some(prefix) => partial_path.is_relative() && prefix.ends_with('/'),
        None => false,
    }
}

#[cfg(test)]
mod test {
    use crate::{
        DebugInfo, DebugRegister, DebugRegisters, ObjectRef, VariableCache,
        exception_handling::{
            armv6m::ArmV6MExceptionHandler, armv7m::ArmV7MExceptionHandler,
            exception_handler_for_core,
        },
        stack_frame::{StackFrameInfo, TestFormatter},
    };

    use probe_rs::{
        CoreDump, MemoryInterface, RegisterValue,
        architecture::arm::core::registers::cortex_m::CORTEX_M_CORE_REGISTERS, test::MockMemory,
    };
    use std::path::{Path, PathBuf};
    use test_case::test_case;

    use super::{TypedPath, path_matches};

    /// Get the full path to a file in the `tests` directory.
    fn get_path_for_test_files(relative_file: &str) -> PathBuf {
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests");
        path.push(relative_file);
        path
    }

    /// Load the DebugInfo from the `elf_file` for the test.
    /// `elf_file` should be the name of a file(or relative path) in the `tests` directory.
    fn load_test_elf_as_debug_info(elf_file: &str) -> DebugInfo {
        let path = get_path_for_test_files(elf_file);
        DebugInfo::from_file(&path).unwrap_or_else(|err: crate::DebugError| {
            panic!("Failed to open file {}: {:?}", path.display(), err)
        })
    }

    #[test]
    fn find_symbol_returns_the_thumb_function_that_starts_at_the_address() {
        let debug_info = load_test_elf_as_debug_info(
            "debug-unwind-tests/rp2040_nightly-2024-04-23/firmware.elf",
        );

        // `SysTick` starts where `semihosting_exit_extended` ends.
        assert_eq!(
            debug_info.find_symbol(0x1000_2e96).as_deref(),
            Some("semihosting_exit_extended")
        );
        assert_eq!(
            debug_info.find_symbol(0x1000_2e98).as_deref(),
            Some("SysTick")
        );
    }

    #[test]
    fn find_symbol_skips_assembler_labels() {
        let debug_info =
            load_test_elf_as_debug_info("debug-unwind-tests/esp32c6_1.98.0/firmware.elf");

        // The return address into the startup code, past `.L0 ` and several `.Lpcrel_hi` labels
        // that follow `_abs_start`. `.L0 ` shares its address.
        assert_eq!(
            debug_info.find_symbol(0x4201_00f8).as_deref(),
            Some("_abs_start")
        );
    }

    #[test]
    fn find_symbol_names_the_exception_stub_past_its_labels() {
        let debug_info =
            load_test_elf_as_debug_info("debug-unwind-tests/esp32s3_1.98.0/firmware.elf");

        // Past `.HandleException`, where the stub calls the Rust handler.
        assert_eq!(
            debug_info.find_symbol(0x4037_ae70).as_deref(),
            Some("__naked_user_exception")
        );
    }

    #[test]
    fn find_symbol_prefers_the_last_of_equal_aliases() {
        let debug_info =
            load_test_elf_as_debug_info("debug-unwind-tests/esp32s3_1.98.0/firmware.elf");

        // `__naked_kernel_exception`, `__default_naked_exception` and `__naked_user_exception`
        // are all at this address, in this order.
        assert_eq!(
            debug_info.find_symbol(0x4037_ae04).as_deref(),
            Some("__naked_user_exception")
        );
    }

    #[test]
    fn unwinding_first_instruction_after_exception() {
        let debug_info = load_test_elf_as_debug_info("exceptions");

        // Registers:
        // R0        : 0x00000001
        // R1        : 0x2001ffcf
        // R2        : 0x20000044
        // R3        : 0x20000044
        // R4        : 0x00000000
        // R5        : 0x00000000
        // R6        : 0x00000000
        // R7        : 0x2001fff0
        // R8        : 0x00000000
        // R9        : 0x00000000
        // R10       : 0x00000000
        // R11       : 0x00000000
        // R12       : 0x00000000
        // R13       : 0x2001ffd0
        // R14       : 0xfffffff9
        // R15       : 0x00000182
        // MSP       : 0x2001ffd0
        // PSP       : 0x00000000
        // XPSR      : 0x2100000b
        // EXTRA     : 0x00000000
        // FPSCR     : 0x00000000

        let values: Vec<_> = [
            0x00000001, // R0
            0x2001ffcf, // R1
            0x20000044, // R2
            0x20000044, // R3
            0x00000000, // R4
            0x00000000, // R5
            0x00000000, // R6
            0x2001fff0, // R7
            0x00000000, // R8
            0x00000000, // R9
            0x00000000, // R10
            0x00000000, // R11
            0x00000000, // R12
            0x2001ffd0, // R13
            0xfffffff9, // R14
            0x00000182, // R15
            0x2001ffd0, // MSP
            0x00000000, // PSP
            0x2100000b, // XPSR
        ]
        .into_iter()
        .enumerate()
        .map(|(id, r)| DebugRegister {
            dwarf_id: Some(id as u16),
            core_register: CORTEX_M_CORE_REGISTERS.core_register(id),
            value: Some(RegisterValue::U32(r)),
        })
        .collect();

        let regs = DebugRegisters(values);

        let expected_regs = regs.clone();

        let mut mocked_mem = MockMemory::new();

        // Stack:
        // 0x2001ffd0 = 0x00000001
        // 0x2001ffd4 = 0x2001ffcf
        // 0x2001ffd8 = 0x20000044
        // 0x2001ffdc = 0x20000044
        // 0x2001ffe0 = 0x00000000
        // 0x2001ffe4 = 0x0000017f
        // 0x2001ffe8 = 0x00000180
        // 0x2001ffec = 0x21000000
        // 0x2001fff0 = 0x2001fff8
        // 0x2001fff4 = 0x00000161
        // 0x2001fff8 = 0x00000000
        // 0x2001fffc = 0x0000013d

        mocked_mem.add_word_range(
            0x2001_ffd0,
            &[
                0x00000001, 0x2001ffcf, 0x20000044, 0x20000044, 0x00000000, 0x0000017f, 0x00000180,
                0x21000000, 0x2001fff8, 0x00000161, 0x00000000, 0x0000013d,
            ],
        );

        let exception_handler = Box::new(ArmV6MExceptionHandler {});

        let frames = debug_info
            .unwind(
                &mut mocked_mem,
                regs,
                exception_handler.as_ref(),
                Some(probe_rs_target::InstructionSet::Thumb2),
                500,
            )
            .unwrap();

        let first_frame = &frames[0];

        assert_eq!(first_frame.pc, RegisterValue::U32(0x00000182));

        assert_eq!(
            first_frame.function_name,
            "__cortex_m_rt_SVCall_trampoline".to_string()
        );

        assert_eq!(first_frame.registers, expected_regs);

        let next_frame = &frames[1];
        assert_eq!(next_frame.function_name, "SVC");
        assert_eq!(next_frame.pc, RegisterValue::U32(0x0000017f));

        // Expected stack frame(s):
        // Frame 0: __cortex_m_rt_SVCall_trampoline @ 0x00000182
        //        /home/dominik/code/probe-rs/probe-rs-repro/nrf/exceptions/src/main.rs:22:1
        //
        // <--- A frame seems to be missing here, to indicate the exception entry
        //
        // Frame 1: __cortex_m_rt_main @ 0x00000180   (<--- This should be 0x17e). See the doc comment
        // on probe_rs::architecture::arm::core::exception_handling::armv6m_armv7m_shared::EXCEPTION_STACK_REGISTERS
        // for the explanation of why this is the case.
        //        /home/dominik/code/probe-rs/probe-rs-repro/nrf/exceptions/src/main.rs:19:5
        // Frame 2: __cortex_m_rt_main_trampoline @ 0x00000160
        //        /home/dominik/code/probe-rs/probe-rs-repro/nrf/exceptions/src/main.rs:11:1
        // Frame 3: memmove @ 0x0000013c
        // Frame 4: memmove @ 0x0000013c

        // Registers in frame 1:
        // R0        : 0x00000001
        // R1        : 0x2001ffcf
        // R2        : 0x20000044
        // R3        : 0x20000044
        // R4        : 0x00000000
        // R5        : 0x00000000
        // R6        : 0x00000000
        // R7        : 0x2001fff0
        // R8        : 0x00000000
        // R9        : 0x00000000
        // R10       : 0x00000000
        // R11       : 0x00000000
        // R12       : 0x00000000
        // R13       : 0x2001fff0
        // R14       : 0x0000017f
        // R15       : 0x0000017e
        // MSP       : 0x2001fff0
        // PSP       : 0x00000000
        // XPSR      : 0x21000000
        // EXTRA     : 0x00000000
        // XPSR      : 0x21000000
    }

    #[test]
    fn unwinding_in_exception_handler() {
        let debug_info = load_test_elf_as_debug_info("exceptions");

        // Registers:
        // R0        : 0x00000001
        // R1        : 0x2001ff9f
        // R2        : 0x20000047
        // R3        : 0x20000047
        // R4        : 0x00000000
        // R5        : 0x00000000
        // R6        : 0x00000000
        // R7        : 0x2001ffc0
        // R8        : 0x00000000
        // R9        : 0x00000000
        // R10       : 0x00000000
        // R11       : 0x00000000
        // R12       : 0x00000000
        // R13       : 0x2001ffc0
        // R14       : 0x0000042f
        // R15       : 0x000001a4
        // MSP       : 0x2001ffc0
        // PSP       : 0x00000000
        // XPSR      : 0x2100000b
        // EXTRA     : 0x00000000

        let values: Vec<_> = [
            0x00000001, // R0
            0x2001ff9f, // R1
            0x20000047, // R2
            0x20000047, // R3
            0x00000000, // R4
            0x00000000, // R5
            0x00000000, // R6
            0x2001ffc0, // R7
            0x00000000, // R8
            0x00000000, // R9
            0x00000000, // R10
            0x00000000, // R11
            0x00000000, // R12
            0x2001ffc0, // R13
            0x0000042f, // R14
            0x000001a4, // R15
            0x2001ffc0, // MSP
            0x00000000, // PSP
            0x2100000b, // XPSR
        ]
        .into_iter()
        .enumerate()
        .map(|(id, r)| DebugRegister {
            dwarf_id: Some(id as u16),
            core_register: CORTEX_M_CORE_REGISTERS.core_register(id),
            value: Some(RegisterValue::U32(r)),
        })
        .collect();

        let regs = DebugRegisters(values);

        let mut dummy_mem = MockMemory::new();

        // Stack:
        // 0x2001ffc0 = 0x2001ffc8
        // 0x2001ffc4 = 0x0000018b
        // 0x2001ffc8 = 0x2001fff0
        // 0x2001ffcc = 0xfffffff9
        // 0x2001ffd0 = 0x00000001
        // 0x2001ffd4 = 0x2001ffcf
        // 0x2001ffd8 = 0x20000044
        // 0x2001ffdc = 0x20000044
        // 0x2001ffe0 = 0x00000000
        // 0x2001ffe4 = 0x0000017f
        // 0x2001ffe8 = 0x00000180
        // 0x2001ffec = 0x21000000
        // 0x2001fff0 = 0x2001fff8
        // 0x2001fff4 = 0x00000161
        // 0x2001fff8 = 0x00000000
        // 0x2001fffc = 0x0000013d

        dummy_mem.add_word_range(
            0x2001_ffc0,
            &[
                0x2001ffc8, 0x0000018b, 0x2001fff0, 0xfffffff9, 0x00000001, 0x2001ffcf, 0x20000044,
                0x20000044, 0x00000000, 0x0000017f, 0x00000180, 0x21000000, 0x2001fff8, 0x00000161,
                0x00000000, 0x0000013d,
            ],
        );

        let exception_handler = Box::new(ArmV6MExceptionHandler {});

        let frames = debug_info
            .unwind(
                &mut dummy_mem,
                regs,
                exception_handler.as_ref(),
                Some(probe_rs_target::InstructionSet::Thumb2),
                500,
            )
            .unwrap();

        assert_eq!(frames[0].pc, RegisterValue::U32(0x000001a4));

        assert_eq!(
            frames[1].function_name,
            "__cortex_m_rt_SVCall_trampoline".to_string()
        );

        assert_eq!(frames[1].pc, RegisterValue::U32(0x00000188)); // <-- This is the instruction for the jump into the topmost frame.

        // The PC value in the exception data
        // depends on the exception type, and for some exceptions, it will
        // be the address of the instruction that caused the exception, while for other exceptions
        // it will be the address of the next instruction after the instruction that caused the exception.
        // See: https://developer.arm.com/documentation/ddi0403/d/System-Level-Architecture/System-Level-Programmers--Model/ARMv7-M-exception-model/Exception-entry-behavior?lang=en
        assert_eq!(
            frames[1]
                .registers
                .get_register(probe_rs::RegisterId(7))
                .and_then(|r| r.value),
            Some(RegisterValue::U32(0x2001ffc8))
        );

        let printed_backtrace = frames
            .into_iter()
            .map(|f| TestFormatter(&f).to_string())
            .collect::<Vec<String>>()
            .join("");

        insta::assert_snapshot!(printed_backtrace);
    }

    #[test]
    fn unwinding_in_exception_trampoline() {
        let debug_info = load_test_elf_as_debug_info("exceptions");

        // Registers:
        // R0        : 0x00000001
        // R1        : 0x2001ffcf
        // R2        : 0x20000044
        // R3        : 0x20000044
        // R4        : 0x00000000
        // R5        : 0x00000000
        // R6        : 0x00000000
        // R7        : 0x2001ffc8
        // R8        : 0x00000000
        // R9        : 0x00000000
        // R10       : 0x00000000
        // R11       : 0x00000000
        // R12       : 0x00000000
        // R13       : 0x2001ffc8
        // R14       : 0x0000018B
        // R15       : 0x0000018A
        // MSP       : 0x2001ffc8
        // PSP       : 0x00000000
        // XPSR      : 0x2100000b
        // EXTRA     : 0x00000000

        let values: Vec<_> = [
            0x00000001, // R0
            0x2001ffcf, // R1
            0x20000044, // R2
            0x20000044, // R3
            0x00000000, // R4
            0x00000000, // R5
            0x00000000, // R6
            0x2001ffc8, // R7
            0x00000000, // R8
            0x00000000, // R9
            0x00000000, // R10
            0x00000000, // R11
            0x00000000, // R12
            0x2001ffc8, // R13
            0x0000018B, // R14
            0x0000018A, // R15
            0x2001ffc8, // MSP
            0x00000000, // PSP
            0x2100000b, // XPSR
        ]
        .into_iter()
        .enumerate()
        .map(|(id, r)| DebugRegister {
            dwarf_id: Some(id as u16),
            core_register: CORTEX_M_CORE_REGISTERS.core_register(id),
            value: Some(RegisterValue::U32(r)),
        })
        .collect();

        let regs = DebugRegisters(values);

        let mut dummy_mem = MockMemory::new();

        // Stack:
        // 0x2001ffc8 = 0x2001fff0
        // 0x2001ffcc = 0xfffffff9
        // 0x2001ffd0 = 0x00000001
        // 0x2001ffd4 = 0x2001ffcf
        // 0x2001ffd8 = 0x20000044
        // 0x2001ffdc = 0x20000044
        // 0x2001ffe0 = 0x00000000
        // 0x2001ffe4 = 0x0000017f
        // 0x2001ffe8 = 0x00000180
        // 0x2001ffec = 0x21000000
        // 0x2001fff0 = 0x2001fff8
        // 0x2001fff4 = 0x00000161
        // 0x2001fff8 = 0x00000000
        // 0x2001fffc = 0x0000013d

        dummy_mem.add_word_range(
            0x2001_ffc8,
            &[
                0x2001fff0, 0xfffffff9, 0x00000001, 0x2001ffcf, 0x20000044, 0x20000044, 0x00000000,
                0x0000017f, 0x00000180, 0x21000000, 0x2001fff8, 0x00000161, 0x00000000, 0x0000013d,
            ],
        );

        let exception_handler = Box::new(ArmV6MExceptionHandler {});

        let frames = debug_info
            .unwind(
                &mut dummy_mem,
                regs,
                exception_handler.as_ref(),
                Some(probe_rs_target::InstructionSet::Thumb2),
                500,
            )
            .unwrap();

        let printed_backtrace = frames
            .into_iter()
            .map(|f| TestFormatter(&f).to_string())
            .collect::<Vec<String>>()
            .join("");

        insta::assert_snapshot!(printed_backtrace);
    }

    #[test]
    fn unwinding_inlined() {
        let debug_info = load_test_elf_as_debug_info("inlined-functions");

        // Registers:
        // R0        : 0xfffffecc
        // R1        : 0x00000001
        // R2        : 0x00000000
        // R3        : 0x40008140
        // R4        : 0x000f4240
        // R5        : 0xfffffec0
        // R6        : 0x00000000
        // R7        : 0x20003ff0
        // R8        : 0x00000000
        // R9        : 0x00000000
        // R10       : 0x00000000
        // R11       : 0x00000000
        // R12       : 0x5000050c
        // R13       : 0x20003ff0
        // R14       : 0x00200000
        // R15       : 0x000002e4
        // MSP       : 0x20003ff0
        // PSP       : 0x00000000
        // XPSR      : 0x61000000
        // EXTRA     : 0x00000000
        // FPSCR     : 0x00000000

        let values: Vec<_> = [
            0xfffffecc, // R0
            0x00000001, // R1
            0x00000000, // R2
            0x40008140, // R3
            0x000f4240, // R4
            0xfffffec0, // R5
            0x00000000, // R6
            0x20003ff0, // R7
            0x00000000, // R8
            0x00000000, // R9
            0x00000000, // R10
            0x00000000, // R11
            0x5000050c, // R12
            0x20003ff0, // R13 (SP)
            0x00200000, // R14 (RA)
            0x000002e4, // R15 (PC)
            0x20003ff0, // MSP
            0x00000000, // PSP
            0x61000000, // XPSR
        ]
        .into_iter()
        .enumerate()
        .map(|(id, r)| DebugRegister {
            dwarf_id: Some(id as u16),
            core_register: CORTEX_M_CORE_REGISTERS.core_register(id),
            value: Some(RegisterValue::U32(r)),
        })
        .collect();

        let regs = DebugRegisters(values);

        let mut dummy_mem = MockMemory::new();

        // Stack:
        // 0x20003ff0 = 0x20003ff8
        // 0x20003ff4 = 0x00000161
        // 0x20003ff8 = 0x00000000
        // 0x20003ffc = 0x0000013d

        dummy_mem.add_word_range(
            0x2000_3ff0,
            &[0x20003ff8, 0x00000161, 0x00000000, 0x0000013d],
        );

        let exception_handler = Box::new(ArmV7MExceptionHandler);

        let frames = debug_info
            .unwind(
                &mut dummy_mem,
                regs,
                exception_handler.as_ref(),
                Some(probe_rs_target::InstructionSet::Thumb2),
                500,
            )
            .unwrap();

        let printed_backtrace = frames
            .into_iter()
            .map(|f| TestFormatter(&f).to_string())
            .collect::<Vec<String>>()
            .join("");

        insta::assert_snapshot!(printed_backtrace);
    }

    #[test]
    fn test_print_stacktrace() {
        let elf = Path::new("./tests/gpio-hal-blinky/elf");
        let coredump = include_bytes!("../tests/gpio-hal-blinky/coredump");

        let mut adapter = CoreDump::load_raw(coredump).unwrap();
        let debug_info = DebugInfo::from_file(elf).unwrap();

        let initial_registers = DebugRegisters::from_coredump(&adapter);
        let exception_handler = exception_handler_for_core(adapter.core_type());
        let instruction_set = adapter.instruction_set();

        let stack_frames = debug_info
            .unwind(
                &mut adapter,
                initial_registers,
                exception_handler.as_ref(),
                Some(instruction_set),
                1000,
            )
            .unwrap();

        let printed_backtrace = stack_frames
            .into_iter()
            .map(|f| TestFormatter(&f).to_string())
            .collect::<Vec<String>>()
            .join("");

        insta::assert_snapshot!(printed_backtrace);
    }

    /// A pointer graph can be cyclic, so the walk stops at a fixed depth.
    const MAX_VARIABLE_DEPTH: usize = 14;

    #[test_case("atsamd51p19a"; "Armv7-em from C source code")]
    #[test_case("esp32c6_coredump_elf"; "Unwind using a RISC-V coredump in ELF format")]
    #[test_case("esp32s3_coredump_elf"; "Unwind using an Xtensa coredump in ELF format")]
    fn full_unwind(test_name: &str) {
        unwind_snapshot(
            load_test_elf_as_debug_info(&format!("debug-unwind-tests/{test_name}.elf")),
            &coredump_path(format!("debug-unwind-tests/{test_name}")),
            test_name,
        );
    }

    /// The DWARF call frame information that a test uses.
    enum CallFrameInfo {
        Keep,
        /// Forces the unwinder down the "no unwind info" path for every frame.
        Remove,
    }

    /// A case of a test firmware: `debug-unwind-tests/<firmware>/firmware.elf` with the coredump
    /// `<case>.coredump` next to it.
    #[test_case("rp2040_nightly-2024-04-23", "full_unwind", CallFrameInfo::Keep; "full_unwind Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "systick", CallFrameInfo::Keep; "systick Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "svcall", CallFrameInfo::Keep; "svcall Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "hardfault_from_usagefault", CallFrameInfo::Keep; "hardfault_from_usagefault Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "hardfault_from_busfault", CallFrameInfo::Keep; "hardfault_from_busfault Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "hardfault_in_systick", CallFrameInfo::Keep; "hardfault_in_systick Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit Armv6-m using RP2040")]
    #[test_case("rp2040_nightly-2024-04-23", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended Armv6-m using RP2040")]
    #[test_case("nrf52833_nightly-2024-04-23", "full_unwind", CallFrameInfo::Keep; "full_unwind Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "systick", CallFrameInfo::Keep; "systick Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "svcall", CallFrameInfo::Keep; "svcall Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "hardfault_from_usagefault", CallFrameInfo::Keep; "hardfault_from_usagefault Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "hardfault_from_busfault", CallFrameInfo::Keep; "hardfault_from_busfault Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "hardfault_in_systick", CallFrameInfo::Keep; "hardfault_in_systick Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit Armv7-m using nRF52833")]
    #[test_case("nrf52833_nightly-2024-04-23", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended Armv7-m using nRF52833")]
    #[test_case("stm32u545_1.96.0", "nested_exceptions", CallFrameInfo::Keep; "nested exceptions Armv8-m using STM32U545")]
    #[test_case("stm32u545_1.96.0", "hardfault_fp", CallFrameInfo::Keep; "hardfault frame pointer Armv8-m using STM32U545")]
    #[test_case("stm32u545_1.96.0", "exception_no_debuginfo", CallFrameInfo::Remove; "exception handler without unwind info Armv8-m using STM32U545")]
    #[test_case("stm32u545_1.96.0", "psp_exception", CallFrameInfo::Keep; "exception through a PSP->MSP transition Armv8-m using STM32U545")]
    #[test_case("stm32u545_1.96.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit Armv8-m using STM32U545")]
    #[test_case("stm32u545_1.96.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended Armv8-m using STM32U545")]
    #[test_case("esp32c3_1.98.0", "full_unwind", CallFrameInfo::Keep; "full_unwind RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.98.0", "panic_in_call_chain", CallFrameInfo::Keep; "panic_in_call_chain RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.98.0", "exception_in_call_chain", CallFrameInfo::Keep; "exception_in_call_chain RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.98.0", "interrupt_in_call_chain", CallFrameInfo::Keep; "interrupt_in_call_chain RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.98.0", "async_task", CallFrameInfo::Keep; "async_task RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.98.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.98.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended RISC-V using ESP32-C3 and rustc 1.98.0")]
    #[test_case("esp32c3_1.86.0", "full_unwind", CallFrameInfo::Keep; "full_unwind RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c3_1.86.0", "panic_in_call_chain", CallFrameInfo::Keep; "panic_in_call_chain RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c3_1.86.0", "exception_in_call_chain", CallFrameInfo::Keep; "exception_in_call_chain RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c3_1.86.0", "interrupt_in_call_chain", CallFrameInfo::Keep; "interrupt_in_call_chain RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c3_1.86.0", "async_task", CallFrameInfo::Keep; "async_task RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c3_1.86.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c3_1.86.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended RISC-V using ESP32-C3 and rustc 1.86.0")]
    #[test_case("esp32c6_1.98.0", "full_unwind", CallFrameInfo::Keep; "full_unwind RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.98.0", "panic_in_call_chain", CallFrameInfo::Keep; "panic_in_call_chain RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.98.0", "exception_in_call_chain", CallFrameInfo::Keep; "exception_in_call_chain RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.98.0", "interrupt_in_call_chain", CallFrameInfo::Keep; "interrupt_in_call_chain RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.98.0", "async_task", CallFrameInfo::Keep; "async_task RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.98.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.98.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended RISC-V using ESP32-C6 and rustc 1.98.0")]
    #[test_case("esp32c6_1.86.0", "full_unwind", CallFrameInfo::Keep; "full_unwind RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32c6_1.86.0", "panic_in_call_chain", CallFrameInfo::Keep; "panic_in_call_chain RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32c6_1.86.0", "exception_in_call_chain", CallFrameInfo::Keep; "exception_in_call_chain RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32c6_1.86.0", "interrupt_in_call_chain", CallFrameInfo::Keep; "interrupt_in_call_chain RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32c6_1.86.0", "async_task", CallFrameInfo::Keep; "async_task RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32c6_1.86.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32c6_1.86.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended RISC-V using ESP32-C6 and rustc 1.86.0")]
    #[test_case("esp32s3_1.98.0", "full_unwind", CallFrameInfo::Keep; "full_unwind Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "panic_in_call_chain", CallFrameInfo::Keep; "panic_in_call_chain Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "exception_in_call_chain", CallFrameInfo::Keep; "exception_in_call_chain Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "interrupt_in_call_chain", CallFrameInfo::Keep; "interrupt_in_call_chain Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "async_task", CallFrameInfo::Keep; "async_task Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.98.0", "window_spill", CallFrameInfo::Keep; "window_spill Xtensa using ESP32-S3 and rustc 1.98.0")]
    #[test_case("esp32s3_1.86.0", "full_unwind", CallFrameInfo::Keep; "full_unwind Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "panic_in_call_chain", CallFrameInfo::Keep; "panic_in_call_chain Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "exception_in_call_chain", CallFrameInfo::Keep; "exception_in_call_chain Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "interrupt_in_call_chain", CallFrameInfo::Keep; "interrupt_in_call_chain Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "async_task", CallFrameInfo::Keep; "async_task Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "semihosting_exit", CallFrameInfo::Keep; "semihosting_exit Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "semihosting_exit_extended", CallFrameInfo::Keep; "semihosting_exit_extended Xtensa using ESP32-S3 and rustc 1.86.0")]
    #[test_case("esp32s3_1.86.0", "window_spill", CallFrameInfo::Keep; "window_spill Xtensa using ESP32-S3 and rustc 1.86.0")]
    fn firmware_unwind(firmware: &str, case: &str, call_frame_info: CallFrameInfo) {
        let elf_file = format!("debug-unwind-tests/{firmware}/firmware.elf");
        let debug_info = match call_frame_info {
            CallFrameInfo::Keep => load_test_elf_as_debug_info(&elf_file),
            CallFrameInfo::Remove => {
                DebugInfo::from_raw(&elf_without_debug_frame(&elf_file)).unwrap()
            }
        };
        unwind_snapshot(
            debug_info,
            &get_path_for_test_files(&format!("debug-unwind-tests/{firmware}/{case}.coredump")),
            &format!("{firmware}_{case}"),
        );
    }

    /// The data of `elf_file` with the `.debug_frame` section renamed, so that [`DebugInfo`] finds
    /// no call frame information.
    fn elf_without_debug_frame(elf_file: &str) -> Vec<u8> {
        let mut data = std::fs::read(get_path_for_test_files(elf_file)).unwrap();
        let name = b".debug_frame\0";
        let mut matches = data
            .windows(name.len())
            .enumerate()
            .filter(|(_, window)| *window == name)
            .map(|(position, _)| position);
        let position = matches.next().expect("no .debug_frame section name");
        assert!(matches.next().is_none(), "more than one .debug_frame name");
        data[position + 1] = b'x';
        data
    }

    /// Unwinds the coredump at `coredump_path` with `debug_info`, and compares the stack frames with
    /// the snapshot `snapshot_name`.
    fn unwind_snapshot(debug_info: DebugInfo, coredump_path: &Path, snapshot_name: &str) {
        let mut adapter = CoreDump::load(coredump_path).unwrap();

        let initial_registers = DebugRegisters::from_coredump(&adapter);
        let exception_handler = exception_handler_for_core(adapter.core_type());
        let instruction_set = adapter.instruction_set();

        let mut stack_frames = debug_info
            .unwind(
                &mut adapter,
                initial_registers,
                exception_handler.as_ref(),
                Some(instruction_set),
                1000,
            )
            .unwrap();

        // Expand and validate the static and local variables for each stack frame.
        for i in 0..stack_frames.len() {
            let caller_registers = stack_frames.get(i + 1).map(|frame| frame.registers.clone());
            let caller_frame_base = stack_frames.get(i + 1).and_then(|frame| frame.frame_base);
            let caller_cfa = stack_frames
                .get(i + 1)
                .and_then(|frame| frame.canonical_frame_address);
            let caller = caller_registers.as_ref().map(|registers| StackFrameInfo {
                registers,
                frame_base: caller_frame_base,
                canonical_frame_address: caller_cfa,
                caller: None,
            });

            let frame = &mut stack_frames[i];
            let mut variable_caches = Vec::new();
            if let Some(local_variables) = &mut frame.local_variables {
                variable_caches.push(local_variables);
            }
            for variable_cache in variable_caches {
                // Cache the deferred top level children of the of the cache.
                variable_cache.recurse_deferred_variables(
                    &debug_info,
                    &mut adapter,
                    MAX_VARIABLE_DEPTH,
                    &StackFrameInfo {
                        registers: &frame.registers,
                        frame_base: frame.frame_base,
                        canonical_frame_address: frame.canonical_frame_address,
                        caller: caller.as_ref(),
                    },
                );
            }
        }

        // Using YAML output because it is easier to read than the default snapshot output,
        // and also because they provide better diffs.
        insta::assert_yaml_snapshot!(snapshot_name, stack_frames);
    }

    #[test]
    fn a_cyclic_pointer_in_a_wrapper_type_has_a_value() {
        // The executor's run queue head, null in the capture, becomes an `AtomicPtr` to the task.
        // The task's `executor` field points back at the executor.
        const RUN_QUEUE_HEAD: u64 = 0x4086_D9B8;
        const TASK_HEADER: u32 = 0x4080_10A8;

        let debug_info =
            load_test_elf_as_debug_info("debug-unwind-tests/esp32c6_1.86.0/firmware.elf");
        let mut adapter = CoreDump::load(&get_path_for_test_files(
            "debug-unwind-tests/esp32c6_1.86.0/async_task.coredump",
        ))
        .unwrap();
        let (range, data) = adapter
            .data
            .iter_mut()
            .find(|(range, _)| range.contains(&RUN_QUEUE_HEAD))
            .unwrap();
        let offset = (RUN_QUEUE_HEAD - range.start) as usize;
        data[offset..offset + 4].copy_from_slice(&TASK_HEADER.to_le_bytes());

        let initial_registers = DebugRegisters::from_coredump(&adapter);
        let exception_handler = exception_handler_for_core(adapter.core_type());
        let instruction_set = adapter.instruction_set();
        let mut stack_frames = debug_info
            .unwind(
                &mut adapter,
                initial_registers,
                exception_handler.as_ref(),
                Some(instruction_set),
                1000,
            )
            .unwrap();

        let pointer = format!("*mut TaskHeader @ {TASK_HEADER:#010X}");
        let mut saw_head = false;
        for frame in &mut stack_frames {
            let Some(local_variables) = &mut frame.local_variables else {
                continue;
            };
            local_variables.recurse_deferred_variables(
                &debug_info,
                &mut adapter,
                MAX_VARIABLE_DEPTH,
                &StackFrameInfo {
                    registers: &frame.registers,
                    frame_base: frame.frame_base,
                    canonical_frame_address: frame.canonical_frame_address,
                    caller: None,
                },
            );
            let root = local_variables.root_variable().variable_key;
            saw_head |= has_value(local_variables, root, &pointer);
        }
        assert!(saw_head);
    }

    fn has_value(cache: &VariableCache, key: ObjectRef, value: &str) -> bool {
        cache.get_children(key).any(|child| {
            child.to_string(cache) == value || has_value(cache, child.variable_key, value)
        })
    }

    /// Expand every variable below `key` except a device register, and report how many device
    /// registers the walk left unexpanded.
    fn expand_around_registers(
        cache: &mut VariableCache,
        debug_info: &DebugInfo,
        memory: &mut dyn MemoryInterface,
        frame_info: &StackFrameInfo<'_>,
        key: ObjectRef,
        depth: usize,
    ) -> usize {
        let Some(mut variable) = cache.get_variable_by_key(key) else {
            return 0;
        };

        if variable.type_name.ident() == Some("VolatileCell") {
            // A read of the register flattens the wrapper away and replaces the value, so a
            // deferred node is the proof that the walk left the register alone.
            assert!(
                variable.variable_node_type.is_deferred(),
                "{:?} holds a device register, so the walk must not read it, but it read {:?}",
                variable.name,
                variable.value
            );
            return 1;
        }

        if depth == 0 {
            return 0;
        }

        if debug_info
            .cache_deferred_variables(cache, memory, &mut variable, frame_info)
            .is_err()
        {
            return 0;
        }

        let children: Vec<_> = cache.get_children(key).map(|c| c.variable_key).collect();
        children
            .into_iter()
            .map(|child| {
                expand_around_registers(cache, debug_info, memory, frame_info, child, depth - 1)
            })
            .sum()
    }

    #[test]
    fn a_device_register_does_not_expand_without_a_request() {
        let debug_info =
            load_test_elf_as_debug_info("debug-unwind-tests/esp32s3_1.98.0/firmware.elf");
        let coredump_path = get_path_for_test_files(
            "debug-unwind-tests/esp32s3_1.98.0/interrupt_in_call_chain.coredump",
        );
        let mut adapter = CoreDump::load(&coredump_path).unwrap();

        let initial_registers = DebugRegisters::from_coredump(&adapter);
        let exception_handler = exception_handler_for_core(adapter.core_type());
        let instruction_set = adapter.instruction_set();

        let mut stack_frames = debug_info
            .unwind(
                &mut adapter,
                initial_registers,
                exception_handler.as_ref(),
                Some(instruction_set),
                1000,
            )
            .unwrap();

        let mut registers = 0;
        for frame in &mut stack_frames {
            let frame_info = StackFrameInfo {
                registers: &frame.registers,
                frame_base: frame.frame_base,
                canonical_frame_address: frame.canonical_frame_address,
                caller: None,
            };
            let Some(cache) = &mut frame.local_variables else {
                continue;
            };
            let root = cache.root_variable().variable_key;
            registers += expand_around_registers(
                cache,
                &debug_info,
                &mut adapter,
                &frame_info,
                root,
                MAX_VARIABLE_DEPTH,
            );
        }

        assert!(registers > 0, "the test found no device register to check");
    }

    #[test_case("rp2040_nightly-2024-04-23/firmware.elf", "rp2040_nightly-2024-04-23/full_unwind.coredump", "rp2040_nightly-2024-04-23_full_unwind"; "Armv6-m using RP2040")]
    #[test_case("nrf52833_nightly-2024-04-23/firmware.elf", "nrf52833_nightly-2024-04-23/full_unwind.coredump", "nrf52833_nightly-2024-04-23_full_unwind"; "Armv7-m using nRF52833")]
    #[test_case("atsamd51p19a.elf", "atsamd51p19a.coredump", "atsamd51p19a"; "Armv7-em from C source code")]
    #[test_case("esp32c3_1.98.0/firmware.elf", "esp32c3_1.98.0/full_unwind.coredump", "esp32c3_1.98.0_full_unwind"; "RISC-V using ESP32-C3")]
    #[test_case("esp32c6_1.98.0/firmware.elf", "esp32c6_1.98.0/full_unwind.coredump", "esp32c6_1.98.0_full_unwind"; "RISC-V using ESP32-C6")]
    #[test_case("esp32s3_1.98.0/firmware.elf", "esp32s3_1.98.0/full_unwind.coredump", "esp32s3_1.98.0_full_unwind"; "Xtensa using ESP32-S3")]
    fn static_variables(elf_file: &str, coredump_file: &str, name: &str) {
        let debug_info = load_test_elf_as_debug_info(&format!("debug-unwind-tests/{elf_file}"));

        let coredump_path = get_path_for_test_files(&format!("debug-unwind-tests/{coredump_file}"));
        let mut adapter = CoreDump::load(&coredump_path).unwrap();

        let initial_registers = DebugRegisters::from_coredump(&adapter);

        let snapshot_name = format!("{name}_static_variables");

        let mut static_variables = debug_info.create_static_scope_cache();

        static_variables.recurse_deferred_variables(
            &debug_info,
            &mut adapter,
            MAX_VARIABLE_DEPTH,
            &StackFrameInfo {
                registers: &initial_registers,
                frame_base: None,
                canonical_frame_address: None,
                caller: None,
            },
        );
        // Using YAML output because it is easier to read than the default snapshot output,
        // and also because they provide better diffs.
        insta::assert_yaml_snapshot!(snapshot_name, static_variables);
    }

    fn coredump_path(base: String) -> PathBuf {
        let possible_coredump_paths = [
            get_path_for_test_files(format!("{base}.coredump").as_str()),
            get_path_for_test_files(format!("{base}_coredump.elf").as_str()),
        ];

        possible_coredump_paths
            .iter()
            .find(|path| path.exists())
            .unwrap_or_else(|| {
                panic!(
                    "No coredump found for chip {base}. Expected one of: {possible_coredump_paths:?}"
                )
            })
            .clone()
    }

    #[test_case("/home/user/src/main.rs", true; "identical absolute path")]
    #[test_case("/home/user/./other/../src/main.rs", true; "unnormalized absolute path")]
    #[test_case("main.rs", true; "file name only")]
    #[test_case("src/main.rs", true; "partial sub path")]
    #[test_case("./src/main.rs", true; "unnormalized partial sub path")]
    #[test_case("ain.rs", false; "suffix that does not start at a component boundary")]
    #[test_case("/src/main.rs", false; "absolute path that is only a suffix")]
    #[test_case("src/lib.rs", false; "different file name")]
    #[test_case("/home/user/src", false; "prefix of the full path")]
    #[test_case("/home/other/src/main.rs", false; "different absolute path")]
    fn path_matches_unix(partial_path: &str, expected: bool) {
        let full_path = TypedPath::unix("/home/user/src/main.rs");

        assert_eq!(
            path_matches(full_path, TypedPath::unix(partial_path)),
            expected
        );
    }

    #[test_case(r"C:\Users\me\src\main.rs", true; "identical absolute path")]
    #[test_case(r"c:\users\me\SRC\Main.rs", true; "absolute path with different case")]
    #[test_case(r"src\main.rs", true; "partial sub path")]
    #[test_case(r"Main.rs", true; "file name with different case")]
    #[test_case(r"C:\Users\me\src\lib.rs", false; "different file name")]
    fn path_matches_windows(partial_path: &str, expected: bool) {
        let full_path = TypedPath::windows(r"C:\Users\me\src\main.rs");

        assert_eq!(
            path_matches(full_path, TypedPath::windows(partial_path)),
            expected
        );
    }

    /// DWARF info that a Windows compiler emitted can be inspected on a Unix host, and the other
    /// way around.
    #[test_case(TypedPath::windows(r"C:\Users\me\src\main.rs"), TypedPath::unix("src/main.rs"), true; "unix partial path against windows full path")]
    #[test_case(TypedPath::windows(r"C:\Users\me\src\main.rs"), TypedPath::unix("SRC/Main.rs"), true; "unix partial path with different case")]
    #[test_case(TypedPath::unix("/home/user/src/main.rs"), TypedPath::windows(r"src\main.rs"), true; "windows partial path against unix full path")]
    #[test_case(TypedPath::windows(r"C:\Users\me\src\main.rs"), TypedPath::unix("src/lib.rs"), false; "unix partial path with different file name")]
    fn path_matches_mixed_flavours(full_path: TypedPath, partial_path: TypedPath, expected: bool) {
        assert_eq!(path_matches(full_path, partial_path), expected);
    }

    fn elf_with_sections(sections: &[(&str, &[u8])]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut name_offsets = Vec::with_capacity(sections.len() + 1);
        for (name, _) in sections {
            name_offsets.push(shstrtab.len() as u32);
            shstrtab.extend_from_slice(name.as_bytes());
            shstrtab.push(0);
        }
        let shstr_name = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");

        let mut data = vec![0u8; 52];
        data[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        data[4] = 1; // ELFCLASS32
        data[5] = 1; // ELFDATA2LSB
        data[6] = 1; // EV_CURRENT
        data[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        data[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        data[20..24].copy_from_slice(&1u32.to_le_bytes());
        data[40..42].copy_from_slice(&52u16.to_le_bytes()); // e_ehsize
        data[46..48].copy_from_slice(&40u16.to_le_bytes()); // e_shentsize
        let shnum = (sections.len() + 2) as u16;
        data[48..50].copy_from_slice(&shnum.to_le_bytes());
        data[50..52].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx = 1

        let mut headers = vec![[0u8; 40]; shnum as usize];
        let mut push_section = |idx: usize, name_off: u32, sh_type: u32, bytes: &[u8]| {
            let offset = data.len() as u32;
            data.extend_from_slice(bytes);
            let h = &mut headers[idx];
            h[0..4].copy_from_slice(&name_off.to_le_bytes());
            h[4..8].copy_from_slice(&sh_type.to_le_bytes());
            h[16..20].copy_from_slice(&offset.to_le_bytes());
            h[20..24].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        };
        push_section(1, shstr_name, 3, &shstrtab);
        for (i, (_, bytes)) in sections.iter().enumerate() {
            push_section(i + 2, name_offsets[i], 1, bytes);
        }

        let shoff = data.len() as u32;
        data[32..36].copy_from_slice(&shoff.to_le_bytes());
        for h in headers {
            data.extend_from_slice(&h);
        }
        data
    }

    #[test]
    fn cpp_class_static_variable_expands_members_and_reads_bool() {
        let abbrev: &[u8] = &[
            1, 0x11, 1, 0x13, 0x05, 0, 0, // CU: DW_AT_language (data2)
            2, 0x24, 0, 0x03, 0x08, 0x3e, 0x0b, 0x0b, 0x0b, 0,
            0, // base_type: name, encoding, byte_size
            3, 0x02, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // class_type: name, byte_size
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0,
            0, // member: name, type(ref4), loc(data1)
            5, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0,
            0, // variable: name, type(ref4), loc(exprloc)
            0,
        ];

        let mut info = vec![0u8; 11]; // placeholder for CU header
        info[4..6].copy_from_slice(&4u16.to_le_bytes()); // DWARF 4
        info[10] = 4; // address_size
        info.push(1);
        info.extend_from_slice(&0x001au16.to_le_bytes()); // DW_LANG_C_plus_plus_14

        let bool_off = info.len() as u32;
        info.push(2);
        info.extend_from_slice(b"bool\0");
        info.extend_from_slice(&[0x02, 1]); // DW_ATE_boolean, size 1

        let uint_off = info.len() as u32;
        info.push(2);
        info.extend_from_slice(b"unsigned int\0");
        info.extend_from_slice(&[0x07, 4]); // DW_ATE_unsigned, size 4

        let class_off = info.len() as u32;
        info.push(3);
        info.extend_from_slice(b"Sensor\0");
        info.push(8);
        info.push(4);
        info.extend_from_slice(b"ready\0");
        info.extend_from_slice(&bool_off.to_le_bytes());
        info.push(0);
        info.push(4);
        info.extend_from_slice(b"count\0");
        info.extend_from_slice(&uint_off.to_le_bytes());
        info.push(4);
        info.push(0); // end Sensor children

        info.push(5);
        info.extend_from_slice(b"g_sensor\0");
        info.extend_from_slice(&class_off.to_le_bytes());
        info.push(5); // exprloc length
        info.push(0x03); // DW_OP_addr
        info.extend_from_slice(&0x2000_0000u32.to_le_bytes());
        info.push(0); // end CU children

        let unit_len = (info.len() - 4) as u32;
        info[0..4].copy_from_slice(&unit_len.to_le_bytes());

        let elf = elf_with_sections(&[(".debug_abbrev", abbrev), (".debug_info", &info)]);
        let debug_info = DebugInfo::from_raw(&elf).unwrap();

        let mut memory = MockMemory::new();
        memory.add_range(0x2000_0000, vec![1, 0, 0, 0, 42, 0, 0, 0]);
        let frame_info = StackFrameInfo {
            registers: &DebugRegisters::default(),
            frame_base: None,
            canonical_frame_address: None,
            caller: None,
        };

        let mut cache = debug_info.create_static_scope_cache();
        let mut root = cache.root_variable().clone();
        debug_info
            .cache_deferred_variables(&mut cache, &mut memory, &mut root, &frame_info)
            .unwrap();

        let mut sensor = cache
            .get_variable_by_name(&crate::VariableName::Named("g_sensor".to_string()))
            .expect("g_sensor variable");
        assert_eq!(sensor.type_name(), "Sensor");

        debug_info
            .cache_deferred_variables(&mut cache, &mut memory, &mut sensor, &frame_info)
            .unwrap();
        let mut children = cache.get_children(sensor.variable_key);
        let ready = children
            .clone()
            .find(|v| v.name == crate::VariableName::Named("ready".to_string()))
            .expect("ready member");
        let count = children
            .find(|v| v.name == crate::VariableName::Named("count".to_string()))
            .expect("count member");
        assert_eq!(ready.to_string(&cache), "1");
        assert_eq!(count.to_string(&cache), "42");
    }

    #[test]
    fn const_qualified_pointer_displays_target_address_and_dereferences() {
        let abbrev: &[u8] = &[
            1, 0x11, 1, 0x13, 0x05, 0, 0, // CU: DW_AT_language (data2)
            2, 0x24, 0, 0x03, 0x08, 0x3e, 0x0b, 0x0b, 0x0b, 0,
            0, // base_type: name, encoding, byte_size
            3, 0x02, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // class_type: name, byte_size
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0,
            0, // member: name, type(ref4), loc(data1)
            5, 0x0f, 0, 0x0b, 0x0b, 0x49, 0x13, 0, 0, // pointer_type: byte_size, type(ref4)
            6, 0x26, 0, 0x49, 0x13, 0, 0, // const_type: type(ref4)
            7, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x02, 0x18, 0,
            0, // variable: name, type(ref4), loc(exprloc)
            0,
        ];

        let mut info = vec![0u8; 11]; // placeholder for CU header
        info[4..6].copy_from_slice(&4u16.to_le_bytes()); // DWARF 4
        info[10] = 4; // address_size
        info.push(1);
        info.extend_from_slice(&0x001au16.to_le_bytes()); // DW_LANG_C_plus_plus_14

        let bool_off = info.len() as u32;
        info.push(2);
        info.extend_from_slice(b"bool\0");
        info.extend_from_slice(&[0x02, 1]); // DW_ATE_boolean, size 1

        let class_off = info.len() as u32;
        info.push(3);
        info.extend_from_slice(b"Sensor\0");
        info.push(4);
        info.push(4);
        info.extend_from_slice(b"ready\0");
        info.extend_from_slice(&bool_off.to_le_bytes());
        info.push(0);
        info.push(0); // end Sensor children

        let ptr_off = info.len() as u32;
        info.push(5);
        info.push(4); // byte_size
        info.extend_from_slice(&class_off.to_le_bytes());

        let const_ptr_off = info.len() as u32;
        info.push(6);
        info.extend_from_slice(&ptr_off.to_le_bytes());

        info.push(7); // static variable "p_sensor" of type Sensor * const
        info.extend_from_slice(b"p_sensor\0");
        info.extend_from_slice(&const_ptr_off.to_le_bytes());
        info.push(5); // exprloc length
        info.push(0x03); // DW_OP_addr
        info.extend_from_slice(&0x2000_0000u32.to_le_bytes());
        info.push(0); // end CU children

        let unit_len = (info.len() - 4) as u32;
        info[0..4].copy_from_slice(&unit_len.to_le_bytes());

        let elf = elf_with_sections(&[(".debug_abbrev", abbrev), (".debug_info", &info)]);
        let debug_info = DebugInfo::from_raw(&elf).unwrap();

        let mut memory = MockMemory::new();
        memory.add_range(0x2000_0000, vec![0x00, 0x01, 0x00, 0x20]);
        memory.add_range(0x2000_0100, vec![1, 0, 0, 0]);
        let frame_info = StackFrameInfo {
            registers: &DebugRegisters::default(),
            frame_base: None,
            canonical_frame_address: None,
            caller: None,
        };

        let mut cache = debug_info.create_static_scope_cache();
        let mut root = cache.root_variable().clone();
        debug_info
            .cache_deferred_variables(&mut cache, &mut memory, &mut root, &frame_info)
            .unwrap();

        let mut p_sensor = cache
            .get_variable_by_name(&crate::VariableName::Named("p_sensor".to_string()))
            .expect("p_sensor variable");
        assert!(
            p_sensor.to_string(&cache).contains("0x20000100"),
            "unexpected pointer value: {}",
            p_sensor.to_string(&cache)
        );
        debug_info
            .cache_deferred_variables(&mut cache, &mut memory, &mut p_sensor, &frame_info)
            .unwrap();

        let ready = cache
            .get_children(p_sensor.variable_key)
            .find(|v| v.name == crate::VariableName::Named("ready".to_string()))
            .expect("ready member");
        assert_eq!(ready.to_string(&cache), "1");
    }

    #[test]
    fn cpp_method_preserves_artificial_this_pointer_and_hides_other_artificials() {
        let abbrev: &[u8] = &[
            1, 0x11, 1, 0x13, 0x05, 0, 0, // CU: DW_AT_language (data2)
            2, 0x24, 0, 0x03, 0x08, 0x3e, 0x0b, 0x0b, 0x0b, 0,
            0, // base_type: name, encoding, byte_size
            3, 0x02, 1, 0x03, 0x08, 0x0b, 0x0b, 0, 0, // class_type: name, byte_size
            4, 0x0d, 0, 0x03, 0x08, 0x49, 0x13, 0x38, 0x0b, 0,
            0, // member: name, type(ref4), loc(data1)
            5, 0x0f, 0, 0x0b, 0x0b, 0x49, 0x13, 0, 0, // pointer_type: byte_size, type(ref4)
            6, 0x26, 0, 0x49, 0x13, 0, 0, // const_type: type(ref4)
            7, 0x2e, 1, 0x03, 0x08, 0x11, 0x01, 0x12, 0x06, 0,
            0, // subprogram: name, low_pc(addr), high_pc(data4)
            8, 0x05, 0, 0x03, 0x08, 0x49, 0x13, 0x34, 0x19, 0x02, 0x18, 0,
            0, // formal_parameter: name, type(ref4), artificial(flag_present), loc(exprloc)
            9, 0x34, 0, 0x03, 0x08, 0x49, 0x13, 0x34, 0x19, 0x02, 0x18, 0,
            0, // variable: name, type(ref4), artificial(flag_present), loc(exprloc)
            0,
        ];

        let mut info = vec![0u8; 11]; // placeholder for CU header
        info[4..6].copy_from_slice(&4u16.to_le_bytes()); // DWARF 4
        info[10] = 4; // address_size
        info.push(1);
        info.extend_from_slice(&0x001au16.to_le_bytes()); // DW_LANG_C_plus_plus_14

        let bool_off = info.len() as u32;
        info.push(2);
        info.extend_from_slice(b"bool\0");
        info.extend_from_slice(&[0x02, 1]); // DW_ATE_boolean, size 1

        let class_off = info.len() as u32;
        info.push(3);
        info.extend_from_slice(b"Sensor\0");
        info.push(4);
        info.push(4);
        info.extend_from_slice(b"ready\0");
        info.extend_from_slice(&bool_off.to_le_bytes());
        info.push(0);
        info.push(0); // end Sensor children

        let ptr_off = info.len() as u32;
        info.push(5);
        info.push(4); // byte_size
        info.extend_from_slice(&class_off.to_le_bytes());

        let const_ptr_off = info.len() as u32;
        info.push(6);
        info.extend_from_slice(&ptr_off.to_le_bytes());

        info.push(7); // subprogram "poll"
        info.extend_from_slice(b"poll\0");
        info.extend_from_slice(&0x0800_1000u32.to_le_bytes());
        info.extend_from_slice(&0x20u32.to_le_bytes());

        info.push(8); // artificial formal_parameter "this"
        info.extend_from_slice(b"this\0");
        info.extend_from_slice(&const_ptr_off.to_le_bytes());
        info.push(5); // exprloc length
        info.push(0x03); // DW_OP_addr
        info.extend_from_slice(&0x2000_0000u32.to_le_bytes());

        info.push(9); // artificial local "__for_range" should remain hidden
        info.extend_from_slice(b"__for_range\0");
        info.extend_from_slice(&bool_off.to_le_bytes());
        info.push(5);
        info.push(0x03); // DW_OP_addr
        info.extend_from_slice(&0x2000_0004u32.to_le_bytes());

        info.push(0); // end subprogram children
        info.push(0); // end CU children

        let unit_len = (info.len() - 4) as u32;
        info[0..4].copy_from_slice(&unit_len.to_le_bytes());

        let elf = elf_with_sections(&[(".debug_abbrev", abbrev), (".debug_info", &info)]);
        let debug_info = DebugInfo::from_raw(&elf).unwrap();

        let mut memory = MockMemory::new();
        memory.add_range(0x2000_0000, vec![0x00, 0x01, 0x00, 0x20, 1, 0, 0, 0]);
        memory.add_range(0x2000_0100, vec![1, 0, 0, 0]);
        let frame_info = StackFrameInfo {
            registers: &DebugRegisters::default(),
            frame_base: None,
            canonical_frame_address: None,
            caller: None,
        };

        let (unit_info, funcs) = debug_info.get_function_dies(0x0800_1004).unwrap();
        let mut cache = debug_info
            .create_function_scope_cache(&funcs[0], unit_info)
            .unwrap();
        let mut root = cache.root_variable().clone();
        debug_info
            .cache_deferred_variables(&mut cache, &mut memory, &mut root, &frame_info)
            .unwrap();

        assert!(
            cache
                .get_variable_by_name(&crate::VariableName::Named("__for_range".to_string()))
                .is_none(),
            "non-this artificial local should stay hidden"
        );

        let mut this_var = cache
            .get_variable_by_name(&crate::VariableName::Named("this".to_string()))
            .expect("this parameter");
        assert!(
            this_var.to_string(&cache).contains("0x20000100"),
            "unexpected this value: {}",
            this_var.to_string(&cache)
        );
        debug_info
            .cache_deferred_variables(&mut cache, &mut memory, &mut this_var, &frame_info)
            .unwrap();

        let ready = cache
            .get_children(this_var.variable_key)
            .find(|v| v.name == crate::VariableName::Named("ready".to_string()))
            .expect("ready member");
        assert_eq!(ready.to_string(&cache), "1");
    }
}
