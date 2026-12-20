//! Written run boundaries shared by calibration warnings. W011 includes
//! steady-state assignments and generated numeric literals. W122 uses the
//! written spelling and checks top-level values before actual run commands.

use crate::engine::language::expr::{BinOp, ExprId, ExprKind, UnOp};
use crate::engine::language::intern::Name;
use crate::engine::language::lexer::TokenKind;
use crate::engine::language::model::{Assignment, Decl, Equation, Model};
use crate::engine::language::span::Span;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

#[cfg(test)]
thread_local! {
    pub(super) static VISIBILITY_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static COMMAND_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const RUN_COMMANDS: &[&str] = &[
    "steady",
    "check",
    "stoch_simul",
    "simul",
    "estimation",
    "perfect_foresight_setup",
    "perfect_foresight_solver",
    "ramsey_policy",
    "discretionary_policy",
    "osr",
    "calib_smoother",
    "forecast",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Numbers {
    Executed,
    Written,
}

pub(super) struct Calibration<'a> {
    model: &'a Model,
    commands: OnceCell<Vec<Span>>,
    assignments: OnceCell<Vec<&'a Assignment>>,
    parameters: OnceCell<Vec<&'a Decl>>,
    parameter_names: OnceCell<HashSet<Name>>,
    targets: OnceCell<Targets>,
}

#[derive(Default)]
pub(super) struct Targets {
    pub assigned: HashSet<Name>,
    pub repeated: bool,
}

pub(super) struct Row<'a> {
    pub name: Name,
    pub expression: &'a str,
    pub span: Span,
    pub value: Option<f64>,
    pub namespace_refused: bool,
}

impl<'a> Calibration<'a> {
    pub(super) fn new(model: &'a Model) -> Self {
        Self {
            model,
            commands: OnceCell::new(),
            assignments: OnceCell::new(),
            parameters: OnceCell::new(),
            parameter_names: OnceCell::new(),
            targets: OnceCell::new(),
        }
    }

    pub(super) fn parameters(&self) -> &[&'a Decl] {
        self.parameters
            .get_or_init(|| self.model.final_parameters())
    }

    pub(super) fn parameter_names(&self) -> &HashSet<Name> {
        self.parameter_names
            .get_or_init(|| self.parameters().iter().map(|p| p.name).collect())
    }

    /// Only top-level assignments can repeat a calibration. Steady-state
    /// targets also count as assigned for the missing-parameter warning.
    pub(super) fn targets(&self) -> &Targets {
        self.targets.get_or_init(|| {
            let mut targets = Targets::default();
            for row in &self.model.param_assignments {
                if crate::engine::control::cancelled() {
                    return Targets::default();
                }
                targets.repeated |= !targets.assigned.insert(row.name);
            }
            for eq in &self.model.steady_state_equations {
                if crate::engine::control::cancelled() {
                    return Targets::default();
                }
                targets
                    .assigned
                    .extend(eq.steady_state_targets.iter().map(|t| t.name));
            }
            targets
        })
    }

    pub(super) fn commands(&self) -> &[Span] {
        let retained = &self.model.history.run_commands;
        if let Some(runs) = retained.get() {
            return runs;
        }
        self.commands.get_or_init(|| {
            #[cfg(test)]
            COMMAND_WALKS.update(|n| n + 1);
            let source = &self.model.source;
            let mut runs = Vec::new();
            for (i, tok) in self.model.written_tokens().iter().enumerate() {
                if i % 256 == 0 && crate::engine::control::cancelled() {
                    return Vec::new();
                }
                if tok.kind == TokenKind::Ident {
                    let name = tok.text(source);
                    if RUN_COMMANDS
                        .iter()
                        .any(|cmd| name.eq_ignore_ascii_case(cmd))
                    {
                        runs.push(tok.span);
                    }
                }
            }
            // Larger command lists are shared only within this check.
            if self.model.local_diagnostics.is_enabled()
                && runs.len() <= 1024
                && !crate::engine::control::cancelled()
            {
                let _ = retained.set(runs.as_slice().into());
            }
            runs
        })
    }

    /// In reverse assignment order the earliest start of any later assignment
    /// is the last boundary at which this row can still be the winner. This
    /// also covers equal macro spans and out-of-order steady-state rows.
    /// A final row remains visible even if no command reads it.
    pub(super) fn visible<'r>(
        &'r self,
        rows: &'r [Row<'a>],
    ) -> impl Iterator<Item = (&'r Row<'a>, Option<Span>)> {
        let commands = self.commands();
        let mut later = HashMap::<Name, u32>::new();
        rows.iter()
            .rev()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter_map(move |row| {
                #[cfg(test)]
                VISIBILITY_ROWS.update(|n| n + 1);
                let start = row.span.start;
                let mut upper = None;
                later
                    .entry(row.name)
                    .and_modify(|limit| {
                        upper = Some(*limit);
                        *limit = (*limit).min(start);
                    })
                    .or_insert(start);
                let index = commands.partition_point(|cmd| cmd.start <= start);
                let first = commands.get(index).copied();
                upper
                    .is_none_or(|limit| first.is_some_and(|cmd| cmd.start <= limit))
                    .then_some((row, first))
            })
    }

    /// Fold the entire environment. A warning can be hidden only by a
    /// later assignment, so visibility needs the suffix from the first
    /// candidate, including *all* subsequent successful assignments.
    pub(super) fn rows(&self, numbers: Numbers, candidate: fn(&Row<'_>) -> bool) -> Vec<Row<'a>> {
        let model = self.model;
        let param_names = self.parameter_names();
        if param_names.is_empty() {
            return Vec::new();
        }
        let ordered = self.assignments.get_or_init(|| {
            let mut assignments: Vec<_> = model
                .param_assignments
                .iter()
                .chain(&model.helper_assignments)
                .collect();
            // Stable ties preserve parser order for repeated macro sites.
            assignments.sort_by_key(|a| a.span.start);
            assignments
        });
        // These folds can diverge on generated or date literals. Keep their
        // environments independent even for later expressions using helpers.
        let mut known = HashMap::new();
        let mut subjects = Vec::new();
        let mut consider = |row: Row<'a>| {
            if !subjects.is_empty() || candidate(&row) {
                subjects.push(row);
            }
        };
        for &a in ordered {
            if crate::engine::control::cancelled() {
                return Vec::new();
            }
            let value = a.expr.and_then(|id| eval_expr(model, id, &known, numbers));
            bind(&mut known, a.name, value);
            if param_names.contains(&a.name) {
                consider(Row {
                    name: a.name,
                    expression: a.expression.trim(),
                    span: a.span,
                    value,
                    namespace_refused: numbers == Numbers::Executed
                        && value.is_none()
                        && a.expr.is_some_and(|id| namespace_refused(model, id)),
                });
            }
        }
        if numbers == Numbers::Written {
            return subjects;
        }
        for exo in &model.exogenous {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            known.insert(exo.name, 0.0);
        }

        for eq in &model.steady_state_equations {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let Some(name) = ss_lhs_ident(model, eq) else {
                // A multiple-output RHS does not provide one scalar value per name.
                // Its outputs also replace any earlier scalar calibration knowledge.
                for target in &eq.steady_state_targets {
                    if crate::engine::control::cancelled() {
                        return Default::default();
                    }
                    known.remove(&target.name);
                }
                continue;
            };
            let value = eq
                .rhs_expr
                .and_then(|id| eval_expr(model, id, &known, numbers));
            bind(&mut known, name, value);
            if param_names.contains(&name) {
                consider(Row {
                    name,
                    expression: eq.rhs.trim(),
                    span: eq.span,
                    value,
                    namespace_refused: value.is_none()
                        && eq.rhs_expr.is_some_and(|id| namespace_refused(model, id)),
                });
            }
        }
        subjects
    }
}

fn bind(known: &mut HashMap<Name, f64>, name: Name, value: Option<f64>) {
    match value {
        Some(v) => {
            known.insert(name, v);
        }
        None => {
            known.remove(&name);
        }
    }
}

fn namespace_refused(model: &Model, id: ExprId) -> bool {
    if model.namespace_qualified_exprs.contains(&id) {
        return true;
    }
    match &model.exprs.get(id).kind {
        ExprKind::Unary { arg, .. }
        | ExprKind::SteadyState { arg }
        | ExprKind::Expectation { arg, .. } => namespace_refused(model, *arg),
        ExprKind::Binary { lhs, rhs, .. } => {
            namespace_refused(model, *lhs) || namespace_refused(model, *rhs)
        }
        ExprKind::Call { args, .. } => args.iter().any(|id| namespace_refused(model, *id)),
        ExprKind::Number
        | ExprKind::String
        | ExprKind::Ident { .. }
        | ExprKind::Error
        | ExprKind::PathNamespace { .. } => false,
    }
}

fn ss_lhs_ident(model: &Model, eq: &Equation) -> Option<Name> {
    if eq.is_local {
        return None;
    }
    let id = eq.lhs_expr?;
    match &model.exprs.get(id).kind {
        ExprKind::Ident { name, .. } => Some(*name),
        _ => None,
    }
}

fn eval_expr(
    model: &Model,
    id: ExprId,
    known: &HashMap<Name, f64>,
    numbers: Numbers,
) -> Option<f64> {
    match &model.exprs.get(id).kind {
        ExprKind::Number => {
            if numbers == Numbers::Executed
                && let Some(value) = model.numeric_literals.get(&id)
            {
                return Some(*value);
            }
            let span = model.exprs.get(id).span;
            let raw = model.source.get(span.start as usize..span.end as usize)?;
            raw.parse().ok()
        }
        ExprKind::Ident { name, timing, .. } => {
            if *timing != 0 {
                return None;
            }
            if let Some(&v) = known.get(name) {
                return Some(v);
            }
            let s = model.name(*name);
            if s.eq_ignore_ascii_case("pi") {
                Some(std::f64::consts::PI)
            } else if s.eq_ignore_ascii_case("inf") {
                Some(f64::INFINITY)
            } else if s.eq_ignore_ascii_case("nan") {
                Some(f64::NAN)
            } else {
                None
            }
        }
        ExprKind::Unary { op, arg } => {
            let v = eval_expr(model, *arg, known, numbers)?;
            Some(match op {
                UnOp::Pos => v,
                UnOp::Neg => -v,
            })
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = eval_expr(model, *lhs, known, numbers)?;
            let r = eval_expr(model, *rhs, known, numbers)?;
            match op {
                BinOp::Add => Some(l + r),
                BinOp::Sub => Some(l - r),
                BinOp::Mul => Some(l * r),
                BinOp::Div => Some(l / r),
                BinOp::Pow => Some(l.powf(r)),
                BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge | BinOp::EqEq | BinOp::Ne => None,
            }
        }
        ExprKind::Call { callee, args } => {
            let fname = model.name(*callee);
            eval_call(model, fname, args, known, numbers)
        }
        ExprKind::String
        | ExprKind::Error
        | ExprKind::PathNamespace { .. }
        | ExprKind::SteadyState { .. }
        | ExprKind::Expectation { .. } => None,
    }
}

fn eval_call(
    model: &Model,
    fname: &str,
    args: &[ExprId],
    known: &HashMap<Name, f64>,
    numbers: Numbers,
) -> Option<f64> {
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        vals.push(eval_expr(model, *a, known, numbers)?);
    }
    let f = fname.to_ascii_lowercase();
    match f.as_str() {
        "exp" => unary(&vals, f64::exp),
        "log" | "ln" => unary(&vals, f64::ln),
        "log2" => unary(&vals, f64::log2),
        "log10" => unary(&vals, f64::log10),
        "sqrt" => unary(&vals, f64::sqrt),
        "cbrt" => unary(&vals, |x| x.abs().powf(1.0 / 3.0).copysign(x)),
        "abs" => unary(&vals, f64::abs),
        "sign" => unary(&vals, |x| {
            if x > 0.0 {
                1.0
            } else if x < 0.0 {
                -1.0
            } else {
                0.0
            }
        }),
        "sin" => unary(&vals, f64::sin),
        "cos" => unary(&vals, f64::cos),
        "tan" => unary(&vals, f64::tan),
        "asin" => unary(&vals, f64::asin),
        "acos" => unary(&vals, f64::acos),
        "atan" => unary(&vals, f64::atan),
        "sinh" => unary(&vals, f64::sinh),
        "cosh" => unary(&vals, f64::cosh),
        "tanh" => unary(&vals, f64::tanh),
        "asinh" => unary(&vals, f64::asinh),
        "acosh" => unary(&vals, f64::acosh),
        "atanh" => unary(&vals, f64::atanh),
        "floor" => unary(&vals, f64::floor),
        "ceil" => unary(&vals, f64::ceil),
        "round" => unary(&vals, dynare_round),
        "erf" => unary(&vals, erf),
        "erfc" => unary(&vals, |x| 1.0 - erf(x)),
        "min" => {
            if vals.is_empty() {
                None
            } else {
                vals.into_iter().reduce(f64::min)
            }
        }
        "max" => {
            if vals.is_empty() {
                None
            } else {
                vals.into_iter().reduce(f64::max)
            }
        }
        "normpdf" => {
            let x = *vals.first()?;
            let mu = vals.get(1).copied().unwrap_or(0.0);
            let sigma = vals.get(2).copied().unwrap_or(1.0);
            if vals.len() > 3 {
                return None;
            }
            Some(
                (-0.5 * ((x - mu) / sigma).powi(2)).exp()
                    / (sigma * (2.0 * std::f64::consts::PI).sqrt()),
            )
        }
        "normcdf" => {
            let x = *vals.first()?;
            let mu = vals.get(1).copied().unwrap_or(0.0);
            let sigma = vals.get(2).copied().unwrap_or(1.0);
            if vals.len() > 3 {
                return None;
            }
            Some(0.5 * (1.0 + erf((x - mu) / (sigma * 2.0_f64.sqrt()))))
        }
        "norminv" => {
            let p = *vals.first()?;
            let mu = vals.get(1).copied().unwrap_or(0.0);
            let sigma = vals.get(2).copied().unwrap_or(1.0);
            if vals.len() > 3 {
                return None;
            }
            Some(norminv(p, mu, sigma))
        }
        "logncdf" => {
            let x = *vals.first()?;
            let mu = vals.get(1).copied().unwrap_or(0.0);
            let sigma = vals.get(2).copied().unwrap_or(1.0);
            if vals.len() > 3 {
                return None;
            }
            if sigma <= 0.0 {
                return Some(f64::NAN);
            }
            if x <= 0.0 {
                return Some(0.0);
            }
            Some(0.5 * (1.0 + erf((x.ln() - mu) / (sigma * 2.0_f64.sqrt()))))
        }
        _ => None,
    }
}

fn unary(vals: &[f64], f: fn(f64) -> f64) -> Option<f64> {
    if vals.len() == 1 {
        Some(f(vals[0]))
    } else {
        None
    }
}

fn dynare_round(value: f64) -> f64 {
    if value >= 0.0 {
        (value + 0.5).floor()
    } else {
        (value - 0.5).ceil()
    }
}

/// Abramowitz & Stegun 7.1.26.
fn erf(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let ans = t * f64::exp(
        -z * z - 1.26551223
            + t * (1.00002368
                + t * (0.37409196
                    + t * (0.09678418
                        + t * (-0.18628806
                            + t * (0.27886807
                                + t * (-1.13520398
                                    + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277)))))))),
    );
    if x >= 0.0 { 1.0 - ans } else { ans - 1.0 }
}

/// Acklam's inverse normal CDF, then affine scale.
fn norminv(p: f64, mu: f64, sigma: f64) -> f64 {
    if sigma <= 0.0 || !(0.0 < p && p < 1.0) {
        return f64::NAN;
    }
    mu + sigma * standard_norminv(p)
}

fn standard_norminv(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969683028665376e+01,
        2.209460984245205e+02,
        -2.759285104469687e+02,
        1.383577459006915e+02,
        -3.066479806614716e+01,
        2.506628277459239e+00,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e+01,
        1.615858368580409e+02,
        -1.556989798598866e+02,
        6.680131188771972e+01,
        -1.328068155288572e+01,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e+00,
        -2.549732539343734e+00,
        4.374664141464968e+00,
        2.938163982698783e+00,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e+00,
        3.754408661907416e+00,
    ];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;
    if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}
