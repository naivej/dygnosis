//! E010 equation-count diagnostics.

use crate::engine::analysis::equations::{
    aggregate_count, planner_expected_delta, unreferenced_endogenous,
};
use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::model::{Decl, Equation, Model, PolicyCommand};
use crate::engine::language::span::Span;

pub fn check_e010(model: &Model) -> Vec<Diagnostic> {
    check_count(model, || super::check_e030::aggregate_count_disputed(model))
}

pub(super) fn check_count(model: &Model, disputed: impl FnOnce() -> bool) -> Vec<Diagnostic> {
    if model.model_rows_rejected() {
        return Vec::new();
    }
    if model.model_block.is_none() && model.equations.is_empty() {
        return Vec::new();
    }

    let n_eq = aggregate_count(model);
    let endogenous = model.final_endogenous();
    let n_endo = endogenous.len();
    let expected = planner_expected_delta(model);
    if n_eq as i32 - n_endo as i32 == expected.unwrap_or(0) || disputed() {
        return Vec::new();
    }

    let span = mismatch_span(model);
    if expected.is_some() {
        return vec![planner_e010(model, span, n_eq, n_endo)];
    }
    if n_endo > n_eq
        && let Some(linked) = link_unused_endo(model, span, n_eq, &endogenous)
    {
        return vec![linked];
    }
    vec![generic_e010(span, n_eq, n_endo)]
}

fn is_static(eq: &Equation) -> bool {
    !eq.is_local && !eq.dynamic_tag
}

fn mismatch_span(model: &Model) -> Span {
    match model.model_block {
        Some(span) => span,
        None => {
            let end = model
                .source
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            Span::new(0, end)
        }
    }
}

fn planner_e010(model: &Model, span: Span, n_eq: usize, n_endo: usize) -> Diagnostic {
    let cmd = model
        .policy_commands
        .iter()
        .copied()
        .find(|c| c.is_planner())
        .map(PolicyCommand::as_str)
        .expect("expected_delta is set only when a planner command is present");
    let n = model.instruments.len();
    Diagnostic {
        span,
        severity: Severity::Warning,
        code: "W013".to_string(),
        message: format!(
            "Equation count mismatch: {n_eq} equation(s) but {n_endo} endogenous variable(s). {cmd} with {n} instrument(s) expects delta = -{n}."
        ),
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }
}

fn generic_e010(span: Span, n_eq: usize, n_endo: usize) -> Diagnostic {
    let fix_msg = if n_eq > n_endo {
        format!(
            "Fix: remove {} duplicate/extra equation(s) from the model block, or add {} missing variable(s) to the 'var' declaration.",
            n_eq - n_endo,
            n_eq - n_endo,
        )
    } else {
        format!(
            "Fix: add {} missing equation(s) to the model block, or remove {} extra variable(s) from the 'var' declaration.",
            n_endo - n_eq,
            n_endo - n_eq,
        )
    };
    Diagnostic {
        span,
        severity: Severity::Warning,
        code: "W013".to_string(),
        message: format!(
            "Equation count mismatch: {n_eq} equation(s) but {n_endo} endogenous variable(s). {fix_msg}"
        ),
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }
}

fn link_unused_endo(
    model: &Model,
    span: Span,
    n_eq: usize,
    endogenous: &[&Decl],
) -> Option<Diagnostic> {
    if !model.equations.iter().any(is_static) {
        return None;
    }

    // Only this form of W013 can use the identifier walk. Agent requests
    // for the full count gap always include unreferenced names.
    let n_endo = endogenous.len();
    let n_missing = n_endo - n_eq;
    let unreferenced = unreferenced_endogenous(model, endogenous);
    if unreferenced.is_empty() || unreferenced.len() > n_missing + 2 {
        return None;
    }

    let names = unreferenced.join(", ");
    let message = if unreferenced.len() == n_missing {
        format!(
            "Equation count mismatch: {n_eq} equation(s) but {n_endo} endogenous variable(s) ({n_missing} extra variable(s)). The unreferenced variable(s) {names} should be removed from the 'var' declaration. Fix: remove {names} from 'var'."
        )
    } else {
        format!(
            "Equation count mismatch: {n_eq} equation(s) but {n_endo} endogenous variable(s) ({n_missing} equation(s) missing). The unreferenced variable(s) {names} likely need equation(s). Fix: look for commented-out or deleted equations involving {names}, and restore or re-add them to the model block."
        )
    };

    Some(Diagnostic {
        span,
        severity: Severity::Warning,
        code: "W013".to_string(),
        message,
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    })
}
