//! E023 / E024 / E025 / E020 undeclared-and-related diagnostics.

use std::collections::{HashMap, HashSet};

use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::expr::IdentRef;
use crate::engine::language::intern::Name;
use crate::engine::language::model::{Decl, Equation, Model};
use crate::engine::language::span::Span;

#[cfg(test)]
thread_local! {
    static EQUATION_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CAPTURED_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SUGGESTION_INPUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SUGGESTION_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SPELLING_TRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn check_e020(model: &Model) -> Vec<Diagnostic> {
    let (mut rows, _) = declaration_errors(model);
    let names = std::cell::LazyCell::new(|| UndeclaredNames::collect(model));
    let mut lookup = SingleDifference::default();
    visit_unknowns(model, &mut None, |eq, r, _| {
        rows.push(undeclared_diag(
            eq,
            r.span,
            model.name(r.name),
            r.name,
            &names,
            &mut lookup,
        ));
    });
    rows
}

/// Parse needs the first refusal in execution order. Share display rows
/// when they can fit, without rendering every typo just to discard them.
pub(crate) fn parse_refusals(model: &Model) -> (Vec<(Diagnostic, usize)>, bool) {
    if model.history.checked_reads.get().is_some() {
        return (Vec::new(), true);
    }
    let (rows, orders) = declaration_errors(model);
    let mut receipts: Vec<_> = rows.into_iter().zip(orders).collect();
    let limit =
        (super::MAX_POSITION_BYTES / size_of::<Diagnostic>()).saturating_sub(receipts.len());
    let mut pending = Vec::new();
    let mut first = None;
    let mut all_rows = true;
    // A clean immutable snapshot can also answer W020. The two walks
    // differ for removed equations, rejected roots and local targets.
    let mut reads = (model.callbacks.is_enabled()
        && receipts.is_empty()
        && model.intern.len() <= super::MAX_POSITION_BYTES
        && model.equation_surgery.is_empty()
        && model.constructor_refused_statements.is_empty())
    .then(|| vec![false; model.intern.len()]);
    visit_unknowns(model, &mut reads, |eq, r, order| {
        if first.is_none_or(|(_, _, prior)| order < prior) {
            first = Some((eq, r, order));
        }
        if pending.len() < limit {
            pending.push((eq, r, order));
        } else {
            all_rows = false;
        }
    });
    if let Some(names) = reads
        && first.is_none()
        && !crate::engine::control::cancelled()
    {
        let _ = model.history.checked_reads.set(names.into_boxed_slice());
    }
    if !all_rows {
        pending.clear();
        pending.extend(first);
    }
    let names = std::cell::LazyCell::new(|| UndeclaredNames::collect(model));
    let mut lookup = SingleDifference::default();
    for (eq, r, order) in pending {
        if crate::engine::control::cancelled() {
            return (Vec::new(), false);
        }
        receipts.push((
            undeclared_diag(eq, r.span, model.name(r.name), r.name, &names, &mut lookup),
            order,
        ));
    }
    (receipts, all_rows)
}

fn declaration_errors(model: &Model) -> (Vec<Diagnostic>, Vec<usize>) {
    #[cfg(test)]
    EQUATION_PASSES.set(EQUATION_PASSES.get() + 1);
    let mut orders = Vec::new();
    let mut out = check_e023(model, &mut orders);
    out.extend(check_e024(model, &mut orders));
    out.extend(check_e025(model, &mut orders));
    (out, orders)
}

/// Aggregate-written equations plus every per-dimension heterogeneous body, in
/// file order. The official preprocessor resolves symbols while it parses each
/// body, so the shipped walkers see both (probe `r32`: an unknown symbol in a
/// heterogeneous equation refuses at parse).
pub(crate) fn all_model_equations(model: &Model) -> Vec<&Equation> {
    let mut eqs: Vec<&Equation> = model.equations.iter().collect();
    eqs.extend(
        model
            .heterogeneous_models
            .iter()
            .flat_map(|block| block.equations.iter()),
    );
    eqs
}

/// One data tree per list: the aggregate model, then each distinct dimension.
/// `AddLocalVariable` is per tree, so a `#` name may be defined once in each.
pub(crate) fn equation_trees(model: &Model) -> Vec<Vec<&Equation>> {
    let mut agg: Vec<&Equation> = model.equations.iter().collect();
    agg.sort_by_key(|eq| eq.parse_order);
    let mut trees = vec![agg];
    let mut dimensions = HashMap::new();
    for block in &model.heterogeneous_models {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let next = trees.len();
        let index = *dimensions.entry(block.dimension).or_insert_with(|| {
            trees.push(Vec::new());
            next
        });
        trees[index].extend(&block.equations);
    }
    for tree in trees.iter_mut().skip(1) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        tree.sort_by_key(|eq| eq.parse_order);
    }
    trees
}

fn local_names(model: &Model, eqs: &[&Equation]) -> HashSet<Name> {
    eqs.iter()
        .filter_map(|eq| model_local_name(model, eq).map(|(name, _)| name))
        .collect()
}

/// Earliest `#` definition of each name, across every tree.
fn earliest_local_defs(model: &Model, trees: &[Vec<&Equation>]) -> HashMap<Name, usize> {
    let mut earliest = HashMap::new();
    for tree in trees {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for eq in tree {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let Some((name, _)) = model_local_name(model, eq) else {
                continue;
            };
            earliest
                .entry(name)
                .and_modify(|start: &mut usize| {
                    if eq.parse_order < *start {
                        *start = eq.parse_order;
                    }
                })
                .or_insert(eq.parse_order);
        }
    }
    earliest
}

fn check_e023(model: &Model, orders: &mut Vec<usize>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    let mut diagnostics = Vec::new();
    for decl in &model.predetermined {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        // ParsingDriver accepts only ordinary endogenous names at this command.
        // Later declarations and type changes cannot validate an earlier mark.
        if model.symbol_kind_in_context(decl.name, decl.symbol_type_context) == Some("var")
            && !model.heterogeneous_in_context(decl.name, decl.symbol_type_context)
        {
            continue;
        }
        if !seen.insert(decl.name) {
            continue;
        }
        let name = model.name(decl.name);
        orders.push(decl.parse_order);
        diagnostics.push(Diagnostic {
            span: decl.span,
            severity: Severity::Error,
            code: "E023".to_string(),
            message: format!(
                "Predetermined variable '{name}' is not declared as an endogenous variable."
            ),
            fix: None,
            related: Vec::new(),
            tags: Vec::new(),
            model_dimension: None,
            display_keyword: None,
            writing: None,
        });
    }
    diagnostics
}

fn check_e024(model: &Model, orders: &mut Vec<usize>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    let mut diagnostics = Vec::new();
    for usage in &model.model_expression_uses {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if usage.timing == 0
            || model.symbol_kind_in_context(usage.name, usage.context) != Some("varexo_det")
            || !seen.insert((usage.name, usage.span))
        {
            continue;
        }
        let name = model.name(usage.name);
        orders.push(usage.parse_order);
        diagnostics.push(Diagnostic {
            span: usage.full_span,
            severity: Severity::Error,
            code: "E024".to_string(),
            message: format!(
                "Exogenous deterministic variable {name} cannot be given a lead or a lag."
            ),
            fix: None,
            related: Vec::new(),
            tags: Vec::new(),
            model_dimension: None,
            display_keyword: None,
            writing: None,
        });
    }
    diagnostics
}

fn check_e025(model: &Model, orders: &mut Vec<usize>) -> Vec<Diagnostic> {
    let declared = std::cell::LazyCell::new(|| declared_symbol_names(model));
    let mut eqs = all_model_equations(model);
    eqs.sort_by_key(|eq| eq.parse_order);

    let mut seen_shadowing = HashSet::new();
    let mut diagnostics = Vec::new();

    for eq in &eqs {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some((name, span)) = model_local_name(model, eq) else {
            continue;
        };
        let wrong_type = eq
            .lhs_expr
            .and_then(|target| model.model_local_target_contexts.get(&target))
            .map(|&context| {
                model
                    .symbol_kind_in_context(name, context)
                    .is_some_and(|kind| kind != "model_local_variable")
            })
            .unwrap_or_else(|| declared.contains(&name));
        let self_use = eq
            .rhs_expr
            .is_some_and(|rhs| model.exprs.walk_idents(rhs).any(|read| read.name == name))
            && eq
                .lhs_expr
                .and_then(|target| model.model_local_target_contexts.get(&target))
                .is_some_and(|&context| model.symbol_kind_in_context(name, context).is_none());
        if (wrong_type || self_use) && seen_shadowing.insert(name) {
            orders.push(eq.active_tokens.end);
            diagnostics.push(shadowing_diag(model, name, span));
        }
    }

    // The pound-LHS refusal is per tree. A definition in an earlier tree has
    // already made the name a model local, so a later tree may use it before
    // its own definition. A use before any definition, in the tree that then
    // defines it, still refuses.
    let trees = equation_trees(model);
    let earliest = earliest_local_defs(model, &trees);
    for tree in &trees {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let first_definition = local_def_starts(model, tree);
        if first_definition.is_empty() {
            continue;
        }
        let mut visible_locals = HashSet::new();
        let mut seen_early = HashSet::new();
        for eq in tree {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let local = model_local_name(model, eq).map(|(n, _)| n);
            for r in expression_reads(model, eq) {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                if local == Some(r.name) {
                    continue;
                }
                let Some(&def_start) = first_definition.get(&r.name) else {
                    continue;
                };
                if visible_locals.contains(&r.name)
                    || declared.contains(&r.name)
                    || model
                        .model_local_variables
                        .iter()
                        .any(|decl| decl.name == r.name && decl.parse_order <= eq.parse_order)
                    || seen_early.contains(&r.name)
                {
                    continue;
                }
                if eq.parse_order >= def_start {
                    continue;
                }
                if earliest
                    .get(&r.name)
                    .is_some_and(|start| *start < def_start)
                {
                    continue;
                }
                seen_early.insert(r.name);
                let name = model.name(r.name);
                orders.push(eq.active_tokens.end);
                diagnostics.push(Diagnostic {
                    span: r.span,
                    severity: Severity::Error,
                    code: "E025".to_string(),
                    message: format!(
                        "{name} has wrong type or was already used on the right-hand side. You cannot use it on the left-hand side of a pound ('#') expression"
                    ),
                    fix: None,
                    related: Vec::new(),
                    tags: Vec::new(),
                    model_dimension: None,
                    display_keyword: None,
                    writing: None,
                });
            }
            if let Some(n) = local {
                visible_locals.insert(n);
            }
        }
    }

    for eq in &model.steady_state_equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some((name, span)) = model_local_name(model, eq) else {
            continue;
        };
        if !declared.contains(&name) || !seen_shadowing.insert(name) {
            continue;
        }
        orders.push(eq.active_tokens.end);
        diagnostics.push(shadowing_diag(model, name, span));
    }
    diagnostics
}

fn shadowing_diag(model: &Model, name: Name, span: Span) -> Diagnostic {
    let name = model.name(name);
    Diagnostic {
        span,
        severity: Severity::Error,
        code: "E025".to_string(),
        message: format!(
            "{name} has wrong type or was already used on the right-hand side. You cannot use it on the left-hand side of a pound ('#') expression"
        ),
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }
}

fn visit_unknowns<'a>(
    model: &'a Model,
    reads: &mut Option<Vec<bool>>,
    mut visit: impl FnMut(&'a Equation, IdentRef, usize),
) {
    let mut refused_roots = HashSet::new();
    // Written rows and reads normally advance in the same execution order.
    // Editable models may have been reordered, so prove it in this walk.
    let mut sorted = true;
    let mut prior = 0;
    for row in &model.written_equations {
        if crate::engine::control::cancelled() {
            return;
        }
        sorted &= prior <= row.equation.parse_order;
        prior = row.equation.parse_order;
        if model
            .constructor_refused_statements
            .contains(&row.statement_id)
        {
            refused_roots.extend(
                [row.equation.lhs_expr, row.equation.rhs_expr]
                    .into_iter()
                    .flatten(),
            );
        }
    }
    let mut written = model.written_equations.as_slice();
    // Equations a surgery statement removed still refuse an undeclared name: 7.1 resolves
    // symbols while it parses the model block, before the removal statement runs.
    let removed_equations = || {
        model
            .equation_surgery
            .iter()
            .flat_map(|surgery| surgery.removed.iter().map(|row| &row.equation))
    };
    // A `#` local is visible only inside its own tree. A name defined in
    // another tree before this use crashes 7.2 with no sentence
    // (`UnknownLocalVariableException`); a use before every definition is
    // `Unknown symbol`.
    let trees = equation_trees(model);
    let mut pounds: Vec<HashSet<Name>> =
        trees.iter().map(|tree| local_names(model, tree)).collect();
    for eq in removed_equations() {
        if crate::engine::control::cancelled() {
            return;
        }
        if let Some((name, _)) = model_local_name(model, eq) {
            pounds[0].insert(name);
        }
    }
    let earliest = earliest_local_defs(model, &trees);
    let mut eqs = all_model_equations(model);
    eqs.extend(removed_equations());
    eqs.sort_by_key(|eq| eq.parse_order);

    let mut seen = HashSet::new();
    let visibility = EquationVisibility::collect(model);
    for eq in eqs {
        if crate::engine::control::cancelled() {
            return;
        }
        // Unknown model names are reported when this reader completes. An
        // eager constructor refusal prevents that flush, including earlier rows
        // in this same execution; another completed reader keeps its own names.
        if [eq.lhs_expr, eq.rhs_expr]
            .into_iter()
            .flatten()
            .any(|id| refused_roots.contains(&id))
        {
            continue;
        }
        if eq.is_local {
            *reads = None;
        }
        for r in expression_reads(model, eq) {
            if crate::engine::control::cancelled() {
                return;
            }
            if let Some(names) = reads {
                names[r.name.index()] = true;
            }
            // The captured use also proves visibility for a removed row.
            // A later removal alone cannot establish an earlier declaration.
            if visibility.contains(model, eq, r.name) {
                continue;
            }
            let ref_name = model.name(r.name);
            if is_skipped_ref(ref_name)
                || local_hides_unknown(model, eq, r.name, eq.parse_order, &pounds, &earliest)
            {
                continue;
            }
            if model.mod_file_locals.contains(&r.name)
                || model.external_function_names.contains(&r.name)
            {
                continue;
            }
            if ref_name == "_" || ref_name.ends_with("__") {
                continue;
            }
            if !seen.insert(r.name) {
                continue;
            }
            let row = if sorted {
                while written
                    .first()
                    .is_some_and(|r| r.equation.parse_order < eq.parse_order)
                {
                    if written.len().is_multiple_of(256) && crate::engine::control::cancelled() {
                        return;
                    }
                    written = &written[1..];
                }
                written
                    .first()
                    .filter(|r| r.equation.parse_order == eq.parse_order)
            } else {
                written
                    .iter()
                    .find(|r| r.equation.parse_order == eq.parse_order)
            };
            let order = row
                .and_then(|r| model.statements.get(r.statement_id))
                .map_or(eq.active_tokens.end, |statement| statement.token_range.end);
            visit(eq, r, order);
        }
    }
}

struct UndeclaredNames<'a> {
    local: Vec<Spelling<'a>>,
    shocks: HashSet<Name>,
    assigned: HashSet<Name>,
    exo: std::collections::BTreeSet<&'a str>,
    endo: HashSet<&'a str>,
    params: HashSet<&'a str>,
    exo_underscore: bool,
}

impl<'a> UndeclaredNames<'a> {
    fn collect(model: &'a Model) -> Self {
        #[cfg(test)]
        SUGGESTION_INPUTS.set(SUGGESTION_INPUTS.get() + 1);
        let shocks: HashSet<Name> = model.shocks_vars.iter().copied().collect();
        let assigned: HashSet<Name> = model
            .param_assignments
            .iter()
            .chain(&model.helper_assignments)
            .map(|a| a.name)
            .collect();
        let exo_names: std::collections::BTreeSet<_> = model
            .final_decls(&["varexo", "varexo_det"])
            .iter()
            .map(|d| model.name(d.name))
            .collect();
        let endo_names = model
            .final_decls(&["var"])
            .iter()
            .map(|d| model.name(d.name))
            .collect();
        let param_names = model
            .final_parameters()
            .iter()
            .map(|d| model.name(d.name))
            .collect();
        let exo_underscore = exo_names.iter().any(|e| e.ends_with('_'));
        Self {
            local: declared_symbol_names(model)
                .into_iter()
                .map(|n| Spelling::new(model.name(n)))
                .collect(),
            shocks,
            assigned,
            exo: exo_names,
            endo: endo_names,
            params: param_names,
            exo_underscore,
        }
    }
}

/// Pound targets are binding names. Their written references stay available
/// to editor tools, while language reads come only from that definition's RHS.
fn expression_reads(model: &Model, eq: &Equation) -> Vec<IdentRef> {
    if eq.is_local {
        eq.rhs_expr
            .map(|rhs| model.exprs.walk_idents(rhs).collect())
            .unwrap_or_default()
    } else {
        model.ident_refs(eq)
    }
}

fn undeclared_diag<'a>(
    eq: &Equation,
    span: Span,
    ref_name: &str,
    ref_id: Name,
    names: &'a UndeclaredNames<'_>,
    lookup: &mut SingleDifference<'a>,
) -> Diagnostic {
    #[cfg(test)]
    SUGGESTION_QUERIES.set(SUGGESTION_QUERIES.get() + 1);
    let mut msg = format!("Undeclared identifier '{ref_name}' in equation");
    if !eq.name.is_empty() {
        msg.push_str(" '");
        msg.push_str(&eq.name);
        msg.push('\'');
    }
    msg.push('.');

    let ref_matches_exo_pattern = ref_name.ends_with('_') && names.exo_underscore;
    let definite_decl = names.shocks.contains(&ref_id)
        || names.assigned.contains(&ref_id)
        || ref_matches_exo_pattern;

    // Only the first choice is displayed for an unambiguous typo. A
    // definite declaration needs all three suggestions in its explanation.
    let (similar, close_match) =
        if !definite_decl && let Some(best) = lookup.best(ref_name, &names.local) {
            (vec![best], true)
        } else {
            find_similar_names(ref_name, &names.local)
        };

    if close_match && !definite_decl {
        let best = similar[0];
        msg.push_str(&format!(
            " This is likely a typo for '{best}'. Fix: replace '{ref_name}' with '{best}'."
        ));
    } else {
        if !similar.is_empty() {
            msg.push_str(" Did you mean: ");
            msg.push_str(&similar.join(", "));
            msg.push('?');
        }
        if names.shocks.contains(&ref_id) {
            msg.push_str(&format!(
                " Since '{ref_name}' is referenced in the shocks block, it is an exogenous variable. Fix: add '{ref_name}' to the 'varexo' declaration."
            ));
        } else if ref_matches_exo_pattern {
            let sample: Vec<&str> = names.exo.iter().take(2).copied().collect();
            msg.push_str(&format!(
                " Since '{ref_name}' follows the naming pattern of exogenous shock variables (like {}), it is likely an exogenous variable. Fix: add '{ref_name}' to the 'varexo' declaration.",
                sample.join(", ")
            ));
        } else if names.assigned.contains(&ref_id) {
            msg.push_str(&format!(
                " Since '{ref_name}' has a value assignment in the file, it is likely a parameter. Fix: add '{ref_name}' to the 'parameters' declaration."
            ));
        } else if !similar.is_empty() {
            let sim_in_exo = similar.iter().all(|s| names.exo.contains(s));
            let sim_in_params = similar.iter().all(|s| names.params.contains(s));
            let sim_in_endo = similar.iter().all(|s| names.endo.contains(s));
            if sim_in_exo {
                msg.push_str(&format!(
                    " Similar declared names ({}) are all exogenous variables. Fix: add '{ref_name}' to the 'varexo' declaration.",
                    similar.join(", ")
                ));
            } else if sim_in_params {
                msg.push_str(&format!(
                    " Similar declared names ({}) are all parameters. Fix: add '{ref_name}' to the 'parameters' declaration.",
                    similar.join(", ")
                ));
            } else if sim_in_endo {
                msg.push_str(&format!(
                    " Similar declared names ({}) are all endogenous variables. Fix: add '{ref_name}' to the 'var' declaration.",
                    similar.join(", ")
                ));
            } else {
                msg.push_str(&format!(
                    " Fix: replace '{ref_name}' with the correct name, or add '{ref_name}' to a var/varexo/parameters declaration."
                ));
            }
        } else {
            msg.push_str(&format!(
                " Fix: add '{ref_name}' to a var, varexo, or parameters declaration."
            ));
        }
    }

    Diagnostic {
        span,
        severity: Severity::Error,
        code: "E020".to_string(),
        message: msg,
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }
}

/// One check's visibility facts. Each equation queries only its read names;
/// it does not rebuild a set from every declaration and captured use.
#[derive(Default)]
struct EquationVisibility {
    declarations: HashMap<Name, usize>,
    captured_uses: std::cell::OnceCell<HashMap<Name, Vec<usize>>>,
    written_starts: HashMap<Name, u32>,
}

impl EquationVisibility {
    fn collect(model: &Model) -> Self {
        let mut visibility = Self::default();
        for decl in visibility_decls(model) {
            if crate::engine::control::cancelled() {
                return visibility;
            }
            let nested = model
                .model_block
                .is_some_and(|block| nested_or_equal(block, decl.span));
            let order = if nested { 0 } else { decl.parse_order };
            visibility
                .declarations
                .entry(decl.name)
                .and_modify(|earliest| *earliest = (*earliest).min(order))
                .or_insert(order);
        }
        // Trend and epilogue visibility follows written source positions,
        // independently of the declaration and captured-use execution rules.
        for (name, span) in model
            .trend_vars
            .iter()
            .map(|trend| (trend.name, trend.span))
            .chain(
                model
                    .epilogue
                    .iter()
                    .map(|assignment| (assignment.name, assignment.span)),
            )
        {
            if crate::engine::control::cancelled() {
                return visibility;
            }
            visibility
                .written_starts
                .entry(name)
                .and_modify(|earliest| *earliest = (*earliest).min(span.start))
                .or_insert(span.start);
        }
        visibility
    }

    fn captured(model: &Model) -> HashMap<Name, Vec<usize>> {
        let mut uses: HashMap<Name, Vec<usize>> = HashMap::new();
        #[cfg(test)]
        CAPTURED_SCANS.update(|n| n + 1);
        // Endogenous tags can declare a symbol without a separate Decl. Keep
        // each known read's execution order, because macro spans can repeat.
        for usage in &model.model_expression_uses {
            if crate::engine::control::cancelled() {
                return uses;
            }
            if model
                .symbol_kind_in_context(usage.name, usage.context)
                .is_some()
            {
                uses.entry(usage.name).or_default().push(usage.parse_order);
            }
        }
        for orders in uses.values_mut() {
            if crate::engine::control::cancelled() {
                return uses;
            }
            orders.sort_unstable();
        }
        uses
    }

    fn contains(&self, model: &Model, equation: &Equation, name: Name) -> bool {
        if self
            .declarations
            .get(&name)
            .is_some_and(|order| *order <= equation.parse_order)
            || self
                .written_starts
                .get(&name)
                .is_some_and(|start| *start <= equation.span.start)
        {
            return true;
        }
        self.captured_uses
            .get_or_init(|| Self::captured(model))
            .get(&name)
            .is_some_and(|orders| {
                let first = orders.partition_point(|order| *order < equation.active_tokens.start);
                orders
                    .get(first)
                    .is_some_and(|order| *order < equation.active_tokens.end)
            })
    }
}

fn visibility_decls(model: &Model) -> impl Iterator<Item = &Decl> {
    model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.deterministic_exogenous)
        .chain(&model.parameters)
        .chain(&model.model_local_variables)
        .chain(&model.predetermined)
}

fn nested_or_equal(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn declared_symbol_names(model: &Model) -> HashSet<Name> {
    model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.parameters)
        .map(|d| d.name)
        .collect()
}

/// `true` when `name` is not an unknown symbol in `eq`'s tree.
///
/// Same-tree `#` definitions hide it (an early use is E025, not E020). A
/// definition in another tree that starts before this use is the crash shape
/// with no official sentence, so it stays quiet too.
fn local_hides_unknown(
    model: &Model,
    eq: &Equation,
    name: Name,
    use_start: usize,
    pounds: &[HashSet<Name>],
    earliest: &HashMap<Name, usize>,
) -> bool {
    if earliest.is_empty() && model.equation_surgery.is_empty() {
        return false;
    }
    let tree = equation_tree_index(model, eq);
    if pounds.get(tree).is_some_and(|pound| pound.contains(&name)) {
        return true;
    }
    earliest
        .get(&name)
        .is_some_and(|def_start| *def_start <= use_start)
}

fn equation_tree_index(model: &Model, eq: &Equation) -> usize {
    let mut dimensions = HashMap::new();
    for block in &model.heterogeneous_models {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let next = dimensions.len() + 1;
        let index = *dimensions.entry(block.dimension).or_insert(next);
        if block.equations.iter().any(|other| std::ptr::eq(other, eq)) {
            return index;
        }
    }
    0
}

fn local_def_starts(model: &Model, eqs: &[&Equation]) -> HashMap<Name, usize> {
    let mut first = HashMap::new();
    for eq in eqs {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some((name, _)) = model_local_name(model, eq) else {
            continue;
        };
        first.entry(name).or_insert(eq.parse_order);
    }
    first
}

fn model_local_name(model: &Model, eq: &Equation) -> Option<(Name, Span)> {
    if !model.model_local_action_attempted(eq) {
        return None;
    }
    if !eq.text.trim().starts_with('#') {
        return None;
    }
    let id = eq.lhs_expr?;
    model.exprs.walk_idents(id).next().map(|r| (r.name, r.span))
}

struct Spelling<'a> {
    name: &'a str,
    lower: String,
    len: usize,
}

impl<'a> Spelling<'a> {
    fn new(name: &'a str) -> Self {
        Self {
            name,
            lower: name.to_lowercase(),
            len: name.chars().count(),
        }
    }

    fn distance(&self, other: &Spelling<'_>) -> Option<usize> {
        if self.lower == other.lower {
            return None;
        }
        let delta = self.len.abs_diff(other.len);
        if delta > 2 {
            return (self.lower.starts_with(&other.lower) || other.lower.starts_with(&self.lower))
                .then_some(delta);
        }
        let differences = self
            .lower
            .chars()
            .zip(other.lower.chars())
            .filter(|(a, b)| a != b)
            .take(3 - delta)
            .count();
        (delta + differences <= 2).then_some(delta + differences)
    }
}

/// Many unknowns after a declaration edit can differ by one character.
/// Borrow the existing lowercase spellings for this check only. The general
/// ranking still handles longer queries, Unicode and scores above one.
#[derive(Default)]
struct SingleDifference<'a> {
    queries: usize,
    words: HashMap<&'a [u8], &'a str>,
    alphabet: Vec<u8>,
}

impl<'a> SingleDifference<'a> {
    fn best(&mut self, name: &str, declared: &'a [Spelling<'_>]) -> Option<&'a str> {
        if declared.len() < 256 || name.is_empty() || name.len() > 32 || !name.is_ascii() {
            return None;
        }
        self.queries += 1;
        // Amortize construction only after several requests. A single
        // mistake in a large model needs no extra table.
        if self.queries == 4 {
            let mut used = [false; 128];
            for (i, word) in declared.iter().enumerate() {
                if (i % 256 == 0 && crate::engine::control::cancelled()) || !word.name.is_ascii() {
                    return None;
                }
                if word.len > 33 {
                    continue;
                }
                for byte in word.lower.bytes() {
                    used[byte as usize] = true;
                }
                let best = self.words.entry(word.lower.as_bytes()).or_insert(word.name);
                *best = word.name.min(*best);
            }
            self.alphabet = (0..128).filter(|&b| used[b as usize]).collect();
        }
        if self.alphabet.is_empty() {
            return None;
        }
        // With this distance metric a score of one requires exactly one
        // substitution or a one-byte difference at the end. Equal folded
        // spellings are excluded. The written name breaks all ties.
        let mut bytes = name.as_bytes().to_ascii_lowercase();
        let mut best = self.words.get(&bytes[..bytes.len() - 1]).copied();
        bytes.push(0);
        for i in 0..bytes.len() {
            let old = bytes[i];
            let len = name.len().max(i + 1);
            for &byte in &self.alphabet {
                if i < name.len() && byte == old {
                    continue;
                }
                bytes[i] = byte;
                if let Some(&other) = self.words.get(&bytes[..len]) {
                    best = Some(best.map_or(other, |prior| prior.min(other)));
                }
            }
            bytes[i] = old;
        }
        best
    }
}

fn find_similar_names<'a>(name: &str, declared: &[Spelling<'a>]) -> (Vec<&'a str>, bool) {
    let query = Spelling::new(name);
    // Maintain the first three by distance and written spelling. A query
    // need not sort the declarations or allocate a string per candidate.
    let mut best = [(usize::MAX, ""); 3];
    for (i, d) in declared.iter().enumerate() {
        if i % 256 == 0 && crate::engine::control::cancelled() {
            return Default::default();
        }
        #[cfg(test)]
        SPELLING_TRIES.set(SPELLING_TRIES.get() + 1);
        let Some(score) = query.distance(d) else {
            continue;
        };
        let item = (score, d.name);
        let at = best.partition_point(|&prior| prior < item);
        if at < best.len() {
            best[at..].rotate_right(1);
            best[at] = item;
        }
    }
    let close = best[0].0 <= 2;
    let names = best
        .into_iter()
        .take_while(|(cost, _)| *cost != usize::MAX)
        .map(|(_, name)| name)
        .collect();
    (names, close)
}

fn is_skipped_ref(name: &str) -> bool {
    const BUILTINS: &[&str] = &[
        "exp",
        "log",
        "ln",
        "log2",
        "log10",
        "sqrt",
        "cbrt",
        "abs",
        "sign",
        "sin",
        "cos",
        "tan",
        "asin",
        "acos",
        "atan",
        "sinh",
        "cosh",
        "tanh",
        "asinh",
        "acosh",
        "atanh",
        "floor",
        "ceil",
        "round",
        "min",
        "max",
        "normpdf",
        "normcdf",
        "norminv",
        "logncdf",
        "erf",
        "erfc",
        "inf",
        "nan",
        "steady_state",
        "expectation",
        "pac_expectation",
        "diff",
        "adl",
        "end",
    ];
    BUILTINS.iter().any(|b| name.eq_ignore_ascii_case(b))
}

#[cfg(test)]
mod visibility_index_tests {
    use super::*;

    #[test]
    fn typo_suggestions_match_exhaustive_ranking_regardless_of_declaration_order() {
        // Equal scores must retain the lexical tie-break. Long prefix matches
        // can fill the list, but not displace a closer spelling.
        let names = [
            "rhoa_", "rhob_", "Rhoc_", "rhod_", "rho_", "rho_long", "rate_", "aa", "A",
        ];
        for offset in 0..names.len() {
            let mut declared = names;
            declared.rotate_left(offset);
            for query in [
                "rhox_",
                "rhoz_",
                "rh_",
                "RHO_",
                "rate_more_",
                "a_",
                "missing_",
            ] {
                let mut rank = Vec::new();
                let needle = query.to_lowercase();
                for d in declared.into_iter().chain(["anchor", "shock_"]) {
                    let lower = d.to_lowercase();
                    let extra = needle.len().abs_diff(lower.len());
                    let distance = extra
                        + needle
                            .bytes()
                            .zip(lower.bytes())
                            .filter(|(x, y)| x != y)
                            .count();
                    if needle != lower
                        && (distance <= 2
                            || needle.starts_with(&lower)
                            || lower.starts_with(&needle))
                    {
                        rank.push((distance, d));
                    }
                }
                rank.sort();
                let expected = rank
                    .into_iter()
                    .take(3)
                    .map(|(_, d)| d)
                    .collect::<Vec<_>>()
                    .join(", ");
                let text = format!(
                    "var anchor; varexo shock_; parameters {}; model; anchor={query}; end;",
                    declared.join(" ")
                );
                let rows = check_e020(&parse(&text));
                let error = rows
                    .iter()
                    .find(|d| d.code == "E020")
                    .unwrap_or_else(|| panic!("{text}: {rows:?}"));
                let actual = error
                    .message
                    .split_once("Did you mean: ")
                    .and_then(|(_, s)| s.split_once('?'))
                    .map(|(s, _)| s)
                    .unwrap_or("");
                assert_eq!(actual, expected, "{text}: {error:?}");
            }
        }
    }

    #[test]
    fn declared_equation_reads_do_not_build_a_second_use_index() {
        // An ordinary declaration proves visibility for every later
        // equation. An earlier use before a tagged declaration stays unknown.
        for n in [1, 17, 257] {
            for tag in [false, true] {
                let head = if tag {
                    "var x; model; x=z; end; model; [endogenous='z'] z=1; end; model;"
                } else {
                    "var x z; model; z=1;"
                };
                let text = format!("{head} x=z{}; end;", "+z(-1)".repeat(n));
                let model = parse(&text);
                CAPTURED_SCANS.set(0);
                let rows = check_e020(&model);
                assert_eq!(rows.len(), usize::from(tag), "{text}: {rows:?}");
                if let Some(row) = rows.first() {
                    assert_eq!(row.code, "E020");
                    assert_eq!(row.span.start as usize, text.find("=z").unwrap() + 1);
                }
                assert_eq!(CAPTURED_SCANS.get(), usize::from(tag), "{text}");
            }
        }
    }

    #[test]
    fn parameter_values_keep_checked_names_but_edits_to_reads_recheck_them() {
        // W020 counts written reads even when construction drops a term.
        // Replacing a name must invalidate the clean result and any use set.
        use crate::engine::diagnostics::check_w010::{WRITTEN_WALKS, check_w020};
        use crate::engine::workspace::Workspace;
        for (a, b) in [("x", "y"), ("output", "income")] {
            let mut ws = Workspace::new();
            for (i, (value, ref_name)) in [
                (1, b),
                (2, b),
                (3, b),
                (3, "missing"),
                (3, a),
                (7, a),
                (7, b),
            ]
            .into_iter()
            .enumerate()
            {
                let source = format!(
                    "var {a} {b}; parameters p; p={value}; model; {a}=p*{a}(-1)+0*{ref_name}; {a}=1; end;"
                );
                let fresh = parse(&source);
                let expected = crate::analyze(&fresh);
                let unused = check_w020(&fresh);
                assert_eq!(unused.is_empty(), ref_name == b, "{source}: {unused:?}");
                ws.update_document("root.mod", &source);
                let model = ws.get_model("root.mod").unwrap();
                EQUATION_PASSES.set(0);
                WRITTEN_WALKS.set(0);
                let actual = crate::analyze(model);
                assert_eq!(actual, expected, "{source}");
                assert_eq!(
                    actual.iter().any(|d| d.code == "E020"),
                    ref_name == "missing",
                    "{source}"
                );
                assert_eq!(check_w020(model), unused, "{source}");
                assert_eq!(
                    EQUATION_PASSES.get(),
                    usize::from(!matches!(i, 1 | 2 | 5)),
                    "{source}"
                );
                if ref_name != "missing" {
                    assert_eq!(WRITTEN_WALKS.get(), 0, "{source}");
                }
                let mut owned = model.clone();
                owned.equations.clear();
                assert!(check_w020(&owned).is_empty());
            }
        }
    }

    #[test]
    fn diagnostics_and_parse_coverage_share_equation_checks_in_either_order() {
        // A warm coverage read must preserve every refusal and its first
        // execution, without collecting spelling suggestions on a clean model.
        use crate::engine::analysis::named_callbacks;
        for body in [
            "x=rho*x(-1);",
            "x=rah+x(-1);",
            "x=rah; x=oops;",
            "x=tmp; # tmp=1;",
        ] {
            let source = format!("var x; parameters rho; model; {body} end;");
            let fresh = parse(&source);
            let expected = check_e020(&fresh);
            let refusal = named_callbacks::collect(&fresh).refusal.clone();
            for coverage_first in [false, true] {
                let model = crate::engine::analysis::snapshot(parse(&source));
                EQUATION_PASSES.set(0);
                SUGGESTION_INPUTS.set(0);
                if coverage_first {
                    named_callbacks::collect(&model);
                }
                let actual: Vec<_> = crate::analyze(&model)
                    .into_iter()
                    .filter(|r| matches!(r.code.as_str(), "E020" | "E023" | "E024" | "E025"))
                    .collect();
                assert_eq!(actual, expected, "{source}");
                let observed = named_callbacks::collect(&model);
                let first = |r: &crate::engine::diagnostics::parse_preflight::ParseRefusal| {
                    (r.order, r.span, r.cause.clone())
                };
                assert_eq!(
                    observed.refusal.as_ref().map(first),
                    refusal.as_ref().map(first),
                    "{source}"
                );
                assert_eq!(
                    EQUATION_PASSES.get(),
                    1,
                    "{source}: coverage first {coverage_first}"
                );
                assert_eq!(
                    SUGGESTION_INPUTS.get(),
                    usize::from(expected.iter().any(|d| d.code == "E020")),
                    "{source}"
                );
            }
        }
    }
    use crate::engine::language::parser::parse;

    #[test]
    fn repeated_one_letter_typos_do_not_compare_every_pair_of_names() {
        // Changing one letter, adding a suffix or dropping a suffix all
        // score one. Preserve the original case-sensitive tie-break.
        for count in [256, 1024] {
            let mut declared: Vec<_> = (0..count).map(|n| format!("v{n:04}")).collect();
            declared.extend(["V0001", "a1234", "a12345", "q00", "q0002", "Z007"].map(String::from));
            let mut queries: Vec<_> = (0..count).map(|n| format!("w{n:04}")).collect();
            queries
                .extend(["a123", "a1234x", "q000", "Z0078", "v0001x", "other"].map(String::from));
            let mut text = format!("var {}; model;\n", declared.join(" "));
            for (i, name) in queries.iter().enumerate() {
                text.push_str(&format!("v{:04}={name};\n", i % count));
            }
            text.push_str("end;");
            let model = parse(&text);
            SPELLING_TRIES.set(0);
            let rows = check_e020(&model);
            let tries = SPELLING_TRIES.get();
            assert_eq!(rows.len(), queries.len(), "{count}");
            let spellings: Vec<_> = declared.iter().map(|v| Spelling::new(v)).collect();
            for (name, row) in queries.iter().zip(rows) {
                let (expected, close) = find_similar_names(name, &spellings);
                if close {
                    let best = expected[0];
                    assert!(
                        row.message.contains(&format!("typo for '{best}'")),
                        "{row:?} {expected:?}"
                    );
                } else {
                    assert!(!row.message.contains("likely a typo"), "{row:?}");
                }
            }
            assert!(
                tries < declared.len() * 10,
                "{tries} full comparisons for {count} names"
            );
        }
    }

    #[test]
    fn a_large_refusal_prepares_only_the_first_message_until_diagnostics_are_requested() {
        // Coverage must neither format a model's worth of suggestions nor
        // install a truncated diagnostic result when full rows cannot fit.
        use crate::engine::analysis::named_callbacks;
        for count in [512, 769] {
            for split in [false, true] {
                let mut source = String::from("var actual; model;\n");
                for i in 0..count {
                    if split && i == count / 2 {
                        source.push_str("end;\nmodel;\n");
                    }
                    source.push_str(&format!("actual=typo{i};\n"));
                }
                source.push_str("end;");
                let model = crate::engine::analysis::snapshot(parse(&source));
                SUGGESTION_QUERIES.set(0);
                let coverage = named_callbacks::collect(&model);
                assert_eq!(SUGGESTION_QUERIES.get(), 1, "{count} {split}");
                assert!(coverage.equation_diagnostics.is_none());
                let refusal = coverage.refusal.as_ref().unwrap();
                let rows: Vec<_> = crate::analyze(&model)
                    .into_iter()
                    .filter(|row| row.code == "E020")
                    .collect();
                assert_eq!(rows.len(), count, "{count} {split}");
                assert_eq!(refusal.cause, rows[0].message);
                assert_eq!(refusal.span, rows[0].span);
                for (i, row) in rows.iter().enumerate() {
                    assert!(row.message.contains(&format!("'typo{i}'")), "{row:?}");
                }
            }
        }
    }

    #[test]
    fn late_declarations_do_not_hide_earlier_macro_copy_unknowns() {
        // Guards a final declaration table making an earlier macro copy known.
        // Both refused copies share the same written span; later uses are valid.
        let source = "var y;\n@#for i in 1:2\nmodel; y=late@{i}; end;\nvar late@{i};\nmodel; y=late@{i}; end;\n@#endfor\n";
        let model = parse(source);
        let rows: Vec<_> = check_e020(&model)
            .into_iter()
            .filter(|row| row.code == "E020")
            .collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].message.starts_with("Undeclared identifier 'late1'"));
        assert!(rows[1].message.starts_with("Undeclared identifier 'late2'"));
        assert_eq!(rows[0].span, rows[1].span);
    }

    #[test]
    fn equation_tag_visibility_starts_at_its_captured_use() {
        // Guards treating a later endogenous tag's captured symbol as globally
        // visible, or losing that symbol in equations after its declaration.
        let source = "var y; model; y=tagged; end; model; [endogenous='tagged'] tagged=0; end; model; y=tagged; end;";
        let model = parse(source);
        let rows: Vec<_> = check_e020(&model)
            .into_iter()
            .filter(|row| row.code == "E020")
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            &model.source[rows[0].span.start as usize..rows[0].span.end as usize],
            "tagged"
        );
        assert_eq!(rows[0].span.start as usize, source.find("tagged").unwrap());
    }
}
