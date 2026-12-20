//! Apply stored `Diagnostic.fix` edits. Family modules stay pure.

use crate::engine::diagnostics::check_parse::check_parse;
use crate::engine::diagnostics::{Diagnostic, TextEdit, analyze};
use crate::engine::language::lexer::{TokenKind, tokenize};
use crate::engine::language::span::{LineIndex, Span};
use crate::engine::macro_work::MacroWorkLimit;
use std::sync::{Arc, atomic::AtomicBool};

const PASS2_CODES: &[&str] = &["E020", "E030", "W013", "W054", "W055", "W056", "W057"];

pub(crate) fn eligible_code(code: &str) -> bool {
    code == "E001" || PASS2_CODES.contains(&code)
}

/// Apply `edits` to `text`. Columns are Unicode scalars (`chars().count()`).
///
/// Order matches Python `_apply_edits`: later position first; overlapping
/// ranges skip; `999999` clamps to end-of-line.
pub fn apply_fix(text: &str, edits: &[TextEdit]) -> String {
    if edits.is_empty() {
        return text.to_owned();
    }
    apply_indexed(text, &LineIndex::written(text), edits)
}

fn apply_indexed(text: &str, index: &LineIndex, edits: &[TextEdit]) -> String {
    let mut sorted: Vec<_> = edits.iter().collect();
    sorted.sort_by_key(|edit| std::cmp::Reverse((edit.start_line, edit.start_char)));
    let mut accepted: Vec<(&TextEdit, Span)> = Vec::with_capacity(sorted.len());
    let mut sequential = false;
    for edit in sorted {
        if crate::engine::control::cancelled() {
            return text.to_owned();
        }
        let Some(span) = edit.span_in(index, text) else {
            continue;
        };
        if accepted
            .iter()
            .rev()
            .take_while(|(prior, _)| {
                (prior.start_line, prior.start_char) < (edit.end_line, edit.end_char)
            })
            .any(|(prior, _)| ranges_overlap(edit, prior))
        {
            continue;
        }
        // An insertion at a replacement's start, or two clamped columns,
        // can change the meaning of the next edit in stable input order.
        if let Some((_, earlier)) = accepted.last() {
            sequential |= span.end > earlier.start
                || (span.end == earlier.start
                    && index.position(text, span.end).character < edit.end_char);
        }
        accepted.push((edit, span));
    }
    if sequential {
        let mut result = text.to_owned();
        for (edit, _) in accepted {
            if crate::engine::control::cancelled() {
                return text.to_owned();
            }
            if let Some(span) = edit.span_in(&LineIndex::written(&result), &result) {
                result.replace_range(span.start as usize..span.end as usize, &edit.new_text);
            }
        }
        return result;
    }
    // Disjoint edits use one pass over the original bytes. Preserve every
    // untouched terminator and avoid allocating one String per line.
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    for (edit, span) in accepted.into_iter().rev() {
        result.push_str(&text[cursor..span.start as usize]);
        result.push_str(&edit.new_text);
        cursor = span.end as usize;
    }
    result.push_str(&text[cursor..]);
    result
}

/// Two-pass auto-fix. A stored edit is applied only when that edit, by itself,
/// reduces the number of diagnostics with the same code and message.
///
/// Refuses when the raw file has both `@#define`/`@#for` and a `@{ident}`
/// interpolation (lexer tokens; comments are trivia).
pub fn auto_fix(text: &str) -> String {
    auto_fix_outcome(text).unwrap_or_else(|_| text.to_string())
}

pub(crate) fn auto_fix_outcome(text: &str) -> Result<String, &'static str> {
    auto_fix_outcome_with_limit(text, MacroWorkLimit::default(), None).map_err(|failure| {
        match failure {
            AutoFixFailure::Refused(message) => message,
            AutoFixFailure::Cancelled => "The request was cancelled",
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoFixFailure {
    Cancelled,
    Refused(&'static str),
}

pub(crate) fn auto_fix_outcome_with_limit(
    text: &str,
    work_limit: MacroWorkLimit,
    cancelled: Option<&Arc<AtomicBool>>,
) -> Result<String, AutoFixFailure> {
    crate::engine::control::run(cancelled.cloned(), || {
        auto_fix_worker(text, work_limit, cancelled)
    })
    .map_err(|_| AutoFixFailure::Cancelled)?
}

fn auto_fix_worker(
    text: &str,
    work_limit: MacroWorkLimit,
    cancelled: Option<&Arc<AtomicBool>>,
) -> Result<String, AutoFixFailure> {
    if refuse_macro_rewrite(text) {
        return Err(AutoFixFailure::Refused(
            "Automatic fixes were withheld because macro definitions or loops with identifier interpolation can change the written edit targets.",
        ));
    }
    let mut text = text.to_owned();
    let mut model = parse_candidate(&text, work_limit, cancelled);
    for _ in 0..3 {
        if crate::engine::control::cancelled() {
            return Err(AutoFixFailure::Cancelled);
        }
        let diags = check_parse(&model);
        let Some(repair) = repairing_fixes(&text, &diags, true, work_limit, cancelled) else {
            break;
        };
        text = repair.text;
        drop(model);
        model = repair
            .model
            .unwrap_or_else(|| parse_candidate(&text, work_limit, cancelled));
    }
    if crate::engine::control::cancelled() {
        return Err(AutoFixFailure::Cancelled);
    }
    let diags = match cancelled {
        Some(flag) => crate::engine::diagnostics::analyze_controlled(&model, flag)
            .map_err(|_| AutoFixFailure::Cancelled)?,
        None => analyze(&model),
    };
    drop(model);
    if let Some(repair) = repairing_fixes(&text, &diags, false, work_limit, cancelled) {
        text = repair.text;
    }
    Ok(text)
}

fn parse_candidate(
    text: &str,
    work_limit: MacroWorkLimit,
    cancelled: Option<&Arc<AtomicBool>>,
) -> Arc<crate::Model> {
    crate::engine::analysis::snapshot(crate::engine::language::parser::parse_with_budget(
        text,
        &mut crate::engine::language::macro_expr::MacroBudget::with_limit(
            work_limit,
            cancelled.cloned(),
        ),
    ))
}

struct Repair {
    text: String,
    // Only one verified edit can supply the exact next model. A combination
    // changes the bytes and must be parsed afresh.
    model: Option<Arc<crate::Model>>,
}

fn repairing_fixes(
    text: &str,
    diags: &[Diagnostic],
    parse_pass: bool,
    work_limit: MacroWorkLimit,
    cancelled: Option<&Arc<AtomicBool>>,
) -> Option<Repair> {
    let mut candidates = diags
        .iter()
        .filter(|row| {
            if parse_pass {
                row.code == "E001"
            } else {
                PASS2_CODES.contains(&row.code.as_str())
            }
        })
        .filter_map(|owner| Some((owner, owner.fix.as_ref()?)))
        .peekable();
    candidates.peek()?;
    let index = LineIndex::written(text);
    let mut accepted = Vec::new();
    while let Some((owner, fix)) = candidates.next() {
        if crate::engine::control::cancelled() {
            return None;
        }
        let Some(span) = fix.span_in(&index, text) else {
            continue;
        };
        let mut fix = fix.clone();
        fix.adapt_stored_breaks(&index, text);
        let mut candidate = String::with_capacity(text.len() + fix.new_text.len());
        candidate.push_str(&text[..span.start as usize]);
        candidate.push_str(&fix.new_text);
        candidate.push_str(&text[span.end as usize..]);
        if candidate == text || crate::engine::control::cancelled() {
            continue;
        }
        let model = parse_candidate(&candidate, work_limit, cancelled);
        let after = if parse_pass {
            check_parse(&model)
        } else {
            analyze(&model)
        };
        if owner_count(&after, owner) >= owner_count(diags, owner) {
            continue;
        }
        if accepted.is_empty() && candidates.peek().is_none() {
            return Some(Repair {
                text: candidate,
                model: Some(model),
            });
        }
        accepted.push(fix);
    }
    (!accepted.is_empty()).then(|| Repair {
        text: apply_indexed(text, &index, &accepted),
        model: None,
    })
}

fn owner_count(diags: &[Diagnostic], owner: &Diagnostic) -> usize {
    diags
        .iter()
        .filter(|diagnostic| diagnostic.code == owner.code && diagnostic.message == owner.message)
        .count()
}

pub(crate) fn refuse_macro_rewrite(text: &str) -> bool {
    if !text.contains("@{") {
        return false;
    }
    let tokens = tokenize(text);
    let mut has_define_or_for = false;
    let mut has_interp = false;
    for tok in &tokens {
        if crate::engine::control::cancelled() {
            return false;
        }
        match tok.kind {
            TokenKind::MacroDir
                if matches!(dir_kind(tok.text(text)).as_deref(), Some("define" | "for")) =>
            {
                has_define_or_for = true;
            }
            TokenKind::MacroInterp if is_ident(interp_inner(tok.text(text))) => {
                has_interp = true;
            }
            _ => {}
        }
        if has_define_or_for && has_interp {
            return true;
        }
    }
    false
}

fn dir_kind(text: &str) -> Option<String> {
    let rest = text.trim_start().strip_prefix("@#")?;
    let rest = rest.trim_start();
    let ident: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic() || *c == '_')
        .collect();
    if ident.is_empty() {
        None
    } else {
        Some(ident.to_ascii_lowercase())
    }
}

fn interp_inner(text: &str) -> &str {
    text.strip_prefix("@{")
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(text)
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

fn ranges_overlap(a: &TextEdit, b: &TextEdit) -> bool {
    let a_start = (a.start_line, a.start_char);
    let a_end = (a.end_line, a.end_char);
    let b_start = (b.start_line, b.start_char);
    let b_end = (b.end_line, b.end_char);
    a_start < b_end && b_start < a_end
}

#[cfg(test)]
mod request_cancellation_tests {
    use super::*;
    use crate::engine::language::parser::parse;
    use std::sync::atomic::Ordering;

    #[test]
    fn unchanged_auto_fix_input_shares_its_verified_parse() {
        // Auto Fix reparsed the same bytes between the syntax and semantic
        // checks. Every unchanged source needs only one parse diagnostic pass.
        use crate::engine::diagnostics::check_parse::PARSE_CHECKS;
        for newline in ["\n", "\r", "\r\n"] {
            for rhs in ["1", "exp(0)", "1+y(-1)"] {
                let text = ["var y;", "model;", &format!("y={rhs};"), "end;"].join(newline);
                PARSE_CHECKS.set(0);
                assert_eq!(auto_fix(&text), text);
                assert_eq!(PARSE_CHECKS.get(), 1, "{text:?}");
                let missing = text.replace(&format!("y={rhs};"), &format!("y={rhs}"));
                PARSE_CHECKS.set(0);
                assert_eq!(auto_fix(&missing), text);
                assert_eq!(PARSE_CHECKS.get(), 2, "{missing:?}");
            }
        }
    }

    #[test]
    fn cancellation_stops_stored_fix_repair_verification() {
        // Guards bulk Auto Fix continuing with all proposed-input reparses after
        // cancellation. The stop is armed after diagnostics and fixes exist.
        let text = "var y;model;\ny=1\nend;";
        let diagnostics = check_parse(&parse(text));
        assert!(diagnostics.iter().any(|row| row.fix.is_some()));
        let flag = Arc::new(AtomicBool::new(false));
        crate::engine::control::cancel_after(&flag, 4);
        let outcome = crate::engine::control::run(Some(flag.clone()), || {
            repairing_fixes(
                text,
                &diagnostics,
                true,
                MacroWorkLimit::default(),
                Some(&flag),
            )
        });
        assert!(matches!(outcome, Err(crate::engine::control::Cancelled)));
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(
            auto_fix_outcome_with_limit(text, MacroWorkLimit::default(), Some(&flag)),
            Err(AutoFixFailure::Cancelled)
        );
        assert_eq!(auto_fix_outcome(text).unwrap(), "var y;model;\ny=1;\nend;");
    }
}
