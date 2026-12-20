//! Dynare 7.2 semi-structural refusals on the written `.mod` file.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::constructor::VarLhs;
use crate::engine::language::expr::{BinOp, ExprId, ExprKind, UnOp};
use crate::engine::language::intern::Name;
use crate::engine::language::model::{
    Model, NamedModelOperatorKind, PacTargetComponentRow, PacTargetInfoBlock, PacTargetInfoRow,
    SemiStructuralCommand, SemiStructuralKind, SemiStructuralOption, SemiStructuralValue,
    WrittenExpression,
};
use crate::engine::language::span::Span;

fn error(span: Span, code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(span, Severity::Error, code, message)
}

fn warning(span: Span, code: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(span, Severity::Warning, code, message)
}

fn option<'a>(command: &'a SemiStructuralCommand, name: &str) -> Option<&'a SemiStructuralOption> {
    command
        .options
        .iter()
        .rev()
        .find(|option| option.name.eq_ignore_ascii_case(name))
}

fn symbol_option(command: &SemiStructuralCommand, name: &str) -> Option<(Name, Span)> {
    match &option(command, name)?.value {
        SemiStructuralValue::Symbol { name, span } => Some((*name, *span)),
        _ => None,
    }
}

fn expression_option<'a>(
    command: &'a SemiStructuralCommand,
    name: &str,
) -> Option<&'a WrittenExpression> {
    match &option(command, name)?.value {
        SemiStructuralValue::Expression(expression) => Some(expression),
        _ => None,
    }
}

fn tags_option<'a>(command: &'a SemiStructuralCommand, name: &str) -> Option<&'a [(String, Span)]> {
    match &option(command, name)?.value {
        SemiStructuralValue::Tags(tags) => Some(tags),
        _ => None,
    }
}

fn kind_label(kind: SemiStructuralKind) -> &'static str {
    match kind {
        SemiStructuralKind::VarModel => "var_model",
        SemiStructuralKind::TrendComponentModel => "trend_component_model",
        SemiStructuralKind::VarExpectationModel => "var_expectation_model",
        SemiStructuralKind::PacModel => "pac_model",
    }
}

fn required(command: &SemiStructuralCommand, name: &str) -> Diagnostic {
    error(
        command.span,
        "E439",
        format!(
            "You must pass the '{name}' option to the '{}' statement.",
            kind_label(command.kind)
        ),
    )
}

/// ParsingDriver and shared parse-level name/option checks. A parse refusal
/// prevents Dynare from running checkPass or transformPass.
pub fn check_parse(model: &Model) -> Vec<Diagnostic> {
    let mut out = named_callbacks(model).diagnostics;
    out.sort_by_key(|diag| (diag.span.start, diag.span.end));
    out.into_iter().take(1).collect()
}

/// Successful Parse callbacks share the diagnostic pass's ordered checks.
/// Raw command/operator rows remain available when a callback is refused.
#[derive(Default)]
pub(crate) struct NamedCallbacks {
    pub commands: HashSet<usize>,
    pub operators: HashSet<usize>,
    pub variable_lookups: HashSet<usize>,
    pub complete: bool,
    pub frontier: Option<usize>,
    pub cause: Option<String>,
    pub cause_span: Option<Span>,
    diagnostics: Vec<Diagnostic>,
}

pub(crate) fn named_callbacks(model: &Model) -> NamedCallbacks {
    let mut result = NamedCallbacks {
        complete: true,
        ..Default::default()
    };
    let mut out = Vec::new();
    for (index, (name, span)) in model.option_twice.iter().enumerate() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if model.semi_structural_commands.iter().any(|command| {
            model
                .fact_receipts
                .get("option_duplicate_callback")
                .and_then(|rows| rows.get(index))
                .is_some_and(|receipt| {
                    command
                        .active_tokens
                        .contains(&receipt.parse_order.saturating_sub(1))
                })
        }) {
            out.push(error(
                *span,
                "E271",
                format!("option {name} declared twice"),
            ));
        }
    }
    let mut model_names: HashSet<(SemiStructuralKind, Name)> = HashSet::new();
    let mut option_refusal_orders = HashMap::new();
    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let before = out.len();
        let refuse_at = |result: &mut NamedCallbacks, order: usize, cause: String, span: Span| {
            if result.frontier.is_none_or(|prior| order < prior) {
                result.frontier = Some(order);
                result.cause = Some(cause);
                result.cause_span = Some(span);
            }
        };
        let mut seen_options = HashSet::new();
        let duplicate_option = command.options.iter().find(|option| {
            !command.kind.option_can_repeat(&option.name)
                && !seen_options.insert(option.name.to_ascii_lowercase())
        });
        if let Some(option) = duplicate_option {
            option_refusal_orders.insert(command.parse_order, option.callback_order);
            refuse_at(
                &mut result,
                option.callback_order,
                format!("option {} declared twice", option.name),
                option.span,
            );
        }
        let duplicate_option = duplicate_option.is_some();
        match command.kind {
            SemiStructuralKind::VarModel => {
                if option(command, "model_name").is_none() {
                    out.push(required(command, "model_name"));
                } else if option(command, "eqtags").is_none() {
                    out.push(required(command, "eqtags"));
                }
            }
            SemiStructuralKind::TrendComponentModel => {
                for name in ["model_name", "eqtags", "targets"] {
                    if crate::engine::control::cancelled() {
                        return Default::default();
                    }
                    if option(command, name).is_none() {
                        out.push(required(command, name));
                        break;
                    }
                }
            }
            SemiStructuralKind::VarExpectationModel => {
                // Its discount is an ordinary expression, not a model
                // expression. ParsingDriver refuses forbidden symbol uses
                // while reading it, before checking the discount's form.
                if let Some(refusal) = expression_option(command, "discount")
                    .and_then(|discount| discount.expr)
                    .and_then(|id| {
                        crate::engine::diagnostics::check_mom::outside_model_expression(model, id)
                    })
                {
                    let cause = refusal.message.clone();
                    out.push(refusal);
                    result.complete = false;
                    refuse_at(
                        &mut result,
                        command.active_tokens.end,
                        cause,
                        out.get(before).map_or(command.span, |row| row.span),
                    );
                    continue;
                }
                let variable = symbol_option(command, "variable");
                let expression = expression_option(command, "expression");
                if variable.is_some() && expression.is_some() {
                    out.push(error(
                        command.span,
                        "E441",
                        "You can't pass both the 'variable' or the 'expression' options to the var_expectation_model statement.",
                    ));
                } else if variable.is_none() && expression.is_none() {
                    out.push(error(
                        command.span,
                        "E441",
                        "You must pass either the 'variable' or the 'expression' option to the var_expectation_model statement.",
                    ));
                }
                // ParsingDriver calls SymbolTable::getID directly here. An
                // unknown variable aborts the pin without a diagnostic line.
                if let Some((name, _)) = variable
                    && model
                        .symbol_kind_in_context(name, command.symbol_type_context)
                        .is_none()
                {
                    result.complete = false;
                    refuse_at(
                        &mut result,
                        command.active_tokens.end,
                        format!(
                            "The variable '{}' is unknown; the named model callback did not complete.",
                            model.name(name)
                        ),
                        variable.map_or(command.span, |(_, span)| span),
                    );
                    continue;
                }
                if variable.is_some()
                    && expression.is_none()
                    && command.callback_completed
                    && !duplicate_option
                {
                    result.variable_lookups.insert(command.parse_order);
                }
                if let Some(discount) = expression_option(command, "discount")
                    && !valid_var_discount(model, discount)
                {
                    out.push(error(
                        discount.span,
                        "E442",
                        "The discount factor must be a constant expression or a parameter",
                    ));
                }
                if let Some(row) = option(command, "time_shift")
                    && let SemiStructuralValue::Integer { text, span } = &row.value
                    && text.parse::<i32>().is_ok_and(|shift| shift > 0)
                {
                    out.push(error(
                        *span,
                        "E443",
                        "The 'time_shift' option must be a non-positive integer",
                    ));
                }
                for name in ["model_name", "auxiliary_model_name", "horizon"] {
                    if crate::engine::control::cancelled() {
                        return Default::default();
                    }
                    if option(command, name).is_none() {
                        out.push(required(command, name));
                        break;
                    }
                }
            }
            SemiStructuralKind::PacModel => {
                if let Some((discount, span)) = symbol_option(command, "discount") {
                    if model
                        .symbol_kind_in_context(discount, command.symbol_type_context)
                        .is_none()
                    {
                        out.push(error(
                            span,
                            "E058",
                            format!("Unknown symbol: {}.", model.name(discount)),
                        ));
                    } else if !model.parameter_in_context(discount, command.symbol_type_context) {
                        out.push(error(
                            span,
                            "E444",
                            format!("{} is not a parameter", model.name(discount)),
                        ));
                    }
                } else {
                    out.push(required(command, "discount"));
                }
                if option(command, "model_name").is_none() {
                    out.push(required(command, "model_name"));
                }
            }
        }
        if command.callback_completed
            && out.len() == before
            && !duplicate_option
            && let Some((name, span)) = symbol_option(command, "model_name")
            && !model_names.insert((command.kind, name))
        {
            let article = match command.kind {
                SemiStructuralKind::VarModel => "VAR model",
                SemiStructuralKind::TrendComponentModel => "trend component model",
                SemiStructuralKind::VarExpectationModel => "var_expectation_model",
                SemiStructuralKind::PacModel => "PAC model",
            };
            out.push(error(
                span,
                "E440",
                format!(
                    "a {article} already exists with the name {}",
                    model.name(name)
                ),
            ));
        }
        if command.callback_completed && out.len() == before && !duplicate_option {
            result.commands.insert(command.parse_order);
        } else {
            result.complete = false;
            let cause = out
                .get(before)
                .map(|row| row.message.clone())
                .unwrap_or_else(|| {
                    "The named model command did not complete its Parse callback.".into()
                });
            refuse_at(
                &mut result,
                command.active_tokens.end,
                cause,
                out.get(before).map_or(command.span, |row| row.span),
            );
        }
    }
    for block in &model.deterministic_trends {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for row in &block.rows {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if let Some(refusal) = row.expression.expr.and_then(|id| {
                crate::engine::diagnostics::check_mom::outside_model_expression(model, id)
            }) {
                if result
                    .frontier
                    .is_none_or(|prior| row.callback_order < prior)
                {
                    result.frontier = Some(row.callback_order);
                    result.cause = Some(refusal.message.clone());
                    result.cause_span = Some(refusal.span);
                }
                out.push(refusal);
                continue;
            }
            if model
                .symbol_kind_in_context(row.name, row.expression.symbol_type_context)
                .is_none()
            {
                if result
                    .frontier
                    .is_none_or(|prior| row.callback_order < prior)
                {
                    result.frontier = Some(row.callback_order);
                    result.cause = Some(format!("Unknown symbol: {}.", model.name(row.name)));
                    result.cause_span = Some(row.name_span);
                }
                out.push(error(
                    row.name_span,
                    "E058",
                    format!("Unknown symbol: {}.", model.name(row.name)),
                ));
            }
        }
    }
    for (index, operator) in model.named_model_operators.iter().enumerate() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let before = out.len();
        if model.semi_structural_commands.iter().any(|command| {
            command
                .active_tokens
                .contains(&operator.callback_order.saturating_sub(1))
                && option_refusal_orders
                    .get(&command.parse_order)
                    .is_some_and(|order| *order < operator.callback_order)
        }) {
            result.complete = false;
            continue;
        }
        let label = match operator.kind {
            NamedModelOperatorKind::VarExpectation => "var_expectation",
            NamedModelOperatorKind::PacExpectation => "pac_expectation",
            NamedModelOperatorKind::PacTargetNonstationary => "pac_target_nonstationary",
        };
        if operator.scope == crate::engine::language::constructor::DataTreeScope::Epilogue {
            out.push(error(
                operator.operator_span,
                "E445",
                format!("The '{label}' operator is forbidden in 'epilogue'."),
            ));
        } else if matches!(
            operator.scope,
            crate::engine::language::constructor::DataTreeScope::Occbin(_)
        ) {
            out.push(error(
                operator.operator_span,
                "E182",
                format!("The '{label}' operator is forbidden in 'occbin_constraints'."),
            ));
        }
        if out.len() == before {
            result.operators.insert(index);
        } else {
            result.complete = false;
            if result
                .frontier
                .is_none_or(|prior| operator.callback_order < prior)
            {
                result.frontier = Some(operator.callback_order);
                result.cause = out.get(before).map(|row| row.message.clone());
                result.cause_span = out.get(before).map(|row| row.span);
            }
        }
    }
    result.complete &= out.is_empty();
    result.diagnostics = out;
    result
}

fn valid_var_discount(model: &Model, expression: &WrittenExpression) -> bool {
    let Some(id) = expression.expr else {
        return true;
    };
    let node = model.exprs.get(id);
    if node.interned.is_some() || matches!(node.kind, ExprKind::Number) {
        return true;
    }
    matches!(&node.kind, ExprKind::Ident { name, timing: 0, .. } if model.parameter_in_context(*name, expression.symbol_type_context))
}

/// PAC target fields and the independent deterministic-trend warning.
pub fn check_check(model: &Model) -> Vec<Diagnostic> {
    check_check_with_usage(model, &std::cell::OnceCell::new())
}

pub(crate) fn check_check_with_usage<'a>(
    model: &'a Model,
    usage: &std::cell::OnceCell<super::usage::Usage<'a>>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let mut target_infos: BTreeMap<&str, Vec<&crate::engine::language::model::PacTargetInfoBlock>> =
        BTreeMap::new();
    for block in &model.pac_target_info {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        target_infos
            .entry(model.name(block.name))
            .or_default()
            .push(block);
    }
    let pac_commands: BTreeMap<_, _> = model
        .semi_structural_commands
        .iter()
        .filter(|command| command.kind == SemiStructuralKind::PacModel)
        .filter_map(|command| {
            symbol_option(command, "model_name").map(|(name, _)| (model.name(name), command))
        })
        .collect();
    // PacModelTable::checkPass walks its sorted growth, auxname, then kind
    // maps. A refusal exits immediately, before target-info field checks.
    for field in ["growth", "auxname", "kind"] {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for (name, command) in &pac_commands {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let Some(row) = option(command, field) else {
                continue;
            };
            if target_infos.contains_key(name) {
                let article = if field == "auxname" { "an" } else { "a" };
                return vec![error(
                    row.span,
                    "E437",
                    format!(
                        "for PAC model '{name}', it is not possible to declare {article} '{field}' option in the 'pac_model' command when there is also a 'pac_target_info' block"
                    ),
                )];
            }
            if field == "kind" && option(command, "auxiliary_model_name").is_none() {
                return vec![error(
                    row.span,
                    "E437",
                    format!(
                        "for PAC model '{name}', it is not possible to declare a 'kind' option in the 'pac_model' command since this is a MCE model"
                    ),
                )];
            }
        }
    }
    for (name, blocks) in target_infos {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let span = blocks[0].span;
        let mut target = false;
        let mut nonstationary_aux = false;
        let mut nonstationary_component = false;
        let mut components = Vec::new();
        for block in blocks {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            for row in &block.rows {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                match row {
                    PacTargetInfoRow::Target(_) => target = true,
                    PacTargetInfoRow::AuxnameTargetNonstationary { .. } => nonstationary_aux = true,
                    PacTargetInfoRow::Component(component) => components.push(component),
                }
            }
        }
        if !target {
            return vec![error(
                span,
                "E438",
                format!("the block 'pac_target_info({name})' is missing the 'target' statement"),
            )];
        }
        if !nonstationary_aux {
            return vec![error(
                span,
                "E438",
                format!(
                    "the block 'pac_target_info({name})' is missing the 'auxname_target_nonstationary' statement"
                ),
            )];
        }
        for component in components {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let auxname = component
                .rows
                .iter()
                .any(|row| matches!(row, PacTargetComponentRow::Auxname { .. }));
            let kind = component.rows.iter().rev().find_map(|row| match row {
                PacTargetComponentRow::Kind { text, .. } => Some(text.as_str()),
                _ => None,
            });
            let growth = component
                .rows
                .iter()
                .any(|row| matches!(row, PacTargetComponentRow::Growth(_)));
            if !auxname {
                return vec![error(
                    component.span,
                    "E438",
                    format!("the block 'pac_target_info({name})' is missing the 'auxname' statement in some 'component'"),
                ).with_display_keyword(component.keyword_span, "component")];
            }
            let Some(kind) = kind else {
                return vec![error(
                    component.span,
                    "E438",
                    format!("the block 'pac_target_info({name})' is missing the 'kind' statement in some 'component'"),
                ).with_display_keyword(component.keyword_span, "component")];
            };
            if kind.eq_ignore_ascii_case("ll") && growth {
                return vec![error(
                    component.span,
                    "E438",
                    format!(
                        "in the block 'pac_target_info({name})', a component of 'kind ll' (i.e. stationary) has a 'growth' option. This is not permitted."
                    ),
                )];
            }
            if kind.eq_ignore_ascii_case("dd") || kind.eq_ignore_ascii_case("dl") {
                nonstationary_component = true;
            }
        }
        if !nonstationary_component {
            return vec![error(
                span,
                "E438",
                format!(
                    "the block 'pac_target_info({name})' must contain at least one nonstationary component (i.e. of 'kind' equal to either 'dd' or 'dl')."
                ),
            )];
        }
    }
    // Reading an undeclared name in these model-expression slots creates an
    // implicit exogenous in Dynare. If the main model never uses it, checkPass
    // refuses with the existing unused-exogenous sentence. PAC growth (both
    // option and component row) exempts its exogenous names from that check.
    let unused = unused_implicit_exogenous(model, usage);
    if let Some((_, span)) = unused.first() {
        let names = unused
            .iter()
            .map(|(name, _)| model.name(*name))
            .collect::<Vec<_>>()
            .join(" ");
        return vec![error(
            *span,
            "E021",
            format!(
                "{names} not used in model block. To bypass this error, use the `nostrict` option. This may lead to crashes or unexpected behavior."
            ),
        )];
    }
    for block in &model.deterministic_trends {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for row in &block.rows {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if model.final_kind_or_written_if_excluded(row.name) != Some("var") {
                out.push(warning(
                    row.name_span,
                    "W206",
                    format!(
                        "Warning: Non-variable symbol used in deterministic_trends: {}",
                        model.name(row.name)
                    ),
                ));
            }
        }
    }
    out
}

fn unused_implicit_exogenous<'a>(
    model: &'a Model,
    shared: &std::cell::OnceCell<super::usage::Usage<'a>>,
) -> Vec<(Name, Span)> {
    if model.semi_structural_commands.is_empty() && model.pac_target_info.is_empty() {
        return Vec::new();
    }
    let mut declared: HashSet<Name> = model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.deterministic_exogenous)
        .chain(&model.parameters)
        .chain(&model.model_local_variables)
        .map(|decl| decl.name)
        .collect();
    declared.extend(model.mod_file_locals.iter().copied());
    for equation in model.equations.iter().filter(|equation| equation.is_local) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if let Some(lhs) = equation.lhs_expr {
            declared.extend(model.exprs.walk_idents(lhs).map(|reference| reference.name));
        }
    }
    let usage = shared.get_or_init(|| super::usage::Usage::new(model));
    let exempt = usage.exogenous_exemptions();
    let used_in_model = usage.model_names();
    let mut expressions = Vec::new();
    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if command.kind == SemiStructuralKind::VarExpectationModel
            && let Some(expression) = expression_option(command, "expression")
        {
            expressions.push(expression);
        }
    }
    for block in &model.pac_target_info {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for row in &block.rows {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            match row {
                PacTargetInfoRow::Target(expression) => expressions.push(expression),
                PacTargetInfoRow::Component(component) => {
                    expressions.push(&component.component);
                }
                PacTargetInfoRow::AuxnameTargetNonstationary { .. } => {}
            }
        }
    }
    let mut seen = HashSet::new();
    let mut unused = Vec::new();
    for expression in expressions {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some(id) = expression.expr else { continue };
        for reference in model.exprs.walk_idents(id) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if declared.contains(&reference.name)
                || exempt.contains(&reference.name)
                || !seen.insert(reference.name)
            {
                continue;
            }
            if !used_in_model.contains(&reference.name) {
                unused.push((reference.name, reference.span));
            }
        }
    }
    unused.sort_by_key(|(_, span)| span.start);
    unused
}

fn tagged_equation<'a>(
    model: &'a Model,
    tag: &str,
) -> Option<&'a crate::engine::language::model::Equation> {
    model.equations.iter().find(|equation| {
        !equation.is_local
            && (equation.name == tag
                || equation
                    .tag_map
                    .get("name")
                    .is_some_and(|value| value == tag))
    })
}

fn selected_equations<'a>(
    model: &'a Model,
    command: &SemiStructuralCommand,
) -> Vec<(&'a crate::engine::language::model::Equation, String, Span)> {
    let mut out = Vec::new();
    if let Some(tags) = tags_option(command, "eqtags") {
        for (tag, span) in tags {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if let Some(equation) = tagged_equation(model, tag) {
                out.push((equation, tag.clone(), *span));
            }
        }
    }
    out
}

fn model_names(model: &Model, kind: SemiStructuralKind) -> HashSet<Name> {
    model
        .semi_structural_commands
        .iter()
        .filter(|command| command.kind == kind)
        .filter_map(|command| symbol_option(command, "model_name").map(|(name, _)| name))
        .collect()
}

#[derive(Clone, Copy)]
struct ResolvedRef {
    name: Name,
    timing: i32,
    span: Span,
}

#[derive(Clone, Copy)]
struct ResolvedOperator {
    kind: NamedModelOperatorKind,
    name: Name,
    span: Span,
}

fn local_rhs(model: &Model, name: Name, before: u32) -> Option<ExprId> {
    model
        .equations
        .iter()
        .rev()
        .filter(|equation| equation.is_local && equation.span.start < before)
        .find(|equation| {
            equation.lhs_expr.is_some_and(|lhs| {
                matches!(&model.exprs.get(lhs).kind, ExprKind::Ident { name: lhs_name, .. } if *lhs_name == name)
            })
        })
        .and_then(|equation| equation.rhs_expr)
}

fn resolved_refs(model: &Model, id: ExprId) -> Vec<ResolvedRef> {
    let mut out = Vec::new();
    collect_refs(model, id, 0, None, &mut HashSet::new(), &mut out);
    out
}

fn collect_refs(
    model: &Model,
    id: ExprId,
    offset: i32,
    origin: Option<Span>,
    visiting: &mut HashSet<Name>,
    out: &mut Vec<ResolvedRef>,
) {
    match &model.exprs.get(id).kind {
        ExprKind::Ident {
            name,
            timing,
            ident_span,
            ..
        } => {
            if let Some(rhs) = local_rhs(model, *name, ident_span.start) {
                if visiting.insert(*name) {
                    collect_refs(
                        model,
                        rhs,
                        offset.saturating_add(*timing),
                        origin.or(Some(*ident_span)),
                        visiting,
                        out,
                    );
                    visiting.remove(name);
                }
            } else {
                out.push(ResolvedRef {
                    name: *name,
                    timing: offset.saturating_add(*timing),
                    span: origin.unwrap_or(*ident_span),
                });
            }
        }
        ExprKind::Unary { arg, .. }
        | ExprKind::SteadyState { arg }
        | ExprKind::Expectation { arg, .. } => {
            collect_refs(model, *arg, offset, origin, visiting, out);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_refs(model, *lhs, offset, origin, visiting, out);
            collect_refs(model, *rhs, offset, origin, visiting, out);
        }
        ExprKind::Call { args, .. } => {
            for arg in args {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                collect_refs(model, *arg, offset, origin, visiting, out);
            }
        }
        ExprKind::Number | ExprKind::String | ExprKind::Error | ExprKind::PathNamespace { .. } => {}
    }
}

fn resolved_operators(model: &Model, id: ExprId) -> Vec<ResolvedOperator> {
    // Only retained parser operators can contribute a resolved operator.
    // Ordinary equations and local definitions need no traversal without one.
    if model.named_model_operators.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    collect_operators(model, id, None, &mut HashSet::new(), &mut out);
    out
}

#[cfg(test)]
thread_local! {
    static OPERATOR_NODE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn collect_operators(
    model: &Model,
    id: ExprId,
    origin: Option<Span>,
    visiting: &mut HashSet<Name>,
    out: &mut Vec<ResolvedOperator>,
) {
    #[cfg(test)]
    OPERATOR_NODE_VISITS.with(|visits| visits.set(visits.get() + 1));
    let node = model.exprs.get(id);
    match &node.kind {
        ExprKind::Ident {
            name, ident_span, ..
        } => {
            if let Some(rhs) = local_rhs(model, *name, ident_span.start)
                && visiting.insert(*name)
            {
                collect_operators(model, rhs, origin.or(Some(*ident_span)), visiting, out);
                visiting.remove(name);
            }
        }
        ExprKind::Unary { arg, .. }
        | ExprKind::SteadyState { arg }
        | ExprKind::Expectation { arg, .. } => {
            collect_operators(model, *arg, origin, visiting, out);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_operators(model, *lhs, origin, visiting, out);
            collect_operators(model, *rhs, origin, visiting, out);
        }
        ExprKind::Call { args, .. } => {
            if let Some(operator) = model
                .named_model_operators
                .iter()
                .find(|operator| operator.span == node.span)
            {
                out.push(ResolvedOperator {
                    kind: operator.kind,
                    name: operator.name,
                    span: origin.unwrap_or(operator.name_span),
                });
            }
            for arg in args {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                collect_operators(model, *arg, origin, visiting, out);
            }
        }
        ExprKind::Number | ExprKind::String | ExprKind::Error | ExprKind::PathNamespace { .. } => {}
    }
}

#[cfg(test)]
mod operator_work_tests {
    use super::*;
    use crate::engine::language::parser::parse;

    #[test]
    fn operator_free_model_does_not_walk_local_expression_trees() {
        // Guards every ordinary equation repeatedly expanding its model locals
        // while looking for operators that the parser did not retain.
        let model = parse("var y;model;# first=y(-1);# second=first+1;y=second;end;");
        assert!(model.named_model_operators.is_empty());
        OPERATOR_NODE_VISITS.with(|visits| visits.set(0));
        assert!(check_transform(&model).is_empty());
        assert_eq!(
            OPERATOR_NODE_VISITS.with(std::cell::Cell::get),
            0,
            "operator-free input must not recurse through equation and local expressions"
        );
    }

    #[test]
    fn retained_operators_resolve_nested_local_uses_and_ignore_removed_uses() {
        // Guards treating operator inventory presence as a resolved use: nested
        // locals retain the outer written cause, while removed equations do not fire.
        let model = parse("var y;model;# first=var_expectation(nope);# second=first;y=second;end;");
        assert!(!model.named_model_operators.is_empty());
        let diagnostics = check_transform(&model);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].code, "E447");
        let span = diagnostics[0].span;
        assert_eq!(
            &model.source[span.start as usize..span.end as usize],
            "second"
        );

        let model = parse(
            "var y;model;# first=var_expectation(nope);[name='Y'] y=first;end;model_remove('Y');",
        );
        assert!(!model.named_model_operators.is_empty());
        assert!(check_transform(&model).is_empty());
    }
}

fn equation_refs(
    model: &Model,
    equation: &crate::engine::language::model::Equation,
) -> Vec<ResolvedRef> {
    let mut out = Vec::new();
    if let Some(lhs) = equation.lhs_expr {
        out.extend(resolved_refs(model, lhs));
    }
    if let Some(rhs) = equation.rhs_expr {
        out.extend(resolved_refs(model, rhs));
    }
    out
}

fn equation_operators(
    model: &Model,
    equation: &crate::engine::language::model::Equation,
) -> Vec<ResolvedOperator> {
    let mut out = Vec::new();
    if let Some(lhs) = equation.lhs_expr {
        out.extend(resolved_operators(model, lhs));
    }
    if let Some(rhs) = equation.rhs_expr {
        out.extend(resolved_operators(model, rhs));
    }
    out
}

/// Written clashes, including direct PAC operator and fixed generated-name
/// cases. Remaining E193/E194 rewrites stay silent without a source mapping.
pub fn check_transform(model: &Model) -> Vec<Diagnostic> {
    let var_models = model_names(model, SemiStructuralKind::VarModel);
    let trend_models = model_names(model, SemiStructuralKind::TrendComponentModel);
    let expectation_models = model_names(model, SemiStructuralKind::VarExpectationModel);
    let mut out = Vec::new();

    // ModFile::transformPass first asks for every selected tag, before checking
    // var(log). The selected tags are collected as a set there.
    let mut selected_tags = BTreeMap::<&str, Span>::new();
    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if matches!(
            command.kind,
            SemiStructuralKind::VarModel | SemiStructuralKind::TrendComponentModel
        ) && let Some(tags) = tags_option(command, "eqtags")
        {
            for (tag, span) in tags {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                selected_tags.entry(tag.as_str()).or_insert(*span);
            }
        }
    }
    for (tag, span) in &selected_tags {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if tagged_equation(model, tag).is_none() {
            out.push(error(
                *span,
                "E433",
                format!("looking for equation tag {tag} failed."),
            ));
            return out;
        }
    }

    let mut scanned = HashSet::new();
    for tag in selected_tags.keys() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if let Some(equation) = tagged_equation(model, tag) {
            scanned.insert(equation.span.start);
        }
    }
    for equation in model.equations.iter().filter(|equation| !equation.is_local) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if equation_operators(model, equation)
            .iter()
            .any(|operator| operator.kind == NamedModelOperatorKind::PacExpectation)
        {
            scanned.insert(equation.span.start);
        }
    }
    let log_names: Vec<Name> = model
        .endogenous
        .iter()
        .filter(|decl| decl.log_transform)
        .map(|decl| decl.name)
        .filter(|name| {
            model.equations.iter().any(|equation| {
                scanned.contains(&equation.span.start)
                    && equation_refs(model, equation)
                        .iter()
                        .any(|reference| reference.name == *name)
            })
        })
        .collect();
    if !log_names.is_empty() {
        let span = model
            .equations
            .iter()
            .filter(|equation| scanned.contains(&equation.span.start))
            .flat_map(|equation| equation_refs(model, equation))
            .find(|reference| log_names.contains(&reference.name))
            .map_or(Span { start: 0, end: 1 }, |reference| reference.span);
        let names = log_names
            .iter()
            .map(|name| model.name(*name))
            .collect::<Vec<_>>()
            .join(" ");
        out.push(error(
            span,
            "E432",
            format!("the following variables are declared with var(log) and therefore cannot appear in a VAR/TCM/PAC equation: {names} "),
        ));
        return out;
    }

    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if command.kind != SemiStructuralKind::TrendComponentModel {
            continue;
        }
        if let Some(tags) = tags_option(command, "targets") {
            for (tag, span) in tags {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                if tagged_equation(model, tag).is_none() {
                    out.push(error(
                        *span,
                        "E433",
                        format!("no equation is named '{tag}'"),
                    ));
                    return out;
                }
            }
        }
    }

    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if !matches!(
            command.kind,
            SemiStructuralKind::VarModel | SemiStructuralKind::TrendComponentModel
        ) {
            continue;
        }
        if let Some(diag) = check_selected_shape(model, command) {
            out.push(diag);
            return out;
        }
    }

    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if command.kind != SemiStructuralKind::VarExpectationModel {
            continue;
        }
        let Some((auxiliary, span)) = symbol_option(command, "auxiliary_model_name") else {
            continue;
        };
        if !var_models.contains(&auxiliary) && !trend_models.contains(&auxiliary) {
            let name = symbol_option(command, "model_name")
                .map(|(name, _)| model.name(name))
                .unwrap_or("");
            out.push(error(
                span,
                "E435",
                format!(
                    "var_expectation_model {name} refers to nonexistent auxiliary model {}",
                    model.name(auxiliary)
                ),
            ));
            return out;
        }
        if let Some(reason) = var_expectation_expression_reason(model, command) {
            let name = symbol_option(command, "model_name")
                .map(|(name, _)| model.name(name))
                .unwrap_or("");
            let span = expression_option(command, "expression")
                .map(|expression| expression.span)
                .or_else(|| symbol_option(command, "variable").map(|(_, span)| span))
                .unwrap_or(command.span);
            out.push(error(
                span,
                "E436",
                format!("expression in var_expectation_model {name} is not of the expected form: {reason}"),
            ));
            return out;
        }
    }
    for equation in model.equations.iter().filter(|equation| !equation.is_local) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for operator in equation_operators(model, equation) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if operator.kind == NamedModelOperatorKind::VarExpectation
                && !expectation_models.contains(&operator.name)
            {
                out.push(error(
                    operator.span,
                    "E447",
                    format!(
                        "unknown model '{}' used in var_expectation expression",
                        model.name(operator.name)
                    ),
                ));
                return out;
            }
        }
    }

    let pac_models = model_names(model, SemiStructuralKind::PacModel);
    // PacModelTable stores models in a sorted set. Transform runs the whole
    // sequence below for one model before moving to the next model name.
    let mut pac_commands: Vec<_> = model
        .semi_structural_commands
        .iter()
        .filter(|command| command.kind == SemiStructuralKind::PacModel)
        .filter_map(|command| {
            symbol_option(command, "model_name").map(|(name, span)| (command, name, span))
        })
        .collect();
    pac_commands.sort_by(|a, b| model.name(a.1).cmp(model.name(b.1)));
    let mut generated_vars = HashSet::new();
    for (command, name, name_span) in pac_commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if let Some(growth) = expression_option(command, "growth")
            && let Some(span) = written_nonlinear_growth(model, growth)
        {
            out.push(error(
                span,
                "E448",
                "PAC growth must be a linear combination of variables",
            ));
            return out;
        }
        let target_rows = model
            .pac_target_info
            .iter()
            .filter(|block| block.name == name)
            .flat_map(|block| &block.rows);
        if let Some(target) = target_rows
            .clone()
            .filter_map(|row| match row {
                PacTargetInfoRow::Target(target) => Some(target),
                _ => None,
            })
            .next_back()
            && written_target_product_without_lhs(model, target)
        {
            out.push(error(
                    target.span,
                    "E458",
                    format!(
                        "there is no equation whose LHS is equal to the 'target' of 'pac_target_info({})'",
                        model.name(name)
                    ),
                ));
            return out;
        }
        if let Some((target_name, span)) = target_rows
            .clone()
            .filter_map(|row| match row {
                PacTargetInfoRow::AuxnameTargetNonstationary { name, span } => Some((*name, *span)),
                _ => None,
            })
            .next_back()
            && let Some(diag) = generated_pac_variable_clash(
                model,
                model.name(target_name),
                span,
                &mut generated_vars,
                true,
            )
        {
            out.push(diag);
            return out;
        }
        if let Some((auxiliary, span)) = symbol_option(command, "auxiliary_model_name")
            && !var_models.contains(&auxiliary)
            && !trend_models.contains(&auxiliary)
        {
            out.push(error(
                span,
                "E446",
                "aux_model_name not recognized as VAR model or Trend Component model",
            ));
            return out;
        }
        // Dynare matches the target equation before it checks PAC operator
        // uses. A direct E193 therefore wins over a later missing-use E449.
        if let Some(block) = model
            .pac_target_info
            .iter()
            .find(|block| block.name == name)
            && let Some(diag) = direct_target_equation_refusal(model, block)
        {
            out.push(diag);
            return out;
        }
        let uses: Vec<_> = model
            .equations
            .iter()
            .filter(|equation| !equation.is_local)
            .filter_map(|equation| {
                equation_operators(model, equation)
                    .into_iter()
                    .find(|operator| {
                        operator.kind == NamedModelOperatorKind::PacExpectation
                            && operator.name == name
                    })
            })
            .collect();
        if uses.is_empty() {
            out.push(error(
                name_span,
                "E449",
                format!(
                    "the model does not contain the 'pac_expectation({})' operator.",
                    model.name(name)
                ),
            ));
            return out;
        }
        if uses.len() > 1 {
            out.push(error(
                uses[1].span,
                "E450",
                format!(
                    "It is not possible to use 'pac_expectation({})' in several equations.",
                    model.name(name)
                ),
            ));
            return out;
        }
        if let Some(diag) =
            pac_generated_name_clash(model, command, name, &var_models, &mut generated_vars)
        {
            out.push(diag);
            return out;
        }
    }
    for (index, equation) in model
        .equations
        .iter()
        .filter(|equation| !equation.is_local)
        .enumerate()
    {
        for operator in equation_operators(model, equation) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if operator.kind == NamedModelOperatorKind::PacExpectation
                && !pac_models.contains(&operator.name)
            {
                out.push(error(
                    operator.span,
                    "E451",
                    format!(
                        "in equation {}, the pac_expectation operator references an unknown pac_model",
                        equation_label(model, index)
                    ),
                ));
                return out;
            }
        }
    }
    for (index, equation) in model
        .equations
        .iter()
        .filter(|equation| !equation.is_local)
        .enumerate()
    {
        for operator in equation_operators(model, equation) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if operator.kind == NamedModelOperatorKind::PacTargetNonstationary
                && (!pac_models.contains(&operator.name)
                    || !model
                        .pac_target_info
                        .iter()
                        .any(|block| block.name == operator.name))
            {
                out.push(error(
                    operator.span,
                    "E452",
                    format!("in equation {}, the pac_target_nonstationary operator does not match a corresponding 'pac_target_info' block", equation_label(model, index)),
                ));
                return out;
            }
        }
    }
    out
}

fn equation_label(model: &Model, target_index: usize) -> String {
    let equations: Vec<_> = model
        .equations
        .iter()
        .filter(|equation| !equation.is_local)
        .collect();
    let mut used: HashSet<String> = equations
        .iter()
        .filter_map(|equation| equation.tag_map.get("name"))
        .filter(|name| !name.is_empty())
        .cloned()
        .collect();
    for (index, equation) in equations.into_iter().enumerate() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if let Some(explicit) = equation.tag_map.get("name").filter(|name| !name.is_empty()) {
            if index == target_index {
                return explicit.clone();
            }
            continue;
        }
        let lhs_name = equation.lhs_expr.and_then(|lhs| {
            if let ExprKind::Ident { name, .. } = &model.exprs.get(lhs).kind {
                is_endogenous(model, *name).then(|| model.name(*name).to_string())
            } else {
                None
            }
        });
        let label = lhs_name
            .filter(|name| !used.contains(name))
            .unwrap_or_else(|| (index + 1).to_string());
        used.insert(label.clone());
        if index == target_index {
            return label;
        }
    }
    (target_index + 1).to_string()
}

fn written_declaration(model: &Model, name: &str) -> Option<Span> {
    model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.deterministic_exogenous)
        .chain(&model.parameters)
        .chain(&model.model_local_variables)
        .find(|decl| model.name(decl.name) == name)
        .map(|decl| decl.span)
        .or_else(|| {
            model
                .trend_vars
                .iter()
                .find(|decl| model.name(decl.name) == name)
                .map(|decl| decl.span)
        })
}

fn generated_pac_variable_clash(
    model: &Model,
    name: &str,
    written_name_span: Span,
    generated_vars: &mut HashSet<String>,
    target_nonstationary: bool,
) -> Option<Diagnostic> {
    let (code, operator) = if target_nonstationary {
        ("E457", "pac_target_nonstationary")
    } else {
        ("E456", "pac_expectation")
    };
    if let Some(span) = written_declaration(model, name) {
        return Some(error(
            span,
            code,
            format!(
                "the variable/parameter '{name}' conflicts with a variable that will be generated for a '{operator}' expression. Please rename it."
            ),
        ));
    }
    if !generated_vars.insert(name.to_string()) {
        return Some(error(
            written_name_span,
            code,
            format!(
                "the variable/parameter '{name}' conflicts with a variable that will be generated for a '{operator}' expression. Please rename it."
            ),
        ));
    }
    None
}

fn pac_generated_name_clash(
    model: &Model,
    command: &SemiStructuralCommand,
    name: Name,
    var_models: &HashSet<Name>,
    generated_vars: &mut HashSet<String>,
) -> Option<Diagnostic> {
    let pac = model.name(name);
    let auxiliary = symbol_option(command, "auxiliary_model_name").map(|(name, _)| name);
    let has_var = auxiliary.is_some_and(|name| var_models.contains(&name));
    let target_infos = model
        .pac_target_info
        .iter()
        .filter(|block| block.name == name);

    if option(command, "growth").is_some() {
        let generated = format!("{pac}_pac_growth_neutrality_correction");
        if let Some(span) = written_declaration(model, &generated) {
            return Some(error(
                span,
                "E453",
                format!(
                    "The variable/parameter '{generated}' conflicts with the auxiliary parameter that will be generated for the growth neutrality correction of the '{pac}' PAC model. Please rename that parameter."
                ),
            ));
        }
    }
    if target_infos.clone().next().is_none() {
        if auxiliary.is_none() {
            let aux = symbol_option(command, "auxname");
            let aux_name = aux
                .map(|(name, _)| model.name(name).to_string())
                .unwrap_or_else(|| format!("mce_Z1_{pac}"));
            if let Some(diag) = generated_pac_variable_clash(
                model,
                &aux_name,
                aux.map_or(command.span, |(_, span)| span),
                generated_vars,
                false,
            ) {
                return Some(diag);
            }
            let generated = format!("mce_alpha_{pac}_1");
            if let Some(span) = written_declaration(model, &generated) {
                return Some(error(
                    span,
                    "E454",
                    format!(
                        "The variable/parameter '{generated}' conflicts with a parameter that will be generated for the '{pac}' PAC model. Please rename it."
                    ),
                ));
            }
        } else {
            if has_var {
                let generated = format!("h_{pac}_constant");
                if let Some(span) = written_declaration(model, &generated) {
                    return Some(error(
                        span,
                        "E455",
                        format!(
                            "the variable/parameter '{generated}' conflicts with some auxiliary parameter that will be generated for the '{pac}' PAC model. Please rename that parameter."
                        ),
                    ));
                }
            }
            let aux = symbol_option(command, "auxname");
            let aux_name = aux
                .map(|(name, _)| model.name(name).to_string())
                .unwrap_or_else(|| format!("pac_expectation_{pac}"));
            if let Some(diag) = generated_pac_variable_clash(
                model,
                &aux_name,
                aux.map_or(command.span, |(_, span)| span),
                generated_vars,
                false,
            ) {
                return Some(diag);
            }
        }
        return None;
    }

    if auxiliary.is_none() {
        let generated = format!("mce_alpha_{pac}_1");
        if let Some(span) = written_declaration(model, &generated) {
            return Some(error(
                span,
                "E454",
                format!(
                    "The variable/parameter '{generated}' conflicts with a parameter that will be generated for the '{pac}' PAC model. Please rename it."
                ),
            ));
        }
    }
    let mut component_idx = 0;
    for block in target_infos {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for row in &block.rows {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if let PacTargetInfoRow::Component(component) = row {
                component_idx += 1;
                let name_component = format!("{pac}_component{component_idx}");
                if has_var {
                    let generated = format!("h_{name_component}_constant");
                    if let Some(span) = written_declaration(model, &generated) {
                        return Some(error(
                            span,
                            "E455",
                            format!(
                                "the variable/parameter '{generated}' conflicts with some auxiliary parameter that will be generated for the '{pac}' PAC model. Please rename that parameter."
                            ),
                        ));
                    }
                }
                if let Some((aux_name, span)) = component.rows.iter().rev().find_map(|field| {
                    if let PacTargetComponentRow::Auxname { name, span } = field {
                        Some((model.name(*name), *span))
                    } else {
                        None
                    }
                }) && let Some(diag) =
                    generated_pac_variable_clash(model, aux_name, span, generated_vars, false)
                {
                    return Some(diag);
                }
                if component
                    .rows
                    .iter()
                    .any(|row| matches!(row, PacTargetComponentRow::Growth(_)))
                {
                    let generated = format!("{name_component}_pac_growth_neutrality_correction");
                    if let Some(span) = written_declaration(model, &generated) {
                        return Some(error(
                            span,
                            "E455",
                            format!(
                                "the variable/parameter '{generated}' conflicts with some auxiliary parameter that will be generated for the '{pac}' PAC model. Please rename that parameter."
                            ),
                        ));
                    }
                }
            }
        }
    }
    None
}

// A product of two directly written endogenous/exogenous names stays nonlinear
// through Dynare's unary and diff substitutions. Other growth forms need the
// rewritten expression before we can mirror their matcher refusal.
fn written_nonlinear_growth(model: &Model, growth: &WrittenExpression) -> Option<Span> {
    let id = growth.expr?;
    let ExprKind::Binary {
        op: BinOp::Mul,
        lhs,
        rhs,
    } = &model.exprs.get(id).kind
    else {
        return None;
    };
    let variable = |id| match &model.exprs.get(id).kind {
        ExprKind::Ident { name, .. } => is_endogenous(model, *name) || is_exogenous(model, *name),
        _ => false,
    };
    (variable(*lhs) && variable(*rhs)).then_some(growth.span)
}

// Only the direct X*X target is decided here. Dynare can add an equation for
// a unary or diff target during transformation, so those shapes stay silent.
fn written_target_product_without_lhs(model: &Model, target: &WrittenExpression) -> bool {
    let Some(id) = target.expr else { return false };
    let ExprKind::Binary {
        op: BinOp::Mul,
        lhs,
        rhs,
    } = &model.exprs.get(id).kind
    else {
        return false;
    };
    let (ExprKind::Ident { name: left, .. }, ExprKind::Ident { name: right, .. }) =
        (&model.exprs.get(*lhs).kind, &model.exprs.get(*rhs).kind)
    else {
        return false;
    };
    if left != right || !is_endogenous(model, *left) {
        return false;
    }
    !model.equations.iter().filter(|equation| !equation.is_local).any(|equation| {
        equation.lhs_expr.is_some_and(|lhs| {
            let ExprKind::Binary {
                op: BinOp::Mul,
                lhs,
                rhs,
            } = &model.exprs.get(lhs).kind else { return false };
            matches!((&model.exprs.get(*lhs).kind, &model.exprs.get(*rhs).kind),
                (ExprKind::Ident { name: a, .. }, ExprKind::Ident { name: b, .. }) if a == left && b == right)
        })
    })
}

/// Three target-equation branches in `PacModelTable::transformPass` are decided
/// by the written RHS when no rewrite can change the target or component terms.
/// All other shapes stay in E193's rewrite-dependent remainder.
fn direct_target_equation_refusal(model: &Model, block: &PacTargetInfoBlock) -> Option<Diagnostic> {
    if !model.equation_surgery.is_empty() || model.endogenous.iter().any(|decl| decl.log_transform)
    {
        return None;
    }
    if model
        .pac_target_info
        .iter()
        .filter(|other| other.name == block.name)
        .count()
        != 1
    {
        return None;
    }
    let target = block.rows.iter().find_map(|row| match row {
        PacTargetInfoRow::Target(value) => Some(value),
        _ => None,
    })?;
    let target_name = direct_endogenous(model, target.expr?)?;
    let mut equations = model
        .equations
        .iter()
        .filter(|equation| !equation.is_local)
        .filter(|equation| {
            equation
                .lhs_expr
                .and_then(|lhs| direct_endogenous(model, lhs))
                == Some(target_name)
        });
    let equation = equations.next()?;
    if equations.next().is_some() || equation.static_tag || equation.dynamic_tag {
        return None;
    }
    // `simplifyEquations()` visits every equation before PAC matching. An
    // unclassified direct assignment can become a constant or fail during
    // that rewrite, even if the target RHS itself is plainly wrong. Require
    // a positive nonconstant proof for every competing direct assignment.
    for other in model.equations.iter().filter(|other| !other.is_local) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if std::ptr::eq(other, equation)
            || other
                .lhs_expr
                .and_then(|lhs| direct_endogenous(model, lhs))
                .is_none()
        {
            continue;
        }
        if !other
            .rhs_expr
            .is_some_and(|rhs| certain_nonconstant_assignment(model, rhs))
        {
            return None;
        }
    }
    let mut components = Vec::new();
    for row in &block.rows {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let PacTargetInfoRow::Component(component) = row else {
            continue;
        };
        let name = direct_endogenous(model, component.component.expr?)?;
        if components.contains(&name) {
            return None;
        }
        for field in &component.rows {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if let PacTargetComponentRow::Growth(growth) = field
                && !direct_growth_is_safe(model, growth)
            {
                return None;
            }
        }
        components.push(name);
    }
    if components.is_empty() {
        return None;
    }
    let rhs = equation.rhs_expr?;
    let model_name = model.name(block.name);
    let sentence = if direct_nonlinear_rhs(model, rhs) {
        format!(
            "the model equation defining the 'target' of 'pac_target_info({model_name})' is not of the right form (should be a linear combination of endogenous variables)"
        )
    } else {
        let terms = stable_direct_terms(direct_rhs_terms(model, rhs)?)?;
        if let Some(extra) = terms.iter().find(|name| !components.contains(name)) {
            format!(
                "the model equation defining the 'target' of 'pac_target_info({model_name})' contains a variable ({}) that is not declared as a 'component'",
                model.name(*extra)
            )
        } else if components.iter().any(|name| !terms.contains(name)) {
            format!(
                "a 'component' of 'pac_target_info({model_name})' does not appear in the model equation defining the 'target'"
            )
        } else {
            return None;
        }
    };
    Some(error(model.exprs.get(rhs).span, "E193", sentence))
}

/// One direct exogenous additive term, unique in the whole RHS, survives
/// constant-endogenous substitution. Calls, division, powers and unresolved
/// nodes can fail earlier in simplification and cannot prove this branch.
fn certain_nonconstant_assignment(model: &Model, id: ExprId) -> bool {
    fn plain_tree(model: &Model, id: ExprId) -> bool {
        match &model.exprs.get(id).kind {
            ExprKind::Ident { .. } | ExprKind::Number => true,
            ExprKind::Unary { arg, .. } => plain_tree(model, *arg),
            ExprKind::Binary {
                op: BinOp::Add | BinOp::Sub | BinOp::Mul,
                lhs,
                rhs,
            } => plain_tree(model, *lhs) && plain_tree(model, *rhs),
            _ => false,
        }
    }
    fn additive_occurrences(model: &Model, id: ExprId, name: Name) -> usize {
        match &model.exprs.get(id).kind {
            ExprKind::Ident { name: found, .. } => usize::from(*found == name),
            ExprKind::Unary { arg, .. } => additive_occurrences(model, *arg, name),
            ExprKind::Binary {
                op: BinOp::Add | BinOp::Sub,
                lhs,
                rhs,
            } => additive_occurrences(model, *lhs, name) + additive_occurrences(model, *rhs, name),
            _ => 0,
        }
    }
    if !plain_tree(model, id) {
        return false;
    }
    let refs: Vec<_> = model.exprs.walk_idents(id).collect();
    refs.iter().any(|reference| {
        is_exogenous(model, reference.name)
            && refs
                .iter()
                .filter(|other| other.name == reference.name)
                .count()
                == 1
            && additive_occurrences(model, id, reference.name) == 1
    })
}

fn direct_endogenous(model: &Model, id: ExprId) -> Option<Name> {
    match &model.exprs.get(id).kind {
        ExprKind::Ident {
            name, timing: 0, ..
        } if is_endogenous(model, *name) => Some(*name),
        _ => None,
    }
}

fn direct_constant(model: &Model, id: ExprId) -> bool {
    match &model.exprs.get(id).kind {
        ExprKind::Number => true,
        ExprKind::Ident {
            name, timing: 0, ..
        } => model.final_kind_or_written_if_excluded(*name) == Some("parameters"),
        ExprKind::Unary { arg, .. } => direct_constant(model, *arg),
        ExprKind::Binary {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul,
            lhs,
            rhs,
        } => direct_constant(model, *lhs) && direct_constant(model, *rhs),
        _ => false,
    }
}

/// A whole written product survives additive simplification unless one of
/// these variables was substituted from a constant equation (guarded above).
/// A product nested inside a sum may cancel, so it is not proof of refusal.
fn direct_nonlinear_rhs(model: &Model, id: ExprId) -> bool {
    let ExprKind::Binary {
        op: BinOp::Mul,
        lhs,
        rhs,
    } = &model.exprs.get(id).kind
    else {
        return false;
    };
    direct_endogenous(model, *lhs).is_some() && direct_endogenous(model, *rhs).is_some()
}

/// Each term has either an exact written numeric coefficient or an unresolved
/// parameter coefficient. A repeated unresolved coefficient is left quiet.
fn direct_rhs_terms(model: &Model, id: ExprId) -> Option<Vec<(Name, Option<f64>)>> {
    direct_rhs_terms_signed(model, id, 1.0)
}

fn direct_rhs_terms_signed(
    model: &Model,
    id: ExprId,
    sign: f64,
) -> Option<Vec<(Name, Option<f64>)>> {
    if direct_constant(model, id) {
        return Some(Vec::new());
    }
    if let Some(name) = direct_endogenous(model, id) {
        return Some(vec![(name, Some(sign))]);
    }
    match &model.exprs.get(id).kind {
        ExprKind::Unary { op, arg } => {
            direct_rhs_terms_signed(model, *arg, if *op == UnOp::Neg { -sign } else { sign })
        }
        ExprKind::Binary { op, lhs, rhs } if matches!(op, BinOp::Add | BinOp::Sub) => {
            let mut left = direct_rhs_terms_signed(model, *lhs, sign)?;
            let right_sign = if *op == BinOp::Sub { -sign } else { sign };
            left.extend(direct_rhs_terms_signed(model, *rhs, right_sign)?);
            Some(left)
        }
        ExprKind::Binary {
            op: BinOp::Mul,
            lhs,
            rhs,
        } => match (
            direct_endogenous(model, *lhs),
            direct_endogenous(model, *rhs),
        ) {
            (Some(name), None) if direct_constant(model, *rhs) => Some(vec![(
                name,
                direct_numeric_constant(model, *rhs).map(|coefficient| sign * coefficient),
            )]),
            (None, Some(name)) if direct_constant(model, *lhs) => Some(vec![(
                name,
                direct_numeric_constant(model, *lhs).map(|coefficient| sign * coefficient),
            )]),
            _ => None,
        },
        _ => None,
    }
}

fn direct_numeric_constant(model: &Model, id: ExprId) -> Option<f64> {
    match &model.exprs.get(id).kind {
        ExprKind::Number => {
            let span = model.exprs.get(id).span;
            model
                .source
                .get(span.start as usize..span.end as usize)?
                .parse()
                .ok()
        }
        ExprKind::Unary { op, arg } => {
            let value = direct_numeric_constant(model, *arg)?;
            Some(if *op == UnOp::Neg { -value } else { value })
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let left = direct_numeric_constant(model, *lhs)?;
            let right = direct_numeric_constant(model, *rhs)?;
            match op {
                BinOp::Add => Some(left + right),
                BinOp::Sub => Some(left - right),
                BinOp::Mul => Some(left * right),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Collapse only exact written numeric cancellation. A repeated nonzero term
/// may be simplified by Dynare in ways this source checker does not model.
fn stable_direct_terms(terms: Vec<(Name, Option<f64>)>) -> Option<Vec<Name>> {
    let mut names = Vec::new();
    for (name, _) in &terms {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if !names.contains(name) {
            names.push(*name);
        }
    }
    let mut present = Vec::new();
    for name in names {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let coefficients: Vec<_> = terms
            .iter()
            .filter(|(term, _)| *term == name)
            .map(|(_, weight)| *weight)
            .collect();
        if coefficients.len() == 1 {
            if coefficients[0] != Some(0.0) {
                present.push(name);
            }
            continue;
        }
        let sum: f64 = coefficients
            .into_iter()
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .sum();
        if sum == 0.0 {
            continue;
        }
        return None;
    }
    Some(present)
}

/// The accepted PAC audit model uses `growth diff(x(-1))`, already present in
/// its ordinary model equation. Dynare reuses that diff auxiliary. A growth
/// expression needing a new helper could refuse before the target RHS check.
fn direct_growth_is_safe(model: &Model, growth: &WrittenExpression) -> bool {
    let Some(id) = growth.expr else { return false };
    if direct_rhs_terms(model, id).is_some() {
        return true;
    }
    let ExprKind::Call { callee, args } = &model.exprs.get(id).kind else {
        return false;
    };
    if !model.name(*callee).eq_ignore_ascii_case("diff") || args.len() != 1 {
        return false;
    }
    let ExprKind::Ident {
        name, timing: -1, ..
    } = &model.exprs.get(args[0]).kind
    else {
        return false;
    };
    model
        .equations
        .iter()
        .filter(|equation| !equation.is_local)
        .any(|equation| {
            model.exprs.iter().any(|(_, expression)| {
                expression.span.start >= equation.span.start
                    && expression.span.end <= equation.span.end
                    && match &expression.kind {
                        ExprKind::Call {
                            callee: found,
                            args: found_args,
                        } if found == callee && found_args.len() == 1 => {
                            matches!(&model.exprs.get(found_args[0]).kind,
                                ExprKind::Ident { name: found_name, timing: -1, .. }
                                    if found_name == name)
                        }
                        _ => false,
                    }
            })
        })
}

fn is_endogenous(model: &Model, name: Name) -> bool {
    model.final_kind_or_written_if_excluded(name) == Some("var")
}

fn is_exogenous(model: &Model, name: Name) -> bool {
    matches!(
        model.final_kind_or_written_if_excluded(name),
        Some("varexo" | "varexo_det")
    )
}

fn check_selected_shape(model: &Model, command: &SemiStructuralCommand) -> Option<Diagnostic> {
    let var = command.kind == SemiStructuralKind::VarModel;
    let family = if var {
        "VAR model"
    } else {
        "trend component model"
    };
    let rows = selected_equations(model, command);
    for (equation, tag, _) in &rows {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let lhs = equation.lhs_expr?;
        let facts = model.var_lhs.get(&lhs);
        let written_refs;
        let lhs_refs = match facts {
            Some(VarLhs::Variable(_, reference)) => std::slice::from_ref(reference),
            Some(VarLhs::Diff(_, references)) => references,
            _ => {
                written_refs = resolved_refs(model, lhs)
                    .into_iter()
                    .map(|reference| (reference.name, reference.timing))
                    .collect::<Vec<_>>();
                &written_refs
            }
        };
        if lhs_refs.iter().any(|&(name, _)| {
            model.final_kind_or_written_if_excluded(name) == Some("model_local_variable")
        }) {
            if matches!(facts, Some(VarLhs::Variable(..))) {
                return Some(error(
                    equation.span,
                    "E434",
                    "you can only have endogenous variables or unary ops on LHS of VAR",
                ));
            }
            // The original VAR table cannot establish a diff identity through
            // an unsubstituted model-local variable.
            return None;
        }
        let endos: HashSet<_> = lhs_refs
            .iter()
            .copied()
            .filter(|&(name, _)| is_endogenous(model, name))
            .collect();
        let other = lhs_refs.iter().any(|&(name, _)| {
            is_exogenous(model, name)
                || model.final_kind_or_written_if_excluded(name) == Some("parameters")
        });
        if endos.len() != 1 || other {
            let text = if var {
                "A VAR may only have one endogenous variable on the LHS. "
            } else {
                "A trend component model may only have one endogenous variable on the LHS. "
            };
            return Some(error(
                equation.span,
                "E434",
                format!("in Equation {tag}. {text}"),
            ));
        }
        if endos.iter().next().is_some_and(|(_, timing)| *timing != 0) {
            let text = if var {
                "The variable on the LHS of a VAR may not appear with a lead or a lag. "
            } else {
                "The variable on the LHS of a trend component model may not appear with a lead or a lag. "
            };
            return Some(error(
                equation.span,
                "E434",
                format!("in Equation {tag}. {text}"),
            ));
        }
        if matches!(facts, Some(VarLhs::InvalidShape)) {
            return Some(error(
                equation.span,
                "E434",
                "you can only have variables or unary ops on LHS of VAR",
            ));
        }
    }
    // Their RHS timing checks read the original equations after the LHS table
    // is filled. `structural` admits contemporaneous endogenous variables in a VAR.
    let structural = var && option(command, "structural").is_some();
    for (equation, tag, _) in &rows {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some(rhs) = equation.rhs_expr else {
            continue;
        };
        for reference in resolved_refs(model, rhs) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if is_endogenous(model, reference.name) {
                let text = if var {
                    if reference.timing > 0 {
                        Some("A VAR model may not have leaded endogenous variables on the RHS. ")
                    } else if reference.timing == 0 && !structural {
                        Some(
                            "A non-structural VAR model may not have contemporaneous endogenous variables on the RHS. ",
                        )
                    } else {
                        None
                    }
                } else if reference.timing >= 0 {
                    Some(
                        "A trend component model may not have leaded or contemporaneous endogenous variables on the RHS. ",
                    )
                } else {
                    None
                };
                if let Some(text) = text {
                    return Some(error(
                        reference.span,
                        "E434",
                        format!("in Equation {tag}. {text}"),
                    ));
                }
            } else if is_exogenous(model, reference.name) && reference.timing != 0 {
                return Some(error(
                    reference.span,
                    "E434",
                    format!(
                        "in Equation {tag}. A {family} may not have lagged or leaded exogenous variables on the RHS. "
                    ),
                ));
            }
        }
    }
    let mut lhs = HashSet::new();
    for (equation, _, _) in &rows {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some(VarLhs::Variable(key, _) | VarLhs::Diff(key, _)) =
            equation.lhs_expr.and_then(|id| model.var_lhs.get(&id))
        else {
            continue;
        };
        if !lhs.insert(key) {
            let text = if var {
                "The LHS variables of the VAR model are not unique"
            } else {
                "The LHS variables of the trend component model are not unique"
            };
            return Some(error(equation.span, "E434", text));
        }
    }
    None
}

fn var_expectation_expression_reason(
    model: &Model,
    command: &SemiStructuralCommand,
) -> Option<String> {
    if let Some((name, _)) = symbol_option(command, "variable") {
        if model.final_kind_or_written_if_excluded(name) == Some("parameters") {
            return Some("No variable in this expression".to_string());
        }
        if model.final_kind_or_written_if_excluded(name) == Some("varexo_det") {
            return Some(format!("Symbol {} not allowed here", model.name(name)));
        }
        if is_exogenous(model, name) {
            return Some("Variable is not an endogenous".to_string());
        }
        return None;
    }
    let expression = expression_option(command, "expression")?;
    let id = expression.expr?;
    // A single deterministic exogenous is already the written expression.
    // Its matcher refusal does not depend on unary/diff substitution.
    if let ExprKind::Ident { name, .. } = &model.exprs.get(id).kind
        && model.final_kind_or_written_if_excluded(*name) == Some("varexo_det")
    {
        return Some(format!("Symbol {} not allowed here", model.name(*name)));
    }
    let mut terms = Vec::new();
    decompose_additive(model, id, &mut terms);
    for term in terms {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let mut factor = LinearFactor::default();
        match collect_linear_factors(model, term, false, &mut factor) {
            Ok(()) => {}
            Err(Some(reason)) => return Some(reason.to_string()),
            Err(None) => return None, // unary rewrite needed before deciding
        }
        let Some((name, lag)) = factor.variable else {
            return Some("No variable in this expression".to_string());
        };
        if lag != 0 {
            return Some("lead/lags are not allowed".to_string());
        }
        if !is_endogenous(model, name) {
            return Some("Variable is not an endogenous".to_string());
        }
    }
    None
}

fn decompose_additive(model: &Model, id: ExprId, terms: &mut Vec<ExprId>) {
    match &model.exprs.get(id).kind {
        ExprKind::Binary {
            op: BinOp::Add | BinOp::Sub,
            lhs,
            rhs,
        } => {
            decompose_additive(model, *lhs, terms);
            decompose_additive(model, *rhs, terms);
        }
        ExprKind::Unary { op: UnOp::Neg, arg } => decompose_additive(model, *arg, terms),
        _ => terms.push(id),
    }
}

#[derive(Default)]
struct LinearFactor {
    variable: Option<(Name, i32)>,
    parameter: bool,
}

fn collect_linear_factors(
    model: &Model,
    id: ExprId,
    denominator: bool,
    factor: &mut LinearFactor,
) -> Result<(), Option<&'static str>> {
    match &model.exprs.get(id).kind {
        ExprKind::Number => Ok(()),
        ExprKind::Ident { name, timing, .. } => {
            if denominator {
                return Err(Some("A variable or parameter cannot appear at denominator"));
            }
            if model.final_kind_or_written_if_excluded(*name) == Some("parameters") {
                if factor.parameter {
                    return Err(Some("More than one parameter in this expression"));
                }
                factor.parameter = true;
            } else if model.final_kind_or_written_if_excluded(*name) == Some("varexo_det") {
                return Err(None);
            } else if is_endogenous(model, *name) || is_exogenous(model, *name) {
                if factor.variable.is_some() {
                    return Err(Some("More than one variable in this expression"));
                }
                factor.variable = Some((*name, *timing));
            } else {
                return Err(None);
            }
            Ok(())
        }
        ExprKind::Unary { op: UnOp::Neg, arg } => {
            collect_linear_factors(model, *arg, denominator, factor)
        }
        ExprKind::Binary {
            op: BinOp::Mul,
            lhs,
            rhs,
        } => {
            collect_linear_factors(model, *lhs, denominator, factor)?;
            collect_linear_factors(model, *rhs, denominator, factor)
        }
        ExprKind::Binary {
            op: BinOp::Div,
            lhs,
            rhs,
        } => {
            collect_linear_factors(model, *lhs, denominator, factor)?;
            collect_linear_factors(model, *rhs, !denominator, factor)
        }
        ExprKind::Binary { .. } => Err(Some("Operator not allowed in this expression")),
        ExprKind::Call { .. } => Err(None),
        _ => Err(Some(
            "Expression not allowed in linear combination of variables",
        )),
    }
}
