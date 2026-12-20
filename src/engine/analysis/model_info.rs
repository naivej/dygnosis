//! Structural model notes for hover and model counts. No `blocks`, no BK.

use std::collections::{HashMap, HashSet};

use crate::engine::analysis::equations::aggregate_count;
use crate::engine::analysis::equations::{IdentClass, identifier_class};
use crate::engine::analysis::model_locals::ModelLocals;
use crate::engine::language::intern::Name;
use crate::engine::language::model::{Assignment, Model};
use crate::engine::language::span::Span;
use serde_json::{Value, json};

use crate::engine::analysis::timing::TimingAnalysis;
pub use crate::engine::analysis::timing::{
    StructureSummary, TimingClass, TimingInfo, classify_variable_timing, structure_summary,
};

/// Hover shows the timing class and the declared convention when applicable.
pub fn format_timing_line(info: &TimingInfo) -> String {
    if info.predetermined_convention {
        format!(
            "Timing: **{}**, end-of-period convention",
            info.class.label()
        )
    } else {
        format!("Timing: **{}**", info.class.label())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NumberMode {
    Strict,
    Hover,
    Legacy,
}

/// Strict evaluation uses retained numeric tokens and finite intermediates.
/// Hover keeps the legacy calculation and can read a generated numeric token.
pub(crate) fn arithmetic_number(
    model: &Model,
    id: crate::engine::language::expr::ExprId,
    known: &HashMap<Name, f64>,
    mode: NumberMode,
) -> Option<f64> {
    use crate::engine::language::expr::{BinOp, ExprKind, UnOp};
    let strict = mode == NumberMode::Strict;
    let value = match &model.exprs.get(id).kind {
        ExprKind::Number => {
            if strict {
                return model
                    .numeric_literals
                    .get(&id)
                    .copied()
                    .filter(|value| value.is_finite());
            }
            if mode == NumberMode::Hover
                && let Some(value) = model.numeric_literals.get(&id)
            {
                return Some(*value);
            }
            let span = model.exprs.get(id).span;
            model
                .source
                .get(span.start as usize..span.end as usize)?
                .parse()
                .ok()
        }
        ExprKind::Ident {
            name,
            timing,
            timing_span,
            ..
        } => {
            if *timing != 0 || (strict && timing_span.is_some()) {
                return None;
            }
            known.get(name).copied()
        }
        ExprKind::Unary { op, arg } => {
            let v = arithmetic_number(model, *arg, known, mode)?;
            Some(match op {
                UnOp::Pos => v,
                UnOp::Neg => -v,
            })
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = arithmetic_number(model, *lhs, known, mode)?;
            let r = arithmetic_number(model, *rhs, known, mode)?;
            match op {
                BinOp::Add => Some(l + r),
                BinOp::Sub => Some(l - r),
                BinOp::Mul => Some(l * r),
                BinOp::Div => Some(l / r),
                BinOp::Pow => Some(l.powf(r)),
                BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge | BinOp::EqEq | BinOp::Ne => None,
            }
        }
        ExprKind::Call { .. }
        | ExprKind::String
        | ExprKind::Error
        | ExprKind::PathNamespace { .. }
        | ExprKind::SteadyState { .. }
        | ExprKind::Expectation { .. } => None,
    };
    value.filter(|value| !strict || value.is_finite())
}

/// Final values from the legacy parameter-then-helper walk, not execution traces.
pub fn assigned_number(model: &Model, name: &str) -> Option<f64> {
    let name = model.intern.lookup(name)?;
    legacy_assigned_values(model, NumberMode::Legacy, |_, _, _| {})
        .get(&name)
        .copied()
}

pub(crate) fn hover_assigned_number_values(model: &Model) -> HashMap<Name, f64> {
    legacy_assigned_values(model, NumberMode::Hover, |_, _, _| {})
}

#[derive(Default)]
pub(crate) struct AssignedNumbers<'a> {
    values: HashMap<Name, f64>,
    writes: HashMap<Name, ParameterWrite<'a>>,
}

struct ParameterWrite<'a> {
    assignment: &'a Assignment,
    epoch: usize,
    producer: Option<&'a Assignment>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Calibration<'a> {
    pub assignment: Option<&'a Assignment>,
    pub value: Option<f64>,
    pub producer: Option<Name>,
}

impl<'a> AssignedNumbers<'a> {
    pub(crate) fn calibration(&self, name: Name) -> Calibration<'a> {
        let write = self.writes.get(&name);
        // An equal reassignment still replaces the displayed producer.
        let producer = write
            .and_then(|w| w.producer)
            .and_then(|a| std::ptr::eq(self.writes.get(&a.name)?.assignment, a).then_some(a.name));
        Calibration {
            assignment: write.map(|w| w.assignment),
            value: self.values.get(&name).copied(),
            producer,
        }
    }

    pub(crate) fn named(&self, model: &Model, name: &str) -> Calibration<'a> {
        #[cfg(test)]
        CALIBRATION_NAMES.update(|n| n + 1);
        model
            .intern
            .lookup(name)
            .map(|id| self.calibration(id))
            .unwrap_or_default()
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static CALIBRATION_NAMES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static ASSIGNED_NUMBER_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn assigned_numbers(model: &Model) -> AssignedNumbers<'_> {
    let capacity = model.param_assignments.len().min(model.intern.len());
    let mut writes: HashMap<Name, ParameterWrite<'_>> = HashMap::with_capacity(capacity);
    // The legacy walk does not execute native code or interleave helpers.
    let can_link = model.opaque_tokens.is_empty() && model.helper_assignments.is_empty();
    let values = legacy_assigned_values(
        model,
        NumberMode::Legacy,
        |assignment, parameter_index, value| {
            let Some(index) = parameter_index else {
                return;
            };
            let epoch = if can_link && value.is_some() {
                model
                    .parameter_assignment_epochs
                    .get(index)
                    .copied()
                    .unwrap_or(usize::MAX)
            } else {
                usize::MAX
            };
            let producer = if epoch != usize::MAX
                && let Some(id) = assignment.expr
                && model
                    .assignment_syntax
                    .get(&id)
                    .is_some_and(|syntax| syntax.full_rhs)
                && let crate::engine::language::expr::ExprKind::Ident {
                    name,
                    timing: 0,
                    timing_span: None,
                    ..
                } = model.exprs.get(id).kind
                && let Some(parent) = writes.get(&name)
                && parent.epoch == epoch
            {
                Some(parent.assignment)
            } else {
                None
            };
            writes.insert(
                assignment.name,
                ParameterWrite {
                    assignment,
                    epoch,
                    producer,
                },
            );
        },
    );
    AssignedNumbers { values, writes }
}

// Single-name hover queries need values only. Comparison also keeps the last
// parameter assignment during this same walk, without another source pass.
fn legacy_assigned_values<'a>(
    model: &'a Model,
    mode: NumberMode,
    mut observe: impl FnMut(&'a Assignment, Option<usize>, Option<f64>),
) -> HashMap<Name, f64> {
    #[cfg(test)]
    ASSIGNED_NUMBER_PASSES.with(|count| count.set(count.get() + 1));
    let mut known = HashMap::new();
    for (index, a) in model
        .param_assignments
        .iter()
        .chain(model.helper_assignments.iter())
        .enumerate()
    {
        if crate::engine::control::cancelled() {
            break;
        }
        let value = a
            .expr
            .and_then(|id| arithmetic_number(model, id, &known, mode));
        observe(
            a,
            (index < model.param_assignments.len()).then_some(index),
            value.filter(|v| v.is_finite()),
        );
        match value {
            Some(v) if v.is_finite() => {
                known.insert(a.name, v);
            }
            _ => {
                known.remove(&a.name);
            }
        }
    }
    known
}

/// Shared count fields for MCP and LSP. Locations are added by each transport.
pub fn model_info_json(model: &Model) -> Value {
    model_info_json_with_locals(model, &accepted_model_locals(model))
}

/// Complete model facts with the same accepted locals used for source origins.
pub(crate) fn model_info_json_with_locals(model: &Model, locals: &ModelLocals) -> Value {
    model_info_json_with_locals_and_timing(model, Some(locals), &TimingAnalysis::for_model(model))
}

/// Project one request's shared timing and accepted-local facts. A caller
/// without local facts retains the same accepted-parser collection boundary.
pub(crate) fn model_info_json_with_locals_and_timing(
    model: &Model,
    locals: Option<&ModelLocals>,
    timing: &TimingAnalysis,
) -> Value {
    let collected_locals;
    let locals = match locals {
        Some(locals) => locals,
        None => {
            collected_locals = accepted_model_locals(model);
            &collected_locals
        }
    };
    // Partition each final declaration list once. A new dimension must not
    // trigger another walk over every other dimension's declarations.
    let split_names = |kinds: &[&str]| {
        let mut aggregate = Vec::new();
        let mut dimensions: HashMap<Name, Vec<&str>> = HashMap::new();
        for decl in timing.symbols.declarations(model, kinds) {
            let name = model.name(decl.name);
            if let Some(dimension) = timing.symbols.heterogeneity(decl) {
                dimensions.entry(dimension).or_default().push(name);
            } else {
                aggregate.push(name);
            }
        }
        (aggregate, dimensions)
    };
    let (endogenous, mut by_dimension) = split_names(&["var"]);
    let (exogenous, mut shocks_by_dimension) = split_names(&["varexo", "varexo_det"]);
    let (parameters, mut params_by_dimension) = split_names(&["parameters"]);
    let mut static_vars = Vec::new();
    let mut predetermined = Vec::new();
    let mut forward_looking = Vec::new();
    let mut mixed = Vec::new();
    for &name in &endogenous {
        if crate::engine::control::cancelled() {
            break;
        }
        match timing.lookup(name).map(|t| t.class) {
            Some(TimingClass::Mixed) => mixed.push(name),
            Some(TimingClass::ForwardLooking) => forward_looking.push(name),
            Some(TimingClass::Predetermined) => predetermined.push(name),
            _ => static_vars.push(name),
        }
    }
    let summary = model.summary();
    let model_locals = model_locals_json_with_facts(model, locals, Some(timing));
    let mut equation_counts: HashMap<Name, usize> = HashMap::new();
    for block in &model.heterogeneous_models {
        *equation_counts.entry(block.dimension).or_default() += block
            .equations
            .iter()
            .filter(|eq| !eq.is_local && !eq.static_tag)
            .count();
    }
    let heterogeneous_dimensions: Vec<Value> = heterogeneous_dimension_names(model)
        .into_iter()
        .map(|dimension| {
            let names = by_dimension.remove(&dimension).unwrap_or_default();
            let shocks = shocks_by_dimension.remove(&dimension).unwrap_or_default();
            let params = params_by_dimension.remove(&dimension).unwrap_or_default();
            let mut static_vars = Vec::new();
            let mut predetermined = Vec::new();
            let mut forward_looking = Vec::new();
            let mut mixed = Vec::new();
            for &name in &names {
                if crate::engine::control::cancelled() {
                    break;
                }
                match timing.lookup(name).map(|info| info.class) {
                    Some(TimingClass::Mixed) => mixed.push(name),
                    Some(TimingClass::ForwardLooking) => forward_looking.push(name),
                    Some(TimingClass::Predetermined) => predetermined.push(name),
                    _ => static_vars.push(name),
                }
            }
            let n_equations = equation_counts.get(&dimension).copied().unwrap_or_default();
            json!({
                "dimension": model.name(dimension),
                "n_endogenous": names.len(),
                "endogenous": names,
                "n_exogenous": shocks.len(),
                "exogenous": shocks,
                "n_parameters": params.len(),
                "parameters": params,
                "n_equations": n_equations,
                "static": static_vars,
                "predetermined": predetermined,
                "forward_looking": forward_looking,
                "mixed": mixed,
            })
        })
        .collect();
    let mut result = json!({
        "n_endogenous": endogenous.len(),
        "endogenous": endogenous,
        "n_exogenous": exogenous.len(),
        "exogenous": exogenous,
        "n_parameters": parameters.len(),
        "parameters": parameters,
        "n_equations": aggregate_count(model),
        "static": static_vars,
        "predetermined": predetermined,
        "forward_looking": forward_looking,
        "mixed": mixed,
        "n_static": static_vars.len(),
        "n_predetermined": predetermined.len(),
        "n_forward_looking": forward_looking.len(),
        "n_mixed": mixed.len(),
        "n_state_variables": predetermined.len() + mixed.len(),
        "n_jumpers": forward_looking.len() + mixed.len(),
        "n_model_equations": summary.n_model_equations,
        "n_steady_state_equations": summary.n_steady_state_equations,
        "n_initval_entries": summary.n_initval_entries,
        "is_linear": summary.is_linear,
        "has_model_block": summary.has_model_block,
        "has_steady_state_model_block": summary.has_steady_state_model_block,
        "has_initval_block": summary.has_initval_block,
        "has_shocks_block": summary.has_shocks_block,
    });
    result["heterogeneity_dimensions"] = Value::Array(heterogeneous_dimensions);
    result["model_locals"] = model_locals;
    result
}

#[cfg(test)]
thread_local! {
    pub(crate) static MODEL_INFO_LOCAL_FACT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LOCAL_USE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Accepted locals for a model-information response and its source origins.
pub(crate) fn accepted_model_locals(model: &Model) -> ModelLocals {
    #[cfg(test)]
    MODEL_INFO_LOCAL_FACT_BUILDS.with(|builds| builds.set(builds.get() + 1));
    ModelLocals::collect_before(
        model,
        crate::engine::diagnostics::parse_preflight::first_refusal(model)
            .map(|refusal| refusal.order),
    )
}

/// Parsed model-local declarations and definitions shared by MCP and LSP.
/// Source origins are attached by the transport that owns the source map.
pub(crate) fn model_locals_json_with_facts(
    model: &Model,
    facts: &ModelLocals,
    timing: Option<&TimingAnalysis>,
) -> Value {
    // A local-only query needs timing only if an identifier is presented.
    let fallback = std::cell::LazyCell::new(|| TimingAnalysis::for_model(model));
    let declarations: Vec<Value> = facts
        .declarations
        .iter()
        .map(|declaration| {
            let mut row = json!({ "name": model.name(declaration.name) });
            if let Some(tex_name) = &declaration.tex_name {
                row["tex_name"] = json!(tex_name);
            }
            row
        })
        .collect();
    let local_uses: HashSet<_> = facts
        .uses
        .iter()
        .take_while(|_| !crate::engine::control::cancelled())
        .map(|usage| {
            #[cfg(test)]
            LOCAL_USE_VISITS.update(|n| n + 1);
            (usage.equation_index, usage.name, usage.span)
        })
        .collect();
    let definitions: Vec<Value> = facts
        .definitions
        .iter()
        .map(|definition| {
            let written = &model.written_equations[definition.equation_index];
            let equation = &written.equation;
            let expression_text = equation.rhs.trim();
            let idents: Vec<Value> = model
                .exprs
                .walk_idents(definition.rhs_expr)
                .map(|reference| {
                    let timing = timing.unwrap_or_else(|| &fallback);
                    let is_local = local_uses.contains(&(
                        definition.equation_index,
                        reference.name,
                        reference.span,
                    ));
                    let class = identifier_class(model, reference.name, is_local);
                    let mut ident = json!({
                        "name": model.name(reference.name),
                        "timing": reference.timing,
                        "dynare_timing": if definition.dimension.is_some() {
                            reference.timing
                        } else {
                            timing.aggregate_dynare_offset(reference.name, reference.timing)
                        },
                        "class": class.as_str(),
                    });
                    if class == IdentClass::Endogenous
                        && let Some(info) =
                            timing.for_reference(reference.name, definition.dimension)
                    {
                        ident["timing_class"] = json!(info.class.label());
                    }
                    ident
                })
                .collect();
            let mut row = json!({
                "name": model.name(definition.name),
                "dimension": definition.dimension.map(|dimension| model.name(dimension)),
                "text": equation.text,
                "expression": expression_text,
            });
            row["idents"] = Value::Array(idents);
            row
        })
        .collect();
    let mut locals = json!({});
    locals["declarations"] = Value::Array(declarations);
    locals["definitions"] = Value::Array(definitions);
    locals
}

const MACRO_INCOMPLETE_MESSAGE: &str = "Macro expansion is incomplete";

/// Shared by MCP and the LSP commands so both transports report the same status.
pub(crate) fn macro_incomplete_status() -> Value {
    json!({"status": "incomplete", "message": MACRO_INCOMPLETE_MESSAGE})
}

pub(crate) fn incomplete_model_status(model: &Model, includes_complete: bool) -> Option<Value> {
    if let Some(cause) = model
        .invocation_analysis
        .as_ref()
        .and_then(|analysis| analysis.failure.as_ref())
    {
        return Some(json!({"status":"incomplete", "message":cause}));
    }
    if !includes_complete {
        Some(model_incomplete_status())
    } else if model.macro_incomplete() {
        Some(macro_incomplete_status())
    } else if !crate::engine::workspace::model_map::parser_complete(model) {
        Some(model_incomplete_status())
    } else {
        None
    }
}

pub(crate) fn model_incomplete_status() -> Value {
    json!({"status": "incomplete", "message": "Model expansion is incomplete"})
}

/// Applied work limits, from engine receipts rather than diagnostic prose.
pub(crate) fn macro_work_limits(model: &Model, root: Option<&str>) -> Vec<Value> {
    let mut seen = HashSet::new();
    model
        .incomplete_reasons
        .iter()
        .filter_map(|reason| {
            let name = reason.limit_name?;
            if name == "request cancelled" || !seen.insert(name) {
                return None;
            }
            macro_limit_record(reason, root)
        })
        .collect()
}

pub(crate) fn macro_limit_record(
    reason: &crate::engine::language::macro_expand::IncompleteReason,
    root: Option<&str>,
) -> Option<Value> {
    let name = reason.limit_name?;
    if name == "request cancelled" {
        return None;
    }
    let ceiling = reason.limit_ceiling;
    Some(
        json!({"code":"MACRO_LIMIT","limit":name,"ceiling":ceiling.map(|bound|bound.0),
        "unit":ceiling.map(|bound|bound.1),"root":root,
        "affected":"macro expansion and dependent model analysis",
        "omitted":"authoritative model counts and complete navigation"}),
    )
}

/// Optional `incomplete_reasons` retain shared causes and diagnostic sentences.
pub(crate) fn model_incomplete_status_with_reasons(reasons: &[Value]) -> Value {
    let mut status = model_incomplete_status();
    if !reasons.is_empty() {
        status["incomplete_reasons"] = Value::Array(reasons.to_vec());
    }
    status
}

fn e061_reasons(
    records: &crate::engine::workspace::IncludeRecords,
) -> Vec<(Span, &'static str, String)> {
    crate::engine::diagnostics::check_e060::check_e061(records)
        .into_iter()
        .map(|diagnostic| (diagnostic.span, "E061", diagnostic.message))
        .collect()
}

/// Diagnostic incomplete causes plus captured unfinished Dynare statements.
pub fn incomplete_reason_records(
    model: &Model,
    includes: Option<&crate::engine::workspace::IncludeRecords>,
) -> Vec<(Span, &'static str, String)> {
    if let Some(cause) = model
        .invocation_analysis
        .as_ref()
        .and_then(|analysis| analysis.failure.as_ref())
    {
        return vec![(
            model.model_block.unwrap_or_default(),
            "ANALYSIS_EQUATION_SELECTION_UNAVAILABLE",
            cause.clone(),
        )];
    }
    // Missing includes suppress possibly downstream unknown names and I211,
    // as in workspace diagnostics. Independent proven macro Errors remain.
    if let Some(records) = includes
        && !records.unresolved.is_empty()
    {
        let mut reasons = incomplete_reason_records(model, None);
        reasons.retain(|(_, code, _)| !matches!(*code, "E001" | "E063" | "I211" | "PARSE_REFUSED"));
        reasons.extend(e061_reasons(records));
        return reasons;
    }
    // Match analyze_positions: official macro Errors before I211.
    let e062 = crate::engine::diagnostics::check_e060::check_e062(model);
    if !e062.is_empty() {
        return e062
            .into_iter()
            .map(|diagnostic| (diagnostic.span, "E062", diagnostic.message))
            .collect();
    }
    if !model.macro_type_errors.is_empty() {
        let mut seen = HashSet::new();
        return model
            .macro_type_errors
            .iter()
            .filter_map(|(span, code, message)| {
                seen.insert((*span, *code, message.clone())).then_some((
                    *span,
                    *code,
                    message.clone(),
                ))
            })
            .collect();
    }
    if !model.incomplete_reasons.is_empty() || model.macro_incomplete_span.is_some() {
        let e064 = crate::engine::diagnostics::check_e060::check_e064(model);
        if !e064.is_empty() {
            return e064
                .into_iter()
                .map(|diagnostic| (diagnostic.span, "E064", diagnostic.message))
                .collect();
        }
        if !model.incomplete_reasons.is_empty() {
            return model
                .incomplete_reasons
                .iter()
                .map(|reason| (reason.span, reason.code, reason.message.clone()))
                .collect();
        }
        if let Some(span) = model.macro_incomplete_span {
            return vec![(
                span,
                "I211",
                "Macro expansion is incomplete; some model checks were withheld.".to_string(),
            )];
        }
    }
    let mut reasons: Vec<_> = crate::engine::diagnostics::check_parse::check_parse(model)
        .into_iter()
        .filter(|diagnostic| diagnostic.code == "E001")
        .map(|diagnostic| (diagnostic.span, "E001", diagnostic.message))
        .collect();
    // Presentation completeness also observes accepted but unfinished command
    // and block records. These causes are not new language diagnostics.
    reasons.extend(
        model
            .statements
            .iter()
            .filter(|row| !row.native && !row.complete)
            .map(|row| {
                let block = row.kind == crate::engine::language::model::StatementKind::Block;
                (
                    row.keyword_span,
                    if block {
                        "INCOMPLETE_BLOCK"
                    } else {
                        "INCOMPLETE_STATEMENT"
                    },
                    format!(
                        "{} '{}' was not completely parsed.",
                        if block { "Block" } else { "Statement" },
                        row.name
                    ),
                )
            }),
    );
    if let Some(refusal) = crate::engine::diagnostics::parse_preflight::first_refusal(model)
        && !reasons
            .iter()
            .any(|(_, _, message)| message == &refusal.cause)
    {
        reasons.insert(0, (refusal.span, "PARSE_REFUSED", refusal.cause));
    }
    reasons
}

/// An incomplete cause with verified written locations. Both transports use
/// this conversion; no caller derives a resource name from diagnostic prose.
pub(crate) struct IncompleteCause {
    pub code: &'static str,
    pub message: String,
    pub origin: Option<crate::engine::workspace::IncludeSite>,
    pub include_chain: Vec<crate::engine::workspace::IncludeSite>,
    pub limit: Option<Value>,
}

impl IncompleteCause {
    pub(crate) fn outcome_json(&self) -> Value {
        let mut result = json!({"code":self.code,"message":self.message,
            "available":"verified emitted prefix and already established facts",
            "omitted":"authoritative model counts, complete source navigation and edits that need the complete model"});
        if let Some(limit) = &self.limit {
            result["limit"] = limit.clone();
        }
        result
    }
}

pub(crate) fn incomplete_causes(
    workspace: &mut crate::engine::workspace::Workspace,
    root: &str,
    model: &Model,
) -> Vec<IncompleteCause> {
    let includes = workspace.include_records(root).cloned();
    let limits = macro_work_limits(model, Some(root));
    incomplete_reason_records(model, includes.as_ref())
        .into_iter()
        .map(|(span, code, message)| {
            let (origin, include_chain) = workspace.incomplete_cause_origin(root, span, code);
            let limit = model
                .incomplete_reasons
                .iter()
                .find(|reason| {
                    reason.span == span && reason.code == code && reason.message == message
                })
                .and_then(|reason| reason.limit_name)
                .and_then(|name| limits.iter().find(|limit| limit["limit"] == name))
                .cloned();
            IncompleteCause {
                code,
                message,
                origin,
                include_chain,
                limit,
            }
        })
        .collect()
}

/// The same include/companion rows, with each transport retaining its path keys.
pub(crate) fn related_files_json(
    includes: &crate::engine::workspace::IncludeRecords,
    companions: &[crate::engine::workspace::companion::CompanionRecord],
    path: impl Fn(&std::path::Path) -> String,
) -> Value {
    let row = |kind: &str, filename: &str, resolved: Option<&std::path::Path>| {
        let mut result =
            json!({ "kind": kind, "filename": filename, "resolved": resolved.is_some() });
        if let Some(resolved) = resolved {
            result["path"] = json!(path(resolved));
        }
        result
    };
    let rows = includes
        .resolved
        .iter()
        .map(|include| row("include", &include.filename, Some(&include.path)))
        .chain(
            includes
                .unresolved
                .iter()
                .map(|include| row("include", &include.filename, None)),
        )
        .chain(
            companions
                .iter()
                .map(|record| row(record.kind.as_str(), &record.name, record.path.as_deref())),
        )
        .collect();
    Value::Array(rows)
}

pub(crate) fn heterogeneous_dimension_names(model: &Model) -> Vec<Name> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for name in model
        .heterogeneity_dimensions
        .iter()
        .map(|dimension| dimension.name)
        .chain(
            model
                .endogenous
                .iter()
                .chain(model.exogenous.iter())
                .chain(model.parameters.iter())
                .filter_map(|decl| decl.heterogeneity.map(|(name, _)| name)),
        )
        .chain(
            model
                .heterogeneous_models
                .iter()
                .map(|block| block.dimension),
        )
    {
        if seen.insert(name) {
            names.push(name);
        }
    }
    names
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    #[test]
    fn local_identifier_classes_keep_their_own_equation_and_dimension() {
        // Scanning the entire use list for each identifier made Model Info
        // quadratic. Identical local names in separate trees must stay distinct.
        for count in [1, 3, 25] {
            let dims: Vec<_> = (0..count).map(|i| format!("h{i}")).collect();
            let mut source = format!(
                "heterogeneity_dimension {}; var y; parameters p; varexo e;\n",
                dims.join(",")
            );
            for d in &dims {
                source.push_str(&format!("var(heterogeneity={d}) x{d}; parameters(heterogeneity={d}) p{d}; varexo(heterogeneity={d}) e{d};\n"));
            }
            source.push_str("model; y=p*y(-1)+e; end;\n");
            for d in dims.iter().rev() {
                source.push_str(&format!("model(heterogeneity={d}); #base=p{d}; #scaled=base*x{d}(-1); x{d}=scaled+e{d}; end;\n"));
            }
            let model = crate::parse(&source);
            let facts = accepted_model_locals(&model);
            LOCAL_USE_VISITS.set(0);
            let response = model_info_json_with_locals(&model, &facts);
            let definitions = &response["model_locals"]["definitions"];
            assert_eq!(response["endogenous"], json!(["y"]));
            for (i, d) in dims.iter().enumerate() {
                let row = &response["heterogeneity_dimensions"][i];
                assert_eq!(row["dimension"], *d);
                assert_eq!(row["endogenous"], json!([format!("x{d}")]));
                assert_eq!(row["parameters"], json!([format!("p{d}")]));
                assert_eq!(row["exogenous"], json!([format!("e{d}")]));
                assert_eq!(row["n_equations"], 1);
                let def = &definitions[(count - i) * 2 - 1];
                assert_eq!(def["dimension"], *d);
                assert_eq!(def["idents"][0]["class"], "model_local");
                assert_eq!(def["idents"][1]["class"], "endogenous");
                assert_eq!(def["idents"][1]["timing"], -1);
            }
            assert!(
                LOCAL_USE_VISITS.get() <= facts.uses.len(),
                "{} inspections for {} local uses",
                LOCAL_USE_VISITS.get(),
                facts.uses.len()
            );
        }
    }
}
