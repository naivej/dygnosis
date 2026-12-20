//! W120–W122: stochastic commands, timed parameters, and non-finite deep params.

use super::calibration::{Calibration, Numbers};
use std::collections::HashSet;

use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::intern::Name;
use crate::engine::language::model::Model;
use crate::engine::language::span::Span;

const STOCH_COMMANDS: &[&str] = &["stoch_simul", "estimation"];

const AUTO_PARAM: &str = "optimal_policy_discount_factor";

pub fn check_w120(model: &Model) -> Vec<Diagnostic> {
    w120(model, &Calibration::new(model))
}

fn w120(model: &Model, calibration: &Calibration<'_>) -> Vec<Diagnostic> {
    let det: HashSet<Name> = model
        .deterministic_exogenous
        .iter()
        .map(|d| d.name)
        .collect();
    let has_stochastic = model.exogenous.iter().any(|d| !det.contains(&d.name));
    if has_stochastic {
        return Vec::new();
    }
    let Some((name, span)) = calibration.commands().iter().find_map(|&span| {
        let text = &model.source[span.start as usize..span.end as usize];
        STOCH_COMMANDS
            .iter()
            .any(|cmd| text.eq_ignore_ascii_case(cmd))
            .then_some((text, span))
    }) else {
        return Vec::new();
    };
    vec![Diagnostic::new(
        span,
        Severity::Warning,
        "W120",
        format!(
            "'{name}' is a stochastic command, but no stochastic exogenous declaration was found. Review the intended command and shock setup."
        ),
    )]
}

#[cfg(test)]
thread_local! {
    pub(super) static PARAMETER_TIMING_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn check_w121(model: &Model) -> Vec<Diagnostic> {
    w121(model, &Calibration::new(model))
}

fn w121(model: &Model, calibration: &Calibration<'_>) -> Vec<Diagnostic> {
    super::equation_check(model, &model.history.checked_parameter_timing, || {
        timed_parameters(model, calibration.parameter_names())
    })
}

fn timed_parameters(model: &Model, params: &HashSet<Name>) -> Vec<Diagnostic> {
    #[cfg(test)]
    PARAMETER_TIMING_WALKS.update(|n| n + 1);
    if params.is_empty() {
        return Vec::new();
    }
    let index = model.line_index();
    let mut seen: HashSet<(Name, u32)> = HashSet::new();
    let mut diagnostics = Vec::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if eq.is_local || eq.static_tag {
            continue;
        }
        let line = index.line(eq.span.start);
        for r in model.ident_refs(eq) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if r.timing == 0 || !params.contains(&r.name) {
                continue;
            }
            let Some(timing_span) = r.timing_span else {
                continue;
            };
            if !seen.insert((r.name, line)) {
                continue;
            }
            let name = model.name(r.name);
            diagnostics.push(Diagnostic::new(
                Span {
                    start: r.span.start,
                    end: timing_span.end,
                },
                Severity::Warning,
                "W121",
                format!("The following parameter(s) are used with a lead or a lag: {name}"),
            ));
        }
    }
    diagnostics
}

pub fn check_w122(model: &Model) -> Vec<Diagnostic> {
    w122(model, &Calibration::new(model))
}

fn w122(model: &Model, calibration: &Calibration<'_>) -> Vec<Diagnostic> {
    if calibration.commands().is_empty() {
        return Vec::new();
    }
    let rows = calibration.rows(Numbers::Written, |row| {
        nonfinite_kind(row.expression, row.value).is_some()
    });
    let mut used = None;
    let mut diagnostics = Vec::new();
    for (row, first) in calibration.visible(&rows) {
        let Some(cmd) = first else {
            continue;
        };
        let Some(kind) = nonfinite_kind(row.expression, row.value) else {
            continue;
        };
        let name = model.name(row.name);
        if name == AUTO_PARAM
            || !used
                .get_or_insert_with(|| used_in_model(model))
                .contains(&row.name)
        {
            continue;
        }
        let command = &model.source[cmd.start as usize..cmd.end as usize];
        diagnostics.push((cmd.start,Diagnostic::new(
            row.span, Severity::Warning, "W122",
            format!("Parameter '{name}' is assigned {kind}. Dynare requires every deep parameter used in the model to be finite before running '{command}'."),
        )));
    }
    diagnostics.sort_by_key(|(command, row)| (*command, row.span.start));
    diagnostics.into_iter().map(|(_, row)| row).collect()
}

pub fn check_w120_family(model: &Model) -> Vec<Diagnostic> {
    check_family(model, &Calibration::new(model))
}

pub(super) fn check_family(model: &Model, calibration: &Calibration<'_>) -> Vec<Diagnostic> {
    let mut out = w120(model, calibration);
    out.extend(w121(model, calibration));
    out.extend(w122(model, calibration));
    out
}

fn used_in_model(model: &Model) -> HashSet<Name> {
    let mut used = HashSet::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if eq.is_local {
            continue;
        }
        for r in model.ident_refs(eq) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            used.insert(r.name);
        }
    }
    used
}

fn nonfinite_kind(expression: &str, value: Option<f64>) -> Option<&'static str> {
    if let Some(kind) = literal_kind(expression) {
        return Some(kind);
    }
    match value {
        Some(v) if !v.is_finite() => {
            if v.is_infinite() {
                Some("Inf")
            } else {
                Some("a non-finite value")
            }
        }
        _ => None,
    }
}

fn literal_kind(expression: &str) -> Option<&'static str> {
    let t = expression.trim();
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    if t.eq_ignore_ascii_case("nan") {
        Some("NaN")
    } else if t.eq_ignore_ascii_case("inf") || t.eq_ignore_ascii_case("infinity") {
        Some("Inf")
    } else {
        None
    }
}
