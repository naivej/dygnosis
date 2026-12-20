//! Literal equation tags and per-symbol long names for editor metadata edits.
//!
//! The language server turns the plan into one workspace edit. This module
//! does not write a file.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::engine::analysis::equations::{EquationRow, equations, heterogeneous_equations};
use crate::engine::diagnostics::{WritingContext, WritingRows};
use crate::engine::language::expand::{EquationOrigin, ExpandReport};
use crate::engine::language::expr::ExprKind;
use crate::engine::language::lexer::{Token, TokenKind, tokenize};
use crate::engine::language::model::Model;
use crate::engine::language::span::Span;
use crate::engine::workspace::Workspace;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NameTagEdit {
    pub file: String,
    pub span: Span,
    pub new_text: String,
}

pub(crate) struct NameTagPlan {
    pub title: String,
    pub edits: Vec<NameTagEdit>,
    pub skipped: usize,
    pub skipped_rows: Vec<SkippedMetadata>,
}

pub(crate) struct SkippedMetadata {
    pub row_id: usize,
    pub source: Option<(String, Span)>,
    pub reason: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MetadataCompletion {
    pub label: &'static str,
    pub edit: NameTagEdit,
    /// Byte range of the whole placeholder in new_text.
    pub value: std::ops::Range<usize>,
}

pub(crate) fn equation_name_plan(
    ws: &mut Workspace,
    uri: &str,
    context: &WritingContext,
) -> Option<NameTagPlan> {
    let WritingRows::Equations(rows) = &context.rows else {
        return None;
    };
    if context.statement_ids.is_empty()
        || !crate::engine::diagnostics::check_writing::context_is_current(ws, uri, "I208", context)
    {
        return None;
    }
    equation_name_plan_rows(ws, uri, rows)
}

/// A request-owned, freshly checked writing note. Its rows are supplied by the
/// shared diagnostic producer; this path does not repeat unchanged analysis.
pub(crate) fn equation_name_plan_captured(
    ws: &mut Workspace,
    root: &str,
    context: &WritingContext,
) -> Result<NameTagPlan, String> {
    let WritingRows::Equations(rows) = &context.rows else {
        return Err("The diagnostic does not select equation rows.".into());
    };
    if !captured_context_is_current(ws, root, context) {
        return Err("The diagnostic's source revision or model owner changed.".into());
    }
    equation_name_plan_rows_result(ws, root, rows)
}

fn captured_context_is_current(ws: &mut Workspace, root: &str, context: &WritingContext) -> bool {
    let root_key = ws.document_key(root);
    !context.statement_ids.is_empty()
        && !context.rows.ids().is_empty()
        && context.root == root_key
        && ws.input_revision(root).as_deref() == Some(&context.input_revision)
        && ws.input_snapshot_is_current(root)
}

fn equation_name_plan_rows(ws: &mut Workspace, uri: &str, rows: &[usize]) -> Option<NameTagPlan> {
    equation_name_plan_rows_result(ws, uri, rows).ok()
}

fn equation_name_plan_rows_result(
    ws: &mut Workspace,
    uri: &str,
    rows: &[usize],
) -> Result<NameTagPlan, String> {
    let model = ws
        .get_effective_model(uri)
        .ok_or("The captured model is unavailable.")?
        .clone();
    let report = ws
        .expand_report(uri)
        .ok_or("The captured macro origins are unavailable.")?
        .clone();
    let mut sources = BTreeMap::<String, String>::new();
    for origin in &report.origins {
        let Some(file) = origin.origin_uri.as_deref() else {
            continue;
        };
        if sources.contains_key(file) {
            continue;
        }
        if let Some(text) = ws.get_source(file) {
            sources.insert(file.to_string(), text.to_string());
        }
    }
    let plan = plan_edits(&model, &report, &sources, rows)?;
    collision_safe(ws, uri, &plan.edits)?;
    Ok(plan)
}

fn plan_edits(
    model: &Model,
    report: &ExpandReport,
    sources: &BTreeMap<String, String>,
    row_ids: &[usize],
) -> Result<NameTagPlan, String> {
    let (aggregate, heterogeneous) = counted_rows(model, report)
        .ok_or("Equation counts do not match the captured source origins.")?;
    let selected: HashSet<_> = row_ids.iter().copied().collect();
    let mut shared: HashMap<(String, u32, u32), usize> = HashMap::new();
    for row in aggregate.iter().chain(&heterogeneous) {
        *shared.entry(span_key(row.origin)).or_insert(0) += 1;
    }
    let mut sites = Vec::new();
    let mut skipped = 0usize;
    let mut skipped_rows = Vec::new();
    for row in aggregate.iter().chain(&heterogeneous) {
        if !row.unnamed || !selected.contains(&row.id) {
            continue;
        }
        if !can_edit(row.origin, &shared) {
            skipped += 1;
            skipped_rows.push(skipped_equation(
                row,
                "The equation has repeated or ambiguous written source.",
            ));
            continue;
        }
        let file = row
            .origin
            .origin_uri
            .as_deref()
            .ok_or("The equation has no written source file.")?;
        let Some(source) = sources.get(file) else {
            skipped += 1;
            skipped_rows.push(skipped_equation(
                row,
                "The equation's written source is unavailable.",
            ));
            continue;
        };
        if tag_edit(source, row.origin.written_span, "eq1").is_none() {
            skipped += 1;
            skipped_rows.push(skipped_equation(
                row,
                "The existing tag source has no safe empty name slot.",
            ));
            continue;
        }
        sites.push((row, file, source));
    }
    let edited: HashSet<_> = sites.iter().map(|(row, _, _)| row.id).collect();
    let mut taken = reserved_names(model, &edited);
    let mut edits = Vec::new();
    for (row, file, source) in sites {
        let name = allocate(&taken);
        let (span, new_text) = tag_edit(source, row.origin.written_span, &name)
            .ok_or("The equation tag slot could not be verified.")?;
        taken.insert(name);
        edits.push(NameTagEdit {
            file: file.to_string(),
            span,
            new_text,
        });
    }
    if edits.is_empty() {
        return Err(skipped_rows
            .first()
            .map(|row| row.reason)
            .unwrap_or("The selected equations have no missing name tags.")
            .into());
    }
    let title = if skipped == 0 {
        "Add equation tags".to_string()
    } else {
        format!("Add equation tags ({skipped} skipped)")
    };
    Ok(NameTagPlan {
        title,
        edits,
        skipped,
        skipped_rows,
    })
}

struct Counted<'a> {
    id: usize,
    unnamed: bool,
    origin: &'a EquationOrigin,
}

fn skipped_equation(row: &Counted<'_>, reason: &'static str) -> SkippedMetadata {
    SkippedMetadata {
        row_id: row.id,
        source: (!row.origin.ambiguous)
            .then(|| {
                row.origin
                    .origin_uri
                    .clone()
                    .map(|file| (file, row.origin.written_span))
            })
            .flatten(),
        reason,
    }
}

fn counted_rows<'a>(
    model: &Model,
    report: &'a ExpandReport,
) -> Option<(Vec<Counted<'a>>, Vec<Counted<'a>>)> {
    let aggregate_rows = equations(model);
    if aggregate_rows.len() != report.aggregate_origins.len() {
        return None;
    }
    let aggregate = aggregate_rows
        .iter()
        .zip(&report.aggregate_origins)
        .zip(
            model
                .equations
                .iter()
                .filter(|equation| !equation.is_local && !equation.static_tag),
        )
        .map(|((row, origin), equation)| counted(row, origin, equation.parse_order))
        .collect();

    let blocks = heterogeneous_equations(model);
    let mut heterogeneous = Vec::new();
    for block in &blocks {
        let origins = report.heterogeneous_origins.get(block.block_index)?;
        if origins.len() != block.equations.len() {
            return None;
        }
        for ((row, origin), equation) in block.equations.iter().zip(origins).zip(
            model.heterogeneous_models[block.block_index]
                .equations
                .iter()
                .filter(|equation| !equation.is_local && !equation.static_tag),
        ) {
            heterogeneous.push((
                block.dimension.clone(),
                counted(row, origin, equation.parse_order),
            ));
        }
    }
    heterogeneous.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(left.1.origin.scope_index.cmp(&right.1.origin.scope_index))
    });
    let heterogeneous = heterogeneous.into_iter().map(|(_, row)| row).collect();
    Some((aggregate, heterogeneous))
}

fn counted<'a>(row: &EquationRow, origin: &'a EquationOrigin, id: usize) -> Counted<'a> {
    Counted {
        id,
        unnamed: is_unnamed(row),
        origin,
    }
}

fn is_unnamed(row: &EquationRow) -> bool {
    let named = row.tags.get("name").is_some_and(|value| !value.is_empty());
    !named && row.name.is_empty()
}

fn taken_names(model: &Model) -> BTreeSet<String> {
    let mut taken = BTreeSet::new();
    let equations = model.equations.iter().chain(
        model
            .heterogeneous_models
            .iter()
            .flat_map(|block| block.equations.iter()),
    );
    for equation in equations {
        if let Some(value) = equation.tag_map.get("name")
            && !value.is_empty()
        {
            taken.insert(value.clone());
        }
        if !equation.name.is_empty() {
            taken.insert(equation.name.clone());
        }
    }
    taken
}

/// Explicit names are root-wide. Untouched rows also keep the defaults that
/// expandEqTags would assign in execution order. An empty explicit key has no
/// implicit fallback.
fn reserved_names(model: &Model, edited: &HashSet<usize>) -> BTreeSet<String> {
    let mut taken = taken_names(model);
    for rows in std::iter::once(model.equations.as_slice()).chain(
        model
            .heterogeneous_models
            .iter()
            .map(|block| block.equations.as_slice()),
    ) {
        let mut index = 0;
        for equation in rows.iter().filter(|equation| !equation.is_local) {
            index += 1;
            if edited.contains(&equation.parse_order) || equation.tag_map.contains_key("name") {
                continue;
            }
            let lhs = equation
                .lhs_expr
                .and_then(|id| match model.exprs.get(id).kind {
                    ExprKind::Ident { name, .. } => Some(model.name(name).to_string()),
                    _ => None,
                });
            if let Some(lhs) = lhs.filter(|lhs| !taken.contains(lhs)) {
                taken.insert(lhs);
            } else {
                taken.insert(index.to_string());
            }
        }
    }
    taken
}

fn allocate(taken: &BTreeSet<String>) -> String {
    let mut n = 1u32;
    loop {
        let candidate = format!("eq{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn apply_edits(ws: &mut Workspace, edits: &[NameTagEdit]) -> Option<()> {
    let mut files = BTreeMap::<String, Vec<&NameTagEdit>>::new();
    for edit in edits {
        files.entry(edit.file.clone()).or_default().push(edit);
    }
    for (file, mut edits) in files {
        let mut source = ws.get_source(&file)?.to_string();
        edits.sort_by_key(|edit| std::cmp::Reverse((edit.span.start, edit.span.end)));
        for edit in edits {
            source.get(edit.span.start as usize..edit.span.end as usize)?;
            source.replace_range(
                edit.span.start as usize..edit.span.end as usize,
                &edit.new_text,
            );
        }
        ws.update_document(&file, source);
    }
    Some(())
}

fn collision_safe(ws: &mut Workspace, root: &str, edits: &[NameTagEdit]) -> Result<(), String> {
    let before = collision_counts(ws, root);
    let mut candidate = ws.snapshot_with_root_settings(root);
    if apply_edits(&mut candidate, edits).is_none() {
        return Err("The metadata edits could not be applied to the captured source.".into());
    }
    if let Some((message, _)) = collision_counts(&mut candidate, root)
        .into_iter()
        .find(|(message, count)| *count > before.get(message).copied().unwrap_or(0))
    {
        return Err(format!(
            "The proposed equation tags introduce a conflict: {message}"
        ));
    }
    Ok(())
}

fn collision_counts(ws: &mut Workspace, root: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for diagnostic in
        crate::engine::diagnostics::check_in_workspace_with_origins(ws, root).diagnostics
    {
        if diagnostic.code == "E257" {
            *counts.entry(diagnostic.message).or_insert(0) += 1;
        }
    }
    counts
}

pub(crate) fn long_name_plan(
    ws: &mut Workspace,
    root: &str,
    context: &WritingContext,
) -> Option<NameTagPlan> {
    let WritingRows::Declarations(rows) = &context.rows else {
        return None;
    };
    if context.statement_ids.is_empty()
        || !crate::engine::diagnostics::check_writing::context_is_current(ws, root, "I209", context)
    {
        return None;
    }
    long_name_plan_rows(ws, root, rows).ok()
}

pub(crate) fn long_name_plan_captured(
    ws: &mut Workspace,
    root: &str,
    context: &WritingContext,
) -> Result<NameTagPlan, String> {
    let WritingRows::Declarations(rows) = &context.rows else {
        return Err("The diagnostic does not select declaration rows.".into());
    };
    if !captured_context_is_current(ws, root, context) {
        return Err("The diagnostic's source revision or model owner changed.".into());
    }
    long_name_plan_rows(ws, root, rows)
}

fn long_name_plan_rows(
    ws: &mut Workspace,
    root: &str,
    rows: &[usize],
) -> Result<NameTagPlan, String> {
    let model = ws
        .get_effective_model(root)
        .ok_or("The captured model is unavailable.")?
        .clone();
    let report = ws
        .expand_report(root)
        .ok_or("The captured declaration origins are unavailable.")?
        .clone();
    let selected: HashSet<_> = rows.iter().copied().collect();
    let mut edits = Vec::new();
    let mut skipped = 0;
    let mut skipped_rows = Vec::new();
    for (written, occurrence) in model
        .written_declarations
        .iter()
        .zip(&report.model_map.declarations)
    {
        if !selected.contains(&written.declaration.parse_order) {
            continue;
        }
        let Some(anchor) = occurrence.anchor.as_ref() else {
            skipped += 1;
            skipped_rows.push(SkippedMetadata {
                row_id: written.declaration.parse_order,
                source: None,
                reason: "The declaration has no verified written name.",
            });
            continue;
        };
        let Some(file) = anchor.file.as_deref() else {
            skipped += 1;
            skipped_rows.push(SkippedMetadata {
                row_id: written.declaration.parse_order,
                source: None,
                reason: "The declaration has no written source file.",
            });
            continue;
        };
        let Some(source) = ws.get_source(file) else {
            skipped += 1;
            skipped_rows.push(SkippedMetadata {
                row_id: written.declaration.parse_order,
                source: Some((file.into(), anchor.span)),
                reason: "The declaration's written source is unavailable.",
            });
            continue;
        };
        let name = model.name(written.declaration.name);
        // A declaration token produced by @{...} is not a literal name site.
        if source.get(anchor.span.start as usize..anchor.span.end as usize) != Some(name) {
            skipped += 1;
            skipped_rows.push(SkippedMetadata {
                row_id: written.declaration.parse_order,
                source: Some((file.into(), anchor.span)),
                reason: "The declaration name is generated by macro expansion.",
            });
            continue;
        }
        let Some((span, new_text)) = declaration_edit(source, anchor.span, name) else {
            skipped += 1;
            skipped_rows.push(SkippedMetadata {
                row_id: written.declaration.parse_order,
                source: Some((file.into(), anchor.span)),
                reason: "The declaration already has a name or has no safe metadata slot.",
            });
            continue;
        };
        let same = model
            .written_declarations
            .iter()
            .zip(&report.model_map.declarations)
            .filter(|(_, other)| other.anchor == occurrence.anchor)
            .all(|(other, _)| {
                model.name(other.declaration.name) == name
                    && !other
                        .declaration
                        .long_name
                        .as_ref()
                        .is_some_and(|value| !value.is_empty())
            });
        if !same {
            skipped += 1;
            skipped_rows.push(SkippedMetadata {
                row_id: written.declaration.parse_order,
                source: Some((file.into(), anchor.span)),
                reason: "Shared written bytes serve declarations with incompatible metadata.",
            });
            continue;
        }
        let edit = NameTagEdit {
            file: file.to_string(),
            span,
            new_text,
        };
        if !edits.contains(&edit) {
            edits.push(edit);
        }
    }
    if edits.is_empty() {
        return Err(skipped_rows
            .first()
            .map(|row| row.reason)
            .unwrap_or("The selected declarations have no missing long_name values.")
            .into());
    }
    let title = if skipped == 0 {
        "Add long names".to_string()
    } else {
        format!("Add long names ({skipped} skipped)")
    };
    Ok(NameTagPlan {
        title,
        edits,
        skipped,
        skipped_rows,
    })
}

fn span_key(origin: &EquationOrigin) -> (String, u32, u32) {
    (
        origin.origin_uri.clone().unwrap_or_default(),
        origin.written_span.start,
        origin.written_span.end,
    )
}

fn can_edit(origin: &EquationOrigin, shared: &HashMap<(String, u32, u32), usize>) -> bool {
    if origin.ambiguous || origin.loop_copy || origin.origin_uri.is_none() {
        return false;
    }
    shared.get(&span_key(origin)).copied() == Some(1)
}

enum ExistingName {
    None,
    Empty { at: u32, text: String },
    Kept,
}

fn tag_edit(source: &str, span: Span, name: &str) -> Option<(Span, String)> {
    let start = span.start as usize;
    let end = span.end as usize;
    if start >= end || end > source.len() {
        return None;
    }
    let groups = leading_groups(source, start, end);
    if groups.is_empty() {
        if source.as_bytes().get(start) == Some(&b'[') {
            return None;
        }
        return Some((
            Span {
                start: span.start,
                end: span.start,
            },
            format!("[name='{name}'] "),
        ));
    }
    let mut empty = None;
    for &(open, close) in &groups {
        match name_in_group(source, open, close, name) {
            ExistingName::Kept => return None,
            ExistingName::Empty { at, text } => {
                if empty.is_none() {
                    empty = Some((at, text));
                }
            }
            ExistingName::None => {}
        }
    }
    if let Some((at, text)) = empty {
        return Some((Span { start: at, end: at }, text));
    }
    let (open, close) = groups[0];
    let interior = source.get(open + 1..close)?;
    let text = if tokenize(interior).len() == 1 {
        format!("name='{name}'")
    } else {
        format!(", name='{name}'")
    };
    let close = u32::try_from(close).ok()?;
    Some((
        Span {
            start: close,
            end: close,
        },
        text,
    ))
}

fn leading_groups(source: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut at = start;
    let mut groups = Vec::new();
    while at < end {
        let tokens = tokenize(&source[at..end]);
        let Some(token) = tokens
            .first()
            .filter(|token| token.kind == TokenKind::LBrack)
        else {
            break;
        };
        let open = at + token.span.start as usize;
        let Some(close) = group_close(source, open, b']').filter(|close| *close < end) else {
            break;
        };
        groups.push((open, close));
        at = close + 1;
    }
    groups
}

fn name_in_group(source: &str, open: usize, close: usize, name: &str) -> ExistingName {
    literal_value(source, open, close, "name", name)
}

fn declaration_edit(source: &str, symbol: Span, name: &str) -> Option<(Span, String)> {
    let tokens = tokenize(source.get(symbol.end as usize..)?);
    let mut at = symbol.end as usize;
    let mut next = 0;
    if tokens.first()?.kind == TokenKind::Latex {
        let tex = &tokens[0];
        if !tex.text(&source[symbol.end as usize..]).ends_with('$') {
            return None;
        }
        at += tex.span.end as usize;
        next += 1;
    }
    if tokens.get(next)?.kind != TokenKind::LParen {
        return Some((Span::new(at, at), format!(" (long_name='{name}')")));
    }
    let open = symbol.end as usize + tokens[next].span.start as usize;
    let close = group_close(source, open, b')')?;
    match literal_value(source, open, close, "long_name", name) {
        ExistingName::Kept => None,
        ExistingName::Empty { at, text } => Some((Span { start: at, end: at }, text)),
        ExistingName::None => Some((
            Span::new(close, close),
            format!(
                "{}long_name='{name}'",
                if tokenize(&source[open + 1..close]).len() == 1 {
                    ""
                } else {
                    ", "
                }
            ),
        )),
    }
}

#[cfg(test)]
thread_local! {
    static METADATA_LEXED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static METADATA_PROOF_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn metadata_tokens(source: &str) -> Vec<Token> {
    #[cfg(test)]
    METADATA_LEXED_BYTES.with(|bytes| bytes.set(bytes.get() + source.len()));
    tokenize(source)
}

fn group_close(source: &str, open: usize, delimiter: u8) -> Option<usize> {
    let close_kind = if delimiter == b']' {
        TokenKind::RBrack
    } else {
        TokenKind::RParen
    };
    let open_kind = if delimiter == b']' {
        TokenKind::LBrack
    } else {
        TokenKind::LParen
    };
    let mut depth = 0;
    for token in metadata_tokens(source.get(open..)?) {
        if token.kind == open_kind {
            depth += 1;
        }
        if token.kind == close_kind {
            depth -= 1;
            if depth == 0 {
                return Some(open + token.span.start as usize);
            }
        }
    }
    None
}

/// Keep only groups touching the cursor. Parentheses and brackets have
/// independent stacks so crossed or unfinished edits keep their old meaning.
fn completion_groups(tokens: &[Token], cursor: usize) -> Vec<(usize, Option<usize>)> {
    let mut parentheses = Vec::new();
    let mut brackets = Vec::new();
    let mut groups = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        let at = token.span.start as usize;
        if at >= cursor && parentheses.is_empty() && brackets.is_empty() {
            break;
        }
        let stack = match token.kind {
            TokenKind::LParen | TokenKind::RParen => &mut parentheses,
            TokenKind::LBrack | TokenKind::RBrack => &mut brackets,
            _ => continue,
        };
        if matches!(token.kind, TokenKind::LParen | TokenKind::LBrack) {
            stack.push(i);
        } else if let Some(open) = stack.pop()
            && at + 1 >= cursor
            && (tokens[open].span.start as usize) < cursor
        {
            groups.push((open, Some(at)));
        }
    }
    groups.extend(
        parentheses
            .into_iter()
            .chain(brackets)
            .filter(|&i| (tokens[i].span.start as usize) < cursor)
            .map(|i| (i, None)),
    );
    groups.sort_unstable_by_key(|&(index, _)| std::cmp::Reverse(index));
    groups
}
/// Read keys as lexer tokens so comments and unrelated quoted values cannot
/// become metadata. A nonempty written macro string is never flattened.
fn literal_value(source: &str, open: usize, close: usize, key: &str, value: &str) -> ExistingName {
    let interior = &source[open + 1..close];
    let tokens = tokenize(interior);
    let mut empty = None;
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident || token.text(interior) != key {
            continue;
        }
        let at = open + 1 + token.span.end as usize;
        let Some(next) = tokens.get(index + 1) else {
            return ExistingName::Kept;
        };
        if matches!(next.kind, TokenKind::Comma | TokenKind::Eof) {
            empty = Some(ExistingName::Empty {
                at: at as u32,
                text: format!("='{value}'"),
            });
            continue;
        }
        if next.kind != TokenKind::Eq {
            return ExistingName::Kept;
        }
        let Some(next_value) = tokens.get(index + 2) else {
            return ExistingName::Kept;
        };
        if matches!(next_value.kind, TokenKind::Comma | TokenKind::Eof) {
            let at = open + 1 + next.span.end as usize;
            empty = Some(ExistingName::Empty {
                at: at as u32,
                text: format!("'{value}'"),
            });
        } else if next_value.kind == TokenKind::String
            && matches!(next_value.text(interior), "''" | "\"\"")
        {
            let at = open + 1 + next_value.span.start as usize + 1;
            empty = Some(ExistingName::Empty {
                at: at as u32,
                text: value.to_string(),
            });
        } else {
            return ExistingName::Kept;
        }
    }
    empty.unwrap_or(ExistingName::None)
}

const COMPLETION_PROOF: &str = "__dygnosis_metadata_site__";

#[derive(Clone, Copy)]
enum MetadataKind {
    Equation,
    Declaration,
}

struct CompletionSite {
    kind: MetadataKind,
    group: Option<usize>,
    span: Span,
    prefix: String,
    suffix: String,
}

impl CompletionSite {
    fn completion(&self, file: &str, value: &str) -> MetadataCompletion {
        let value_at = self.prefix.len();
        MetadataCompletion {
            label: match self.kind {
                MetadataKind::Equation => "name",
                MetadataKind::Declaration => "long_name",
            },
            edit: NameTagEdit {
                file: file.to_string(),
                span: self.span,
                new_text: format!("{}{value}{}", self.prefix, self.suffix),
            },
            value: value_at..value_at + value.len(),
        }
    }
}

/// Repair only one recognised metadata group in a snapshot. The parser and
/// source map must then prove that it is a counted equation or a declaration.
/// This permits unfinished prefixes without guessing through other recovery.
pub(crate) fn metadata_completion(
    ws: &mut Workspace,
    root: &str,
    file: &str,
    cursor: u32,
) -> Option<MetadataCompletion> {
    ws.input_revision(root)?;
    let file = ws.document_key(file);
    let doc = ws.source_document(root, &file)?;
    let source = doc.source();
    let tokens = doc.written_tokens();
    let sites = completion_sites_in(source, cursor as usize, &tokens);
    let expression_end = sites.iter().any(|site| site.group.is_none())
        && copied_model_leaf_end(ws, root, &file, source, cursor, &tokens);
    for site in sites {
        if expression_end && site.group.is_none() {
            continue;
        }
        #[cfg(test)]
        METADATA_PROOF_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
        let proof = site.completion(&file, COMPLETION_PROOF);
        let mut candidate = ws.snapshot_with_root_settings(root);
        apply_edits(&mut candidate, std::slice::from_ref(&proof.edit))?;
        let Some(mut model) = candidate.effective_model_snapshot(root) else {
            continue;
        };
        let Some(mut report) = candidate.expand_report_snapshot(root) else {
            continue;
        };
        let proof_value = Span::new(
            proof.edit.span.start as usize + proof.value.start,
            proof.edit.span.start as usize + proof.value.end,
        );
        let selected_declarations = declaration_proof_rows(
            &model,
            &report,
            &file,
            candidate.get_source(&file)?,
            proof_value,
        );
        // A declaration being typed at EOF has no semicolon yet. Complete
        // only that selected statement in the proof; acceptance still inserts
        // metadata alone. A later statement or any other recovery stays unsafe.
        if matches!(site.kind, MetadataKind::Declaration)
            && matches!(model.parse_issues.as_slice(), [issue]
                if matches!(&issue.kind, crate::engine::language::model::ParseIssueKind::MissingDeclSemi { next_span: None, .. }))
            && !selected_declarations.is_empty()
            && selected_declarations.iter().all(|&index| {
                let written = &model.written_declarations[index];
                written.statement_id + 1 == model.statements.len()
                    && !model.statements[written.statement_id].complete
            })
        {
            let repaired = format!("{};", candidate.get_source(&file)?);
            candidate.update_document(&file, repaired);
            model = candidate.effective_model_snapshot(root)?;
            report = candidate.expand_report_snapshot(root)?;
        }
        if !report.model_map.complete
            || crate::engine::diagnostics::check_writing::model_structure_incomplete(&model)
            || !candidate.find_unresolved_includes(root).is_empty()
        {
            continue;
        }
        let value = match site.kind {
            MetadataKind::Equation => {
                let (aggregate, heterogeneous) = counted_rows(&model, &report)?;
                let rows: Vec<_> = aggregate.iter().chain(&heterogeneous).collect();
                let mut shared = HashMap::new();
                for row in &rows {
                    *shared.entry(span_key(row.origin)).or_insert(0) += 1;
                }
                let matching: Vec<_> = rows
                    .into_iter()
                    .filter(|row| {
                        row.origin.origin_uri.as_deref() == Some(file.as_str())
                            && row.origin.written_span.start <= site.span.start
                            && site.span.start < row.origin.written_span.end
                            && model.written_equations.iter().any(|written| {
                                written.token_range.start == row.id
                                    && written.equation.tag_map.get("name").map(String::as_str)
                                        == Some(COMPLETION_PROOF)
                            })
                    })
                    .collect();
                if matching.len() != 1 || !can_edit(matching[0].origin, &shared) {
                    continue;
                }
                let origin = matching[0].origin;
                let delta = proof.edit.new_text.len() as i64
                    - (proof.edit.span.end - proof.edit.span.start) as i64;
                let Ok(original_end) = usize::try_from(origin.written_span.end as i64 - delta)
                else {
                    continue;
                };
                if original_end > source.len() {
                    continue;
                }
                let original_groups =
                    leading_groups(source, origin.written_span.start as usize, original_end);
                if original_groups.iter().any(|&(open, close)| {
                    match literal_value(source, open, close, "name", COMPLETION_PROOF) {
                        ExistingName::Kept => true,
                        ExistingName::Empty { .. } => site.group != Some(open),
                        ExistingName::None => false,
                    }
                }) {
                    continue;
                }
                let mut taken = reserved_names(&model, &HashSet::from([matching[0].id]));
                taken.remove(COMPLETION_PROOF);
                allocate(&taken)
            }
            MetadataKind::Declaration => {
                let matching: Vec<_> = declaration_proof_rows(
                    &model,
                    &report,
                    &file,
                    candidate.get_source(&file)?,
                    proof_value,
                )
                .into_iter()
                .map(|index| {
                    (
                        &model.written_declarations[index],
                        &report.model_map.declarations[index],
                    )
                })
                .collect();
                let Some((first, occurrence)) = matching.first() else {
                    continue;
                };
                let name = model.name(first.declaration.name);
                if matching.iter().any(|(written, other)| {
                    other.anchor != occurrence.anchor
                        || model.name(written.declaration.name) != name
                }) {
                    continue;
                }
                // Reject an insertion before an existing TeX name or before
                // an option group. Dynare orders TeX before per-name options.
                let anchor = occurrence.anchor.as_ref()?;
                let old_suffix = tokenize(source.get(anchor.span.end as usize..)?);
                let after_tex = usize::from(
                    old_suffix
                        .first()
                        .is_some_and(|token| token.kind == TokenKind::Latex),
                );
                if site.group.is_none()
                    && old_suffix
                        .get(after_tex)
                        .is_some_and(|token| token.kind == TokenKind::LParen)
                {
                    continue;
                }
                if old_suffix.first().is_some_and(|token| {
                    matches!(token.kind, TokenKind::Latex | TokenKind::LParen)
                        && anchor.span.end as usize + token.span.start as usize
                            >= site.span.start as usize
                        && matches!(
                            source.as_bytes().get(site.span.start as usize),
                            Some(b' ') | Some(b';') | None
                        )
                }) {
                    continue;
                }
                name.to_string()
            }
        };
        let completion = site.completion(&file, &value);
        if collision_safe(ws, root, std::slice::from_ref(&completion.edit)).is_ok() {
            return Some(completion);
        }
    }
    None
}

/// Generic metadata cannot follow a literal identifier in a model expression.
/// Uncertain, generated, repeated and incomplete sources keep the edited proof.
fn copied_model_leaf_end(
    ws: &mut Workspace,
    root: &str,
    file: &str,
    source: &str,
    cursor: u32,
    tokens: &[Token],
) -> bool {
    let index = tokens.partition_point(|token| token.span.end < cursor);
    let Some(raw) = tokens
        .get(index)
        .filter(|token| token.kind == TokenKind::Ident && token.span.end == cursor)
    else {
        return false;
    };
    let positions = ws.effective_positions(root, file, raw.span.start);
    let [start] = positions.as_slice() else {
        return false;
    };
    let span = Span {
        start: *start,
        end: *start + raw.span.end - raw.span.start,
    };
    let mapped = ws.map_effective_segments(root, span);
    if !matches!(mapped.as_slice(), [segment]
        if segment.file.as_deref() == Some(file) && segment.span == raw.span)
    {
        return false;
    }
    let Some(model) = ws.effective_model_snapshot(root) else {
        return false;
    };
    let Some(report) = ws.expand_report_snapshot(root) else {
        return false;
    };
    if !report.complete || !report.model_map.complete {
        return false;
    }
    let mut overlaps = model
        .expanded_tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| token.span.start < span.end && span.start < token.span.end);
    let Some((order, token)) = overlaps.next() else {
        return false;
    };
    if overlaps.next().is_some()
        || token.kind != TokenKind::Ident
        || token.span != span
        || token.text(&model.source) != raw.text(source)
    {
        return false;
    }
    use crate::engine::language::constructor::DataTreeScope;
    let Some(usage) = model.model_expression_uses.iter().find(|usage| {
        usage.parse_order == order
            && usage.span == span
            && matches!(
                usage.scope,
                DataTreeScope::Dynamic | DataTreeScope::Heterogeneous(_)
            )
    }) else {
        return false;
    };
    if !model.written_equations.iter().any(|row| {
        row.equation.active_tokens.contains(&order)
            && [row.equation.lhs_expr, row.equation.rhs_expr]
                .into_iter()
                .flatten()
                .flat_map(|expr| model.exprs.walk_idents(expr))
                .any(|read| read.name == usage.name && read.span == usage.span)
    }) {
        return false;
    }
    let Some(emitted) = &token.emitted else {
        return token.lexeme.is_none();
    };
    if emitted
        .source
        .text
        .get(emitted.span.start as usize..emitted.span.end as usize)
        != Some(raw.text(source))
    {
        return false;
    }
    let mut next_emitted = emitted.span.start;
    let mut next_written = raw.span.start;
    let first = emitted
        .source
        .origins
        .partition_point(|origin| origin.emitted.end <= emitted.span.start);
    for origin in emitted.source.origins[first..]
        .iter()
        .take_while(|origin| origin.emitted.start < emitted.span.end)
    {
        if crate::engine::control::cancelled() {
            return false;
        }
        let start = origin.emitted.start.max(emitted.span.start);
        let end = origin.emitted.end.min(emitted.span.end);
        if !origin.copied || start != next_emitted || end <= start {
            return false;
        }
        let part = Span {
            start: origin.written.start + start - origin.emitted.start,
            end: origin.written.start + end - origin.emitted.start,
        };
        let mut mapped_bytes = 0;
        for segment in ws.map_effective_segments(root, part) {
            if segment.file.as_deref() != Some(file)
                || segment.span.start != next_written
                || segment.span.end <= segment.span.start
                || segment.span.end > raw.span.end
            {
                return false;
            }
            mapped_bytes += segment.span.end - segment.span.start;
            next_written = segment.span.end;
        }
        if mapped_bytes != end - start {
            return false;
        }
        next_emitted = end;
    }
    next_emitted == emitted.span.end && next_written == raw.span.end
}

/// The marker alone is not a proof: a user can already have that literal
/// label elsewhere. Bind it to the inserted value in the mapped symbol's
/// immediate per-name group and its owning statement.
fn declaration_proof_rows(
    model: &Model,
    report: &ExpandReport,
    file: &str,
    source: &str,
    value: Span,
) -> Vec<usize> {
    model
        .written_declarations
        .iter()
        .zip(&report.model_map.declarations)
        .enumerate()
        .filter(|(_, (written, occurrence))| {
            matches!(
                written.written_kind.as_str(),
                "var" | "varexo" | "varexo_det" | "parameters"
            ) && written.declaration.long_name.as_deref() == Some(COMPLETION_PROOF)
                && occurrence.anchor.as_ref().is_some_and(|anchor| {
                    anchor.file.as_deref() == Some(file)
                        && source.get(anchor.span.start as usize..anchor.span.end as usize)
                            == Some(model.name(written.declaration.name))
                        && declaration_value_span(source, anchor.span) == Some(value)
                })
                && report
                    .model_map
                    .statements
                    .get(written.statement_id)
                    .is_some_and(|statement| {
                        statement.segments.iter().any(|segment| {
                            segment.file.as_deref() == Some(file)
                                && segment.span.start <= value.start
                                && value.end <= segment.span.end
                        })
                    })
        })
        .map(|(index, _)| index)
        .collect()
}

fn declaration_value_span(source: &str, symbol: Span) -> Option<Span> {
    let suffix = source.get(symbol.end as usize..)?;
    let tokens = tokenize(suffix);
    let next = usize::from(tokens.first()?.kind == TokenKind::Latex);
    let token = tokens.get(next)?;
    if token.kind != TokenKind::LParen {
        return None;
    }
    let open = symbol.end as usize + token.span.start as usize;
    let close = group_close(source, open, b')')?;
    let interior = &source[open + 1..close];
    tokenize(interior).windows(3).find_map(|entry| {
        (entry[0].kind == TokenKind::Ident
            && entry[0].text(interior) == "long_name"
            && entry[1].kind == TokenKind::Eq
            && entry[2].kind == TokenKind::String)
            .then(|| {
                Span::new(
                    open + 1 + entry[2].span.start as usize + 1,
                    open + 1 + entry[2].span.end as usize - 1,
                )
            })
    })
}

#[cfg(test)]
fn completion_sites(source: &str, cursor: usize) -> Vec<CompletionSite> {
    completion_sites_in(source, cursor, &metadata_tokens(source))
}

fn completion_sites_in(source: &str, cursor: usize, tokens: &[Token]) -> Vec<CompletionSite> {
    if cursor > source.len() || !source.is_char_boundary(cursor) {
        return Vec::new();
    }
    let groups = completion_groups(tokens, cursor);
    let at = tokens.partition_point(|token| token.span.end <= cursor as u32);
    let inside_token = tokens
        .get(at)
        .is_some_and(|token| token.span.start < cursor as u32);
    if (inside_token && groups.is_empty()) || cursor_in_comment(source, cursor) {
        return Vec::new();
    }
    let mut sites = Vec::new();
    let mut inside_group = false;
    for (index, close) in groups {
        let token = &tokens[index];
        let (kind, key, delimiter) = match token.kind {
            TokenKind::LBrack => (MetadataKind::Equation, "name", b']'),
            TokenKind::LParen => (MetadataKind::Declaration, "long_name", b')'),
            _ => continue,
        };
        let open = token.span.start as usize;
        inside_group |= close.is_none_or(|close| cursor <= close);
        if let Some(site) = group_completion_site(source, cursor, open, close, kind, key, delimiter)
        {
            sites.push(site);
        }
    }
    // Ordinary insertion requires a token boundary. Strings, TeX, macro
    // expressions, and identifiers being typed do not become metadata sites.
    if inside_group || inside_token {
        return sites;
    }
    sites.push(CompletionSite {
        kind: MetadataKind::Equation,
        group: None,
        span: Span::new(cursor, cursor),
        prefix: "[name='".into(),
        suffix: "'] ".into(),
    });
    sites.push(CompletionSite {
        kind: MetadataKind::Declaration,
        group: None,
        span: Span::new(cursor, cursor),
        prefix: " (long_name='".into(),
        suffix: "')".into(),
    });
    sites
}

fn group_completion_site(
    source: &str,
    cursor: usize,
    open: usize,
    close: Option<usize>,
    kind: MetadataKind,
    key: &str,
    delimiter: u8,
) -> Option<CompletionSite> {
    let end = close.unwrap_or(cursor);
    if end < open + 1 || cursor < open + 1 {
        return None;
    }
    if let Some(close) = close {
        match literal_value(source, open, close, key, COMPLETION_PROOF) {
            ExistingName::Empty { at, text } => {
                let value_at = text.find(COMPLETION_PROOF)?;
                // The cursor must be on the metadata key or its empty value.
                let tokens = tokenize(&source[open + 1..close]);
                let key_token = tokens.iter().find(|token| {
                    token.kind == TokenKind::Ident && token.text(&source[open + 1..close]) == key
                })?;
                let key_at = open + 1 + key_token.span.start as usize;
                let entry_end = tokens
                    .iter()
                    .find(|token| {
                        token.kind == TokenKind::Comma && token.span.start >= key_token.span.end
                    })
                    .map(|token| open + 1 + token.span.start as usize)
                    .unwrap_or(close);
                if cursor < key_at || cursor > entry_end {
                    return None;
                }
                let at = at as usize;
                // Completion ranges contain the request position. Whitespace
                // after an empty key can stay before a value inserted there;
                // a typed quote or key prefix is copied into the replacement.
                let (span, before, after) = if cursor >= at && source[at..cursor].trim().is_empty()
                {
                    (Span::new(cursor, cursor), "", "")
                } else {
                    let start = cursor.min(at);
                    let end = cursor.max(at);
                    if source[start..end].contains(['\r', '\n']) {
                        return None;
                    }
                    (
                        Span::new(start, end),
                        if cursor < at { &source[cursor..at] } else { "" },
                        if cursor > at { &source[at..cursor] } else { "" },
                    )
                };
                return Some(CompletionSite {
                    kind,
                    group: Some(open),
                    span,
                    prefix: format!("{before}{}", &text[..value_at]),
                    suffix: format!("{}{after}", &text[value_at + COMPLETION_PROOF.len()..]),
                });
            }
            ExistingName::Kept => return None,
            ExistingName::None => {}
        }
    }
    let interior = source.get(open + 1..end)?;
    let tokens = tokenize(interior);
    let relative_cursor = cursor.saturating_sub(open + 1);
    let start = tokens
        .iter()
        .filter(|token| {
            token.kind == TokenKind::Comma && token.span.end as usize <= relative_cursor
        })
        .map(|token| token.span.end as usize)
        .max()
        .unwrap_or(0);
    let next_comma = tokens
        .iter()
        .find(|token| {
            token.kind == TokenKind::Comma && token.span.start as usize >= relative_cursor
        })
        .map(|token| token.span.start as usize)
        .unwrap_or(interior.len());
    let entry = interior.get(start..next_comma)?;
    let entry_tokens: Vec<_> = tokenize(entry)
        .into_iter()
        .filter(|token| token.kind != TokenKind::Eof)
        .collect();
    let base = open + 1 + start;
    let (replace, prefix) = if entry_tokens.is_empty() {
        (
            Span::new(cursor.min(end), cursor.min(end)),
            format!("{key}='"),
        )
    } else {
        let first = &entry_tokens[0];
        if first.kind != TokenKind::Ident || !key.starts_with(first.text(entry)) {
            return None;
        }
        if entry_tokens
            .get(1)
            .is_some_and(|token| token.kind != TokenKind::Eq)
        {
            return None;
        }
        if entry_tokens.len() > 3 {
            return None;
        }
        if let Some(value) = entry_tokens.get(2)
            && (value.kind != TokenKind::String
                || !matches!(value.text(entry), "'" | "\"" | "''" | "\"\""))
        {
            return None;
        }
        let last = entry_tokens.last()?;
        // Replacing a typed prefix must preserve comments; decline a prefix
        // containing them rather than deleting that source text.
        for pair in entry_tokens.windows(2) {
            if !entry[pair[0].span.end as usize..pair[1].span.start as usize]
                .trim()
                .is_empty()
            {
                return None;
            }
        }
        (
            Span::new(
                base + first.span.start as usize,
                base + last.span.end as usize,
            ),
            format!("{key}='"),
        )
    };
    if cursor < replace.start as usize || cursor > next_comma + base {
        return None;
    }
    let mut suffix = if close.is_some() {
        "'".to_string()
    } else {
        format!("'{}", delimiter as char)
    };
    let mut replace = replace;
    if (replace.end as usize) < cursor {
        let tail = source.get(replace.end as usize..cursor)?;
        if tail.contains(['\r', '\n']) {
            return None;
        }
        suffix.push_str(tail);
        replace.end = cursor as u32;
    }
    Some(CompletionSite {
        kind,
        group: Some(open),
        span: replace,
        prefix,
        suffix,
    })
}

fn cursor_in_comment(source: &str, cursor: usize) -> bool {
    let bytes = source.as_bytes();
    let mut at = 0;
    let mut quote = None;
    while at < cursor {
        if let Some(delimiter) = quote {
            if bytes[at] == delimiter {
                quote = None;
            }
            at += 1;
        } else if matches!(bytes[at], b'\'' | b'"' | b'$') {
            quote = Some(bytes[at]);
            at += 1;
        } else if bytes.get(at..at + 2) == Some(b"/*") {
            let end = source[at + 2..]
                .find("*/")
                .map(|length| at + 4 + length)
                .unwrap_or(source.len());
            if cursor < end {
                return true;
            }
            at = end;
        } else if bytes.get(at..at + 2) == Some(b"//") || bytes[at] == b'%' {
            let end = source[at..]
                .find('\n')
                .map(|length| at + length)
                .unwrap_or(source.len());
            if cursor <= end {
                return true;
            }
            at = end;
        } else {
            at += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_metadata_refusal_retains_the_failed_source_or_revision_check() {
        // Guards discarding the reason when every generated declaration is uneditable.
        let root = "C:/metadata/context/root.mod";
        let mut workspace = Workspace::new();
        workspace.update_document(root, "@#define NAME=\"y\"\nvar @{NAME};\nmodel; y=0; end;");
        let set = crate::engine::diagnostics::check_in_workspace_with_origins(&mut workspace, root);
        let context = set
            .diagnostics
            .iter()
            .find(|note| note.code == "I209")
            .and_then(|note| note.writing.as_ref())
            .unwrap();
        let cause = long_name_plan_captured(&mut workspace, root, context)
            .err()
            .expect("generated name must withhold its metadata edit");
        assert!(
            cause.contains("generated") || cause.contains("verified written name"),
            "{cause}"
        );
        let mut stale = context.clone();
        stale.input_revision = "changed".into();
        let cause = long_name_plan_captured(&mut workspace, root, &stale)
            .err()
            .unwrap();
        assert!(cause.contains("revision"), "{cause}");
    }

    #[test]
    fn literal_model_leaf_completion_does_not_inject_metadata_proofs() {
        // Guards a request at an ordinary model identifier's end reparsing two
        // impossible metadata edits, including when the identifier is included.
        let root = "C:/metadata/leaf/root.mod";
        let child = "C:/metadata/leaf/shared.inc";
        for (root_source, child_source, file, needle) in [
            (
                "@#define unrelated=1\n@#include \"shared.inc\"\nvar y;model;y=p+y(-1);end;",
                "parameters p;p=0.9;",
                root,
                "y=p",
            ),
            (
                "@#define unrelated=1\nvar y;parameters p;p=0.9;model;\n@#include \"shared.inc\"\nend;",
                "y=p*y(-1);\n",
                child,
                "y=p",
            ),
        ] {
            let mut workspace = Workspace::new();
            workspace.update_document(child, child_source);
            workspace.update_document(root, root_source);
            let text = if file == root {
                root_source
            } else {
                child_source
            };
            let cursor = (text.find(needle).unwrap() + needle.len()) as u32;
            METADATA_PROOF_ATTEMPTS.with(|attempts| attempts.set(0));
            assert!(metadata_completion(&mut workspace, root, file, cursor).is_none());
            assert_eq!(
                METADATA_PROOF_ATTEMPTS.with(std::cell::Cell::get),
                0,
                "literal model leaves cannot acquire equation or declaration metadata"
            );
        }
    }

    #[test]
    fn uncertain_leaf_ends_and_valid_metadata_keep_the_edited_proof() {
        // Guards the fast rejection accepting generated or mixed executions as
        // one literal leaf, or suppressing valid and unfinished metadata sites.
        let root = "C:/metadata/fallback/root.mod";
        let child = "C:/metadata/fallback/shared.inc";
        for (marked, expected) in [
            ("@#define i=1\nvar y1;model;y|@{i}=0;end;", None),
            ("@#define i=1\nvar y1;model;y@{i}|=0;end;", None),
            ("var y;model;y|=0;", None),
            ("var y;model;\n@#for i in 1:2\ny|=0;\n@#endfor\nend;", None),
            (
                "var y;\n@#for i in 1:2\n@#if i==1\n@#define HEAD=\"parameters\"\n@#else\n@#define HEAD=\"model; y=\"\n@#endif\n@{HEAD} p|;\n@#if i==2\nend;\n@#endif\n@#endfor\n",
                None,
            ),
            ("var y|;model;y=0;end;", Some("long_name")),
            ("var y;model;|y=0;end;", Some("name")),
            ("var y(long_name=|);model;y=0;end;", Some("long_name")),
            ("var y;model;[name=|]y=0;end;", Some("name")),
        ] {
            let cursor = marked.find('|').unwrap() as u32;
            let source = marked.replacen('|', "", 1);
            let mut workspace = Workspace::new();
            workspace.update_document(root, source);
            METADATA_PROOF_ATTEMPTS.with(|attempts| attempts.set(0));
            let completion = metadata_completion(&mut workspace, root, root, cursor);
            assert_eq!(
                completion.as_ref().map(|item| item.label),
                expected,
                "{marked}"
            );
            assert!(
                METADATA_PROOF_ATTEMPTS.with(std::cell::Cell::get) > 0,
                "uncertain and valid sites need their existing proof: {marked}"
            );
        }
        let mut workspace = Workspace::new();
        workspace.update_document(child, "y=p;");
        workspace.update_document(
            root,
            "var y;parameters p;model;\n@#include \"shared.inc\"\n@#include \"shared.inc\"\nend;",
        );
        METADATA_PROOF_ATTEMPTS.with(|attempts| attempts.set(0));
        assert!(metadata_completion(&mut workspace, root, child, 1).is_none());
        assert!(METADATA_PROOF_ATTEMPTS.with(std::cell::Cell::get) > 0);
    }

    #[test]
    fn completion_group_index_keeps_nested_and_unfinished_group_boundaries() {
        // Guards changed completion boundaries for nested, crossed, unfinished,
        // quoted and commented delimiters while replacing repeated suffix lexing.
        for source in [
            "var y(long_name='x()'); model; [name='eq[1]']y=max(y(-1),1); end;",
            "([)] ] unmatched( [name='tail'",
            "var y (long_name= /* ) ] */ ''); // [ (\nmodel; [name=",
            "@#define text = \"[(])\"\nvar y; model; y=y(-1); [name='x']y=0; end;",
        ] {
            let tokens = tokenize(source);
            for cursor in 0..=source.len() {
                let expected: Vec<_> = tokens
                    .iter()
                    .enumerate()
                    .rev()
                    .filter_map(|(index, token)| {
                        let delimiter = match token.kind {
                            TokenKind::LParen => b')',
                            TokenKind::LBrack => b']',
                            _ => return None,
                        };
                        let open = token.span.start as usize;
                        let close = group_close(source, open, delimiter);
                        (open < cursor && close.is_none_or(|close| cursor <= close + 1))
                            .then_some((index, close))
                    })
                    .collect();
                assert_eq!(
                    completion_groups(&tokens, cursor),
                    expected,
                    "{source} at {cursor}"
                );
            }
        }
        let source = "var y (long_name=\nmodel; [name=";
        let cursor = source.len();
        let sites = completion_sites(source, cursor);
        assert!(
            sites
                .iter()
                .any(|site| matches!(site.kind, MetadataKind::Equation)
                    && site.group == Some(source.find('[').unwrap()))
        );
        assert!(completion_sites("model; /* [name= */ y=0;", "model; /* [name=".len()).is_empty());
    }

    #[test]
    fn completion_does_not_relex_each_closed_expression_group() {
        // Guards quadratic suffix lexing when completion follows hundreds of
        // ordinary equations with nested function and timing parentheses.
        let mut source = String::new();
        for id in 1..=300 {
            source.push_str(&format!("x{id}=max(x{id}(-1),x{id}(-2));\n"));
        }
        source.push_str("last_identifier");
        METADATA_LEXED_BYTES.with(|bytes| bytes.set(0));
        assert!(completion_sites(&source, source.len() - 1).is_empty());
        assert_eq!(
            METADATA_LEXED_BYTES.with(std::cell::Cell::get),
            source.len(),
            "closed expression groups require one full-source lexer pass"
        );
    }

    // Allocator tests exercise all rows; the editor entry point always validates
    // a single note's revision-bound scope before calling the row planner.
    fn all_rows_plan(ws: &mut Workspace, uri: &str) -> Option<NameTagPlan> {
        let model = ws.get_effective_model(uri)?;
        let rows: Vec<_> = model
            .equations
            .iter()
            .chain(
                model
                    .heterogeneous_models
                    .iter()
                    .flat_map(|block| &block.equations),
            )
            .map(|equation| equation.parse_order)
            .collect();
        equation_name_plan_rows(ws, uri, &rows)
    }

    fn apply(source: &str, edits: &[(Span, &str)]) -> String {
        let mut ordered: Vec<(Span, &str)> = edits.to_vec();
        ordered.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
        let mut out = source.to_string();
        for (span, text) in ordered {
            out.replace_range(span.start as usize..span.end as usize, text);
        }
        out
    }

    fn planned(source: &str) -> Option<(String, String)> {
        let mut ws = Workspace::new();
        let uri = r"C:\dygnosis-equation-names\plan.mod";
        ws.update_document(uri, source);
        let plan = all_rows_plan(&mut ws, uri)?;
        let edits: Vec<(Span, String)> = plan
            .edits
            .iter()
            .map(|edit| (edit.span, edit.new_text.clone()))
            .collect();
        let pairs: Vec<(Span, &str)> = edits
            .iter()
            .map(|(span, text)| (*span, text.as_str()))
            .collect();
        Some((plan.title, apply(source, &pairs)))
    }

    #[test]
    fn fills_an_empty_name_and_keeps_other_tags() {
        let source = include_str!("../../../tests/fixtures/equation_names/tags.mod");
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags");
        assert_eq!(
            edited,
            include_str!("../../../tests/fixtures/equation_names/tags.named.mod")
        );
    }

    #[test]
    fn an_if_branch_names_each_equation() {
        let source = "\
var y, z;
@#if 1
model;
y = 1;
z = 2;
end;
@#endif
";
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags");
        let model_at = edited.find("model;").unwrap();
        let first = edited.find("[name='eq1']").unwrap();
        let second = edited.find("[name='eq2']").unwrap();
        assert!(model_at < first && first < second, "{edited}");
        assert!(edited.contains("y = 1;"));
        assert!(edited.contains("z = 2;"));
    }

    #[test]
    fn an_if_branch_with_a_local_names_the_counted_equation() {
        let source = "\
var y;
@#if 1
model;
# z = 1;
y = z;
end;
@#endif
";
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags");
        let local = edited.find("# z = 1;").unwrap();
        let named = edited.find("[name='eq1']").unwrap();
        assert!(local < named, "{edited}");
        assert!(
            edited.contains("[name='eq1'] y = z;") || edited.contains("[name='eq1']\ny = z;"),
            "{edited}"
        );
        assert!(!edited[..=local].contains("[name="), "{edited}");
    }

    #[test]
    fn a_for_with_an_inner_if_is_a_copy() {
        let source = "\
var y;
@#define once = 1:1
model;
@#for i in once
@#if 1
y = @{i};
@#else
y = 0;
@#endif
@#endfor
end;
";
        assert!(
            planned(source).is_none(),
            "a one-iteration loop stays unedited"
        );
    }

    #[test]
    fn a_for_copy_is_skipped_and_keeps_its_number() {
        let source = include_str!("../../../tests/fixtures/equation_names/for_copy.mod");
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags (2 skipped)");
        assert_eq!(
            edited,
            include_str!("../../../tests/fixtures/equation_names/for_copy.named.mod")
        );
    }

    #[test]
    fn a_name_on_a_skipped_loop_is_still_taken() {
        let source = include_str!("../../../tests/fixtures/equation_names/taken.mod");
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags");
        assert_eq!(
            edited,
            include_str!("../../../tests/fixtures/equation_names/taken.named.mod")
        );
    }

    #[test]
    fn cross_scope_names_visit_aggregate_then_dimensions() {
        let source = include_str!("../../../tests/fixtures/equation_names/collision.mod");
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags");
        assert_eq!(
            edited,
            include_str!("../../../tests/fixtures/equation_names/collision.named.mod")
        );
    }

    #[test]
    fn one_iteration_loop_is_skipped() {
        let source = "\
var y;
@#define is = 1:1
model;
y = y(-1);
@#for i in is
y = y(-1);
@#endfor
end;
";
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags (1 skipped)");
        assert!(edited.contains("[name='eq1'] y = y(-1);"));
        assert!(edited.contains("@#for i in is\ny = y(-1);"));
    }

    #[test]
    fn a_file_of_only_loop_copies_has_no_plan() {
        let source = include_str!("../../../tests/fixtures/equation_names/only_for.mod");
        assert!(planned(source).is_none());
    }

    #[test]
    fn a_shared_include_is_skipped_and_keeps_its_number() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/equation_names/shared_root.mod");
        let inc = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/equation_names/shared_eq.inc");
        let root_text = std::fs::read_to_string(&root)
            .unwrap()
            .replace("\r\n", "\n");
        let inc_text = std::fs::read_to_string(&inc).unwrap().replace("\r\n", "\n");
        let mut ws = Workspace::new();
        let root_uri = root.to_string_lossy();
        ws.update_document(&root_uri, &root_text);
        ws.update_document(&inc.to_string_lossy(), &inc_text);
        let plan = all_rows_plan(&mut ws, &root_uri).expect("action");
        assert_eq!(plan.title, "Add equation tags (2 skipped)");
        assert_eq!(plan.edits.len(), 1);
        let edit = &plan.edits[0];
        assert_eq!(
            crate::engine::workspace::include_resolver::normalize_uri(&edit.file),
            crate::engine::workspace::include_resolver::normalize_uri(&root_uri)
        );
        let edited = apply(&root_text, &[(edit.span, edit.new_text.as_str())]);
        let expected = include_str!("../../../tests/fixtures/equation_names/shared_root.named.mod")
            .replace("\r\n", "\n");
        assert_eq!(edited, expected);
        assert_eq!(
            ws.get_source(&inc.to_string_lossy()).unwrap(),
            inc_text.as_str()
        );
    }

    #[test]
    fn a_unique_include_is_edited_in_that_file() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/equation_names/one_inc.mod");
        let inc = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/equation_names/one_eq.inc");
        let root_text = std::fs::read_to_string(&root)
            .unwrap()
            .replace("\r\n", "\n");
        let inc_text = std::fs::read_to_string(&inc).unwrap().replace("\r\n", "\n");
        let mut ws = Workspace::new();
        let root_uri = root.to_string_lossy();
        let inc_uri = inc.to_string_lossy();
        ws.update_document(&root_uri, &root_text);
        ws.update_document(&inc_uri, &inc_text);
        let plan = all_rows_plan(&mut ws, &root_uri).expect("action");
        assert_eq!(plan.title, "Add equation tags");
        assert_eq!(plan.edits.len(), 1);
        let edit = &plan.edits[0];
        assert_eq!(
            crate::engine::workspace::include_resolver::normalize_uri(&edit.file),
            crate::engine::workspace::include_resolver::normalize_uri(&inc_uri)
        );
        let edited = apply(&inc_text, &[(edit.span, edit.new_text.as_str())]);
        let expected = include_str!("../../../tests/fixtures/equation_names/one_eq.named.inc")
            .replace("\r\n", "\n");
        assert_eq!(edited, expected);
    }

    #[test]
    fn an_equation_from_two_files_is_skipped() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/equation_names/mixed.mod");
        let inc = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/equation_names/piece.inc");
        let root_text = std::fs::read_to_string(&root)
            .unwrap()
            .replace("\r\n", "\n");
        let inc_text = std::fs::read_to_string(&inc).unwrap().replace("\r\n", "\n");
        let mut ws = Workspace::new();
        let root_uri = root.to_string_lossy();
        ws.update_document(&root_uri, &root_text);
        ws.update_document(&inc.to_string_lossy(), &inc_text);
        let plan = all_rows_plan(&mut ws, &root_uri).expect("action");
        assert_eq!(plan.title, "Add equation tags (1 skipped)");
        assert_eq!(plan.edits.len(), 1);
        let edit = &plan.edits[0];
        let edited = apply(&root_text, &[(edit.span, edit.new_text.as_str())]);
        assert!(edited.contains("[name='eq1'] y = y(-1);"));
        assert!(edited.contains("y =\n@#include \"piece.inc\""));
        assert_eq!(ws.get_source(&inc.to_string_lossy()).unwrap(), inc_text);
    }

    #[test]
    fn rejected_local_tag_does_not_reserve_name() {
        let source = "\
var y;
model;
[name='eq1']
# x = 1;
y = y(-1);
end;
";
        let (title, edited) = planned(source).expect("action");
        assert_eq!(title, "Add equation tags");
        assert!(edited.contains("[name='eq1']\n# x = 1;"));
        assert!(edited.contains("[name='eq1'] y = y(-1);"));
    }

    #[test]
    fn a_taken_suffix_moves_to_the_next_free_name() {
        let source = "\
heterogeneity_dimension d;
var y;
var(heterogeneity=d) c;
model;
[name='eq1']
y = y(-1);
[name='eq2']
y = y(-1);
end;
model(heterogeneity=d);
c = c(-1);
end;
";
        let (_, edited) = planned(source).expect("action");
        assert!(edited.contains("[name='eq1']\ny = y(-1);"));
        assert!(edited.contains("[name='eq2']\ny = y(-1);"));
        assert!(edited.contains("[name='eq3'] c = c(-1);"));
    }
}
