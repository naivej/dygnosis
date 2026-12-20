//! E001 parse diagnostics. Token/AST walks; Python supplies messages, not regex.

use crate::engine::diagnostics::{Diagnostic, Severity, TextEdit};
use crate::engine::language::intern::Name;
use crate::engine::language::lexer::{Token, TokenKind};
use crate::engine::language::model::{Decl, Model, ParseIssueKind, ShocksSemiFamily};
use crate::engine::language::span::{LineIndex, Span, SpanCoverage};

const BLOCK_OPENERS: &[&str] = &[
    "model",
    "initval",
    "endval",
    "shocks",
    "occbin_constraints",
    "steady_state_model",
];

const DECL_KEYWORDS: &[&str] = &[
    "varexo_det",
    "var",
    "varexo",
    "parameters",
    "predetermined_variables",
];

const DECL_OR_BLOCK: &[&str] = &[
    "varexo_det",
    "var",
    "varexo",
    "parameters",
    "predetermined_variables",
    "varobs",
    "epilogue",
    "init2shocks",
];

/// Words that are not identifiers even inside a statement: each has a
/// `<DYNARE_STATEMENT>` lexer rule, so `var y stoch_simul;` is a syntax error.
/// An `<INITIAL>`-only command (`steady`, `check`, `dynatype`, …) is a legal
/// name there and is not in this list. At statement head that same word is
/// still the command: `steady = 0.9;` is `parser::INITIAL_COMMANDS`.
const DYNARE_COMMANDS: &[&str] = &["stoch_simul", "simul", "forecast", "identification"];

#[cfg(test)]
thread_local! {
    static EXECUTION_TOKEN_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Declaration keywords and `varobs`. Each has a `<DYNARE_STATEMENT>` rule, so
/// none of them can be a declared name. Block openers and `<INITIAL>`-only
/// commands are legal names and are not listed here. `end` is legal in a
/// declaration list (its only rule is `<DYNARE_BLOCK>`); a use inside a block
/// is the closer, which the block parsers refuse.
const RESERVED_BLOCK_KEYWORDS: &[&str] = &[
    "var",
    "varexo",
    "varexo_det",
    "parameters",
    "predetermined_variables",
    "varobs",
];

#[cfg(any(test, feature = "mcp-perf"))]
thread_local! {
    pub(crate) static PARSE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn check_parse(model: &Model) -> Vec<Diagnostic> {
    std::sync::Arc::unwrap_or_clone(
        model
            .parse_diagnostics
            .get_or_compute(|| parse_diagnostics(model)),
    )
}

fn parse_diagnostics(model: &Model) -> Vec<Diagnostic> {
    #[cfg(any(test, feature = "mcp-perf"))]
    PARSE_CHECKS.with(|count| count.set(count.get() + 1));
    let execution = ExecutionTokens::new(model);
    let index = model.line_index();
    let tokens = model.written_tokens();
    let mut out = Vec::new();
    out.extend(format_recorded_issues(&execution, &index));
    out.extend(invalid_ident_diags(model, &tokens, &index));
    out.extend(reserved_ident_diags(model, &index));
    out.extend(reserved_symbol_use_diags(model));
    // A terminating-semicolon refusal already explains a merged row.
    // The merged-equation suggestions themselves are a different message.
    let reported = SpanCoverage::new(
        out.iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter_map(|d| {
                #[cfg(test)]
                crate::engine::language::parser::CHECKED_SEPARATORS.update(|n| n + 1);
                d.message
                    .contains("missing its terminating semicolon")
                    .then_some(d.span)
            })
            .collect(),
    );
    out.extend(merged_equation_diags(&execution, &index, &reported));
    out.extend(merged_assignment_diags(&execution, &index, &reported));
    out.extend(unbalanced_paren_diags(&execution));
    out
}

/// `dsge_prior_weight` is reserved inside Dynare blocks. The parser records
/// those expression uses; ordinary statement expressions keep the identifier.
/// A declaration list and `estimated_params` may name it. The slots below name
/// a symbol inside a block without building an expression for it.
/// `shocks` / `mshocks` var lists are the exception: their names carry no span
/// of their own, and the shock type checks (E266–E270, their texts) refuse
/// them instead.
const RESERVED_SYMBOL: &str = "dsge_prior_weight";

fn reserved_symbol_use_diags(model: &Model) -> Vec<Diagnostic> {
    let mut spans = model.reserved_block_symbol_uses.clone();

    let mut slots: Vec<(Name, Span)> = Vec::new();
    for entry in model.initval.iter().chain(&model.endval) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        slots.push((entry.name, entry.span));
    }
    for entry in model.histval.iter().chain(&model.filter_initial_state) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        slots.push((entry.name, entry.span));
    }
    for block in &model.init2shocks_blocks {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        for row in &block.rows {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            slots.push((row.endo, row.endo_span));
            slots.push((row.exo, row.exo_span));
        }
    }
    for row in &model.homotopy_rows {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        slots.push((row.name, row.span));
    }
    for group in &model.shock_groups {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        slots.extend(group.members.iter().copied());
    }
    for row in &model.optim_weights {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        slots.push((row.first, row.first_span));
        if let Some(second) = row.second
            && let Some(span) = row.second_span
        {
            slots.push((second, span));
        }
    }
    slots.extend(model.observation_trends.iter().copied());
    for assignment in &model.epilogue {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        slots.push((assignment.name, assignment.span));
    }
    for (name, span) in slots {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if model.name(name) == RESERVED_SYMBOL {
            spans.push(span);
        }
    }

    spans.sort_by_key(|span| (span.start, span.end));
    spans.dedup();
    spans
        .into_iter()
        .map(|span| {
            e001(
                span,
                format!(
                    "Invalid use of '{RESERVED_SYMBOL}' in a Dynare block: \
                     reserved preprocessor symbol. Choose a different name."
                ),
                None,
            )
        })
        .collect()
}

pub fn has_structural_error(model: &Model) -> bool {
    !check_parse(model).is_empty()
}

fn e001(span: Span, message: String, fix: Option<TextEdit>) -> Diagnostic {
    Diagnostic {
        span,
        severity: Severity::Error,
        code: "E001".to_string(),
        message,
        fix,
        related: Vec::new(),
        tags: Vec::new(),
        model_dimension: None,
        display_keyword: None,
        writing: None,
    }
}

fn ident_eq(tok: &Token, src: &str, name: &str) -> bool {
    tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case(name)
}

fn ident_in(tok: &Token, src: &str, names: &[&str]) -> bool {
    if tok.kind != TokenKind::Ident {
        return false;
    }
    let name = tok.text(src);
    names.iter().any(|n| name.eq_ignore_ascii_case(n))
}

fn skip_balanced(tokens: &[Token], mut i: usize, open: TokenKind, close: TokenKind) -> usize {
    if i >= tokens.len() || tokens[i].kind != open {
        return i;
    }
    let mut depth = 1;
    i += 1;
    while i < tokens.len() && depth > 0 {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if tokens[i].kind == open {
            depth += 1;
        } else if tokens[i].kind == close {
            depth -= 1;
        }
        i += 1;
    }
    i
}

/// Original-source checks recognize only a statement head. A prior
/// declaration makes that name an identifier inside a body. In particular,
/// a bare row just before `end;` must not start an empty block.
fn complete_block_ranges(tokens: &[Token], src: &str, model: &Model) -> Vec<Span> {
    let mut first = [u32::MAX; BLOCK_OPENERS.len()];
    let opener = |name: &str| {
        BLOCK_OPENERS
            .iter()
            .position(|key| key.eq_ignore_ascii_case(name))
    };
    for decl in identifier_declarations(model) {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        if let Some(key) = opener(model.name(decl.name)) {
            first[key] = first[key].min(decl.span.start);
        }
    }
    crate::engine::language::command_skip::block_ranges(tokens, src, |i, name, semi| {
        opener(name).is_some_and(|key| first[key] >= tokens[i].span.start)
            && at_statement_head(tokens, i)
            && !(tokens
                .get(semi + 1)
                .is_some_and(|t| ident_eq(t, src, "end"))
                && tokens
                    .get(semi + 2)
                    .is_some_and(|t| t.kind == TokenKind::Semi))
    })
}

/// The token at `i` heads a statement: it is the first token, or the token after a
/// `;`. Macro directives carry no token of their own once the file is expanded, so
/// the written scan steps over them.
fn at_statement_head(tokens: &[Token], i: usize) -> bool {
    let mut k = i;
    while k > 0 && tokens[k - 1].kind == TokenKind::MacroDir {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        k -= 1;
    }
    k == 0 || tokens.get(k - 1).is_some_and(|t| t.kind == TokenKind::Semi)
}

fn last_eq_line(src: &str, index: &LineIndex, from: u32, to: u32) -> Option<u32> {
    let to = to.min(src.len() as u32);
    if from >= to {
        return None;
    }
    let body = mask_line_comments(&src[from as usize..to as usize]);
    let mut last = None;
    let mut start = 0;
    for (rel, _) in body.match_indices(';') {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let stmt = body[start..rel].trim();
        start = rel + 1;
        if stmt.is_empty() || !stmt.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        if let Some(first) = leading_ident(stmt) {
            let after = stmt.trim_start()[first.len()..].trim_start();
            // Skip command statements, not `ident =` even when ident is a catalog name.
            if crate::engine::language::command_skip::is_parse_skip_command(first)
                && !after.starts_with('=')
            {
                continue;
            }
        }
        let semi_abs = from + rel as u32;
        last = Some(index.line(semi_abs) + 1);
    }
    last
}

fn mask_line_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for line in s.split_inclusive('\n') {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let (content, had_nl) = match line.strip_suffix('\n') {
            Some(c) => (c, true),
            None => (line, false),
        };
        let cut = content
            .find("//")
            .or_else(|| content.find('%'))
            .unwrap_or(content.len());
        out.push_str(&content[..cut]);
        out.extend(std::iter::repeat_n(' ', content[cut..].len()));
        if had_nl {
            out.push('\n');
        }
    }
    out
}

fn leading_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if i == 0 {
            if !(c.is_ascii_alphabetic() || c == '_') {
                return None;
            }
            end = i + c.len_utf8();
        } else if c.is_ascii_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 { None } else { Some(&s[..end]) }
}

fn format_recorded_issues(execution: &ExecutionTokens<'_>, index: &LineIndex) -> Vec<Diagnostic> {
    format_issues(execution, index, &execution.model.parse_issues, None)
}

pub(crate) fn recorded_refusal(
    model: &Model,
    issue: &crate::engine::language::model::ParseIssue,
    order: usize,
) -> Option<Diagnostic> {
    let execution = ExecutionTokens::new(model);
    format_issues(
        &execution,
        &model.line_index(),
        std::slice::from_ref(issue),
        Some(order),
    )
    .into_iter()
    .next()
}

fn format_issues(
    execution: &ExecutionTokens<'_>,
    index: &LineIndex,
    issues: &[crate::engine::language::model::ParseIssue],
    single_order: Option<usize>,
) -> Vec<Diagnostic> {
    let model = execution.model;
    let src = &model.source;
    let mut out = Vec::new();
    for (issue_index, issue) in issues.iter().enumerate() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        match &issue.kind {
            ParseIssueKind::BisonSyntax(message) => {
                out.push(e001(issue.span, message.clone(), None));
            }
            ParseIssueKind::BisonMissingSemi {
                message,
                active_tokens,
            } => {
                let fix = command_separator_edit(execution, index, active_tokens);
                out.push(e001(issue.span, message.clone(), fix));
            }
            ParseIssueKind::MissingEnd {
                keyword,
                next_block_label,
                insert_offset,
                ..
            } => {
                let last = last_eq_line(src, index, issue.span.end, *insert_offset);
                let start_line = index.line(issue.span.start) + 1;
                let insert_line = index.line(*insert_offset) + 1;
                let msg = if let (Some(label), Some(last_eq)) = (next_block_label.as_deref(), last)
                {
                    format!(
                        "Missing 'end;' for '{keyword}' block (line {start_line}). \
                         Fix: add a new line containing only 'end;' between \
                         line {last_eq} and line {insert_line} (before '{label};')."
                    )
                } else if let Some(label) = next_block_label.as_deref() {
                    format!(
                        "Missing 'end;' for '{keyword}' block (line {start_line}). \
                         Fix: add a new line containing only 'end;' before \
                         '{label};' on line {insert_line}."
                    )
                } else {
                    format!(
                        "Missing 'end;' for '{keyword}' block (line {start_line}). \
                         Fix: add 'end;' on its own line before line {insert_line}."
                    )
                };
                let fix_line = last
                    .unwrap_or(insert_line.saturating_sub(1))
                    .saturating_sub(1);
                out.push(e001(
                    issue.span,
                    msg,
                    Some(TextEdit {
                        start_line: fix_line,
                        start_char: 999_999,
                        end_line: fix_line,
                        end_char: 999_999,
                        new_text: "\nend;".to_string(),
                    }),
                ));
            }
            ParseIssueKind::MissingDeclSemi {
                keyword,
                next_is_assign,
                next_span,
            } => {
                // The callback cursor points at the first refused token. Later
                // post-parse suggestions have no callback and never own an edit.
                let order = single_order.or_else(|| {
                    model
                        .parse_issue_callbacks
                        .get(issue_index)
                        .filter(|(recorded, _)| recorded == issue)
                        .map(|(_, order)| *order)
                });
                out.push(decl_semi_diagnostic(
                    execution,
                    index,
                    keyword,
                    issue.span,
                    *next_is_assign,
                    *next_span,
                    order,
                ));
            }
            ParseIssueKind::MissingAssignSemi { name } => {
                let start = index.position(src, issue.span.start);
                let line = line_text(src, index, start.line);
                let code = strip_line_comment(line);
                let fix_char = code.chars().count() as u32;
                let complete = complete_equation(&execution.tokens_starting_in(issue.span));
                let mut message =
                    format!("Parameter assignment '{name}' is missing its terminating semicolon.");
                if complete {
                    message.push_str(&format!(
                        " Fix: add ';' at the end of line {}.",
                        start.line + 1
                    ));
                }
                out.push(e001(
                    issue.span,
                    message,
                    complete.then(|| TextEdit {
                        start_line: start.line,
                        start_char: fix_char,
                        end_line: start.line,
                        end_char: fix_char,
                        new_text: ";".to_string(),
                    }),
                ));
            }
            ParseIssueKind::MissingFinalSemi {
                keyword,
                body_code_end,
            } => {
                let fix_pos = index.position(src, *body_code_end);
                out.push(e001(
                    issue.span,
                    format!(
                        "Statement in '{keyword}' block is missing its terminating semicolon \
                         before 'end;'. Fix: add ';' at the end of line {}.",
                        fix_pos.line + 1
                    ),
                    Some(TextEdit {
                        start_line: fix_pos.line,
                        start_char: fix_pos.character,
                        end_line: fix_pos.line,
                        end_char: fix_pos.character,
                        new_text: ";".to_string(),
                    }),
                ));
            }
            ParseIssueKind::MissingSurgeryTag { keyword } => {
                let line = index.line(issue.span.start) + 1;
                out.push(e001(
                    issue.span,
                    format!(
                        "Missing equation tag in the '{keyword}' statement (line {line}). \
                         Fix: list a tag, e.g. {keyword}('eq1');."
                    ),
                    None,
                ));
            }
            ParseIssueKind::DoubleQuotedString => {
                let line = index.line(issue.span.start) + 1;
                out.push(e001(
                    issue.span,
                    format!(
                        "Double-quoted string in the .mod file (line {line}). \
                         Dynare accepts only single quotes. Fix: replace the double quotes \
                         with single ones."
                    ),
                    None,
                ));
            }
            ParseIssueKind::SurgeryTagUnquoted { keyword } => {
                let line = index.line(issue.span.start) + 1;
                out.push(e001(
                    issue.span,
                    format!(
                        "Unquoted tag value in the '{keyword}' statement (line {line}). \
                         Fix: quote the value, e.g. name='eq1'."
                    ),
                    None,
                ));
            }
            ParseIssueKind::EmptyReplaceBody => {
                let line = index.line(issue.span.start) + 1;
                out.push(e001(
                    issue.span,
                    format!(
                        "Missing equation in the 'model_replace' block (line {line}). \
                         Fix: add an equation before 'end;'."
                    ),
                    None,
                ));
            }
            ParseIssueKind::UnexpectedEqual => out.push(e001(
                issue.span,
                "syntax error, unexpected EQUAL, expecting ';' or '('".to_string(),
                None,
            )),
            ParseIssueKind::UnexpectedEndAssign => out.push(e001(
                issue.span,
                "syntax error, unexpected IDENTIFIER, expecting ';'".to_string(),
                None,
            )),
            ParseIssueKind::UnexpectedEnd => out.push(e001(
                issue.span,
                "syntax error, unexpected END".to_string(),
                None,
            )),
            ParseIssueKind::KeywordTypo { found, correct } => {
                let start = index.position(src, issue.span.start);
                let end = index.position(src, issue.span.end);
                out.push(e001(
                    issue.span,
                    format!(
                        "Possible misspelling of '{correct}' keyword: '{found}'. \
                         Fix: replace '{found}' with '{correct}'."
                    ),
                    Some(TextEdit {
                        start_line: start.line,
                        start_char: start.character,
                        end_line: end.line,
                        end_char: end.character,
                        new_text: correct.clone(),
                    }),
                ));
            }
            ParseIssueKind::MissingShocksSemi {
                family,
                label,
                fix_start,
                fix_end,
            } => {
                let fix_start_pos = index.position(src, *fix_start);
                let fix_end_pos = index.position(src, *fix_end);
                let (msg, new_text) = match family {
                    ShocksSemiFamily::BeforeKeyword => (
                        format!(
                            "Missing semicolon in shocks block before '{label}'. \
                             Fix: add ';' before '{label}' on line {}.",
                            fix_end_pos.line + 1
                        ),
                        "; ".to_string(),
                    ),
                    ShocksSemiFamily::AfterVar => (
                        format!(
                            "Missing semicolon after 'var {label}' in shocks block. \
                             Fix: add ';' after '{label}' on line {}.",
                            fix_end_pos.line + 1
                        ),
                        ";".to_string(),
                    ),
                    ShocksSemiFamily::EndOfStmt => (
                        format!(
                            "Missing semicolon at end of '{label}' shock statement. \
                             Fix: add ';' at the end of line {}.",
                            fix_end_pos.line + 1
                        ),
                        ";".to_string(),
                    ),
                };
                out.push(e001(
                    issue.span,
                    msg,
                    Some(TextEdit {
                        start_line: fix_start_pos.line,
                        start_char: fix_start_pos.character,
                        end_line: fix_end_pos.line,
                        end_char: fix_end_pos.character,
                        new_text,
                    }),
                ));
            }
        }
    }
    out
}

/// Same delimiters as split('\n'), including a trailing CR on CRLF lines.
fn line_text<'a>(src: &'a str, index: &LineIndex, line: u32) -> &'a str {
    let start = index.line_start(line).unwrap_or(src.len());
    let end = index
        .line_start(line + 1)
        .map_or(src.len(), |next| next - 1);
    src.get(start..end).unwrap_or("")
}

fn strip_line_comment(line: &str) -> &str {
    if let Some(i) = line.find("//") {
        return line[..i].trim_end();
    }
    if let Some(i) = line.find('%') {
        return line[..i].trim_end();
    }
    line.trim_end()
}

fn decl_semi_diagnostic(
    execution: &ExecutionTokens<'_>,
    index: &LineIndex,
    kw: &str,
    span: Span,
    is_assign: bool,
    next: Option<Span>,
    order: Option<usize>,
) -> Diagnostic {
    let model = execution.model;
    let src = &model.source;
    // Comments and other statements may precede the declaration on any
    // line. Insert after the last accepted token, never on a guessed line.
    let edge = order.and_then(|at| {
        let previous = at.checked_sub(1)?;
        let tokens = execution.get(&(previous..(at + 1).min(model.expanded_tokens.len())))?;
        let last = &tokens[0];
        if last.span.start < span.end
            || !matches!(
                last.kind,
                TokenKind::Ident | TokenKind::Latex | TokenKind::RParen
            )
            || !proved_separator_edge(src, tokens, 0, last.span.end)
        {
            return None;
        }
        Some((last, index.position(src, last.span.end)))
    });
    let fix = edge.map(|(_, position)| TextEdit {
        start_line: position.line,
        start_char: position.character,
        end_line: position.line,
        end_char: position.character,
        new_text: ";".to_owned(),
    });
    let Some(next) = next else {
        return e001(
            span,
            format!(
                "Declaration '{kw}' is missing its terminating semicolon. Add ';' after the last variable name in this declaration."
            ),
            fix,
        );
    };
    let next_label = if is_assign {
        "assignment".to_string()
    } else {
        format!(
            "'{}' declaration",
            src[next.start as usize..next.end as usize].trim()
        )
    };
    let mut msg = format!(
        "Declaration '{kw}' appears to be missing its terminating semicolon (the next {next_label} starts before a ';' is found). "
    );
    if let Some((last, position)) = edge
        && last.kind == TokenKind::Ident
        && position.line < index.line(next.start)
    {
        msg.push_str(&format!(
            "Fix: add ';' at the end of line {} (after '{}').",
            position.line + 1,
            last.text(src)
        ));
    } else {
        msg.push_str(&format!(
            "Add ';' after the last variable name in this {kw} declaration."
        ));
    }
    e001(span, msg, fix)
}
fn looks_like_matlab(rhs: &str) -> bool {
    rhs.contains('\'')
        || rhs.contains('"')
        || rhs.contains('[')
        || rhs.contains(']')
        || rhs.contains('{')
        || rhs.contains('}')
        || rhs
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| matches!(w, "M_" | "oo_" | "options_"))
}

fn invalid_ident_diags(model: &Model, tokens: &[Token], index: &LineIndex) -> Vec<Diagnostic> {
    let src = &model.source;
    let mut out = Vec::new();
    // Decl-overlap refuses to guess: emit E001 only when a run overlaps an
    // active Decl. Incomplete expansion must not hide those decidable errors.
    let inactive = SpanCoverage::new(model.inactive_macro_spans().to_vec());
    let active_decls = std::cell::LazyCell::new(|| SpanCoverage::new(active_decl_spans(model)));
    let overlaps_decl = |span| active_decls.overlaps(span);
    let mut blocks = complete_block_ranges(tokens, src, model);
    // Statements the parser read claim their own spans: a `keyword=[…]` option
    // value inside one is not a declaration.
    blocks.extend(model.statement_spans());
    let blocks = SpanCoverage::new(blocks);
    let mut i = 0;
    while i < tokens.len() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let tok = &tokens[i];
        if !ident_in(tok, src, DECL_KEYWORDS)
            || blocks.contains(tok.span.start)
            || inactive.contains(tok.span.start)
        {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if tokens.get(j).is_some_and(|t| t.kind == TokenKind::LParen) {
            j = skip_balanced(tokens, j, TokenKind::LParen, TokenKind::RParen);
        }
        let body_start_i = j;
        let mut k = j;
        let mut saw_inner_kw = false;
        while k < tokens.len()
            && tokens[k].kind != TokenKind::Semi
            && tokens[k].kind != TokenKind::Eof
        {
            if tokens[k].kind == TokenKind::Latex {
                k += 1;
                continue;
            }
            if tokens[k].kind == TokenKind::LParen {
                k = skip_balanced(tokens, k, TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            if ident_in(&tokens[k], src, DECL_OR_BLOCK) {
                saw_inner_kw = true;
                break;
            }
            k += 1;
        }
        if saw_inner_kw || k >= tokens.len() || tokens[k].kind != TokenKind::Semi {
            i += 1;
            continue;
        }
        let mut kept: Vec<usize> = Vec::new();
        let mut t = body_start_i;
        while t < k {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if tokens[t].kind == TokenKind::Latex
                || tokens[t].kind == TokenKind::MacroDir
                || inactive.contains(tokens[t].span.start)
            {
                t += 1;
                continue;
            }
            if tokens[t].kind == TokenKind::LParen {
                t = skip_balanced(tokens, t, TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            if tokens[t].kind == TokenKind::Comma {
                flush_invalid_runs(src, tokens, &kept, &overlaps_decl, &mut out);
                kept.clear();
                t += 1;
                continue;
            }
            kept.push(t);
            t += 1;
        }
        flush_invalid_runs(src, tokens, &kept, &overlaps_decl, &mut out);
        i = k + 1;
    }
    // The existing UTF-16 index saw every continuation byte. Only a
    // discarded non-ASCII scalar can trigger the file gap diagnostic.
    if index.has_non_ascii() {
        push_unrecognized_file_gaps(
            src,
            tokens,
            SpanCoverage::new(excluded_character_spans(model)),
            &mut out,
        );
    }
    out
}

fn identifier_declarations(model: &Model) -> impl Iterator<Item = &Decl> {
    model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.deterministic_exogenous)
        .chain(&model.parameters)
        .chain(&model.predetermined)
}

fn active_decl_spans(model: &Model) -> Vec<Span> {
    identifier_declarations(model)
        .take_while(|_| !crate::engine::control::cancelled())
        .map(|decl| {
            #[cfg(test)]
            DECLARATION_SPANS.update(|n| n + 1);
            decl.span
        })
        .collect()
}

/// Byte ranges that are not active Dynare syntax. The lexer still skips
/// non-ASCII there, and Dynare accepts it.
fn excluded_character_spans(model: &Model) -> Vec<Span> {
    let src = &model.source;
    let mut spans = model.inactive_macro_spans().to_vec();
    spans.extend(
        model
            .expanded_tokens
            .iter()
            .filter(|token| {
                token.kind == TokenKind::String
                    && token.text(src).starts_with('\'')
                    && token.text(src).len() > 1
                    && token.text(src).ends_with('\'')
            })
            .map(|token| token.span),
    );
    for span in model.ms_unparsed_spans.iter().copied() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        spans.push(native_line_span(src, span));
    }
    for assignment in &model.helper_assignments {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if !declared_statement_head(model, assignment.name, assignment.symbol_type_context) {
            spans.push(native_line_span(src, assignment.span));
        }
    }
    spans
}

/// A NATIVE entry keeps the rest of its region, including mid-line entries.
fn native_line_span(src: &str, span: Span) -> Span {
    Span {
        start: span.start,
        end: span
            .end
            .max(
                crate::engine::language::native_line::native_region_end(src, span.start as usize)
                    as u32,
            ),
    }
}

fn declared_statement_head(
    model: &Model,
    name: Name,
    context: crate::engine::language::model::SymbolContext,
) -> bool {
    model
        .symbol_kind_in_context(name, context)
        .is_some_and(|kind| !matches!(kind, "mod_file_local" | "external_function"))
}

#[cfg(test)]
thread_local! {
    static DECLARATION_SPANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FILE_GAP_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Non-ASCII characters the lexer skips. Dynare's `<*>.` rule refuses them
/// with `character unrecognized by lexer` in active Dynare syntax, including
/// declarations, equations, and shock lines. Comments, quoted text, `$…$`
/// TeX, verbatim bodies, and the complementarity sign are tokens or trivia.
/// Native MATLAB text and discarded macro branches are not active syntax.
fn push_unrecognized_file_gaps(
    src: &str,
    tokens: &[Token],
    excluded: SpanCoverage,
    out: &mut Vec<Diagnostic>,
) {
    #[cfg(test)]
    FILE_GAP_CHECKS.update(|n| n + 1);
    let verbatim = SpanCoverage::new(verbatim_body_spans(src, tokens));
    let mut prev = 0u32;
    for tok in tokens {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if !verbatim.contains(prev) {
            push_unrecognized_gap(src, prev, tok.span.start, &excluded, out);
        }
        prev = tok.span.end;
    }
    if !verbatim.contains(prev) {
        push_unrecognized_gap(src, prev, src.len() as u32, &excluded, out);
    }
}

fn verbatim_body_spans(src: &str, tokens: &[Token]) -> Vec<Span> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if tokens[i].kind == TokenKind::Ident
            && tokens[i].text(src).eq_ignore_ascii_case("verbatim")
            && tokens
                .get(i + 1)
                .is_some_and(|tok| tok.kind == TokenKind::Semi)
            && crate::engine::language::native_line::verbatim_opener(
                src,
                tokens[i].span.start as usize,
            )
        {
            let start = tokens[i + 1].span.end;
            i += 2;
            while i < tokens.len() {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                if tokens[i].kind == TokenKind::Ident
                    && tokens[i].text(src).eq_ignore_ascii_case("end")
                    && tokens
                        .get(i + 1)
                        .is_some_and(|tok| tok.kind == TokenKind::Semi)
                {
                    ranges.push(Span {
                        start,
                        end: tokens[i].span.start,
                    });
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    ranges
}

fn push_unrecognized_gap(
    src: &str,
    from: u32,
    to: u32,
    excluded: &SpanCoverage,
    out: &mut Vec<Diagnostic>,
) {
    let end = to as usize;
    let mut i = from as usize;
    if i > end || end > src.len() {
        return;
    }
    while i < end {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let rest = &src[i..end];
        if rest.starts_with("//") || rest.starts_with('%') {
            while i < end && !src[i..].starts_with('\n') {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                i += src[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            }
            continue;
        }
        if rest.starts_with("/*") {
            if let Some(rel) = src[i + 2..end].find("*/") {
                i = i + 2 + rel + 2;
            } else {
                i = end;
            }
            continue;
        }
        let Some(ch) = src[i..].chars().next() else {
            break;
        };
        let len = ch.len_utf8();
        if i + len > end {
            break;
        }
        if ch.is_ascii() || excluded.contains(i as u32) {
            i += len;
            continue;
        }
        let run_start = i;
        i += len;
        while i < end {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let Some(c) = src[i..].chars().next() else {
                break;
            };
            let n = c.len_utf8();
            if i + n > end || c.is_ascii() || excluded.contains(i as u32) {
                break;
            }
            i += n;
        }
        out.push(e001(
            Span {
                start: run_start as u32,
                end: i as u32,
            },
            "character unrecognized by lexer".to_string(),
            None,
        ));
    }
}

fn is_dynare_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn flush_invalid_runs(
    src: &str,
    tokens: &[Token],
    kept: &[usize],
    overlaps_decl: &impl Fn(Span) -> bool,
    out: &mut Vec<Diagnostic>,
) {
    if kept.is_empty() {
        return;
    }
    let mut start = 0;
    for i in 1..kept.len() {
        if crate::engine::control::cancelled() {
            return;
        }
        let prev = &tokens[kept[i - 1]];
        let cur = &tokens[kept[i]];
        let between = &src[prev.span.end as usize..cur.span.start as usize];
        if between.chars().any(char::is_whitespace) {
            push_invalid_run(src, tokens, &kept[start..i], overlaps_decl, out);
            start = i;
        }
    }
    push_invalid_run(src, tokens, &kept[start..], overlaps_decl, out);
}

fn push_invalid_run(
    src: &str,
    tokens: &[Token],
    run: &[usize],
    overlaps_decl: &impl Fn(Span) -> bool,
    out: &mut Vec<Diagnostic>,
) {
    if run.is_empty() {
        return;
    }
    let start = tokens[run[0]].span.start;
    let end = tokens[*run.last().unwrap()].span.end;
    let token = &src[start as usize..end as usize];
    if is_dynare_ident(token) || token.contains("@{") {
        return;
    }
    if !token.chars().any(|c| c.is_ascii_alphabetic() || c == '_') {
        return;
    }
    // Ident-like runs must cover an active Decl. A discarded `@#for` body or
    // similar leftover with no Decl stays quiet. A lone string/junk token in an
    // active list has no Decl and still refuses.
    let ident_like = run.iter().any(|&i| {
        matches!(
            tokens[i].kind,
            TokenKind::Ident
                | TokenKind::Number
                | TokenKind::Minus
                | TokenKind::Plus
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::Dot
                | TokenKind::Caret
        )
    });
    if ident_like && !overlaps_decl(Span { start, end }) {
        return;
    }
    out.push(e001(
        Span { start, end },
        format!(
            "Invalid Dynare identifier '{token}'. \
             Identifiers must start with a letter and contain only \
             letters, digits, and underscores."
        ),
        None,
    ));
}

pub(crate) fn reserved_reason(name: &str) -> Option<&'static str> {
    // Declarations and Rename also reserve the constants and the two
    // special expression forms that have their own parser productions.
    if crate::engine::language::parser::is_builtin_function(name)
        || ["inf", "nan", "steady_state", "expectation"]
            .iter()
            .any(|key| name.eq_ignore_ascii_case(key))
    {
        return Some("Dynare built-in function or operator");
    }
    if DYNARE_COMMANDS
        .iter()
        .chain(RESERVED_BLOCK_KEYWORDS)
        .any(|key| name.eq_ignore_ascii_case(key))
    {
        return Some("Dynare command or block keyword");
    }
    None
}

fn reserved_ident_diags(model: &Model, index: &LineIndex) -> Vec<Diagnostic> {
    let src = &model.source;
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for decl in identifier_declarations(model) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let name = model.name(decl.name);
        let Some(reason) = reserved_reason(name) else {
            continue;
        };
        // A block opener whose lexer rule is `<INITIAL>` only is a legal
        // declaration name: a declaration list reads it as an identifier, and
        // 7.1 accepts `var y shocks;`. `epilogue` and `init2shocks` also have a
        // `<DYNARE_STATEMENT>` rule, so the declaration scan still refuses them;
        // skipping the reserved-identifier line here only avoids a second E001.
        if crate::engine::language::parser::BLOCK_OPENERS
            .iter()
            .any(|kw| name.eq_ignore_ascii_case(kw))
        {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if seen.iter().any(|s: &String| s == &key) {
            continue;
        }
        let pos = index.position(src, decl.span.start);
        let line = line_text(src, index, pos.line);
        let leading = line.len() - line.trim_start().len();
        if pos.character == leading as u32 {
            continue;
        }
        seen.push(key);
        out.push(e001(
            decl.span,
            format!(
                "Invalid Dynare identifier '{name}': reserved {}. Choose a different name.",
                reason.to_ascii_lowercase()
            ),
            None,
        ));
    }
    out
}

/// Active tokens of one equation or assignment execution.
///
/// The slice is the parser's expanded-token range. A raw written span is not
/// used: it can cover a discarded macro branch, and a later execution can
/// select a different branch at that same span. An empty range, a
/// `MacroDir` or `MacroInterp` inside the slice, or a retained unresolved
/// directive around the slice is not proof, so the scan does not guess.
struct ExecutionTokens<'a> {
    model: &'a Model,
    index: std::cell::OnceCell<Option<ExecutionIndex>>,
}

struct ExecutionIndex {
    directive_depths: Vec<(usize, i32)>,
    /// Starts of new ordered runs after macro copies or an interior EOF.
    rewinds: Vec<usize>,
}

/// Resolved `@#if` and `@#for` directives leave the expanded stream. A retained
/// directive keeps its opener, so depth is positive only inside that raw block.
impl<'a> ExecutionTokens<'a> {
    fn new(model: &'a Model) -> Self {
        Self {
            model,
            index: std::cell::OnceCell::new(),
        }
    }

    fn collect_index(&self) -> Option<ExecutionIndex> {
        let mut rewinds = Vec::new();
        let mut previous: Option<&Token> = None;
        let mut depth = 0i32;
        let mut directive_depths = Vec::new();
        for (index, token) in self.model.expanded_tokens.iter().enumerate() {
            #[cfg(test)]
            EXECUTION_TOKEN_VISITS.with(|visits| visits.set(visits.get() + 1));
            if crate::engine::control::cancelled() {
                return None;
            }
            if previous
                .is_some_and(|old| old.kind == TokenKind::Eof || old.span.start > token.span.start)
            {
                rewinds.push(index);
            }
            previous = Some(token);
            if token.kind != TokenKind::MacroDir {
                continue;
            }
            let next = (depth + directive_delta(token.text(&self.model.source))).max(0);
            if next != depth {
                directive_depths.push((index, next));
                depth = next;
            }
        }
        Some(ExecutionIndex {
            directive_depths,
            rewinds,
        })
    }

    fn index(&self) -> Option<&ExecutionIndex> {
        self.index.get_or_init(|| self.collect_index()).as_ref()
    }

    /// A missing-assignment issue uses every expanded token whose start
    /// falls inside its written span. A loop can visit that span multiple
    /// times. Keep the original execution order and borrow a lone match.
    fn tokens_starting_in(&self, span: Span) -> std::borrow::Cow<'a, [Token]> {
        use std::borrow::Cow;
        let mut result: Cow<'a, [Token]> = Cow::Borrowed(&[]);
        if span.is_empty() {
            return result;
        }
        let Some(index) = self.index() else {
            return result;
        };
        let tokens = self.model.expanded_tokens.as_slice();
        let mut start = 0;
        for end in index
            .rewinds
            .iter()
            .copied()
            .chain(std::iter::once(tokens.len()))
        {
            if crate::engine::control::cancelled() {
                return Cow::Borrowed(&[]);
            }
            let mut run = &tokens[start..end];
            start = end;
            if run.last().is_some_and(|token| token.kind == TokenKind::Eof) {
                run = &run[..run.len() - 1];
            }
            let left = run.partition_point(|token| token.span.start < span.start);
            let right = run.partition_point(|token| token.span.start < span.end);
            if left < right {
                if result.is_empty() {
                    result = Cow::Borrowed(&run[left..right]);
                } else {
                    result.to_mut().extend_from_slice(&run[left..right]);
                }
            }
        }
        result
    }

    fn get(&self, range: &std::ops::Range<usize>) -> Option<&'a [Token]> {
        if range.is_empty() || crate::engine::control::cancelled() {
            return None;
        }
        let tokens = self.model.expanded_tokens.get(range.clone())?;
        if tokens
            .iter()
            .any(|token| matches!(token.kind, TokenKind::MacroDir | TokenKind::MacroInterp))
        {
            return None;
        }
        let depths = &self.index()?.directive_depths;
        let preceding = depths.partition_point(|(index, _)| *index < range.start);
        let enclosed = preceding
            .checked_sub(1)
            .is_some_and(|index| depths[index].1 > 0);
        if enclosed {
            return None;
        }
        Some(tokens)
    }
}

fn directive_delta(text: &str) -> i32 {
    let word = text
        .trim()
        .trim_start_matches("@#")
        .split_whitespace()
        .next()
        .unwrap_or("");
    if word.eq_ignore_ascii_case("if")
        || word.eq_ignore_ascii_case("ifdef")
        || word.eq_ignore_ascii_case("ifndef")
        || word.eq_ignore_ascii_case("for")
    {
        1
    } else if word.eq_ignore_ascii_case("endif") || word.eq_ignore_ascii_case("endfor") {
        -1
    } else {
        0
    }
}

fn skip_tag_tokens(toks: &[Token], mut i: usize) -> usize {
    if i >= toks.len() || toks[i].kind != TokenKind::LBrack {
        return i;
    }
    i += 1;
    while i < toks.len() && toks[i].kind != TokenKind::RBrack {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        i += 1;
    }
    if i < toks.len() { i + 1 } else { i }
}

fn standalone_eq_indices(toks: &[Token]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if toks[i].kind == TokenKind::LBrack {
            i = skip_tag_tokens(toks, i);
            continue;
        }
        if toks[i].kind == TokenKind::Eq {
            out.push(i);
        }
        i += 1;
    }
    out
}

/// The token span is a written separator candidate.
///
/// A plain token and a macro copy both keep the source bytes in `span`. A
/// generated lexeme is a candidate when `span` is one whole `@{...}` interpolation.
/// Pieces of one multi-token replacement share that span, including pieces whose
/// `expanded_adjacent_next` is set. [`proved_separator_edge`] keeps only the written
/// start of the first piece and the written end of the last.
fn written_boundary(src: &str, token: &Token) -> bool {
    if token.lexeme.is_none() && token.expanded_adjacent_next.is_some() {
        return false;
    }
    let Some(written) = src.get(token.span.start as usize..token.span.end as usize) else {
        return false;
    };
    if token.lexeme.is_none() {
        return written == token.text(src);
    }
    written.starts_with("@{") && written.ends_with('}')
}

fn byte_inside_other_token(tokens: &[Token], skip: usize, at: u32) -> bool {
    tokens
        .iter()
        .enumerate()
        .any(|(index, token)| index != skip && token.span.start < at && at < token.span.end)
}

fn shares_generated_span(tokens: &[Token], index: usize, earlier: bool) -> bool {
    let span = tokens[index].span;
    tokens.iter().enumerate().any(|(other_i, other)| {
        let side = if earlier {
            other_i < index
        } else {
            other_i > index
        };
        side && other.lexeme.is_some() && other.span.start < span.end && span.start < other.span.end
    })
}

/// `at` is this active token's own written edge.
///
/// Copied literals own both edges of their span. A single-token `@{...}` does
/// too. In a multi-token replacement every piece carries the whole interpolation
/// span, so only the first piece's start and the last piece's end are written
/// boundaries. An equal span does not count as a strict overlap.
fn proved_separator_edge(src: &str, tokens: &[Token], index: usize, at: u32) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    if !written_boundary(src, token) || byte_inside_other_token(tokens, index, at) {
        return false;
    }
    if token.lexeme.is_none() {
        return true;
    }
    if at == token.span.start {
        return !shares_generated_span(tokens, index, true);
    }
    if at == token.span.end {
        return !shares_generated_span(tokens, index, false);
    }
    false
}

/// A semicolon edit needs one complete resid production and a proved written
/// edge. Macro copies retain their edge; pieces inside interpolation do not.
fn command_separator_edit(
    execution: &ExecutionTokens<'_>,
    index: &LineIndex,
    active_tokens: &std::ops::Range<usize>,
) -> Option<TextEdit> {
    let model = execution.model;
    let tokens = execution.get(active_tokens)?;
    let complete = match tokens {
        [head] => {
            head.kind == TokenKind::Ident && head.text(&model.source).eq_ignore_ascii_case("resid")
        }
        [head, open, option, close] => {
            head.kind == TokenKind::Ident
                && head.text(&model.source).eq_ignore_ascii_case("resid")
                && open.kind == TokenKind::LParen
                && option.kind == TokenKind::Ident
                && option.text(&model.source).eq_ignore_ascii_case("non_zero")
                && close.kind == TokenKind::RParen
        }
        _ => false,
    };
    let last_i = tokens.len().checked_sub(1)?;
    let at = tokens[last_i].span.end;
    // Include the refusing token. It can be another piece of the same
    // interpolation, even though it is outside the complete command prefix.
    let proof_end = (active_tokens.end + 1).min(model.expanded_tokens.len());
    let proof = execution.get(&(active_tokens.start..proof_end))?;
    if !complete || !proved_separator_edge(&model.source, proof, last_i, at) {
        return None;
    }
    let position = index.position(&model.source, at);
    Some(TextEdit {
        start_line: position.line,
        start_char: position.character,
        end_line: position.line,
        end_char: position.character,
        new_text: ";".to_string(),
    })
}

const EXPR_UNARY_BP: u8 = 7;

/// Binding powers of the infix tokens `parse_expr` already accepts.
fn infix_binding(kind: TokenKind) -> Option<(u8, u8)> {
    match kind {
        TokenKind::Plus | TokenKind::Minus => Some((3, 4)),
        TokenKind::Star | TokenKind::Slash => Some((5, 6)),
        TokenKind::Caret => Some((9, 8)),
        TokenKind::Lt
        | TokenKind::Gt
        | TokenKind::Le
        | TokenKind::Ge
        | TokenKind::EqEq
        | TokenKind::Ne => Some((1, 2)),
        _ => None,
    }
}

struct ExprWalk<'a> {
    tokens: &'a [Token],
    i: usize,
}

impl<'a> ExprWalk<'a> {
    fn kind(&self) -> Option<TokenKind> {
        self.tokens.get(self.i).map(|token| token.kind)
    }

    /// One expression, using the parser's prefix, infix, call, and timing tokens.
    /// A missing operand, an open delimiter, or a trailing operator returns false.
    fn parse_bp(&mut self, min_bp: u8) -> bool {
        if !self.parse_prefix() {
            return false;
        }
        while let Some((left_bp, right_bp)) = self.kind().and_then(infix_binding) {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if left_bp < min_bp {
                break;
            }
            self.i += 1;
            if !self.parse_bp(right_bp) {
                return false;
            }
        }
        true
    }

    fn parse_prefix(&mut self) -> bool {
        let Some(kind) = self.kind() else {
            return false;
        };
        match kind {
            TokenKind::Plus | TokenKind::Minus => {
                self.i += 1;
                self.parse_bp(EXPR_UNARY_BP)
            }
            TokenKind::LParen => self.parse_grouping(),
            TokenKind::Number | TokenKind::String => {
                self.i += 1;
                true
            }
            TokenKind::Ident => {
                self.i += 1;
                self.parse_postfix()
            }
            _ => false,
        }
    }

    fn parse_postfix(&mut self) -> bool {
        loop {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            match self.kind() {
                Some(TokenKind::LParen) => {
                    if !self.parse_call_args() {
                        return false;
                    }
                }
                Some(TokenKind::Dot) => {
                    self.i += 1;
                    if self.kind() != Some(TokenKind::Ident) {
                        return false;
                    }
                    self.i += 1;
                }
                _ => return true,
            }
        }
    }

    /// Bare `(...)` is one nonempty expression and its close. A comma is a call argument.
    fn parse_grouping(&mut self) -> bool {
        if self.kind() != Some(TokenKind::LParen) {
            return false;
        }
        self.i += 1;
        if !self.parse_bp(0) || self.kind() != Some(TokenKind::RParen) {
            return false;
        }
        self.i += 1;
        true
    }

    /// Arguments of a call or a timing suffix. Empty `()` and `a, b` are allowed.
    fn parse_call_args(&mut self) -> bool {
        if self.kind() != Some(TokenKind::LParen) {
            return false;
        }
        self.i += 1;
        if self.kind() == Some(TokenKind::RParen) {
            self.i += 1;
            return true;
        }
        loop {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if !self.parse_bp(0) {
                return false;
            }
            if self.kind() == Some(TokenKind::Comma) {
                self.i += 1;
                continue;
            }
            break;
        }
        if self.kind() != Some(TokenKind::RParen) {
            return false;
        }
        self.i += 1;
        true
    }
}

fn skip_leading_tags(tokens: &[Token]) -> usize {
    let mut i = 0;
    while tokens
        .get(i)
        .is_some_and(|token| token.kind == TokenKind::LBrack)
    {
        let mut depth = 0i32;
        loop {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            let Some(kind) = tokens.get(i).map(|token| token.kind) else {
                return i;
            };
            i += 1;
            match kind {
                TokenKind::LBrack => depth += 1,
                TokenKind::RBrack => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    i
}

/// `tokens` is one equation or assignment: optional tags, then a complete
/// left-hand expression, `=`, and a complete right-hand expression.
fn complete_equation(tokens: &[Token]) -> bool {
    let mut walk = ExprWalk {
        tokens,
        i: skip_leading_tags(tokens),
    };
    if !walk.parse_bp(0) || walk.kind() != Some(TokenKind::Eq) {
        return false;
    }
    walk.i += 1;
    walk.parse_bp(0) && walk.i == tokens.len()
}

/// Semicolon for a merged equation, at a proved active-token boundary that
/// also ends a complete equation.
///
/// A second equation that starts on its own line takes `;` at the end of the
/// previous active token. That skips directives, dormant branches, and comments,
/// which are not tokens. A same-line pair still inserts `;\n` before the name.
/// An unproved generated span, or a boundary after an unfinished expression,
/// stores no edit.
fn equation_separator_edit(
    src: &str,
    index: &LineIndex,
    eq_span: Span,
    tokens: &[Token],
    ident_i: usize,
) -> Option<TextEdit> {
    let ident = tokens.get(ident_i)?;
    if !proved_separator_edge(src, tokens, ident_i, ident.span.start)
        || !complete_equation(&tokens[..ident_i])
    {
        return None;
    }
    let split_pos = index.position(src, ident.span.start);
    let line = line_text(src, index, split_pos.line);
    let prefix = {
        let mut end = 0;
        for (n, c) in line.chars().enumerate() {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if n as u32 >= split_pos.character {
                break;
            }
            end += c.len_utf8();
        }
        &line[..end]
    };
    let eq_start_line = index.line(eq_span.start);
    if !(split_pos.line > eq_start_line && prefix.trim().is_empty()) {
        return Some(TextEdit {
            start_line: split_pos.line,
            start_char: split_pos.character,
            end_line: split_pos.line,
            end_char: split_pos.character,
            new_text: ";\n".to_string(),
        });
    }
    let anchor_i = ident_i.checked_sub(1)?;
    let anchor = &tokens[anchor_i];
    let at = anchor.span.end;
    if !proved_separator_edge(src, tokens, anchor_i, at) || at > ident.span.start {
        return None;
    }
    let pos = index.position(src, at);
    Some(TextEdit {
        start_line: pos.line,
        start_char: pos.character,
        end_line: pos.line,
        end_char: pos.character,
        new_text: ";".to_string(),
    })
}

fn merged_equation_diags(
    execution: &ExecutionTokens<'_>,
    index: &LineIndex,
    reported: &SpanCoverage,
) -> Vec<Diagnostic> {
    let model = execution.model;
    let src = &model.source;
    let mut out = Vec::new();
    for eq in crate::engine::diagnostics::check_e020::all_model_equations(model) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if eq.text.trim_start().starts_with('#') {
            continue;
        }
        if reported.touches(eq.span) {
            continue;
        }
        let Some(toks) = execution.get(&eq.active_tokens) else {
            continue;
        };
        let eqs = standalone_eq_indices(toks);
        if eqs.len() < 2 {
            continue;
        }
        let second = eqs[1];
        // Walk left from the second '=' to the next equation's left-hand name.
        let mut ident_i = None;
        let mut j = second;
        while j > 0 {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            j -= 1;
            if toks[j].kind == TokenKind::Ident {
                ident_i = Some(j);
                break;
            }
            if matches!(
                toks[j].kind,
                TokenKind::RParen | TokenKind::Number | TokenKind::RBrack
            ) {
                break;
            }
        }
        let split_var = ident_i.map(|ii| toks[ii].text(src).to_string());
        let fix = ident_i.and_then(|ii| equation_separator_edit(src, index, eq.span, toks, ii));
        let mut msg =
            "Equation appears to contain multiple equations merged due to a missing semicolon."
                .to_string();
        if let Some(var) = &split_var {
            msg.push_str(&format!(
                " It looks like '{var} = ...' should be a separate equation."
            ));
            if fix.is_some() {
                msg.push_str(&format!(" Fix: add ';' before '{var}'."));
            }
        } else if fix.is_some() {
            msg.push_str(" Fix: add ';' between the two equations.");
        }
        out.push(e001(eq.span, msg, fix));
    }
    out
}

fn merged_assignment_diags(
    execution: &ExecutionTokens<'_>,
    index: &LineIndex,
    reported: &SpanCoverage,
) -> Vec<Diagnostic> {
    let model = execution.model;
    let src = &model.source;
    let current = std::cell::OnceCell::new();
    let boundaries = || {
        model
            .history
            .assignment_context
            .as_ref()
            .unwrap_or_else(|| {
                current.get_or_init(|| {
                    crate::engine::language::command_skip::AssignmentContext::new(
                        &model.expanded_tokens,
                        src,
                    )
                })
            })
    };
    let mut out = Vec::new();

    let mut consider = |span: Span, active: std::ops::Range<usize>, name: &str, context: &str| {
        // A merged assignment needs two identifier/equals pairs. Ordinary
        // literal assignments cannot have them, and they need no raw text.
        if active.len() < 4 {
            return;
        }
        let Some(toks) = execution.get(&active) else {
            return;
        };
        let Some(second) = toks
            .windows(2)
            .enumerate()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter(|(_, pair)| pair[0].kind == TokenKind::Ident && pair[1].kind == TokenKind::Eq)
            .nth(1)
            .map(|(i, _)| i)
        else {
            return;
        };
        if reported.touches(span) || boundaries().commands.covers(span) {
            return;
        }
        if context == "top-level" {
            if boundaries()
                .terminal
                .is_some_and(|offset| index.line(span.start) > index.line(offset))
            {
                return;
            }
            let joined = toks
                .iter()
                .map(|token| token.text(src))
                .collect::<Vec<_>>()
                .join(" ");
            if looks_like_matlab(&joined) {
                return;
            }
        }
        let second_name = toks[second].text(src);
        let proved = proved_separator_edge(src, toks, second, toks[second].span.start)
            && complete_equation(&toks[..second]);
        let split_pos = index.position(src, toks[second].span.start);
        let mut fix_start = toks[second].span.start;
        if proved {
            while fix_start > span.start {
                if crate::engine::control::cancelled() {
                    return Default::default();
                }
                let b = src.as_bytes()[(fix_start - 1) as usize];
                if b == b' ' || b == b'\t' {
                    fix_start -= 1;
                } else {
                    break;
                }
            }
        }
        let fix_start_pos = index.position(src, fix_start);
        let attach = proved && !byte_inside_other_token(toks, second, fix_start);
        let message = if context == "top-level" {
            let mut message = format!(
                "Parameter/helper assignment '{name}' appears to contain \
                 multiple assignments merged due to a missing semicolon."
            );
            if attach {
                message.push_str(&format!(" Fix: add ';' before '{second_name} = ...'."));
            }
            message
        } else {
            let mut message = format!(
                "Statement in '{context}' appears to contain multiple assignments \
                 merged due to a missing semicolon."
            );
            if attach {
                message.push_str(&format!(" Fix: add ';' before '{second_name} = ...'."));
            }
            message
        };
        let fix = attach.then(|| TextEdit {
            start_line: fix_start_pos.line,
            start_char: fix_start_pos.character,
            end_line: split_pos.line,
            end_char: split_pos.character,
            new_text: "; ".to_string(),
        });
        out.push(e001(span, message, fix));
    };

    for a in model
        .param_assignments
        .iter()
        .chain(&model.helper_assignments)
    {
        // A true native line stores MATLAB text and no expression. `nobs = 1`
        // inside `data(nobs=1)` is not a second Dynare assignment.
        if a.native && a.expr.is_none() {
            continue;
        }
        consider(
            a.span,
            a.active_tokens.clone(),
            model.name(a.name),
            "top-level",
        );
    }
    for a in &model.initval {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        consider(
            a.span,
            a.active_tokens.clone(),
            model.name(a.name),
            "initval",
        );
    }
    for a in &model.endval {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        consider(
            a.span,
            a.active_tokens.clone(),
            model.name(a.name),
            "endval",
        );
    }
    for eq in &model.steady_state_equations {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if eq.text.trim_start().starts_with('#') {
            continue;
        }
        let lhs = if eq.lhs.is_empty() {
            eq.text.split('=').next().unwrap_or("").trim()
        } else {
            eq.lhs.as_str()
        };
        consider(eq.span, eq.active_tokens.clone(), lhs, "steady_state_model");
    }
    out
}

fn unbalanced_paren_diags(execution: &ExecutionTokens<'_>) -> Vec<Diagnostic> {
    let model = execution.model;
    let mut out = Vec::new();
    for eq in crate::engine::diagnostics::check_e020::all_model_equations(model) {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        let Some(toks) = execution.get(&eq.active_tokens) else {
            continue;
        };
        let mut depth = 0i32;
        let mut orphan = false;
        let mut i = 0;
        while i < toks.len() {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            if toks[i].kind == TokenKind::LBrack {
                i = skip_tag_tokens(toks, i);
                continue;
            }
            match toks[i].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth < 0 {
                        orphan = true;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if orphan || depth != 0 {
            let unmatched = if orphan { "')'" } else { "'('" };
            out.push(e001(
                eq.span,
                format!("Unbalanced parentheses in equation: unmatched {unmatched}."),
                None,
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::language::lexer::tokenize;

    #[test]
    fn bad_names_need_at_most_one_index_of_active_declarations() {
        // Clean declarations need no overlap table. Each invalid spelling
        // used to walk the declarations again, even past a dormant branch.
        for count in [1, 17, 131] {
            for bad in [true, false] {
                let sep = if bad { "-" } else { "_" };
                let entries = (0..count)
                    .map(|n| format!("price{sep}{n}"))
                    .collect::<Vec<_>>();
                let src = format!(
                    "parameters init\n@#if 0\nunsafe-name\n@#endif\n{};",
                    entries.join(" ")
                );
                let model = crate::parse(&src);
                DECLARATION_SPANS.set(0);
                let hits: Vec<_> = check_parse(&model)
                    .into_iter()
                    .filter(|d| d.message.contains("Invalid Dynare identifier"))
                    .map(|d| &src[d.span.start as usize..d.span.end as usize])
                    .collect();
                if bad {
                    assert_eq!(hits, entries, "{src}");
                    assert!(
                        DECLARATION_SPANS.get() <= model.parameters.len(),
                        "{} declarations read for {} candidates",
                        DECLARATION_SPANS.get(),
                        count
                    );
                } else {
                    assert!(hits.is_empty(), "{src}: {hits:?}");
                    assert_eq!(DECLARATION_SPANS.get(), 0);
                }
            }
        }
    }

    #[test]
    fn file_gap_checks_follow_the_current_written_bytes_even_after_equal_width_edits() {
        // An ASCII document needs no walk for discarded Unicode scalars. A
        // same-size edit can still introduce one at the very end of a line.
        for prefix in ["", "// first\n", "// second\r\n", "// third\r"] {
            for suffix in ["π", "界", "🚀", "αβ🚀"] {
                let spaces = " ".repeat(suffix.len());
                let text = format!("{prefix}var y; model; y = 1{spaces}; end;");
                let model = crate::parse(&text);
                FILE_GAP_CHECKS.set(0);
                assert!(check_parse(&model).is_empty());
                assert_eq!(FILE_GAP_CHECKS.get(), 0, "{text:?}");
                let mut edited = model.clone();
                edited.source = model
                    .source
                    .replace(&format!("1{spaces}"), &format!("1{suffix}"));
                let rows = check_parse(&edited);
                let at = edited.source.find(suffix).unwrap();
                assert!(
                    rows.iter().any(|r| r.code == "E001"
                        && r.message.contains("character unrecognized")
                        && r.span == Span::new(at, at + suffix.len())),
                    "{rows:?}"
                );
            }
        }
    }

    #[test]
    fn full_diagnostics_lex_the_written_input_once_and_reject_stale_text() {
        use crate::engine::language::lexer::TOKENIZED_BYTES;
        // Parse, shape and calibration used to tokenize the entire file again
        // for each check. Reuse must still require exact original bytes.
        for prefix in ["", "// λ\n", "@#define a=1\n", "@#if 0\ny = 0;\n@#endif\n"] {
            let source =
                format!("{prefix}parameters p; p=.9; var y; model; y=p*y(-1); end; stoch_simul;");
            let model = crate::parse(&source);
            TOKENIZED_BYTES.set(0);
            let rows = crate::analyze(&model);
            assert!(
                rows.iter().any(|row| row.code == "W120"),
                "{source}: {rows:?}"
            );
            assert!(
                TOKENIZED_BYTES.get() < 2 * source.len(),
                "{} bytes lexed for {} source bytes",
                TOKENIZED_BYTES.get(),
                source.len()
            );
            let mut edited = model.clone();
            edited.source = source.replace("stoch_simul", "estimation ");
            let hits = crate::check_w120(&edited);
            assert_eq!(hits.len(), 1);
            assert_eq!(
                &edited.source[hits[0].span.start as usize..hits[0].span.end as usize],
                "estimation"
            );
        }
    }

    #[test]
    fn nested_diagnostic_headers_keep_written_declaration_scope() {
        // A written opener that names a declared variable, or sits
        // immediately before end, must leave the original block active.
        use crate::engine::control;
        for depth in [1, 7, 127] {
            for inner in [
                "shocks; y=0;",
                "sHoCks(flag); y=1;",
                "var y;",
                "initval;",
                "y = model; z=2;",
            ] {
                let source = format!(
                    "var shocks;\n{}model; {inner} end;",
                    "model(;".repeat(depth)
                );
                let tokens = tokenize(&source);
                let model = crate::parse("var shocks;");
                let scan = || complete_block_ranges(&tokens, &source, &model);
                let spans = control::within_checks(4 * tokens.len() + 2, scan)
                    .expect("rescanned an unfinished header");
                assert_eq!(
                    spans,
                    [Span::new(source.find("model;").unwrap(), source.len())],
                    "{source}"
                );
                assert!(
                    control::within_checks(3, scan).is_err(),
                    "ignores cancellation"
                );
            }
        }
    }

    #[test]
    fn command_options_and_merged_assignments_share_the_parsed_ranges() {
        // Parser typo checks and missing semicolons used to find blocks
        // separately. Only a possible missing separator needs command
        // coverage. Parser recovery and Check must use it at most once.
        use crate::engine::language::{command_skip::COMMAND_SCANS, parser::BLOCK_SCANS};
        for count in [1, 5, 64] {
            for separator in [";", "", "\n", "\r\n"] {
                let commands = "stoch_simul(order=1, irf=2);\n".repeat(count);
                let source = format!(
                    "var y; parameters p q;\np=.5{separator} q=.2;\nmodel; y=p+q; end;\n{commands}"
                );
                let mut ws = crate::Workspace::new();
                ws.update_document("root.mod", &source);
                BLOCK_SCANS.set(0);
                COMMAND_SCANS.set(0);
                let model = ws.get_model("root.mod").unwrap();
                let checked = check_parse(model);
                let errors: Vec<_> = checked.iter().filter(|row| row.code == "E001").collect();
                assert_eq!(
                    errors.len(),
                    usize::from(separator != ";"),
                    "{source:?} {errors:?}"
                );
                if let Some(error) = errors.first()
                    && separator.is_empty()
                {
                    assert!(error.message.contains("multiple assignments"), "{error:?}");
                    assert!(error.fix.is_some(), "{error:?}");
                }
                assert_eq!(
                    (BLOCK_SCANS.get(), COMMAND_SCANS.get()),
                    (
                        usize::from(separator.ends_with('\n')),
                        usize::from(separator != ";")
                    ),
                    "{source}"
                );
                // Editable clones no longer have immutable parse history.
                assert_eq!(check_parse(&model.clone()), checked);
            }
        }
    }

    #[test]
    fn written_fix_selection_preserves_copies_at_rewound_offsets() {
        // Replacing a filter with one contiguous slice loses iterations,
        // especially when an editable parse has reordered tokens or EOFs.
        for copies in [1, 2, 13] {
            let text = format!("parameters p;\n@#for j in 1:{copies}\np=@{{j}};\n@#endfor\n");
            let mut model = crate::parse(&text);
            let mut edges: Vec<_> = model
                .expanded_tokens
                .iter()
                .flat_map(|token| [token.span.start, token.span.end])
                .collect();
            edges.sort_unstable();
            edges.dedup();
            for shuffle in [false, true] {
                if shuffle {
                    model.expanded_tokens.reverse();
                }
                let execution = ExecutionTokens::new(&model);
                let key = |token: &Token| (token.kind, token.span, token.text(&text).to_owned());
                for &start in &edges {
                    for &end in &edges {
                        let projected = execution.tokens_starting_in(Span { start, end });
                        let expected: Vec<_> = model
                            .expanded_tokens
                            .iter()
                            .filter(|t| {
                                t.kind != TokenKind::Eof && (start..end).contains(&t.span.start)
                            })
                            .map(key)
                            .collect();
                        assert_eq!(
                            projected.iter().map(key).collect::<Vec<_>>(),
                            expected,
                            "{copies} {shuffle} {start}..{end}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn fixes_for_many_missing_separators_visit_the_execution_stream_once() {
        // Rewalking all tokens for each E001 edit made recovery quadratic.
        // A line comment, Unicode and a CR must not move the insertion.
        for newline in ["\n", "\r\n", "\r"] {
            for count in [1, 9, 64] {
                let names = (0..count)
                    .map(|n| format!("p{n} q{n} "))
                    .collect::<String>();
                let pairs = (0..count)
                    .map(|n| format!("p{n}=.5  % π{newline}q{n}=1;{newline}"))
                    .collect::<String>();
                let source = format!("parameters {names};{newline}{pairs}");
                use crate::engine::language::parser::CHECKED_SEPARATORS;
                CHECKED_SEPARATORS.set(0);
                let model = crate::parse(&source);
                EXECUTION_TOKEN_VISITS.set(0);
                let checked = check_parse(&model);
                assert_eq!(checked.len(), count, "{newline:?} {checked:?}");
                for (n, issue) in checked.iter().enumerate() {
                    let line = (2 * n + 1) as u32;
                    let column = format!("p{n}=.5").len() as u32;
                    assert!(
                        issue
                            .message
                            .contains(&format!("'p{n}' is missing its terminating semicolon")),
                        "{issue:?}"
                    );
                    let fix = issue.fix.as_ref().unwrap();
                    assert_eq!(
                        (
                            fix.start_line,
                            fix.start_char,
                            fix.end_line,
                            fix.end_char,
                            fix.new_text.as_str()
                        ),
                        (line, column, line, column, ";")
                    );
                }
                assert!(
                    CHECKED_SEPARATORS.get() <= 2 * count,
                    "{} earlier rows visited across {count} fixes",
                    CHECKED_SEPARATORS.get()
                );
                let visits = EXECUTION_TOKEN_VISITS.get();
                assert!(
                    visits <= model.expanded_tokens.len(),
                    "{visits} visits across {count} fixes"
                );
            }
        }
    }

    #[test]
    fn equation_checks_share_one_directive_scan() {
        // Guards rescanning every preceding token for each equation's macro
        // context during the missing-semicolon and parenthesis checks.
        let source = format!("var y; model; {} end;", "y=y(-1);".repeat(64));
        let model = crate::engine::language::parser::parse(&source);
        EXECUTION_TOKEN_VISITS.with(|visits| visits.set(0));
        assert!(check_parse(&model).is_empty());
        let visits = EXECUTION_TOKEN_VISITS.with(std::cell::Cell::get);
        assert!(
            visits <= model.expanded_tokens.len(),
            "{visits} directive-context token visits for {} tokens",
            model.expanded_tokens.len()
        );
    }

    #[test]
    fn execution_tokens_preserve_nested_raw_directive_boundaries() {
        // Guards treating an unresolved branch/loop body as active source,
        // or letting an unmatched closer hide a later unresolved opener.
        let source = "@#endif\noutside=1;\n@#if unknown\ninside=2;\n@#for i in unknown\nnested=3;\n@#endfor\nstill_inside=4;\n@#else\nother_branch=5;\n@#endif\nafter=6;";
        let mut model = crate::engine::language::parser::parse("");
        model.source = source.into();
        model.expanded_tokens = tokenize(source);
        let execution = ExecutionTokens::new(&model);
        for (name, active) in [
            ("outside", true),
            ("inside", false),
            ("nested", false),
            ("still_inside", false),
            ("other_branch", false),
            ("after", true),
        ] {
            let index = model
                .expanded_tokens
                .iter()
                .position(|token| token.kind == TokenKind::Ident && token.text(source) == name)
                .unwrap();
            assert_eq!(
                execution.get(&(index..index + 3)).is_some(),
                active,
                "{name}"
            );
        }
    }
}
