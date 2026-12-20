//! Counted model equations, per-use idents, and the W013 count gap.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::engine::analysis::model_locals::ModelLocals;
use crate::engine::analysis::timing::{TimingAnalysis, TimingClass};
use crate::engine::language::model::{Complementarity, Decl, Equation, Model};
use crate::engine::language::span::Span;

/// One counted model equation (`!is_local && !static_tag`). `index` is 0-based
/// among those rows and is the identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquationRow {
    pub index: usize,
    pub name: String,
    pub text: String,
    pub span: Span,
    pub static_tag: bool,
    pub dynamic_tag: bool,
    pub idents: Vec<EquationIdent>,
    pub tags: BTreeMap<String, String>,
    pub complementarity: Option<Complementarity>,
}

/// Written equations from one heterogeneous model block. Equation indices
/// continue across blocks of the same dimension.
#[derive(Clone)]
pub(crate) struct HeterogeneousEquationBlockRows {
    pub block_index: usize,
    pub dimension: String,
    pub equations: Vec<EquationRow>,
}

/// One identifier use in an equation (lhs then rhs; ident nodes only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquationIdent {
    pub name: String,
    /// Written offset in the equation's source.
    pub timing: i32,
    /// Offset after predetermined-variable convention conversion only.
    pub dynare_timing: i32,
    pub class: IdentClass,
    pub timing_class: Option<TimingClass>,
}

/// Final symbol class after successful type changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentClass {
    Endogenous,
    Varexo,
    VarexoDet,
    Parameter,
    ModelLocal,
    Undeclared,
}

impl IdentClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Endogenous => "endogenous",
            Self::Varexo => "varexo",
            Self::VarexoDet => "varexo_det",
            Self::Parameter => "parameter",
            Self::ModelLocal => "model_local",
            Self::Undeclared => "undeclared",
        }
    }
}

/// Equation vs endogenous counts. `delta = n_equations − n_endogenous`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountGap {
    pub n_endogenous: usize,
    pub n_equations: usize,
    pub delta: i32,
    pub unreferenced_endogenous: Vec<String>,
    pub expected_delta: Option<i32>,
}

pub fn equations(model: &Model) -> Vec<EquationRow> {
    aggregate_rows(model, &EquationFacts::collect(model))
}

struct EquationFacts {
    timing: std::sync::Arc<TimingAnalysis>,
    local_sites: HashSet<(
        crate::engine::language::intern::Name,
        Span,
        Option<crate::engine::language::intern::Name>,
    )>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static EQUATION_FACT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl EquationFacts {
    fn collect(model: &Model) -> Self {
        Self::with_locals(model, &ModelLocals::collect(model))
    }

    fn with_locals(model: &Model, locals: &ModelLocals) -> Self {
        #[cfg(test)]
        EQUATION_FACT_BUILDS.with(|count| count.set(count.get() + 1));
        let timing = TimingAnalysis::for_model(model);
        let local_sites = locals
            .uses
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .map(|usage| (usage.name, usage.span, usage.dimension))
            .collect();
        Self {
            timing,
            local_sites,
        }
    }
}

/// Both equation scopes use one final-type, timing and model-local pass.
pub(crate) fn equation_collections(
    model: &Model,
) -> (Vec<EquationRow>, Vec<HeterogeneousEquationBlockRows>) {
    equation_collections_with_locals(model, &ModelLocals::collect(model))
}

pub(crate) fn equation_collections_with_locals(
    model: &Model,
    locals: &ModelLocals,
) -> (Vec<EquationRow>, Vec<HeterogeneousEquationBlockRows>) {
    let facts = EquationFacts::with_locals(model, locals);
    (
        aggregate_rows(model, &facts),
        heterogeneous_rows(model, &facts),
    )
}

fn aggregate_rows(model: &Model, facts: &EquationFacts) -> Vec<EquationRow> {
    let mut rows = Vec::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            break;
        }
        if !is_counted(eq) {
            continue;
        }
        rows.push(equation_row(model, eq, rows.len(), None, facts));
    }
    rows
}

pub(crate) fn heterogeneous_equations(model: &Model) -> Vec<HeterogeneousEquationBlockRows> {
    if model.heterogeneous_models.is_empty() {
        return Vec::new();
    }
    heterogeneous_rows(model, &EquationFacts::collect(model))
}

fn heterogeneous_rows(model: &Model, facts: &EquationFacts) -> Vec<HeterogeneousEquationBlockRows> {
    let mut next_index = HashMap::new();
    model
        .heterogeneous_models
        .iter()
        .enumerate()
        .map(|(block_index, block)| {
            let index = next_index.entry(block.dimension).or_insert(0usize);
            let mut rows = Vec::new();
            for eq in &block.equations {
                if crate::engine::control::cancelled() {
                    break;
                }
                if is_counted(eq) {
                    rows.push(equation_row(
                        model,
                        eq,
                        *index,
                        Some(block.dimension),
                        facts,
                    ));
                    *index += 1;
                }
            }
            HeterogeneousEquationBlockRows {
                block_index,
                dimension: model.name(block.dimension).to_string(),
                equations: rows,
            }
        })
        .collect()
}

fn equation_row(
    model: &Model,
    eq: &Equation,
    index: usize,
    heterogeneous_dimension: Option<crate::engine::language::intern::Name>,
    facts: &EquationFacts,
) -> EquationRow {
    let timing = &facts.timing;
    let mut idents = Vec::new();
    model.visit_ident_refs(eq, &mut |reference| {
        let name = model.name(reference.name).to_string();
        let model_local =
            facts
                .local_sites
                .contains(&(reference.name, reference.span, heterogeneous_dimension));
        let kind = timing
            .symbols
            .kind(reference.name)
            .or_else(|| model.final_kind_or_written_if_excluded(reference.name));
        let class = identifier_kind_class(kind, model_local);
        let timing_class = if class == IdentClass::Endogenous {
            timing
                .for_reference(reference.name, heterogeneous_dimension)
                .map(|info| info.class)
        } else {
            None
        };
        idents.push(EquationIdent {
            name,
            timing: reference.timing,
            dynare_timing: if heterogeneous_dimension.is_some() {
                reference.timing
            } else {
                timing.aggregate_dynare_offset(reference.name, reference.timing)
            },
            class,
            timing_class,
        });
    });
    EquationRow {
        index,
        name: eq.name.clone(),
        text: eq.text.clone(),
        span: eq.span,
        static_tag: eq.static_tag,
        dynamic_tag: eq.dynamic_tag,
        idents,
        tags: eq.tag_map.clone(),
        complementarity: eq.complementarity.clone(),
    }
}

pub fn count_gap(model: &Model) -> CountGap {
    count_gap_for_total(model, aggregate_count(model))
}

pub(crate) fn aggregate_count(model: &Model) -> usize {
    collapsed_count(
        model
            .equations
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter(|eq| is_counted(eq))
            .map(|eq| (eq.name.as_str(), &eq.tag_map)),
    )
}

#[test]
fn counting_keeps_occbin_and_static_rules_without_projecting_identifiers() {
    // The editor and E010 need counts without allocating complete equation
    // text, identifiers, local bindings, and timing analysis for each row.
    for n in [1, 4, 19] {
        let mut source = String::from("var y; model; #local=1; [static] y=0; [dynamic] y=y(-1);");
        for i in 0..n {
            source.push_str(&format!(
                "[name='r{i}',bind='z'] y=0; [name='r{i}',relax='z'] y=1; [name='plain'] y=local;"
            ));
        }
        source.push_str("end;");
        let model = crate::parse(&source);
        let rows = equations(&model);
        let expected = count_gap_with_rows(&model, &rows);
        assert_eq!(expected.n_equations, 1 + 2 * n, "{source}");
        EQUATION_FACT_BUILDS.set(0);
        assert_eq!(count_gap(&model), expected, "{source}");
        assert_eq!(EQUATION_FACT_BUILDS.get(), 0, "{source}");
    }
}

/// Reuse the aggregate rows already owned by an equation query.
pub(crate) fn count_gap_with_rows(model: &Model, rows: &[EquationRow]) -> CountGap {
    count_gap_for_total(model, collapsed_counted_rows(rows))
}

fn count_gap_for_total(model: &Model, n_equations: usize) -> CountGap {
    // The official transform-stage count compares the aggregate tree with the
    // plain-endogenous symbol count (`endo_nbr()` collects `endogenous` only,
    // not `heterogeneousEndogenous`); the per-dimension counts are a separate
    // refusal. Heterogeneous declarations therefore stay out of both sides, so
    // opposing tree gaps cannot cancel. Names count by final type after
    // `change_type`, like `endo_nbr()`.
    let final_endogenous = model.final_endogenous();
    let n_endogenous = final_endogenous.len();
    CountGap {
        n_endogenous,
        n_equations,
        delta: n_equations as i32 - n_endogenous as i32,
        unreferenced_endogenous: unreferenced_endogenous(model, &final_endogenous),
        expected_delta: planner_expected_delta(model),
    }
}

pub fn explain_equation(row: &EquationRow) -> String {
    let title = if row.name.is_empty() {
        "unnamed"
    } else {
        row.name.as_str()
    };
    let flags = match (row.static_tag, row.dynamic_tag) {
        (false, false) => "(none)".to_string(),
        (true, false) => "static".to_string(),
        (false, true) => "dynamic".to_string(),
        (true, true) => "static, dynamic".to_string(),
    };
    let mut out = format!(
        "### {title}\n\nindex: {}\nflags: {flags}\n\nDynare offsets apply only the predetermined-variable convention conversion.\n\n",
        row.index
    );
    for id in &row.idents {
        if crate::engine::control::cancelled() {
            break;
        }
        out.push_str(&format!(
            "- `{}`: {}, written offset {}, Dynare offset {}",
            id.name,
            id.class.as_str(),
            id.timing,
            id.dynare_timing
        ));
        if let Some(tc) = id.timing_class {
            out.push_str(", ");
            out.push_str(tc.label());
        }
        out.push('\n');
    }
    out.pop();
    out
}

pub(crate) fn is_counted(eq: &Equation) -> bool {
    !eq.is_local && !eq.static_tag
}

/// Reuse accepted equation rows when a caller already owns their analysis.
pub(crate) fn collapsed_counted_rows(rows: &[EquationRow]) -> usize {
    collapsed_count(rows.iter().map(|row| (row.name.as_str(), &row.tags)))
}

fn collapsed_count<'a>(
    rows: impl Iterator<Item = (&'a str, &'a BTreeMap<String, String>)>,
) -> usize {
    let mut n = 0;
    let mut seen = HashSet::new();
    for (name, tags) in rows {
        if crate::engine::control::cancelled() {
            break;
        }
        let occbin = !name.is_empty() && (tags.contains_key("bind") || tags.contains_key("relax"));
        if !occbin || seen.insert(name) {
            n += 1;
        }
    }
    n
}

pub(crate) fn identifier_class(
    model: &Model,
    name: crate::engine::language::intern::Name,
    model_local: bool,
) -> IdentClass {
    if model_local {
        return IdentClass::ModelLocal;
    }
    identifier_kind_class(
        model
            .final_symbol_kind(name)
            .or_else(|| model.final_kind_or_written_if_excluded(name)),
        model_local,
    )
}

fn identifier_kind_class(kind: Option<&str>, model_local: bool) -> IdentClass {
    if model_local {
        return IdentClass::ModelLocal;
    }
    match kind {
        Some("var") => IdentClass::Endogenous,
        Some("varexo_det") => IdentClass::VarexoDet,
        Some("varexo") => IdentClass::Varexo,
        Some("parameters") => IdentClass::Parameter,
        _ => IdentClass::Undeclared,
    }
}

pub(crate) fn planner_expected_delta(model: &Model) -> Option<i32> {
    let has_planner = model.policy_commands.iter().any(|c| c.is_planner());
    if has_planner && !model.instruments.is_empty() {
        Some(-(model.instruments.len() as i32))
    } else {
        None
    }
}

#[cfg(test)]
thread_local! {
    static EQUATION_REF_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn only_an_ordinary_shortage_needs_unused_names_for_w013() {
    // Counting square models, surplus equations and planner deltas should
    // never build an identifier set. Equation queries still report every
    // unused name, even when the diagnostic has no use for them.
    use crate::engine::diagnostics::e010::check_e010;
    for n in [1usize, 3, 32] {
        let vars = (0..n).map(|i| format!("x{i}")).collect::<Vec<_>>();
        let equations: String = vars
            .iter()
            .map(|name| format!("{name} = {name}(-1);\n"))
            .collect();
        for (extra, policy, missing) in [
            ("x0=0;", "", false),
            ("x0=0; x0=1;", "", false),
            (
                "",
                "planner_objective x0; ramsey_model(instruments=(x0));",
                false,
            ),
            ("", "", true),
        ] {
            let text = format!(
                "var {} absent; model; {equations}{extra} end; {policy}",
                vars.join(" ")
            );
            let model = crate::parse(&text);
            EQUATION_REF_WALKS.set(0);
            let diagnostics = check_e010(&model);
            let walks = EQUATION_REF_WALKS.get();
            let gap = count_gap(&model);
            assert_eq!(gap.unreferenced_endogenous, ["absent"], "{text}");
            assert_eq!(
                diagnostics.is_empty(),
                gap.delta == gap.expected_delta.unwrap_or(0),
                "{text}"
            );
            assert_eq!(
                diagnostics
                    .iter()
                    .any(|d| d.code == "W013"
                        && d.message.contains("unreferenced variable(s) absent")),
                missing,
                "{text}"
            );
            if !missing {
                assert_eq!(walks, 0, "{text}");
            }
        }
    }
}

pub(crate) fn unreferenced_endogenous(model: &Model, endogenous: &[&Decl]) -> Vec<String> {
    #[cfg(test)]
    EQUATION_REF_WALKS.update(|n| n + 1);
    let mut referenced = HashSet::new();
    for eq in model.equations.iter().chain(
        model
            .heterogeneous_models
            .iter()
            .flat_map(|block| block.equations.iter()),
    ) {
        if crate::engine::control::cancelled() {
            break;
        }
        model.visit_ident_refs(eq, &mut |reference| {
            referenced.insert(reference.name);
        });
    }
    endogenous
        .iter()
        .filter(|d| !referenced.contains(&d.name))
        .map(|d| model.name(d.name).to_string())
        .collect()
}
