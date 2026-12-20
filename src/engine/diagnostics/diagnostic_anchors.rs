//! Display ranges derived only after diagnostic selection and suppression.
//! Full parser construct spans remain available to every analysis reader.

use crate::engine::diagnostics::Diagnostic;
use crate::engine::language::model::{Model, Statement};
use crate::engine::language::span::Span;

pub(crate) fn apply(
    model: &Model,
    diagnostics: &mut [Diagnostic],
    mut safely_mapped: impl FnMut(Span, &str) -> bool,
) {
    let mut ordered = (diagnostics.len() == 1).then_some(false);
    for diagnostic in diagnostics {
        if let Some((span, keyword)) = diagnostic.display_keyword {
            if written_keyword(model, span, keyword) && safely_mapped(span, keyword) {
                diagnostic.span = span;
            }
            continue;
        }
        let mut safe = |owner: &Statement| {
            written_keyword(model, owner.keyword_span, &owner.name)
                && safely_mapped(owner.keyword_span, &owner.name)
        };
        if let Some(owner) = summary_owner(model, diagnostic, &mut ordered, &mut safe) {
            diagnostic.span = owner.keyword_span;
        }
    }
}

fn summary_owner<'a>(
    model: &'a Model,
    diagnostic: &Diagnostic,
    ordered: &mut Option<bool>,
    safe: &mut impl FnMut(&Statement) -> bool,
) -> Option<&'a Statement> {
    let mut statements = model.statements.as_slice();
    let code = diagnostic.code.as_str();
    // Decide which summaries can move before searching the statement list.
    // Most diagnostics already identify their own exact token.
    let keywords: &[&str] = match code {
        "E188" | "W013" | "E208" => {
            return statements
                .iter()
                .find(|s| s.name == "model" && s.dimension.is_none() && safe(s));
        }
        "E026" | "E027" => {
            // The first written declaration's execution order identifies the
            // owner across includes and repeated macro spans.
            let declaration = model.deterministic_exogenous.first()?;
            let written = model.written_declarations.iter().find(|written| {
                written.written_kind == "varexo_det"
                    && written.declaration.parse_order == declaration.parse_order
            })?;
            return statements
                .iter()
                .find(|s| s.id == written.statement_id && s.name == "varexo_det" && safe(s));
        }
        "E171" => {
            let [block] = model.occbin_constraints_blocks.as_slice() else {
                return None;
            };
            return statements.iter().find(|s| {
                s.name == "occbin_constraints" && block.start == s.span.start && safe(s)
            });
        }
        "E192" | "W208" => {
            // Multiple checked dimensions can have the same written span.
            let dimension = diagnostic.model_dimension.as_deref()?;
            return statements.iter().find(|s| {
                s.name == "model" && s.dimension.as_deref() == Some(dimension) && safe(s)
            });
        }
        "I050" => &["model"],
        "W042" => &["steady_state_model"],
        "W052" | "E217" => &["initval"],
        "E218" => &["initval", "endval"],
        "E241" => &["histval"],
        "W092" | "E258" => &["varobs"],
        "E259" => &["varexobs"],
        "W203" => &["osr_params"],
        "E100" | "E104" => &["planner_objective"],
        "E203" => &["ramsey_constraints"],
        "E170" => &["occbin_constraints"],
        "E212" => &["estimated_params", "shocks"],
        "E254" => &["osr_params_bounds"],
        "E297" | "E298" | "E299" | "E300" => &["ramsey_model", "ramsey_policy"],
        "E356" | "E357" => &["svar_identification"],
        "E438" => &["pac_target_info"],
        "E474" => &["optim_weights"],
        "E322" => &["external_function"],
        "E338" => &["data"],
        "E341" => &["ms_estimation"],
        "E342" => &["conditional_forecast"],
        "E345" => &["markov_switching"],
        "E363" | "E365" => &["svar"],
        "E382" | "E383" => &["method_of_moments"],
        "E439" => &[
            "var_model",
            "trend_component_model",
            "var_expectation_model",
            "pac_model",
        ],
        "E001" => &[], // empty_moment_block selects the matching block kinds.
        "E441" => &["var_expectation_model"],
        _ => return None,
    };
    // Legacy spans can include following whitespace. Preserve the first safe
    // owner at this start, including repeated and out-of-order macro copies.
    let start = diagnostic.span.start;
    if *ordered.get_or_insert_with(|| statements.is_sorted_by_key(|s| s.span.start)) {
        statements = &statements[statements.partition_point(|s| s.span.start < start)..];
        statements = &statements[..statements.partition_point(|s| s.span.start == start)];
    }
    statements.iter().find(|s| {
        if s.span.start != start || !keywords.is_empty() && !keywords.contains(&s.name.as_str()) {
            return false;
        }
        let owns = match code {
            "E001" => s.complete && empty_moment_block(model, s),
            "E441" => model
                .semi_structural_commands
                .iter()
                .find(|command| command.span == diagnostic.span)
                .is_some_and(|command| {
                    !command
                        .options
                        .iter()
                        .any(|option| matches!(option.name.as_str(), "variable" | "expression"))
                }),
            _ => true,
        };
        owns && safe(s)
    })
}

fn empty_moment_block(model: &Model, statement: &Statement) -> bool {
    match statement.name.as_str() {
        "matched_moments" => {
            model.matched_moments_blocks.contains(&statement.span)
                && !model.matched_moments.iter().any(|row| {
                    statement.span.start <= row.span.start && row.span.end <= statement.span.end
                })
        }
        "matched_irfs" => model
            .matched_irfs
            .iter()
            .any(|block| block.span == statement.span && block.rows.is_empty()),
        "matched_irfs_weights" => model
            .matched_irfs_weights
            .iter()
            .any(|block| block.span == statement.span && block.rows.is_empty()),
        "moment_calibration" => model
            .moment_calibration
            .iter()
            .any(|block| block.span == statement.span && block.rows.is_empty()),
        "irf_calibration" => model
            .irf_calibration
            .iter()
            .any(|block| block.span == statement.span && block.rows.is_empty()),
        _ => false,
    }
}

fn written_keyword(model: &Model, span: Span, keyword: &str) -> bool {
    model
        .source
        .get(span.start as usize..span.end as usize)
        .is_some_and(|text| text.eq_ignore_ascii_case(keyword))
}
