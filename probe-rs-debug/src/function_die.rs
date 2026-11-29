use gimli::{Dwarf, UnitOffset};
use std::ops::Range;

use crate::{GimliReader, MemoryInterface, stack_frame::StackFrameInfo};

use super::{
    ColumnType, DebugError, DebugInfo, SourceLocation, VariableLocation, debug_info, extract_file,
    unit_info::{ExpressionResult, UnitInfo},
};

pub(crate) type Die = gimli::DebuggingInformationEntry<debug_info::GimliReader, usize>;

/// Reference to a DIE for a function
#[derive(Clone)]
pub(crate) struct FunctionDie<'data> {
    /// A reference to the compilation unit this function belongs to.
    pub(crate) unit_info: &'data UnitInfo,
    /// The DIE (Debugging Information Entry) for the function.
    pub(crate) function_die: Die,
    /// The optional specification DIE for the function, if it has one, paired with the
    /// compilation unit it belongs to.
    /// - For regular functions, this applies to the `function_die`.
    /// - For inlined functions, this applies to the `abstract_die`.
    ///
    /// The specification DIE will contain separately declared attributes,
    /// e.g. for the function name.
    /// See DWARF spec, 2.13.2.
    ///
    /// The unit can differ from `unit_info`, because the abstract origin of an inlined
    /// function may live in another compilation unit (cross-unit `DW_FORM_ref_addr`).
    pub(crate) specification_die: Option<(&'data UnitInfo, Die)>,
    /// Only present for inlined functions, where this is a reference
    /// to the declaration of the function, paired with the compilation unit it belongs to.
    ///
    /// The unit can differ from `unit_info` (cross-unit `DW_FORM_ref_addr`).
    pub(crate) abstract_die: Option<(&'data UnitInfo, Die)>,
    /// The address ranges for which this function is valid.
    pub(crate) ranges: Vec<Range<u64>>,
}

impl<'a> FunctionDie<'a> {
    pub(crate) fn function_ranges(
        function_die: &Die,
        unit_info: &UnitInfo,
        dwarf: &Dwarf<GimliReader>,
    ) -> Result<Option<Vec<Range<u64>>>, DebugError> {
        let (gimli::DW_TAG_subprogram | gimli::DW_TAG_inlined_subroutine) = function_die.tag()
        else {
            // We only need DIEs for functions, so we can ignore all other DIEs.
            return Ok(None);
        };

        // Validate the function DIE ranges, and confirm this DIE applies to the requested address.
        let mut gimli_ranges = dwarf.die_ranges(&unit_info.unit, function_die)?;
        let mut die_ranges = Vec::new();
        while let Ok(Some(gimli_range)) = gimli_ranges.next() {
            if gimli_range.begin == 0 {
                // TODO: The DW_AT_subprograms with low_pc == 0 cause overlapping ranges with other 'valid' function dies, and obscures the correct function die.
                // We need to understand what those mean, and how to handle them correctly.
                return Ok(None);
            }
            die_ranges.push(gimli_range.begin..gimli_range.end);
        }

        Ok(Some(die_ranges))
    }

    /// Create a new function DIE reference.
    /// We only return DIE's that are functions, with valid address ranges that represent machine code
    /// relevant to the address/program counter specified.
    /// Other DIE's will return None, and should be ignored.
    pub(crate) fn new(
        function_die: Die,
        unit_info: &'a UnitInfo,
        debug_info: &'a DebugInfo,
        address: u64,
    ) -> Result<Option<Self>, DebugError> {
        let is_inlined_function = match function_die.tag() {
            gimli::DW_TAG_subprogram => false,
            gimli::DW_TAG_inlined_subroutine => true,
            _ => {
                // We only need DIEs for functions, so we can ignore all other DIEs.
                return Ok(None);
            }
        };

        let Some(die_ranges) = Self::function_ranges(&function_die, unit_info, &debug_info.dwarf)?
        else {
            return Ok(None);
        };
        if !die_ranges.iter().any(|range| range.contains(&address)) {
            return Ok(None);
        }

        let specification_die;

        // For inlined functions, we also need to find the abstract origin.
        let abstract_die = if is_inlined_function {
            let Some((abstract_unit, abstract_die)) = debug_info
                .resolve_die_reference_with_unit_info(
                    gimli::DW_AT_abstract_origin,
                    &function_die,
                    unit_info,
                )
            else {
                tracing::debug!("No abstract origin found for inlined function");
                return Ok(None);
            };
            // The abstract origin may reside in a different compilation unit, referenced via a
            // cross-unit `DW_FORM_ref_addr`. Its `DW_AT_specification`, however, is a
            // *unit-relative* reference, so it must be resolved against the abstract origin's
            // own unit. Resolving it against the concrete unit (`unit_info`) lands on an
            // unrelated DIE and yields garbage attributes (e.g. nonsensical inline call_line).
            specification_die = debug_info.resolve_die_reference_with_unit_info(
                gimli::DW_AT_specification,
                &abstract_die,
                abstract_unit,
            );
            Some((abstract_unit, abstract_die))
        } else {
            // The out-of-line copy of a function that is also inlined elsewhere names its abstract
            // instance with `DW_AT_abstract_origin`, and the specification hangs off that instead.
            specification_die = match debug_info.resolve_die_reference_with_unit_info(
                gimli::DW_AT_abstract_origin,
                &function_die,
                unit_info,
            ) {
                Some((origin_unit, origin_die)) => debug_info
                    .resolve_die_reference_with_unit_info(
                        gimli::DW_AT_specification,
                        &origin_die,
                        origin_unit,
                    )
                    .or(Some((origin_unit, origin_die))),
                None => debug_info.resolve_die_reference_with_unit_info(
                    gimli::DW_AT_specification,
                    &function_die,
                    unit_info,
                ),
            };
            None
        };

        Ok(Some(Self {
            unit_info,
            function_die,
            specification_die,
            abstract_die,
            ranges: die_ranges,
        }))
    }

    /// Test whether the given address is contained in the address ranges of this function.
    /// Use this, instead of checking for values between `low_pc()` and `high_pc()`, because
    /// the address ranges can be disjointed.
    pub(crate) fn range_contains(&self, address: u64) -> bool {
        self.ranges.iter().any(|range| range.contains(&address))
    }

    /// Returns the lowest valid address for which this function DIE is valid.
    /// Please use `range_contains()` to check whether an address is contained in the range.
    pub(crate) fn low_pc(&self) -> Option<u64> {
        self.ranges.first().map(|range| range.start)
    }

    /// Returns the highest valid address for which this function DIE is valid.
    /// Please use `range_contains()` to check whether an address is contained in the range.
    pub(crate) fn high_pc(&self) -> Option<u64> {
        self.ranges.last().map(|range| range.end)
    }

    /// Returns whether this is an inlined function DIE reference.
    pub(crate) fn is_inline(&self) -> bool {
        self.abstract_die.is_some()
    }

    /// Returns the function name described by the die.
    pub(crate) fn function_name(&self, debug_info: &'a super::DebugInfo) -> Option<String> {
        let Some((unit_info, fn_name_attr)) =
            self.attribute_with_unit(debug_info, gimli::DW_AT_name)
        else {
            tracing::debug!("DW_AT_name attribute not found, unable to retrieve function name");
            return None;
        };

        match debug_info
            .dwarf
            .attr_string(&unit_info.unit, fn_name_attr.value())
        {
            Ok(fn_name_raw) => {
                let function_name = String::from_utf8_lossy(&fn_name_raw);

                let language = crate::language::from_dwarf(self.unit_info.get_language());
                Some(language.format_function_name(function_name.as_ref(), self, debug_info))
            }
            Err(error) => {
                tracing::debug!("No value for DW_AT_name: {:?}", error);

                None
            }
        }
    }

    /// Get the call site of an inlined function.
    ///
    /// If this function is not inlined (`is_inline()` returns false),
    /// this function returns `None`.
    pub(crate) fn inline_call_location(
        &self,
        debug_info: &super::DebugInfo,
    ) -> Option<SourceLocation> {
        if !self.is_inline() {
            return None;
        }

        let file_name_attr = self.attribute(debug_info, gimli::DW_AT_call_file)?;

        let path = extract_file(debug_info, &self.unit_info.unit, file_name_attr.value())?;
        let line = self
            .attribute(debug_info, gimli::DW_AT_call_line)
            .and_then(|line| line.udata_value());

        let column =
            self.attribute(debug_info, gimli::DW_AT_call_column)
                .map(|column| match column.udata_value() {
                    None => ColumnType::LeftEdge,
                    Some(c) => ColumnType::Column(c),
                });

        let address = self.low_pc();

        Some(SourceLocation {
            line,
            column,
            path,
            address,
        })
    }

    /// Resolve an attribute by looking through both the specification and die, or abstract specification and die, entries.
    pub(crate) fn attribute(
        &self,
        debug_info: &'a super::DebugInfo,
        attribute_name: gimli::DwAt,
    ) -> Option<debug_info::GimliAttribute> {
        self.attribute_with_unit(debug_info, attribute_name)
            .map(|(_, attribute)| attribute)
    }

    /// Same as [`Self::attribute`], but also returns the compilation unit that the attribute
    /// belongs to. String and file indices can only be resolved against that unit.
    pub(crate) fn attribute_with_unit(
        &self,
        debug_info: &'a super::DebugInfo,
        attribute_name: gimli::DwAt,
    ) -> Option<(&'a UnitInfo, debug_info::GimliAttribute)> {
        if let Some((unit_info, specification_die)) = &self.specification_die
            && let Some(attribute) = specification_die.attr(attribute_name)
        {
            return Some((unit_info, attribute.clone()));
        }

        if let Some(attribute) = self.function_die.attr(attribute_name) {
            return Some((self.unit_info, attribute.clone()));
        }

        // For inlined function, the *abstract instance* has to be checked if we cannot find the
        // attribute on the *concrete instance*. The abstract instance my also be a reference to a specification.
        let (abstract_unit, abstract_die) = self.abstract_die.as_ref()?;

        if let Some((specification_unit, specification_die)) = debug_info
            .resolve_die_reference_with_unit_info(
                gimli::DW_AT_specification,
                abstract_die,
                abstract_unit,
            )
            && let Some(attribute) = specification_die.attr(attribute_name)
        {
            return Some((specification_unit, attribute.clone()));
        }

        Some((abstract_unit, abstract_die.attr(attribute_name)?.clone()))
    }

    /// Try to retrieve the frame base for this function
    pub fn frame_base(
        &self,
        debug_info: &super::DebugInfo,
        memory: &mut dyn MemoryInterface,
        frame_info: &StackFrameInfo,
    ) -> Result<Option<u64>, DebugError> {
        match self
            .unit_info
            .location_evaluator(debug_info, memory, frame_info)
            .extract_location(&self.function_die, &VariableLocation::Unknown, None)?
        {
            ExpressionResult::Location(VariableLocation::Address(address)) => Ok(Some(address)),
            ExpressionResult::Location(VariableLocation::RegisterValue(value)) => {
                Ok(value.try_into().ok())
            }
            _ => Ok(None),
        }
    }

    /// Returns the parent DIE offset of the function's declaration, together with the unit
    /// that offset is relative to.
    ///
    /// The declaration is the specification DIE if present (which may live in a different
    /// compilation unit than `unit_info`), otherwise the concrete function DIE.
    pub(crate) fn parent_offset(&self) -> Option<(&'a UnitInfo, UnitOffset)> {
        let (unit, offset) = match &self.specification_die {
            Some((unit, die)) => (*unit, die.offset()),
            None => (self.unit_info, self.function_die.offset()),
        };
        unit.parent_offset(offset).map(|parent| (unit, parent))
    }
}
