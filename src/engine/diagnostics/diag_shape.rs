//! Initval / equation-shape diagnostics (E050–E053, W042, W050–W053, I050).

use std::collections::{HashMap, HashSet};

use crate::engine::diagnostics::{Diagnostic, RelatedDiagnostic, Severity};
use crate::engine::language::intern::Name;
use crate::engine::language::lexer::{Token, TokenKind, tokenize};
use crate::engine::language::model::{Equation, Model, PolicyCommand};
use crate::engine::language::span::{LineIndex, Span};

const I050_MESSAGE: &str = "No initval or steady_state_model block. Add an initval block with initial guesses, or a steady_state_model block with closed-form assignments.";

const OP_CHARS: &[char] = &[
    '=', '+', '-', '*', '/', '^', ',', '(', ')', '[', ']', '<', '>',
];

pub(super) fn check_shape(
    model: &Model,
    calibration: &super::calibration::Calibration<'_>,
    conflicts: &super::check_e030::DeclarationConflicts,
) -> Vec<Diagnostic> {
    let index = model.line_index();
    let mut out = super::equation_check(model, &model.history.unique_equations, || {
        check_e050(model, &index)
    });
    if calibration.targets().repeated {
        out.extend(check_e052(model, &index));
    }
    out.extend(check_e051(model));
    out.extend(check_e053(model, &index));
    out.extend(check_w042(model));
    out.extend(check_i050(model));
    out.extend(check_w050_w053(model));
    out.extend(check_w051(model, &conflicts.names));
    out.extend(check_w052(model));
    out.extend(check_e217(model));
    out.extend(check_e218(model));
    out.extend(check_e241(model));
    out
}

#[cfg(test)]
thread_local! { pub(crate) static DUPLICATE_WALKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

fn check_e050(model: &Model, index: &LineIndex) -> Vec<Diagnostic> {
    #[cfg(test)]
    DUPLICATE_WALKS.update(|n| n + 1);
    if model.equations.is_empty() {
        return Vec::new();
    }
    let mut seen = HashMap::new();
    let mut diagnostics = Vec::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if eq.text.trim().starts_with('#') {
            continue;
        }
        let key = (normalize_eq_text(&eq.text), tag_class(eq));

        match seen.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(eq);
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                let first_equation: &Equation = slot.get();
                let first_span = first_equation.span;
                let first_line = index.line(first_span.start) + 1;
                diagnostics.push(Diagnostic {
                span: eq.span,
                severity: Severity::Warning,
                code: "W054".to_string(),
                message: format!(
                    "Duplicate equation (same as line {first_line}). Fix: remove this duplicate equation."
                ),
                fix: None,
                related: vec![RelatedDiagnostic::equation(model, first_equation, first_span)],
                tags: Vec::new(),
                model_dimension: None,
                display_keyword: None,
                writing: None,
            });
            }
        }
    }
    diagnostics
}

fn tag_class(eq: &Equation) -> (bool, bool) {
    (
        eq.tags.iter().any(|t| t == "static"),
        eq.tags.iter().any(|t| t == "dynamic"),
    )
}

fn normalize_eq_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut operand = false;
    let mut space = false;
    for (i, ch) in text.chars().enumerate() {
        if i % 128 == 0 && crate::engine::control::cancelled() {
            return Default::default();
        }
        if ch.is_whitespace() {
            space = operand;
            continue;
        }
        // A separator matters only between non-operators. Delay the
        // decision until the next character so trailing space disappears.
        operand = !OP_CHARS.contains(&ch);
        if space && operand {
            out.push(' ');
        }
        space = false;
        out.push(ch);
    }
    out
}

fn check_e051(model: &Model) -> Vec<Diagnostic> {
    if model.equations.is_empty() {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let text = eq.text.trim();
        if text.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = text.split_once('=') else {
            continue;
        };
        if let Some(lhs_val) = parse_signed_decimal(lhs.trim())
            && let Some(rhs_val) = parse_signed_decimal(rhs.trim())
            && lhs_val != rhs_val
        {
            diagnostics.push(Diagnostic {
                span: eq.span,
                severity: Severity::Warning,
                code: "W055".to_string(),
                message: format!(
                    "Contradictory equation '{text}' (always false). Fix: remove this equation."
                ),
                fix: None,
                related: Vec::new(),
                tags: Vec::new(),
                model_dimension: None,
                display_keyword: None,
                writing: None,
            });
            continue;
        }
        if !lhs.trim().is_empty()
            && lhs
                .chars()
                .filter(|c| !c.is_whitespace())
                .eq(rhs.chars().filter(|c| !c.is_whitespace()))
        {
            diagnostics.push(Diagnostic {
                span: eq.span,
                severity: Severity::Warning,
                code: "W055".to_string(),
                message: format!(
                    "Trivially true equation '{text}' (LHS = RHS). Fix: remove this equation."
                ),
                fix: None,
                related: Vec::new(),
                tags: Vec::new(),
                model_dimension: None,
                display_keyword: None,
                writing: None,
            });
        }
    }
    diagnostics
}

fn signed_decimal_consumes_all(s: &str) -> bool {
    let mut rest = s;
    if rest.starts_with('+') || rest.starts_with('-') {
        rest = rest[1..].trim_start();
    }
    if rest.is_empty() || !rest.chars().next().unwrap().is_ascii_digit() {
        return false;
    }
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    rest = &rest[digits..];
    if let Some(stripped) = rest.strip_prefix('.') {
        if stripped.is_empty() || !stripped.chars().next().unwrap().is_ascii_digit() {
            return false;
        }
        let frac = stripped.chars().take_while(|c| c.is_ascii_digit()).count();
        rest = &stripped[frac..];
    }
    rest.is_empty()
}

fn parse_signed_decimal(s: &str) -> Option<f64> {
    if !signed_decimal_consumes_all(s) {
        return None;
    }
    if s.contains(' ') {
        s.replace(' ', "").parse().ok()
    } else {
        s.parse().ok()
    }
}

#[cfg(test)]
thread_local! { static REPEAT_FOLDS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[cfg(test)]
#[test]
fn one_write_per_parameter_needs_no_duplicate_value_walk() {
    // A steady-state target supplies a missing value but cannot duplicate
    // a top-level write. A real repeat can depend on all previous writes.
    for count in [1, 7, 67] {
        let names = (0..count).map(|i| format!("p{i}")).collect::<Vec<_>>();
        let mut body = format!("parameters {} q r;\np0=1;\n", names.join(" "));
        for n in 1..count {
            body.push_str(&format!("p{n}=p{};\n", n - 1));
        }
        for repeat in [false, true] {
            let extra = if repeat {
                format!("p0=p{};", count - 1)
            } else {
                String::new()
            };
            let source = format!("{body}{extra}steady_state_model; q=1; p0=1; end;");
            let model = crate::parse(&source);
            REPEAT_FOLDS.set(0);
            let rows = crate::engine::diagnostics::analyze(&model);
            assert_eq!(
                rows.iter().filter(|d| d.code == "W056").count(),
                usize::from(repeat),
                "{source}: {rows:?}"
            );
            let missing = rows.iter().filter(|d| d.code == "W010").collect::<Vec<_>>();
            assert_eq!(missing.len(), 1, "{source}: {rows:?}");
            assert!(missing[0].message.contains("'r'"));
            if !repeat {
                assert_eq!(REPEAT_FOLDS.get(), 0, "{count}");
            }
        }
    }
}

fn check_e052(model: &Model, index: &LineIndex) -> Vec<Diagnostic> {
    let mut known = HashMap::new();
    let mut first: HashMap<(Name, u64), u32> = HashMap::new();
    let mut diagnostics = Vec::new();
    for a in &model.param_assignments {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        #[cfg(test)]
        REPEAT_FOLDS.update(|n| n + 1);
        let name = model.name(a.name);
        // A single number already has a verified spelling. Preserve this
        // check's decimal conversion, including its treatment of D exponents.
        let value = if a
            .expr
            .and_then(|id| model.numeric_literal_texts.get(&id))
            .map(AsRef::as_ref)
            == Some(a.expression.as_str())
        {
            a.expression.parse().ok()
        } else {
            fold_numeric(&a.expression, &known)
        };
        let Some(value) = value else {
            known.remove(name);
            continue;
        };
        let unchanged = known.insert(name, value) == Some(value);
        // Use the same equality as the original f64 comparison. Signed
        // zeros match and a NaN never matches, even another NaN.
        if value.is_nan() {
            continue;
        }
        let bits = if value == 0.0 { 0 } else { value.to_bits() };
        match first.entry((a.name, bits)) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(a.span.start);
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                let first_line = index.line(*slot.get()) + 1;
                let advice = if unchanged {
                    "The later assignment repeats the current value."
                } else {
                    "Check whether you meant to restore this earlier value."
                };
                diagnostics.push(Diagnostic {
                    span: a.span,
                    severity: Severity::Warning,
                    code: "W056".to_string(),
                    message: format!(
                        "Duplicate parameter assignment '{name} = {}' (same value as line {first_line}). {advice}",
                        a.expression
                    ),
                    fix: None,
                    related: Vec::new(),
                    tags: Vec::new(),
                    model_dimension: None,
                    display_keyword: None,
                    writing: None,
                });
            }
        }
    }
    diagnostics
}

#[cfg(test)]
#[test]
fn duplicate_literal_checks_reuse_verified_spelling_at_every_calibration() {
    // A long calibration history must not restart the source lexer for
    // every already-parsed number. The final duplicate points to its first line.
    use crate::engine::language::lexer::TOKENIZED_BYTES;
    use crate::engine::language::parser::parse;

    for count in [1, 17, 257] {
        for suffix in ["", ".0", "e0", "E+0"] {
            let mut text = String::from("parameters p;\n");
            for i in 1..=count {
                text.push_str(&format!("p={i}{suffix};\n"));
            }
            text.push_str("p=1.00;");
            let model = parse(&text);
            let index = model.line_index();
            TOKENIZED_BYTES.set(0);
            let rows = check_e052(&model, &index);
            assert_eq!(rows.len(), 1, "{count} {suffix}: {rows:?}");
            assert_eq!(rows[0].code, "W056");
            assert!(rows[0].message.contains("line 2)"), "{rows:?}");
            assert_eq!(index.line(rows[0].span.start), count + 1);
            assert_eq!(TOKENIZED_BYTES.get(), 0, "{count} {suffix}");
        }
    }
}

fn fold_numeric(expr: &str, known: &HashMap<&str, f64>) -> Option<f64> {
    let mut tokens = tokenize(expr);
    tokens.pop(); // EOF
    if tokens.is_empty() {
        return None;
    }
    let mut p = FoldParser {
        src: expr,
        tokens: &tokens,
        i: 0,
        known,
    };
    let v = p.fold_bp(0)?;
    if p.i != p.tokens.len() {
        return None;
    }
    Some(v)
}

struct FoldParser<'a> {
    src: &'a str,
    tokens: &'a [crate::engine::language::lexer::Token],
    i: usize,
    known: &'a HashMap<&'a str, f64>,
}

impl FoldParser<'_> {
    fn fold_bp(&mut self, min_bp: u8) -> Option<f64> {
        let mut lhs = self.fold_prefix()?;
        while let Some((l_bp, r_bp, op)) = self.infix() {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if l_bp < min_bp {
                break;
            }
            self.i += 1;
            let rhs = self.fold_bp(r_bp)?;
            lhs = match op {
                TokenKind::Plus => lhs + rhs,
                TokenKind::Minus => lhs - rhs,
                TokenKind::Star => lhs * rhs,
                TokenKind::Slash => lhs / rhs,
                TokenKind::Caret => lhs.powf(rhs),
                _ => return None,
            };
        }
        Some(lhs)
    }

    fn fold_prefix(&mut self) -> Option<f64> {
        let tok = self.tokens.get(self.i)?;
        match tok.kind {
            TokenKind::Plus => {
                self.i += 1;
                self.fold_bp(7)
            }
            TokenKind::Minus => {
                self.i += 1;
                Some(-self.fold_bp(7)?)
            }
            TokenKind::LParen => {
                self.i += 1;
                let inner = self.fold_bp(0)?;
                if self.tokens.get(self.i).map(|t| t.kind) != Some(TokenKind::RParen) {
                    return None;
                }
                self.i += 1;
                Some(inner)
            }
            TokenKind::Number => {
                self.i += 1;
                tok.text(self.src).replace(' ', "").parse().ok()
            }
            TokenKind::Ident => {
                if self.tokens.get(self.i + 1).map(|t| t.kind) == Some(TokenKind::LParen) {
                    return None;
                }
                self.i += 1;
                self.known.get(tok.text(self.src)).copied()
            }
            _ => None,
        }
    }

    fn infix(&self) -> Option<(u8, u8, TokenKind)> {
        let kind = self.tokens.get(self.i)?.kind;
        match kind {
            TokenKind::Plus | TokenKind::Minus => Some((1, 2, kind)),
            TokenKind::Star | TokenKind::Slash => Some((3, 4, kind)),
            TokenKind::Caret => Some((6, 5, kind)),
            _ => None,
        }
    }
}

#[cfg(test)]
thread_local! { static STRAY_LINE_LOOKUPS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)}; }

#[test]
fn stray_equalities_need_a_whole_written_line_but_ignore_unrelated_tokens() {
    // A multi-line sign, a comment and a numeric subexpression in a real
    // equation must not be joined or stripped into a stray equality.
    for width in [1, 17, 127] {
        for (tail, hit) in [
            ("+1=-2;", true),
            ("1 = +2", true),
            ("1=-\n2;", false),
            ("-1\n=2;", false),
            ("1=2; 3=4;", false),
            ("1=2 +3;", false),
            ("// -1=2;", false),
        ] {
            let text = format!(
                "var y; parameters p; p=.5;\nmodel;\ny=p{};\nend;\n% 5=6;\n{tail}",
                "+p*y(-1)".repeat(width)
            );
            let model = crate::parse(&text);
            STRAY_LINE_LOOKUPS.set(0);
            let warnings: Vec<_> = crate::analyze(&model)
                .into_iter()
                .filter(|d| d.code == "W057")
                .collect();
            assert_eq!(warnings.len(), usize::from(hit), "{tail:?}: {warnings:?}");
            if let Some(warning) = warnings.first() {
                assert_eq!(
                    &text[warning.span.start as usize..warning.span.end as usize],
                    tail
                );
                assert!(warning.message.contains("line 6)"));
            }
            assert!(
                STRAY_LINE_LOOKUPS.get() <= 2,
                "{} unrelated token lookups for {tail:?}",
                STRAY_LINE_LOOKUPS.get()
            );
        }
    }
}

fn check_e053(model: &Model, index: &LineIndex) -> Vec<Diagnostic> {
    let all = model.written_tokens();
    let tokens = match all.as_slice() {
        [body @ .., eof] if eof.kind == TokenKind::Eof => body,
        body => body,
    };
    let skip_lines = std::cell::OnceCell::new();
    let mut diagnostics = Vec::new();
    for pair in tokens.windows(2) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        // Even a signed left-hand side ends in a number. Raw tokens are
        // ordered by source position, so recover the entire candidate line
        // only at that edge. A partial match within a line is never enough.
        if pair[0].kind != TokenKind::Number || pair[1].kind != TokenKind::Eq {
            continue;
        }
        #[cfg(test)]
        STRAY_LINE_LOOKUPS.update(|n| n + 1);
        let line = index.line(pair[1].span.start);
        let start = index.line_start(line).unwrap_or(0);
        let end = index.line_start(line + 1).unwrap_or(model.source.len());
        let first = tokens.partition_point(|t| (t.span.start as usize) < start);
        let last = tokens.partition_point(|t| (t.span.start as usize) < end);
        let Some(span) = stray_number_eq_span(&tokens[first..last]) else {
            continue;
        };
        if [
            model.model_block,
            model.ss_block,
            model.initval_block,
            model.endval_block,
            model.shocks_block,
        ]
        .into_iter()
        .flatten()
        .any(|s| {
            index.line(s.start) <= line && line <= index.line(s.end.saturating_sub(1).max(s.start))
        }) {
            continue;
        }
        let skip = skip_lines.get_or_init(|| {
            let assignments = model
                .param_assignments
                .iter()
                .chain(&model.helper_assignments)
                .map(|a| a.span.start);
            let declarations = model
                .endogenous
                .iter()
                .chain(&model.exogenous)
                .chain(&model.parameters)
                .map(|d| d.span.start);
            assignments
                .chain(declarations)
                .take_while(|_| !crate::engine::control::cancelled())
                .map(|start| index.line(start))
                .collect::<HashSet<_>>()
        });
        if skip.contains(&line) {
            continue;
        }
        let shown = model.source[span.start as usize..span.end as usize]
            .trim_end_matches(';')
            .trim();
        diagnostics.push(Diagnostic {
        span,
        severity: Severity::Warning,
        code: "W057".to_string(),
        message: format!(
            "Stray equation '{shown}' outside model block (line {}). This will cause a Dynare syntax error. Fix: remove this line.",
            line + 1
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

fn stray_number_eq_span(toks: &[Token]) -> Option<Span> {
    let mut i = 0;
    i = skip_signed_number(toks, i)?;
    if toks.get(i).map(|t| t.kind) != Some(TokenKind::Eq) {
        return None;
    }
    i += 1;
    i = skip_signed_number(toks, i)?;
    let mut end = toks[i - 1].span.end;
    if toks.get(i).map(|t| t.kind) == Some(TokenKind::Semi) {
        end = toks[i].span.end;
        i += 1;
    }
    if i != toks.len() {
        return None;
    }
    Some(Span {
        start: toks[0].span.start,
        end,
    })
}

fn skip_signed_number(toks: &[Token], i: usize) -> Option<usize> {
    let tok = toks.get(i)?;
    match tok.kind {
        TokenKind::Plus | TokenKind::Minus => {
            if toks.get(i + 1).map(|t| t.kind) == Some(TokenKind::Number) {
                Some(i + 2)
            } else {
                None
            }
        }
        TokenKind::Number => Some(i + 1),
        _ => None,
    }
}

fn check_w042(model: &Model) -> Vec<Diagnostic> {
    if model.steady_state_equations.is_empty() {
        return Vec::new();
    }
    // Parsing finishes before steady_state_model.checkPass. These recorded
    // policy refusals therefore prevent this warning even when the offending
    // command follows the block. Statement indices retain macro execution
    // order when written spans repeat or run backwards.
    if !crate::engine::diagnostics::check_d_open::check_ramsey_statements(model).is_empty()
        || model
            .policy_command_statements
            .iter()
            .any(|statement| !statement.discount_parameter_valid)
        || model
            .instrument_uses
            .iter()
            .any(|instrument| instrument.kind != Some("var"))
    {
        return Vec::new();
    }
    if !model.equations.is_empty() && !model.equations.iter().any(is_static_eq) {
        return Vec::new();
    }

    let assigned = ss_assigned_names(model);
    // checkPass keeps a shared instrument list: each supplied Ramsey or
    // discretionary list replaces it. A successful Ramsey statement enables
    // the exemption, including on a mixed-policy file that later refuses at
    // E202. A Ramsey statement without a list leaves the current list intact.
    let has_ramsey = model.policy_command_statements.iter().any(|statement| {
        matches!(
            statement.command,
            PolicyCommand::RamseyModel | PolicyCommand::RamseyPolicy
        )
    });
    let last_instrument_statement = model
        .instrument_uses
        .iter()
        .map(|instrument| instrument.command_index)
        .max();
    let ramsey_instruments: HashSet<Name> = model
        .instrument_uses
        .iter()
        .filter(|instrument| {
            has_ramsey && Some(instrument.command_index) == last_instrument_statement
        })
        .map(|instrument| instrument.name)
        .collect();
    let span_block = model.ss_block;
    model
        .final_endogenous()
        .into_iter()
        .filter(|d| !ramsey_instruments.contains(&d.name) && !assigned.contains(&d.name))
        .map(|d| model.name(d.name))
        .map(|name| Diagnostic {
            span: span_block.unwrap_or_else(|| fallback_span(model)),
            severity: Severity::Warning,
            code: "W042".to_string(),
            message: format!("variable '{name}' is not assigned a value"),
            fix: None,
            related: Vec::new(),
            tags: Vec::new(),
            model_dimension: None,
            display_keyword: None,
            writing: None,
        })
        .collect()
}

fn is_static_eq(eq: &Equation) -> bool {
    !eq.text.trim().starts_with('#') && !eq.dynamic_tag && !eq.tags.iter().any(|t| t == "dynamic")
}

fn ss_assigned_names(model: &Model) -> HashSet<Name> {
    model
        .steady_state_equations
        .iter()
        .flat_map(|eq| &eq.steady_state_targets)
        .map(|target| target.name)
        .collect()
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn initial_value_hint_checks_local_visibility_without_copying_equations() {
    // Asking whether a local shadows a name or appears too late used to
    // sort all equations and allocate a vector of reads for each one.
    use crate::retained_memory::{Owner, Scope};
    for n in [1, 31, 289] {
        let names = (0..n)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let rest = (1..n).map(|i| format!("v{i}=v0;")).collect::<String>();
        for (body, suffix, hint) in [
            ("v0=1;", "", true),
            ("#u=1;v0=u;", "", true),
            ("v0=u;#u=1;", "", false),
            ("#u=1;#u=2;v0=u;", "", false),
            ("#v0=1;v0=1;", "", false),
            ("v0=1;v0=2;", "", false),
            ("v0=1;", "initval;v0=0;end;", false),
            ("v0=1;", "steady_state_model;v0=0;end;", false),
        ] {
            let model = crate::parse(&format!("var {names};model;{body}{rest}end;{suffix}"));
            let owner = Owner::new();
            let rows = {
                let _scope = Scope::enter(owner.clone());
                check_i050(&model)
            };
            assert!(
                rows.iter()
                    .map(|d| d.code.as_str())
                    .eq(hint.then_some("I050")),
                "{n} {body} {suffix}: {rows:?}"
            );
            assert!(
                owner.peak_bytes() <= 4096,
                "{} bytes for {n} equations, {body} {suffix}",
                owner.peak_bytes()
            );
        }
    }
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn steady_state_coverage_copies_only_missing_names() {
    // Long assigned spellings must not be copied into two temporary sets.
    use crate::retained_memory::{Owner, Scope};
    for n in [1, 53, 131] {
        let measure = |suffix: &str| {
            let names = (0..n).map(|i| format!("x{i}{suffix}")).collect::<Vec<_>>();
            let assigned = names
                .iter()
                .map(|name| format!("{name}=1;"))
                .collect::<String>();
            let model = crate::parse(&format!(
                "var {} missing;steady_state_model;{assigned}end;",
                names.join(" ")
            ));
            let owner = Owner::new();
            let rows = {
                let _scope = Scope::enter(owner.clone());
                check_w042(&model)
            };
            assert!(
                rows.iter().map(|d| d.code.as_str()).eq(["W042"]),
                "{rows:?}"
            );
            assert!(rows[0].message.contains("'missing'"));
            owner.peak_bytes()
        };
        let ordinary = measure("");
        let long = measure(&"z".repeat(51));
        assert!(
            long <= ordinary + 512,
            "{n} names grew from {ordinary} to {long} bytes"
        );
    }
}

fn check_i050(model: &Model) -> Vec<Diagnostic> {
    if !model.steady_state_equations.is_empty()
        || !model.initval.is_empty()
        || model.endogenous.is_empty()
    {
        return Vec::new();
    }
    let mut count = 0;
    let mut definitions = HashMap::new();
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        count += usize::from(is_static_eq(eq));
        if let Some(name) = model_local_name(model, eq)
            && definitions.insert(name, eq.span.start).is_some()
        {
            return Vec::new();
        }
    }
    if count != model.endogenous.len() || !model_local_gate_empty(model, &definitions) {
        return Vec::new();
    }
    vec![Diagnostic {
        span: model.model_block.unwrap_or_else(|| fallback_span(model)),
        severity: Severity::Information,
        code: "I050".to_string(),
        message: I050_MESSAGE.to_string(),
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }]
}

fn model_local_gate_empty(model: &Model, definitions: &HashMap<Name, u32>) -> bool {
    if definitions.is_empty() {
        return true;
    }
    if model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.parameters)
        .any(|d| definitions.contains_key(&d.name))
    {
        return false;
    }

    // Each name has a single definition. The previous source-order walk
    // rejected exactly the reads with a strictly smaller written start.
    // Equal spans, including repeated macro locations, are not early reads.
    for eq in &model.equations {
        if crate::engine::control::cancelled() {
            return false;
        }
        let mut early = false;
        model.visit_ident_refs(eq, &mut |read| {
            early |= definitions
                .get(&read.name)
                .is_some_and(|start| eq.span.start < *start);
        });
        if early {
            return false;
        }
    }
    true
}

fn model_local_name(model: &Model, eq: &Equation) -> Option<Name> {
    if !eq.is_local && !eq.text.trim().starts_with('#') {
        return None;
    }
    let id = eq.lhs_expr?;
    model.exprs.walk_idents(id).next().map(|r| r.name)
}

/// The `std(…)` / `corr(…)` prior heads' names that are neither endogenous nor
/// exogenous — their `N is neither endogenous or exogenous.` sentence, which
/// **E059** already prints for `initval` / `endval`.
///
/// A `varexo_det` name prints their `N is an exogenous deterministic.` instead,
/// and that one is **E317** (in `check_d_open`). Their walk stops at the first
/// name it refuses, so this does too.
fn check_prior_head_not_endo_or_exo(model: &Model) -> Vec<Diagnostic> {
    model
        .dotted_statements
        .iter()
        .filter_map(|statement| {
            crate::engine::diagnostics::check_d_ms::prior_head_refusal(model, statement)
        })
        .filter(|row| row.code == "E059")
        .collect()
}

/// Excluded initialization targets retain the established declaration/removal
/// warrant. Other targets use the type captured at their own parser position.
fn initialization_kind(
    model: &Model,
    name: Name,
    context: crate::engine::language::model::SymbolContext,
) -> Option<&'static str> {
    match model.symbol_kind_in_context(name, context) {
        Some("excluded") => model.final_kind_or_written_if_excluded(name),
        kind => kind,
    }
}

fn check_w050_w053(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    diagnostics.extend(check_prior_head_not_endo_or_exo(model));
    for (block_name, entries) in [
        ("initval", model.initval.as_slice()),
        ("endval", model.endval.as_slice()),
    ] {
        for entry in entries {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let name = model.name(entry.name);
            let kind = initialization_kind(model, entry.name, entry.symbol_type_context);
            if kind
                .is_some_and(|kind| !matches!(kind, "var" | "varexo" | "varexo_det" | "excluded"))
            {
                diagnostics.push(Diagnostic {
                    span: entry.span,
                    severity: Severity::Error,
                    code: "E059".to_string(),
                    message: format!("{name} is neither endogenous or exogenous."),
                    fix: None,
                    related: Vec::new(),
                    tags: Vec::new(),
                    model_dimension: None,
                    display_keyword: None,
                    writing: None,
                });
                continue;
            }
            if kind.is_none() {
                diagnostics.push(Diagnostic {
                    span: entry.span,
                    severity: Severity::Error,
                    code: "E058".to_string(),
                    message: format!("Variable '{name}' in {block_name} is not declared."),
                    fix: None,
                    related: Vec::new(),
                    tags: Vec::new(),
                    model_dimension: None,
                    display_keyword: None,
                    writing: None,
                });
            }
        }
    }
    for entry in &model.histval {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let name = model.name(entry.name);
        let kind = initialization_kind(model, entry.name, entry.symbol_type_context);
        if kind.is_some_and(|kind| !matches!(kind, "var" | "varexo" | "varexo_det" | "excluded")) {
            diagnostics.push(Diagnostic {
                span: entry.span,
                severity: Severity::Error,
                code: "E059".to_string(),
                message: format!("{name} is neither endogenous or exogenous."),
                fix: None,
                related: Vec::new(),
                tags: Vec::new(),
                model_dimension: None,
                display_keyword: None,
                writing: None,
            });
            continue;
        }
        if kind.is_none() {
            diagnostics.push(Diagnostic {
                span: entry.span,
                severity: Severity::Error,
                code: "E058".to_string(),
                message: format!("Variable '{name}' in histval is not declared."),
                fix: None,
                related: Vec::new(),
                tags: Vec::new(),
                model_dimension: None,
                display_keyword: None,
                writing: None,
            });
        }
    }
    diagnostics
}

fn check_w051(model: &Model, conflicts: &HashSet<Name>) -> Vec<Diagnostic> {
    if crate::engine::diagnostics::check_w211::perfect_foresight_command(model) {
        return Vec::new();
    }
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
    let mut diagnostics = Vec::new();
    for entry in &model.initval {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if exo.contains(&entry.name) && !conflicts.contains(&entry.name) {
            let name = model.name(entry.name);
            diagnostics.push(Diagnostic {
                span: entry.span,
                severity: Severity::Warning,
                code: "W051".to_string(),
                message: format!(
                    "Exogenous variable '{name}' is assigned in initval. Check that this initial value is intended for your simulation."
                ),
                fix: None,
                related: Vec::new(),
                tags: Vec::new(),
                model_dimension: None,
                display_keyword: None,
                writing: None,
            });
        }
    }
    diagnostics
}

fn check_w052(model: &Model) -> Vec<Diagnostic> {
    if model.initval.is_empty() {
        return Vec::new();
    }
    let initval_names: HashSet<Name> = model.initval.iter().map(|a| a.name).collect();
    let mut missing: Vec<String> = model
        .endogenous
        .iter()
        .filter(|d| !initval_names.contains(&d.name))
        .map(|d| model.name(d.name).to_string())
        .collect();
    missing.sort();
    if missing.is_empty() {
        return Vec::new();
    }
    let n = missing.len();
    let listed = missing
        .iter()
        .take(10)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = if n > 10 {
        format!(" (and {} more)", n - 10)
    } else {
        String::new()
    };
    vec![Diagnostic {
        span: model.initval_block.unwrap_or_else(|| fallback_span(model)),
        severity: Severity::Warning,
        code: "W052".to_string(),
        message: format!(
            "{n} endogenous variable(s) missing from initval (will default to 0): {listed}{suffix}"
        ),
        fix: None,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }]
}

fn fallback_span(model: &Model) -> Span {
    let end = model
        .source
        .chars()
        .next()
        .map(|c| c.len_utf8())
        .unwrap_or(1);
    Span::new(0, end)
}

fn check_e217(model: &Model) -> Vec<Diagnostic> {
    let Some(span) = model.initval_after_endval_span else {
        return Vec::new();
    };
    vec![Diagnostic::new(
        span,
        Severity::Error,
        "E217",
        "an 'initval' block cannot appear after an 'endval' block",
    )]
}

fn check_e218(model: &Model) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if model.initval_all_values_required {
        out.extend(missing_init_end_values(
            model,
            &model.initval,
            model.initval_block.unwrap_or_else(|| fallback_span(model)),
            "initval",
        ));
    }
    if model.endval_all_values_required {
        out.extend(missing_init_end_values(
            model,
            &model.endval,
            model.endval_block.unwrap_or_else(|| fallback_span(model)),
            "endval",
        ));
    }
    out
}

fn check_e241(model: &Model) -> Vec<Diagnostic> {
    if !model.histval_all_values_required {
        return Vec::new();
    }
    let set: HashSet<Name> = model.histval.iter().map(|e| e.name).collect();
    let span = model.histval_block.unwrap_or_else(|| fallback_span(model));
    let mut out = Vec::new();
    let missing_endo: Vec<&str> = model
        .endogenous
        .iter()
        .filter(|d| !set.contains(&d.name))
        .map(|d| model.name(d.name))
        .collect();
    if !missing_endo.is_empty() {
        out.push(Diagnostic::new(
            span,
            Severity::Error,
            "E241",
            format!(
                "You have not set the following endogenous variables in histval: {}",
                missing_endo.join(" ")
            ),
        ));
    }
    let missing_exo: Vec<&str> = model
        .exogenous
        .iter()
        .filter(|d| !set.contains(&d.name))
        .map(|d| model.name(d.name))
        .collect();
    if !missing_exo.is_empty() {
        out.push(Diagnostic::new(
            span,
            Severity::Error,
            "E241",
            format!(
                "You have not set the following exogenous variables in endval: {}",
                missing_exo.join(" ")
            ),
        ));
    }
    out
}

fn missing_init_end_values(
    model: &Model,
    entries: &[crate::engine::language::model::Assignment],
    span: Span,
    block: &str,
) -> Vec<Diagnostic> {
    let set: HashSet<crate::engine::language::intern::Name> =
        entries.iter().map(|a| a.name).collect();
    let mut out = Vec::new();
    let missing_endo: Vec<&str> = model
        .endogenous
        .iter()
        .filter(|d| !set.contains(&d.name))
        .map(|d| model.name(d.name))
        .collect();
    if !missing_endo.is_empty() {
        out.push(Diagnostic::new(
            span,
            Severity::Error,
            "E218",
            format!(
                "You have not set the following endogenous variables in {block}: {}",
                missing_endo.join(" ")
            ),
        ));
    }
    let missing_exo: Vec<&str> = model
        .exogenous
        .iter()
        .filter(|d| !set.contains(&d.name))
        .map(|d| model.name(d.name))
        .collect();
    if !missing_exo.is_empty() {
        out.push(Diagnostic::new(
            span,
            Severity::Error,
            "E218",
            format!(
                "You have not set the following exogenous variables in {block}: {}",
                missing_exo.join(" ")
            ),
        ));
    }
    out
}
