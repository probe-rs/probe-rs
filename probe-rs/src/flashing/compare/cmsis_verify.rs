//! Compare backend that uses the CMSIS `Verify` function of the flash algorithm.

use super::blank_check::compare_after_blank_check;
use super::{CompareContext, CompareCost, CompareOutcome, FlashCompare, SectorCheck};
use crate::config::NvmRegion;
use crate::flashing::{ActiveFlasher, FlashError, Verify};

/// Sends the expected content of each sector to the CMSIS `Verify` function.
#[derive(Debug)]
pub(crate) struct CmsisVerifyCompare;

impl CmsisVerifyCompare {
    fn compare_check(
        active: &mut ActiveFlasher<'_, '_, Verify>,
        ranges: &[(u64, Vec<u8>)],
    ) -> Result<CompareOutcome, FlashError> {
        for (address, data) in ranges {
            if !active.cmsis_verify(*address, data)? {
                return Ok(CompareOutcome::Mismatch);
            }
        }

        Ok(CompareOutcome::Match)
    }
}

impl FlashCompare for CmsisVerifyCompare {
    fn name(&self) -> &str {
        "CMSIS Verify"
    }

    fn cost(&self) -> CompareCost {
        CompareCost::Costly
    }

    fn compare(
        &self,
        context: &mut CompareContext<'_>,
        _region: &NvmRegion,
        checks: &mut [SectorCheck<'_>],
    ) -> Result<(), FlashError> {
        let mut active = context.algorithm()?;
        for check in checks {
            let ranges = check.contiguous_ranges();
            let outcome = compare_after_blank_check(&mut active, check, |active| {
                Self::compare_check(active, &ranges)
            })?;

            // Some `Verify` functions compare whole words, and report a false mismatch in a range
            // that starts or ends inside a word. The next method checks such a sector.
            let aligned = ranges
                .iter()
                .all(|(address, data)| is_word_aligned(*address, data.len()));
            if outcome == CompareOutcome::Mismatch && !aligned {
                continue;
            }
            check.set_outcome(outcome);
        }

        Ok(())
    }
}

/// Returns `true` if a range of `len` bytes at `address` starts and ends on a word boundary.
fn is_word_aligned(address: u64, len: usize) -> bool {
    address.is_multiple_of(4) && len.is_multiple_of(4)
}
