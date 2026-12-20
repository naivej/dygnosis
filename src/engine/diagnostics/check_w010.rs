//! W010–W012 / W020–W022 usage, timing, and calibration diagnostics.

use super::calibration::{Calibration, Numbers};
use std::cell::OnceCell;
use std::collections::HashSet;

use super::usage::Usage;
use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::intern::Name;
use crate::engine::language::model::{Decl, Equation, Model};

pub fn check_w010(model: &Model) -> Vec<Diagnostic> {
    w010(model, &Calibration::new(model))
}

fn w010(model: &Model, calibration: &Calibration<'_>) -> Vec<Diagnostic> {
    let assigned = &calibration.targets().assigned;
    let mut diagnostics = Vec::new();
    for &p in calibration.parameters() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if assigned.contains(&p.name) {
            continue;
        }
        // A heterogeneous parameter takes its value from the loaded steady
        // state, not from an assignment; 7.2 accepts it unassigned.
        if p.heterogeneity.is_some() {
            continue;
        }
        let name = model.name(p.name);
        diagnostics.push(Diagnostic::new(
            p.span,
            Severity::Warning,
            "W010",
            format!("Parameter '{name}' is declared but never assigned a value."),
        ));
    }
    diagnostics
}

pub fn check_w011(model: &Model) -> Vec<Diagnostic> {
    w011(model, &Calibration::new(model))
}

fn w011(model: &Model, calibration: &Calibration<'_>) -> Vec<Diagnostic> {
    let unresolved =
        |row: &super::calibration::Row<'_>| row.value.is_none() && !row.namespace_refused;
    let rows = calibration.rows(Numbers::Executed, unresolved);
    if rows.is_empty() {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for (row, _) in calibration.visible(&rows) {
        if !unresolved(row) {
            continue;
        }
        let name = model.name(row.name);
        diagnostics.push(Diagnostic::new(
        row.span,
        Severity::Warning,
        "W011",
        format!(
            "Parameter '{name}' assignment could not be evaluated: {name} = {}. Check that all referenced names are declared and assigned.",
            row.expression
        ),
    ));
    }
    // Shared macro spans use the diagnostic message as a stable tie-break.
    diagnostics.sort_by(|left, right| {
        (left.span.start, left.span.end, &left.message).cmp(&(
            right.span.start,
            right.span.end,
            &right.message,
        ))
    });
    diagnostics
}

pub fn check_w012(model: &Model) -> Vec<Diagnostic> {
    if model.helper_assignments.is_empty() {
        return Vec::new();
    }
    let declared = declared_names(model);
    let index = model.line_index();
    let first_block_line = [
        model.model_block,
        model.initval_block,
        model.ss_block,
        model.shocks_block,
    ]
    .into_iter()
    .flatten()
    .map(|span| index.line(span.start))
    .min();

    let mut diagnostics = Vec::new();
    for a in &model.helper_assignments {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if declared.contains(&a.name) {
            continue;
        }
        if let Some(line) = first_block_line {
            let assign_line = index.line(a.span.start);
            if assign_line >= line {
                continue;
            }
        }
        let name = model.name(a.name);
        diagnostics.push(Diagnostic::new(
            a.span,
            Severity::Warning,
            "W012",
            format!(
                "'{name}' is assigned but not declared as a parameter. If it is used to compute other parameters, consider declaring it in the parameters block."
            ),
        ));
    }
    diagnostics
}

pub fn check_w020(model: &Model) -> Vec<Diagnostic> {
    let has_static = written_model_equations(model).any(|eq| !eq.is_local && !eq.dynamic_tag);
    if !has_static {
        return Vec::new();
    }
    // Count written reads, even a variable that disappears in a term
    // such as 0*y. The constructor's surviving names answer W021/W022.
    let fallback = std::cell::LazyCell::new(|| model_and_het_eq_refs(model));
    let mut diagnostics = Vec::new();
    for d in model.final_endogenous() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let used = model
            .history
            .checked_reads
            .get()
            .map_or_else(|| fallback.contains(&d.name), |reads| reads[d.name.index()]);
        if !used {
            let name = model.name(d.name);
            diagnostics.push(Diagnostic::new(d.span,Severity::Warning,"W020",
                format!("Endogenous variable '{name}' is declared but never referenced in the model block.")));
        }
    }
    diagnostics
}

pub fn check_w021(model: &Model) -> Vec<Diagnostic> {
    check_w021_with_usage(model, &OnceCell::new())
}

fn check_w021_with_usage<'a>(model: &'a Model, shared: &OnceCell<Usage<'a>>) -> Vec<Diagnostic> {
    if !has_usage_model_or_complete_root(model) {
        return Vec::new();
    }
    // The official unused-exogenous check counts a heterogeneous body as a use
    // (a plain exogenous used only there accepts at check). A
    // heterogeneous-declared exogenous is exempt: the binary accepts one that
    // no tree, block, or shock row uses at all.
    let usage = shared.get_or_init(|| Usage::new(model));
    let mut referenced = usage.model_names().clone();
    referenced.extend(usage.exogenous_exemptions());
    // `Model::exogenous` holds `varexo_det` names too; 7.1's unused check covers
    // plain `varexo` only, so filter them out as the other plain-`varexo`
    // readers do — an unused `varexo_det` is accepted there.
    let exo_det: HashSet<Name> = model
        .deterministic_exogenous
        .iter()
        .map(|d| d.name)
        .collect();
    let mut diagnostics = Vec::new();
    let mut reported = HashSet::new();
    for d in model
        .exogenous
        .iter()
        .filter(|d| !exo_det.contains(&d.name))
    {
        consider_unused_exogenous(model, d, &referenced, &mut reported, &mut diagnostics);
    }
    // `change_type(varexo)` leaves the written `var` declaration in place.
    // The unused check still applies to that final plain exogenous.
    for d in &model.endogenous {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if model.final_symbol_kind(d.name) == Some("varexo") {
            consider_unused_exogenous(model, d, &referenced, &mut reported, &mut diagnostics);
        }
    }
    for d in &model.retyped_trend_decls {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        consider_unused_exogenous(model, d, &referenced, &mut reported, &mut diagnostics);
    }
    diagnostics
}

fn consider_unused_exogenous(
    model: &Model,
    decl: &Decl,
    referenced: &HashSet<Name>,
    reported: &mut HashSet<Name>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if !reported.insert(decl.name) || !final_type_is_plain_varexo(model, decl.name) {
        return;
    }
    if decl.heterogeneity.is_some() || referenced.contains(&decl.name) {
        return;
    }
    let name = model.name(decl.name);
    diagnostics.push(Diagnostic::new(
        decl.span,
        Severity::Error,
        "E021",
        format!(
            "{name} not used in model block. To bypass this error, use the `nostrict` option. This may lead to crashes or unexpected behavior."
        ),
    ));
}

/// Plain `varexo` for the unused check: the final type, not the list `var_remove`
/// or `change_type` left behind. A later declaration of a different type is an
/// E030 clash and does not restore an accepted exogenous.
fn final_type_is_plain_varexo(model: &Model, name: Name) -> bool {
    if exclusion_still_final(model, name) {
        return false;
    }
    match model.final_symbol_kind(name) {
        Some("varexo") => true,
        Some(_) => false,
        None => true,
    }
}

/// True while `name` is still excluded for the unused-exogenous check.
///
/// The last `excluded` event is final until a later `change_type` replaces it.
/// A declaration whose type differs from the event before it is the E030 clash:
/// official refuses that declaration and never reaches this check.
fn exclusion_still_final(model: &Model, name: Name) -> bool {
    let mut events = model.symbol_events_rev(name);
    let Some((_, last)) = events.next() else {
        return false;
    };
    if last.kind == crate::engine::language::model::SymbolKind::Excluded {
        return true;
    }
    !last.changed
        && events
            .next()
            .is_some_and(|(_, prior)| prior.kind != last.kind)
}

pub fn check_w022(model: &Model) -> Vec<Diagnostic> {
    check_w022_with_usage(model, &OnceCell::new(), &Calibration::new(model))
}

fn check_w022_with_usage<'a>(
    model: &'a Model,
    shared: &OnceCell<Usage<'a>>,
    calibration: &Calibration<'_>,
) -> Vec<Diagnostic> {
    if !has_usage_model_or_complete_root(model) {
        return Vec::new();
    }
    let usage = shared.get_or_init(|| Usage::new(model));
    let referenced = usage.model_names();
    let steady = usage.steady_state_names();

    let mut diagnostics = Vec::new();
    for &p in calibration.parameters() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if referenced.contains(&p.name) || steady.contains(&p.name) {
            continue;
        }
        let name = model.name(p.name);
        diagnostics.push(Diagnostic::new(
            p.span,
            Severity::Warning,
            "W022",
            format!("Parameter(s) {name} not used in model equations or steady_state_model"),
        ));
    }
    diagnostics
}

pub fn check_w010_family(model: &Model) -> Vec<Diagnostic> {
    check_w010_family_with_usage(model, &OnceCell::new(), &Calibration::new(model))
}

pub(super) fn check_w010_family_with_usage<'a>(
    model: &'a Model,
    usage: &OnceCell<Usage<'a>>,
    calibration: &Calibration<'_>,
) -> Vec<Diagnostic> {
    let mut out = w010(model, calibration);
    out.extend(w011(model, calibration));
    out.extend(check_w012(model));
    out.extend(check_w020(model));
    out.extend(check_w021_with_usage(model, usage));
    out.extend(check_w022_with_usage(model, usage, calibration));
    out
}

#[cfg(test)]
thread_local! { static HELPER_NAME_TABLES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[cfg(test)]
#[test]
fn helper_warnings_need_a_name_table_only_for_assignments() {
    // A pre-model helper is distinct from a post-model script line.
    for width in [1, 7, 150] {
        let vars = (0..width)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        for (before, after, warnings) in [("", "", 0), ("u=1;", "", 1), ("", "u=1;", 0)] {
            let model = crate::parse(&format!(
                "var {vars};\n{before}\nmodel; x0=1; end;\n{after}\n"
            ));
            HELPER_NAME_TABLES.set(0);
            let rows = check_w012(&model);
            assert_eq!(rows.len(), warnings, "{width} {before} {after}: {rows:?}");
            assert!(
                rows.iter()
                    .all(|row| row.code == "W012" && row.message.contains("'u'"))
            );
            if model.helper_assignments.is_empty() {
                assert_eq!(HELPER_NAME_TABLES.get(), 0);
            }
        }
    }
}

fn declared_names(model: &Model) -> HashSet<Name> {
    #[cfg(test)]
    HELPER_NAME_TABLES.update(|n| n + 1);
    model
        .endogenous
        .iter()
        .chain(model.exogenous.iter())
        .chain(model.parameters.iter())
        .map(|d| d.name)
        .collect()
}

#[cfg(test)]
thread_local! { pub(super) static WRITTEN_WALKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

fn model_and_het_eq_refs(model: &Model) -> HashSet<Name> {
    #[cfg(test)]
    WRITTEN_WALKS.update(|n| n + 1);
    let mut refs = HashSet::new();
    for eq in written_model_equations(model) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for r in model.ident_refs(eq) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            refs.insert(r.name);
        }
    }
    refs
}

fn has_written_model(model: &Model) -> bool {
    written_model_equations(model).next().is_some()
}

/// CheckPass also examines complete roots with no model block. An unfinished
/// include or macro may still supply the equations, so that extension is quiet.
fn has_usage_model_or_complete_root(model: &Model) -> bool {
    if model.model_rows_rejected() {
        return false;
    }
    has_written_model(model)
        || (model.model_block.is_none()
            && model.heterogeneous_models.is_empty()
            && !crate::engine::diagnostics::check_writing::model_structure_incomplete(model))
}

fn written_model_equations(model: &Model) -> impl Iterator<Item = &Equation> {
    model.equations.iter().chain(
        model
            .heterogeneous_models
            .iter()
            .flat_map(|block| block.equations.iter()),
    )
}
