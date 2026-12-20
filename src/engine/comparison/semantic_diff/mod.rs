//! Typed comparison detail shared by editor and agent transports.
//!
//! Producers compare domain values; locations and parser IDs only identify
//! occurrences. Legacy rows retain their original JSON pointers.

mod budget;
pub(super) mod comments;
pub mod equations;
mod expression_values;
mod families;
mod fields;
pub(crate) mod occurrences;
mod priors;
mod schema;
mod source;
mod surfaces;
#[cfg(test)]
mod tests;

pub use budget::{alignment_availability, enforce_output_budget};
pub use schema::*;
pub(super) use source::align_lines;
pub use source::{
    CaptureBoundary, CapturedSourceInput, SourceFilePair, SourceIdentityProof, SourceInputError,
    populate_captured_sources,
};

use crate::engine::comparison::ModelDiff;
use equations::EquationSide;

pub(super) fn populate(
    left: &EquationSide<'_>,
    right: &EquationSide<'_>,
    symbols: &[super::SymbolTable<'_>; 2],
    diff: &mut ModelDiff,
    compare_model_macro_records: bool,
) {
    let (before, after) = (left.model, right.model);
    fields::populate(symbols, diff);
    equations::populate_captured(left, right, diff);
    let mut claims = occurrences::TokenClaims::with_expression_budget(
        diff.semantic.budgets.serialized_output_bytes,
    );
    let pairs = occurrences::ParentPairs::new(before, after);
    surfaces::populate(left, right, &pairs, symbols, diff, &mut claims);
    priors::populate(&pairs, diff, &mut claims);
    families::populate(
        &pairs,
        symbols,
        diff,
        &mut claims,
        compare_model_macro_records,
    );
    surfaces::populate_commands(&pairs, diff, &claims);
    occurrences::populate_context(&pairs, diff);
}
