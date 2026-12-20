//! W130–W131 steady-state order, W140 linear-model operators, W150 deprecations.

use std::collections::{HashMap, HashSet};

use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::expr::{BinOp, ExprId, ExprKind};
use crate::engine::language::intern::Name;
use crate::engine::language::model::{DeprecatedOption, Equation, Model, PolicyCommand};
use crate::engine::language::span::Span;

const SPECIAL_CALLS: &[&str] = &["abs", "max", "min", "sign"];

#[cfg(test)]
mod parse_receipt_tests {
    use super::*;
    use crate::engine::language::parser::parse;

    // The target's type callback follows its completed RHS. Undefined RHS
    // ordering is a Check error and must not refuse an accepted Parse tree.
    #[test]
    fn parse_receipts_include_target_types_but_not_steady_state_order() {
        let model = parse(include_str!(
            "../../../tests/fixtures/w130/e481_target_type.mod"
        ));
        let rows = parse_refusals(&model);
        let (diagnostic, order) = rows.first().unwrap();
        assert_eq!(diagnostic.code, "E481");
        assert_eq!(*order, model.steady_state_equations[0].active_tokens.end);
        let model = parse("var x y;steady_state_model;x=y;y=1;end;");
        assert!(check_w130(&model).iter().any(|row| row.code == "E130"));
        assert!(parse_refusals(&model).is_empty());
    }
}

const MATH_BUILTINS: &[&str] = &[
    "exp", "log", "ln", "log2", "log10", "sqrt", "cbrt", "abs", "sign", "sin", "cos", "tan",
    "asin", "acos", "atan", "sinh", "cosh", "tanh", "asinh", "acosh", "atanh", "floor", "ceil",
    "round", "min", "max", "normpdf", "normcdf", "norminv", "logncdf", "erf", "erfc",
];

pub fn check_w130(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = check_ss_target_types(model);
    diagnostics.extend(check_ss_order(model));
    diagnostics.extend(check_static_dynamic_tags(model));
    diagnostics.extend(super::equation_check(
        model,
        &model.history.checked_operators,
        || check_operators(model),
    ));
    diagnostics.extend(check_w150(model));
    diagnostics.extend(check_e238(model));
    diagnostics.extend(check_w201(model));
    diagnostics
}

fn check_e238(model: &Model) -> Vec<Diagnostic> {
    let n = [
        model.stoch_simul_hp_filter,
        model.stoch_simul_one_sided_hp_filter,
        model.stoch_simul_bandpass_filter,
    ]
    .into_iter()
    .flatten()
    .count();
    if n <= 1 {
        return Vec::new();
    }
    let span = model
        .stoch_simul_hp_filter
        .or(model.stoch_simul_one_sided_hp_filter)
        .or(model.stoch_simul_bandpass_filter)
        .or(model.stoch_simul_span)
        .unwrap_or(Span { start: 0, end: 1 });
    vec![Diagnostic::new(
        span,
        Severity::Error,
        "E238",
        "stoch_simul: can only use one of HP, one-sided HP, and bandpass filters",
    )]
}

fn check_w201(model: &Model) -> Vec<Diagnostic> {
    let Some(span) = model.restriction_fname_span else {
        return Vec::new();
    };
    vec![Diagnostic::new(
        span,
        Severity::Warning,
        "W201",
        "restriction_fname is now deprecated, and may be removed in a future version of Dynare. Use svar_identification instead.",
    )]
}

fn check_ss_target_types(model: &Model) -> Vec<Diagnostic> {
    parse_refusals(model)
        .into_iter()
        .map(|(diagnostic, _)| diagnostic)
        .collect()
}

/// The output-type action runs after the RHS and its terminating semicolon.
/// The equation's retained execution range distinguishes repeated macro rows.
pub(crate) fn parse_refusals(model: &Model) -> Vec<(Diagnostic, usize)> {
    let mut diagnostics = Vec::new();
    for eq in &model.steady_state_equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        // The official driver checks output types only after a parsed RHS.
        if !eq
            .rhs_expr
            .is_some_and(|rhs| !matches!(model.exprs.get(rhs).kind, ExprKind::Error))
        {
            continue;
        }
        for target in &eq.steady_state_targets {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if !target.action_attempted {
                continue;
            }
            if model.steady_state_target_is_valid(target) {
                continue;
            }
            diagnostics.push((
                Diagnostic::new(
                    target.span,
                    Severity::Error,
                    "E481",
                    format!("{} has incorrect type", model.name(target.name)),
                ),
                eq.active_tokens.end,
            ));
        }
    }
    diagnostics
}

fn check_ss_order(model: &Model) -> Vec<Diagnostic> {
    if model.steady_state_equations.is_empty() {
        return Vec::new();
    }

    // Both statements set ModFileStructure::ramsey_model_present before
    // SteadyStateModel::checkPass. Its conditional steady state may use outputs
    // not defined earlier in this block; duplicate assignments still warn.
    let ramsey = model.policy_commands.iter().any(|command| {
        matches!(
            command,
            PolicyCommand::RamseyModel | PolicyCommand::RamseyPolicy
        )
    });
    let mut assigned_so_far: HashSet<Name> = HashSet::new();
    let mut assigned_once: HashSet<Name> = HashSet::new();
    let mut flagged_use_before: HashSet<Name> = HashSet::new();
    let mut diagnostics = Vec::new();

    for eq in &model.steady_state_equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if let Some(rhs) = eq.rhs_expr.filter(|_| !ramsey) {
            for r in model.exprs.walk_idents(rhs) {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                let needs_definition = match model.final_symbol_kind(r.name) {
                    Some("mod_file_local") => true,
                    Some("var") => !model.heterogeneous_in_context(r.name, model.symbol_context()),
                    _ => false,
                };
                if needs_definition
                    && !assigned_so_far.contains(&r.name)
                    && flagged_use_before.insert(r.name)
                {
                    let name = model.name(r.name);
                    let lhs = eq
                        .steady_state_targets
                        .first()
                        .map(|target| model.name(target.name).to_string())
                        .unwrap_or_else(|| name.to_string());
                    diagnostics.push(Diagnostic::new(
                        r.span,
                        Severity::Error,
                        "E130",
                        format!(
                            "variable '{name}' is undefined in the declaration of variable '{lhs}'"
                        ),
                    ));
                }
            }
        }

        for target in &eq.steady_state_targets {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let lhs = target.name;
            if assigned_once.contains(&lhs) {
                let reuses_self = eq.lhs_expr.is_some()
                    && eq
                        .rhs_expr
                        .is_some_and(|rhs| model.exprs.walk_idents(rhs).any(|r| r.name == lhs));
                if !reuses_self {
                    let name = model.name(lhs);
                    diagnostics.push(Diagnostic::new(
                        if eq.lhs_expr.is_some() {
                            eq.span
                        } else {
                            target.span
                        },
                        Severity::Warning,
                        "W131",
                        format!(
                            "in the 'steady_state_model' block, variable '{name}' is declared twice"
                        ),
                    ));
                }
            }
        }
        assigned_once.extend(eq.steady_state_targets.iter().map(|target| target.name));
        assigned_so_far.extend(eq.steady_state_targets.iter().map(|target| target.name));
    }
    diagnostics
}

fn ss_lhs_ident(model: &Model, eq: &Equation) -> Option<Name> {
    let id = eq.lhs_expr?;
    match &model.exprs.get(id).kind {
        ExprKind::Ident { name, .. } => Some(*name),
        _ => None,
    }
}

const E208_MSG: &str = "the number of equations marked [static] must be equal to the number of equations marked [dynamic]";
const E209_MSG: &str = "marking equations as [static] or [dynamic] is not possible with ramsey_model, ramsey_policy or discretionary_policy";
const W200_MSG: &str = r#"you are using a function (max, min, abs, sign) or an operator (<, >, <=, >=, ==, !=) which is unsuitable for a stochastic context; see the reference manual, section about "Expressions", for more details."#;
const E210_MSG: &str = "you have declared your model 'linear' but you are using a function (max, min, abs, sign) or an operator (<, >, <=, >=, ==, !=) on an endogenous variable.";
const E211_MSG: &str = "you have declared your model 'linear' but you are using a function (max, min, abs, sign) or an operator (<, >, <=, >=, ==, !=) on an exogenous variable in a non-perfect-foresight context.";

fn check_static_dynamic_tags(model: &Model) -> Vec<Diagnostic> {
    let n_static = model.equations.iter().filter(|eq| eq.static_tag).count();
    let n_dynamic = model.equations.iter().filter(|eq| eq.dynamic_tag).count();
    let mut diagnostics = Vec::new();
    if n_static != n_dynamic {
        let span = model
            .equations
            .iter()
            .find(|eq| eq.static_tag || eq.dynamic_tag)
            .map(|eq| eq.span)
            .or(model.model_block)
            .unwrap_or(Span { start: 0, end: 1 });
        diagnostics.push(Diagnostic::new(span, Severity::Error, "E208", E208_MSG));
    }
    if n_static > 0 || n_dynamic > 0 {
        let ramsey_or_disc = model.policy_commands.iter().any(|c| {
            matches!(
                c,
                crate::engine::language::model::PolicyCommand::RamseyModel
                    | crate::engine::language::model::PolicyCommand::RamseyPolicy
                    | crate::engine::language::model::PolicyCommand::DiscretionaryPolicy
            )
        });
        if ramsey_or_disc {
            let span = model
                .policy_command_span
                .or(model.model_block)
                .unwrap_or(Span { start: 0, end: 1 });
            diagnostics.push(Diagnostic::new(span, Severity::Error, "E209", E209_MSG));
        }
    }
    diagnostics
}

#[cfg(test)]
thread_local! { pub(crate) static LINEAR_WALKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[cfg(test)]
thread_local! { static OPERATOR_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[cfg(test)]
#[test]
fn operator_checks_visit_each_occurrence_once_and_keep_precedence() {
    // Checking each binary operand from its root made long linear sums
    // quadratic. Preserve the first nonsmooth target and the distinction
    // between parameters, endogenous names, shocks and derived locals.
    for n in [1, 13, 141] {
        let sum = vec!["p"; n].join("+");
        for (term, expected) in [
            ("p*y(-1)", vec![]),
            ("y*y", vec!["W140"]),
            ("y^1", vec![]),
            ("y^2", vec!["W140"]),
            ("abs(p)", vec!["W200"]),
            ("y*y+abs(e)", vec!["W200", "E211"]),
            ("max(y,e)", vec!["W200", "E210"]),
            ("(p>=y)+abs(e)", vec!["W200", "E210"]),
            ("steady_state(abs(y))", vec![]),
            ("abs(u)", vec!["W200", "W140"]),
            ("abs(diff(y))", vec!["W200"]),
            ("diff(abs(y))", vec!["W200", "E210"]),
        ] {
            let text = format!(
                "var y; varexo e; parameters p; model(linear); #u=y; y={sum}+{term}; end; stoch_simul;"
            );
            let model = crate::parse(&text);
            OPERATOR_VISITS.set(0);
            let rows = check_w130(&model);
            let codes: Vec<_> = rows
                .iter()
                .map(|row| row.code.as_str())
                .filter(|code| matches!(*code, "W140" | "W200" | "E210" | "E211"))
                .collect();
            assert_eq!(codes, expected, "{text}: {rows:?}");
            if n > 100 {
                let visits = OPERATOR_VISITS.get();
                assert!(
                    visits > 0 && visits <= model.exprs.len(),
                    "{visits} visits to {} expressions, {term}",
                    model.exprs.len()
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn operator_diagnostics_keep_the_winning_range_and_suppress_only_matching_lines() {
    // Terms can supply a W200 before the operator responsible for the
    // linearity failure. Keep that distinct range, the side and category
    // priorities, and one report for each operator per physical line.
    for (expression, target, code, label) in [
        ("y=y*y+abs(u)", "abs(u)", "W140", "abs"),
        ("y=abs(u)+sign(e)+abs(y)", "sign(e)", "E211", ""),
        ("y=y*y+max(e,y)", "max(e,y)", "E210", ""),
        ("y*y=abs(y)", "y*y", "W140", "*"),
        ("y=log(y)/u", "log(y)/u", "W140", "/"),
        ("y=u>=p", "u>=p", "W140", "comparison"),
    ] {
        for gap in [" ", "\n", "\r\n"] {
            for mode in ["", "stoch_simul;"] {
                let text = format!(
                    "var y; varexo e; parameters p; model(linear); #u=y; y=abs(p); {expression};{gap}{expression}; y=y^2; end; {mode}"
                );
                let model = crate::parse(&text);
                let rows = check_w130(&model);
                let mut expected = Vec::new();
                if !mode.is_empty() {
                    expected.push(("W200", text.find("abs(p)").unwrap(), "abs(p)", ""));
                }
                let count = if gap == " " { 1 } else { 2 };
                for (start, _) in text.match_indices(expression).take(count) {
                    expected.push((
                        code,
                        start + expression.find(target).unwrap(),
                        target,
                        label,
                    ));
                }
                expected.push(("W140", text.find("y^2").unwrap(), "y^2", "^"));
                let actual: Vec<_> = rows
                    .iter()
                    .filter(|d| matches!(d.code.as_str(), "W200" | "W140" | "E210" | "E211"))
                    .collect();
                assert_eq!(actual.len(), expected.len(), "{text}: {actual:?}");
                for (d, (wanted, start, target, label)) in actual.into_iter().zip(expected) {
                    assert_eq!(d.code, wanted, "{text}");
                    assert_eq!(
                        d.span.start as usize..d.span.end as usize,
                        start..start + target.len(),
                        "{text}"
                    );
                    if !label.is_empty() {
                        assert!(
                            d.message.contains(&format!("operator '{label}'")),
                            "{}",
                            d.message
                        );
                    }
                }
            }
        }
    }
}

fn check_operators(model: &Model) -> Vec<Diagnostic> {
    #[cfg(test)]
    LINEAR_WALKS.update(|n| n + 1);
    let stochastic = model.is_stochastic_context();
    let mut variables = HashMap::new();
    if model.is_linear {
        for d in &model.endogenous {
            variables.insert(d.name, ENDO);
        }
        for d in model.exogenous.iter().chain(&model.deterministic_exogenous) {
            *variables.entry(d.name).or_default() |= EXO;
        }
    }
    let linear = !variables.is_empty();
    if !linear && !stochastic {
        return Vec::new();
    }
    let mut check = OperatorCheck {
        model,
        variables,
        parents: Vec::new(),
        first_nonsmooth: None,
    };
    let pf = model.is_pf_solver_context();
    let index = std::cell::OnceCell::new();
    let mut seen: HashSet<(u32, String)> = HashSet::new();
    let mut diagnostics = Vec::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        let left = eq.lhs_expr.map(|id| check.inspect(id)).unwrap_or_default();
        let right = eq.rhs_expr.map(|id| check.inspect(id)).unwrap_or_default();
        if !linear && check.first_nonsmooth.is_some() {
            break;
        }
        // A left-side hit owns the equation before any right-side hit.
        if let Some(hit) = left.hit.or(right.hit) {
            let kind = hit.kind;
            let operator = hit.label(model);
            let span = model.exprs.get(hit.node).span;
            let line = index
                .get_or_init(|| model.line_index())
                .position(&model.source, eq.span.start)
                .line;
            if !seen.insert((line, operator.clone())) {
                continue;
            }
            match kind {
                LinearHit::EndoNonsmooth => diagnostics.push(Diagnostic::new(
                    span,
                    Severity::Error,
                    "E210",
                    E210_MSG,
                )),
                LinearHit::ExoNonsmooth if !pf => diagnostics.push(Diagnostic::new(
                    span,
                    Severity::Error,
                    "E211",
                    E211_MSG,
                )),
                LinearHit::ExoNonsmooth | LinearHit::LocalCall | LinearHit::Extra => diagnostics.push(Diagnostic::new(
                    span,
                    Severity::Warning,
                    "W140",
                    format!(
                        "Model is declared 'linear' but applies the nonlinear operator '{operator}' to a variable. Dynare requires the equations of a 'linear' model to be linear in the variables; drop 'linear' or linearise the equation."
                    ),
                )),
            }
        }
        if eq.is_local
            && right.variables != 0
            && let Some(name) = ss_lhs_ident(model, eq)
        {
            *check.variables.entry(name).or_default() |= LOCAL;
        }
    }
    if stochastic && let Some(span) = check.first_nonsmooth {
        diagnostics.insert(
            0,
            Diagnostic::new(span, Severity::Warning, "W200", W200_MSG),
        );
    }
    diagnostics
}

// The operator decision for one side of an equation. Nonsmooth uses
// of declared variables win over special calls on derived locals, which
// win over other nonlinear operators. Ties use expression preorder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LinearHit {
    EndoNonsmooth,
    ExoNonsmooth,
    LocalCall,
    Extra,
}

impl LinearHit {
    fn priority(self) -> u8 {
        match self {
            Self::EndoNonsmooth | Self::ExoNonsmooth => 2,
            Self::LocalCall => 1,
            Self::Extra => 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Hit {
    kind: LinearHit,
    node: ExprId,
}

impl Hit {
    fn first(left: Option<Self>, right: Option<Self>) -> Option<Self> {
        match (left, right) {
            (Some(a), Some(b)) if b.kind.priority() > a.kind.priority() => Some(b),
            _ => left.or(right),
        }
    }

    fn label(self, model: &Model) -> String {
        match &model.exprs.get(self.node).kind {
            ExprKind::Call { callee, .. } => {
                let name = model.name(*callee);
                if is_math_builtin(name) {
                    name.to_ascii_lowercase()
                } else {
                    name.to_owned()
                }
            }
            ExprKind::Binary { op, .. } => match op {
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Pow => "^",
                _ if self.kind == LinearHit::Extra => "comparison",
                _ => nonsmooth_cmp_op(*op),
            }
            .to_owned(),
            _ => unreachable!("operator hit without a call or binary node"),
        }
    }
}

#[derive(Default)]
struct Terms {
    variables: u8,
    hit: Option<Hit>,
}

const ENDO: u8 = 1;
const EXO: u8 = 2;
const LOCAL: u8 = 4;

impl Terms {
    fn merge(self, right: Self) -> Self {
        Self {
            variables: self.variables | right.variables,
            hit: Hit::first(self.hit, right.hit),
        }
    }

    fn prepend(&mut self, node: ExprId, special: bool, call: bool) {
        let kind = if special && self.variables & ENDO != 0 {
            LinearHit::EndoNonsmooth
        } else if special && self.variables & EXO != 0 {
            LinearHit::ExoNonsmooth
        } else if special && call {
            LinearHit::LocalCall
        } else {
            LinearHit::Extra
        };
        self.hit = Hit::first(Some(Hit { node, kind }), self.hit);
    }
}

struct Parent {
    node: ExprId,
    completed: usize,
    terms: Terms,
}

struct OperatorCheck<'a> {
    model: &'a Model,
    variables: HashMap<Name, u8>,
    // Frames hold only unfinished parents, even for calls with many arguments.
    parents: Vec<Parent>,
    first_nonsmooth: Option<Span>,
}

impl OperatorCheck<'_> {
    // Descend in source order for W200. On the way back, propagate the
    // variable roles and best linearity hit without re-reading either child.
    fn inspect(&mut self, mut node: ExprId) -> Terms {
        let model = self.model;
        'descend: loop {
            if crate::engine::control::cancelled() {
                return Terms::default();
            }
            #[cfg(test)]
            OPERATOR_VISITS.update(|n| n + 1);
            let expr = model.exprs.get(node);
            let mut current = Terms::default();
            let first = match &expr.kind {
                ExprKind::Unary { arg, .. } | ExprKind::Expectation { arg, .. } => {
                    node = *arg;
                    continue;
                }
                ExprKind::Binary { lhs, op, .. } => {
                    if is_nonsmooth_cmp(*op) {
                        self.first_nonsmooth.get_or_insert(expr.span);
                    }
                    Some(*lhs)
                }
                ExprKind::Call { callee, args } => {
                    if is_special(model.name(*callee)) {
                        self.first_nonsmooth.get_or_insert(expr.span);
                    }
                    args.first().copied()
                }
                ExprKind::Ident { name, .. } => {
                    current.variables = self.variables.get(name).copied().unwrap_or_default();
                    None
                }
                ExprKind::SteadyState { .. }
                | ExprKind::Number
                | ExprKind::String
                | ExprKind::Error
                | ExprKind::PathNamespace { .. } => None,
            };
            if self.variables.is_empty() && self.first_nonsmooth.is_some() {
                self.parents.clear();
                return Terms::default();
            }
            if let Some(first) = first {
                self.parents.push(Parent {
                    node,
                    completed: 0,
                    terms: current,
                });
                node = first;
                continue;
            }

            while let Some(parent) = self.parents.last_mut() {
                if crate::engine::control::cancelled() {
                    return Terms::default();
                }
                let left = parent.terms.variables != 0;
                let right = current.variables != 0;
                current = std::mem::take(&mut parent.terms).merge(current);
                parent.completed += 1;
                match &model.exprs.get(parent.node).kind {
                    ExprKind::Binary { op, rhs, .. } => {
                        if parent.completed == 1 {
                            parent.terms = current;
                            node = *rhs;
                            continue 'descend;
                        }
                        let nonlinear = match op {
                            BinOp::Mul => left && right,
                            BinOp::Div => right,
                            BinOp::Pow => right || left && !is_linear_safe_exponent(model, *rhs),
                            _ => (left || right) && is_nonsmooth_cmp(*op),
                        };
                        if nonlinear {
                            current.prepend(parent.node, is_nonsmooth_cmp(*op), false);
                        }
                    }
                    ExprKind::Call { callee, args } => {
                        if let Some(next) = args.get(parent.completed) {
                            parent.terms = current;
                            node = *next;
                            continue 'descend;
                        }
                        let name = model.name(*callee);
                        if name.eq_ignore_ascii_case("diff") {
                            // Operators inside diff still count. Its result
                            // does not expose variable uses to its parent.
                            current.variables = 0;
                        } else if current.variables != 0 {
                            current.prepend(parent.node, is_special(name), true);
                        }
                    }
                    _ => unreachable!("only binary and call nodes have pending siblings"),
                }
                self.parents.pop();
            }
            return current;
        }
    }
}

fn is_nonsmooth_cmp(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge | BinOp::EqEq | BinOp::Ne
    )
}

fn nonsmooth_cmp_op(op: BinOp) -> &'static str {
    match op {
        BinOp::Lt => "<",
        BinOp::Gt => ">",
        BinOp::Le => "<=",
        BinOp::Ge => ">=",
        BinOp::EqEq => "==",
        BinOp::Ne => "!=",
        _ => "comparison",
    }
}

fn is_linear_safe_exponent(model: &Model, id: ExprId) -> bool {
    let expr = model.exprs.get(id);
    if !matches!(expr.kind, ExprKind::Number) {
        return false;
    }
    let Some(raw) = model
        .source
        .get(expr.span.start as usize..expr.span.end as usize)
    else {
        return false;
    };
    raw.parse::<f64>()
        .ok()
        .is_some_and(|v| v == 0.0 || v == 1.0)
}

fn is_special(name: &str) -> bool {
    SPECIAL_CALLS.iter().any(|s| name.eq_ignore_ascii_case(s))
}

fn is_math_builtin(name: &str) -> bool {
    MATH_BUILTINS.iter().any(|s| name.eq_ignore_ascii_case(s))
}

#[cfg(test)]
thread_local! { static OPTION_NAME_TABLES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[cfg(test)]
#[test]
fn deprecations_need_a_name_table_only_for_option_sites() {
    // A declared symbol must still shield the matching option spelling.
    // A deprecated command by itself needs no lookup.
    for width in [1, 7, 150] {
        let vars = (0..width)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        for (extra, command, warnings) in [
            ("", "simul;", 1),
            ("", "stoch_simul(order=1);", 0),
            ("", "stoch_simul(aim_solver);", 1),
            ("parameters aim_solver;", "stoch_simul(aim_solver);", 0),
        ] {
            let model = crate::parse(&format!("var {vars}; {extra} model; x0=1; end; {command}"));
            OPTION_NAME_TABLES.set(0);
            let rows = check_w150(&model);
            assert_eq!(rows.len(), warnings, "{width} {extra} {command}: {rows:?}");
            assert!(rows.iter().all(|row| row.code == "W150" && row.tags == [2]));
            if model.deprecated_option_spans.is_empty() {
                assert_eq!(OPTION_NAME_TABLES.get(), 0, "{command}");
            }
        }
    }
}

fn check_w150(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for &span in &model.simul_spans {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        diagnostics.push(deprecated(
            span,
            "'simul' is deprecated. Please use 'perfect_foresight_setup' and 'perfect_foresight_solver' instead.",
        ));
    }
    if let Some(span) = model.ramsey_policy_span {
        diagnostics.push(deprecated(
            span,
            "'ramsey_policy' is deprecated. Please use 'ramsey_model', 'stoch_simul', and 'evaluate_planner_objective' instead.",
        ));
    }

    if model.deprecated_option_spans.is_empty() {
        return diagnostics;
    }
    #[cfg(test)]
    OPTION_NAME_TABLES.update(|n| n + 1);
    let mut declared: HashSet<&str> = model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.parameters)
        .map(|d| model.name(d.name))
        .collect();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if eq.is_local
            && let Some(name) = ss_lhs_ident(model, eq)
        {
            declared.insert(model.name(name));
        }
    }

    for (option, span) in &model.deprecated_option_spans {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let lex = model
            .source
            .get(span.start as usize..span.end as usize)
            .unwrap_or("");
        if declared.contains(lex) {
            continue;
        }
        let message = match option {
            DeprecatedOption::AimSolver => {
                "The 'aim_solver' option is deprecated. It has been superseded by the 'dr=aim' option."
            }
            DeprecatedOption::Bytecode => {
                "the 'bytecode' option is deprecated and will be removed in a future release of Dynare."
            }
        };
        diagnostics.push(deprecated(*span, message));
    }
    diagnostics
}

fn deprecated(span: Span, message: &str) -> Diagnostic {
    let mut d = Diagnostic::new(span, Severity::Warning, "W150", message);
    d.tags.push(2);
    d
}
