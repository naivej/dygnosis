//! W060 / W110–W112 shocks: requested IRFs, duplicate specs, variance sign, corr range.

use std::collections::{HashMap, HashSet};

use crate::engine::diagnostics::{Diagnostic, RelatedDiagnostic, Severity};
use crate::engine::language::intern::Name;
use crate::engine::language::lexer::TokenKind;
use crate::engine::language::model::{
    Decl, EstimatedParamKind, Model, PeriodPoint, ShockBlock, ShockBlockKind, ShockKind,
};
use crate::engine::language::span::Span;

const FALLBACK: Span = Span { start: 0, end: 1 };

pub fn check_w110(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = check_w060(model);
    diagnostics.extend(check_shock_stmts(model, None));
    diagnostics.extend(check_shock_types(model));
    diagnostics.extend(check_e212(model));
    diagnostics
}

fn check_w060(model: &Model) -> Vec<Diagnostic> {
    if model.stoch_simul_requests.is_empty() {
        return Vec::new();
    }
    let stochastic = stochastic_exo(model);
    if stochastic.is_empty() || model.source.contains("@#") || model.source.contains("@{") {
        return Vec::new();
    }
    let exo: HashSet<Name> = stochastic.iter().map(|d| d.name).collect();
    let mut specified = HashSet::new();
    let mut next_block = 0;
    // This check skips macro input, so command and estimate order agree
    // with the written offsets. Consume each estimate and block just once.
    let mut estimates = model.estimated_params.iter().peekable();
    let mut estimated = HashSet::new();
    let verbatim = model
        .written_tokens()
        .windows(2)
        .find(|pair| {
            pair[0].kind == TokenKind::Ident
                && pair[0].text(&model.source).eq_ignore_ascii_case("verbatim")
                && pair[1].kind == TokenKind::Semi
        })
        .map(|pair| pair[1].span.end);
    let mut out = Vec::new();
    for request in &model.stoch_simul_requests {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        // Verbatim MATLAB may set M_.Sigma_e or a shock standard error.
        if verbatim.is_some_and(|end| end <= request.span.start) {
            break;
        }
        while let Some(row) = estimates.next_if(|row| row.span.start < request.span.start) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if row.kind == EstimatedParamKind::Stderr && exo.contains(&row.name) {
                estimated.insert(row.name);
            }
        }
        while let Some(block) = model.shock_blocks.get(next_block) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if block.span.start >= request.span.start {
                break;
            }
            next_block += 1;
            let regular = block.kind == ShockBlockKind::Regular
                || (block.kind == ShockBlockKind::LearntIn
                    && matches!(
                        block.options.learnt_in.as_ref(),
                        Some(PeriodPoint::Integer(1))
                    ));
            if !regular {
                continue;
            }
            if block.options.overwrite {
                specified.clear();
            }
            for stmt in &block.stochastic {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                if let ShockKind::Var(name) | ShockKind::Stderr(name) = &stmt.kind
                    && exo.contains(name)
                {
                    specified.insert(*name);
                }
            }
        }
        if request.irf.is_some_and(|(value, _)| value == 0) {
            continue;
        }
        if let Some(selected) = &request.irf_shocks {
            let mut seen = HashSet::new();
            for &(name, span) in selected {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                if !exo.contains(&name)
                    || specified.contains(&name)
                    || estimated.contains(&name)
                    || !seen.insert(name)
                {
                    continue;
                }
                out.push(Diagnostic::new(
                    nonempty(span),
                    Severity::Warning,
                    "W060",
                    format!(
                        "stoch_simul requests an IRF for '{}', but no stochastic shock size is specified.",
                        model.name(name)
                    ),
                ));
            }
        } else if let Some((irf, span)) = request.irf
            && irf > 0
            && specified.is_empty()
            && estimated.is_empty()
        {
            out.push(Diagnostic::new(
                nonempty(span),
                Severity::Warning,
                "W060",
                "stoch_simul requests IRFs, but no stochastic shock size is specified.",
            ));
        }
    }
    out
}

/// Completed regular rows whose duplicate action refuses during Parse.
pub(crate) fn completed_regular_parse_duplicates(model: &Model) -> Vec<(Diagnostic, usize)> {
    completed_parse_duplicates(model)
        .into_iter()
        .filter(|(diagnostic, order)| {
            diagnostic.code == "E111"
                && model
                    .shock_stmts
                    .iter()
                    .any(|row| row.parse_order == *order)
        })
        .collect()
}

/// The exact duplicate actions shared by regular and heterogeneous shocks.
pub(crate) fn completed_parse_duplicates(model: &Model) -> Vec<(Diagnostic, usize)> {
    let mut orders = Vec::new();
    check_shock_stmts(model, Some(&mut orders))
        .into_iter()
        .zip(orders)
        .filter(|(diagnostic, _)| matches!(diagnostic.code.as_str(), "E111" | "E393" | "E394"))
        .collect()
}

fn check_shock_stmts(model: &Model, mut parse_orders: Option<&mut Vec<usize>>) -> Vec<Diagnostic> {
    let mut seen: HashMap<SeenKey, Span> = HashMap::new();
    let mut diagnostics = Vec::new();
    for block in &model.shock_blocks {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if ordinary_shock_handler(block) && block.kind != ShockBlockKind::Regular {
            // learnt_in=1 has only scheduled rows, but its pinned handler
            // delegates to end_shocks and clears the retained skew map.
            seen.clear();
            continue;
        }
        if !matches!(
            block.kind,
            ShockBlockKind::Regular | ShockBlockKind::Heterogeneous
        ) {
            continue;
        }
        for stmt in &block.stochastic {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let before = diagnostics.len();
            let span = nonempty(stmt.span);
            match &stmt.kind {
                ShockKind::Var(name) | ShockKind::Stderr(name) => {
                    let key = SeenKey::Var(*name);
                    if let Some(&first_span) = seen.get(&key) {
                        let n = model.name(*name);
                        diagnostics.push(
                            Diagnostic::new(
                                span,
                                Severity::Error,
                                "E111",
                                format!(
                                    "shocks: variance or stderr of shock on {n} declared twice"
                                ),
                            )
                            .with_related(RelatedDiagnostic::new(
                                first_span,
                                "Earlier variance or standard error entry",
                            )),
                        );
                    }
                    seen.entry(key).or_insert(stmt.span);
                    if let (ShockBlockKind::Regular, ShockKind::Var(_), Some(v)) =
                        (block.kind, &stmt.kind, stmt.rhs)
                        && v < 0.0
                    {
                        let n = model.name(*name);
                        diagnostics.push(Diagnostic::new(
                            span,
                            Severity::Warning,
                            "W112",
                            format!(
                                "Shock '{n}' is given a negative variance ({}). A variance must be non-negative.",
                                python_g(v)
                            ),
                        ));
                    }
                }
                ShockKind::Cov(names) => {
                    let key = SeenKey::Pair(sorted_names(model, names));
                    if let Some(&first_span) = seen.get(&key).filter(|_| names.len() >= 2) {
                        let first = model.name(names[0]);
                        let second = model.name(names[1]);
                        diagnostics.push(Diagnostic::new(
                        span,
                        Severity::Error,
                        "E111",
                        format!(
                            "shocks: covariance or correlation shock on variable pair ({first}, {second}) declared twice"
                        ),
                    ).with_related(RelatedDiagnostic::new(first_span, "Earlier covariance or correlation entry")));
                    }
                    seen.entry(key).or_insert(stmt.span);
                }
                ShockKind::Skew(names) => {
                    let key = if names.len() == 1 {
                        SeenKey::Skew(vec![names[0]; 3])
                    } else {
                        SeenKey::Skew(sorted_names(model, names))
                    };
                    if let Some(&first_span) = seen.get(&key) {
                        if names.len() == 1 {
                            diagnostics.push(
                                Diagnostic::new(
                                    span,
                                    Severity::Error,
                                    "E393",
                                    format!(
                                        "shocks: skewness of {} declared twice",
                                        model.name(names[0])
                                    ),
                                )
                                .with_related(
                                    RelatedDiagnostic::new(first_span, "Earlier skewness entry"),
                                ),
                            );
                        } else if names.len() == 3 {
                            diagnostics.push(
                                Diagnostic::new(
                                    span,
                                    Severity::Error,
                                    "E394",
                                    format!(
                                        "shocks: co-skewness of ({}, {}, {}) declared twice",
                                        model.name(names[0]),
                                        model.name(names[1]),
                                        model.name(names[2])
                                    ),
                                )
                                .with_related(
                                    RelatedDiagnostic::new(first_span, "Earlier co-skewness entry"),
                                ),
                            );
                        }
                    } else {
                        seen.insert(key, stmt.span);
                    }
                }
                ShockKind::Corr { a, b } => {
                    let key = SeenKey::Pair(sorted_names(model, &[*a, *b]));
                    if let Some(&first_span) = seen.get(&key) {
                        let first = model.name(*a);
                        let second = model.name(*b);
                        diagnostics.push(Diagnostic::new(
                        span,
                        Severity::Error,
                        "E111",
                        format!(
                            "shocks: covariance or correlation shock on variable pair ({first}, {second}) declared twice"
                        ),
                    ).with_related(RelatedDiagnostic::new(first_span, "Earlier covariance or correlation entry")));
                    }
                    seen.entry(key).or_insert(stmt.span);
                    if let (ShockBlockKind::Regular, Some(v)) = (block.kind, stmt.rhs)
                        && v.abs() > 1.0
                    {
                        let first = model.name(*a);
                        let second = model.name(*b);
                        diagnostics.push(Diagnostic::new(
                            span,
                            Severity::Warning,
                            "W110",
                            format!(
                                "Correlation between '{first}' and '{second}' is {}, which is outside the valid range [-1, 1].",
                                python_g(v)
                            ),
                        ));
                    }
                }
            }
            if let Some(orders) = parse_orders.as_mut() {
                orders.extend(std::iter::repeat_n(
                    stmt.parse_order,
                    diagnostics.len() - before,
                ));
            }
        }
        // Pinned ParsingDriver::end_heterogeneous_shocks clears the variance
        // and pair maps, but retains skew_shocks until end_shocks consumes it.
        if ordinary_shock_handler(block) {
            seen.clear();
        } else {
            seen.retain(|key, _| matches!(key, SeenKey::Skew(_)));
        }
    }
    diagnostics
}

fn ordinary_shock_handler(block: &ShockBlock) -> bool {
    block.kind == ShockBlockKind::Regular
        || (block.kind == ShockBlockKind::LearntIn
            && matches!(block.options.learnt_in, Some(PeriodPoint::Integer(1))))
}

fn check_shock_types(model: &Model) -> Vec<Diagnostic> {
    let det: HashSet<Name> = model
        .deterministic_exogenous
        .iter()
        .map(|d| d.name)
        .collect();
    let exo: HashSet<Name> = model
        .exogenous
        .iter()
        .map(|d| d.name)
        .filter(|n| !det.contains(n))
        .collect();
    let obs: HashSet<Name> = model.varobs.iter().map(|v| v.name).collect();
    let heterogeneous: HashSet<Name> = model
        .exogenous
        .iter()
        .filter(|decl| model.final_heterogeneity(decl).is_some())
        .map(|decl| decl.name)
        .collect();
    let mut pending_skew = Vec::new();
    let mut consumed_skew = Vec::new();
    for block in &model.shock_blocks {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if ordinary_shock_handler(block) {
            consumed_skew.append(&mut pending_skew);
            continue;
        }
        if block.kind == ShockBlockKind::Heterogeneous {
            pending_skew.extend(
                block
                    .stochastic
                    .iter()
                    .filter(|stmt| matches!(stmt.kind, ShockKind::Skew(_))),
            );
        }
    }
    // Heterogeneous blocks retain skew_shocks; the next ordinary block owns
    // their Check-stage type check. Keep the written row as the error's span.
    let mut out = Vec::new();
    for stmt in model.shock_stmts.iter().chain(consumed_skew) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let span = nonempty(stmt.span);
        let is_exo = |name: &Name| {
            if model.trend_vars.iter().any(|trend| trend.name == *name) {
                model.symbol_kind_in_context(*name, stmt.symbol_type_context) == Some("varexo")
            } else {
                exo.contains(name)
            }
        };
        match &stmt.kind {
            ShockKind::Var(name) => {
                if !is_exo(name) && !obs.contains(name) {
                    let n = model.name(*name);
                    out.push(Diagnostic::new(
                        span,
                        Severity::Error,
                        "E266",
                        format!(
                            "shocks: setting a variance on '{n}' is not allowed, because it is neither an exogenous variable nor an observed endogenous variable"
                        ),
                    ));
                }
            }
            ShockKind::Stderr(name) => {
                if !is_exo(name) && !obs.contains(name) {
                    let n = model.name(*name);
                    out.push(Diagnostic::new(
                        span,
                        Severity::Error,
                        "E267",
                        format!(
                            "shocks: setting a standard error on '{n}' is not allowed, because it is neither an exogenous variable nor an observed endogenous variable"
                        ),
                    ));
                }
            }
            ShockKind::Cov(names) if names.len() >= 2 => {
                let a = names[0];
                let b = names[1];
                let both_exo = is_exo(&a) && is_exo(&b);
                let both_obs = obs.contains(&a) && obs.contains(&b);
                if !both_exo && !both_obs {
                    out.push(Diagnostic::new(
                        span,
                        Severity::Error,
                        "E268",
                        format!(
                            "shocks: setting a covariance between '{}' and '{}'is not allowed; covariances can only be specified for exogenous or observed endogenous variables of same type",
                            model.name(a),
                            model.name(b)
                        ),
                    ));
                }
            }
            ShockKind::Corr { a, b } => {
                let both_exo = is_exo(a) && is_exo(b);
                let both_obs = obs.contains(a) && obs.contains(b);
                if !both_exo && !both_obs {
                    out.push(Diagnostic::new(
                        span,
                        Severity::Error,
                        "E269",
                        format!(
                            "shocks: setting a correlation between '{}' and '{}'is not allowed; correlations can only be specified for exogenous or observed endogenous variables of same type",
                            model.name(*a),
                            model.name(*b)
                        ),
                    ));
                }
            }
            ShockKind::Skew(names)
                if names.iter().any(|n| {
                    model.final_symbol_kind(*n) != Some("varexo") || heterogeneous.contains(n)
                }) =>
            {
                let a = names.first().map(|n| model.name(*n)).unwrap_or("");
                let b = names.get(1).map(|n| model.name(*n)).unwrap_or(a);
                let c = names.get(2).map(|n| model.name(*n)).unwrap_or(a);
                out.push(Diagnostic::new(
                    span,
                    Severity::Error,
                    "E270",
                    format!(
                        "shocks: setting skewness for '{a}', '{b}', '{c}' is not allowed; skewness can only be specified for exogenous variables"
                    ),
                ));
            }
            _ => {}
        }
    }
    out
}

fn check_e212(model: &Model) -> Vec<Diagnostic> {
    let estimated: HashSet<Name> = model
        .estimated_params
        .iter()
        .filter(|p| p.kind == EstimatedParamKind::Param)
        .filter(|p| !model.name(p.name).eq_ignore_ascii_case("dsge_prior_weight"))
        .map(|p| p.name)
        .collect();
    if estimated.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<Name> = Vec::new();
    for stmt in &model.shock_stmts {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some(id) = stmt.rhs_expr else {
            continue;
        };
        for r in model.exprs.walk_idents(id) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if estimated.contains(&r.name)
                && model
                    .final_symbol_kind(r.name)
                    .or_else(|| model.final_kind_or_written_if_excluded(r.name))
                    == Some("parameters")
                && !hits.contains(&r.name)
            {
                hits.push(r.name);
            }
        }
    }
    if hits.is_empty() {
        return Vec::new();
    }
    hits.sort_by(|a, b| model.name(*a).cmp(model.name(*b)));
    let listed = hits
        .iter()
        .map(|n| model.name(*n))
        .collect::<Vec<_>>()
        .join(", ");
    let span = model
        .estimated_params_span
        .or(model.shocks_block)
        .unwrap_or(FALLBACK);
    vec![Diagnostic::new(
        span,
        Severity::Error,
        "E212",
        format!(
            "some estimated parameters ({listed}) also appear in the expressions defining the variance/covariance matrix of shocks; this is not allowed."
        ),
    )]
}

fn stochastic_exo(model: &Model) -> Vec<&Decl> {
    let det: HashSet<Name> = model
        .deterministic_exogenous
        .iter()
        .map(|d| d.name)
        .collect();
    model
        .exogenous
        .iter()
        .filter(|d| !det.contains(&d.name))
        .collect()
}

fn sorted_names(model: &Model, names: &[Name]) -> Vec<Name> {
    let mut v = names.to_vec();
    v.sort_by(|a, b| model.name(*a).cmp(model.name(*b)));
    v
}

fn nonempty(span: Span) -> Span {
    if span.is_empty() { FALLBACK } else { span }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum SeenKey {
    Var(Name),
    Pair(Vec<Name>),
    Skew(Vec<Name>),
}

/// Python 3 default `{value:g}` (precision 6).
fn python_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_positive() {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }

    const P: i32 = 6;
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let abs = value.abs();
    let mut exp = abs.log10().floor() as i32;
    let mut rounded = (abs * 10f64.powi(P - 1 - exp)).round();
    if rounded >= 10f64.powi(P) {
        rounded /= 10.0;
        exp += 1;
    }
    let mantissa = rounded / 10f64.powi(P - 1);

    if !(-4..P).contains(&exp) {
        let mut digits = format!("{mantissa:.5}");
        trim_trailing_zeros(&mut digits);
        format!("{sign}{digits}e{exp:+03}")
    } else {
        let decimals = (P - 1 - exp).max(0) as usize;
        let mut digits = format!("{:.*}", decimals, mantissa * 10f64.powi(exp));
        trim_trailing_zeros(&mut digits);
        format!("{sign}{digits}")
    }
}

fn trim_trailing_zeros(s: &mut String) {
    if !s.contains('.') {
        return;
    }
    while s.ends_with('0') {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::language::lexer::TOKENIZED_BYTES;
    use crate::engine::language::parser::parse;

    #[test]
    fn irf_requests_observe_only_prior_shock_sizes_without_relexing_each_prefix() {
        // Overwrite resets explicit sizes. It cannot hide earlier warnings or
        // remove estimates. A commented verbatim marker cannot silence W060.
        let steps = [
            "shocks; var e; stderr 0; end;",
            "shocks(overwrite); var u=1; end;",
            "estimated_params; stderr e,0.1; end;",
            "verbatim ; M_.Sigma_e(1,1) = 1; end;",
            "% verbatim; skipped",
            "stoch_simul(irf=0, irf_shocks=(e,u));",
        ];
        for seq in 0..steps.len().pow(3) {
            let mut text = String::from("var y; varexo e u; model; y=e+u; end;\n");
            let mut sizes = [false; 2];
            let (mut estimated, mut external) = (false, false);
            let mut next = seq;
            let mut expected = Vec::new();
            for _ in 0..3 {
                let index = next % steps.len();
                next /= steps.len();
                text.push_str(steps[index]);
                text.push_str("\nstoch_simul(irf_shocks=(");
                match index {
                    0 => sizes[0] = true,
                    1 => sizes = [false, true],
                    2 => estimated = true,
                    3 => external = true,
                    _ => {}
                }
                if !external && !sizes[0] && !estimated {
                    expected.push(text.len() as u32);
                }
                if !external && !sizes[1] {
                    expected.push(text.len() as u32 + 2);
                }
                text.push_str("e,u));\n");
            }
            let model = parse(&text);
            TOKENIZED_BYTES.set(0);
            let warnings = check_w060(&model);
            let positions: Vec<_> = warnings.iter().map(|row| row.span.start).collect();
            assert_eq!(positions, expected, "{text}");
            assert!(
                TOKENIZED_BYTES.get() <= text.len(),
                "{} bytes lexed for {} bytes",
                TOKENIZED_BYTES.get(),
                text.len()
            );
        }
    }
}
