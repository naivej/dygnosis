use std::collections::{HashMap, HashSet};

use crate::engine::comparison::ModelDiff;

use super::schema::*;

/// Multiplication overflow is a limit, never permission for unbounded work.
pub fn alignment_availability(before: usize, after: usize, cells: usize) -> Availability {
    if before.checked_mul(after).is_some_and(|work| work <= cells) {
        Availability::Complete
    } else {
        Availability::LimitExceeded
    }
}

impl SemanticDiff {
    pub fn charge_token_alignment(&mut self, before: usize, after: usize) -> Availability {
        charge(
            &mut self.work.token_alignment_cells,
            before,
            after,
            self.budgets.token_alignment_cells,
        )
    }
    pub fn charge_source_alignment(&mut self, before: usize, after: usize) -> Availability {
        charge(
            &mut self.work.source_alignment_cells,
            before,
            after,
            self.budgets.source_alignment_cells,
        )
    }
}

fn charge(used: &mut usize, before: usize, after: usize, limit: usize) -> Availability {
    let Some(cells) = before
        .checked_mul(after)
        .and_then(|cells| used.checked_add(cells))
    else {
        return Availability::LimitExceeded;
    };
    if cells > limit {
        return Availability::LimitExceeded;
    }
    *used = cells;
    Availability::Complete
}

fn json_bytes<T: serde::Serialize>(value: &T) -> usize {
    // Count the serializer's actual escaped bytes without materializing a
    // JSON buffer for each row, hunk, reference or display-only projection.
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut size = Count(0);
    serde_json::to_writer(&mut size, value)
        .map(|_| size.0)
        .unwrap_or(usize::MAX)
}
fn detail_bytes(diff: &ModelDiff) -> usize {
    diff.semantic
        .rows
        .iter()
        .map(json_bytes)
        .chain(diff.semantic.references.iter().map(json_bytes))
        .chain(
            diff.source_changes
                .files
                .iter()
                .flat_map(|file| file.hunks.iter().map(json_bytes)),
        )
        .fold(0, usize::saturating_add)
}

fn add_limit(
    limits: &mut Vec<ComparisonLimit>,
    code: &str,
    reason: &str,
    omitted: usize,
    owner: &str,
) {
    if omitted == 0 {
        return;
    }
    if let Some(existing) = limits.iter_mut().find(|limit| limit.code == code) {
        existing.omitted = Some(existing.omitted.unwrap_or(0).saturating_add(omitted));
    } else {
        let mut limit = ComparisonLimit::new(code, reason, owner);
        limit.omitted = Some(omitted);
        limits.push(limit);
    }
}

/// Apply comparison-wide reference, hunk and optional serialized-detail caps.
/// Complete captured-file actions survive hunk omission. Legacy rows survive
/// every cap; the resulting availability cannot imply a complete review.
pub fn enforce_output_budget(diff: &mut ModelDiff) {
    let cap = diff.semantic.budgets.references_per_side;
    let mut counts = [0_usize; 2];
    let old_references = diff.semantic.references.len();
    diff.semantic.references.retain(|reference| {
        let side = if reference.side == Side::Before { 0 } else { 1 };
        counts[side] += 1;
        counts[side] <= cap
    });
    let omitted_references = old_references - diff.semantic.references.len();
    add_limit(
        &mut diff.semantic.limits,
        "reference_limit",
        "Direct equation references were omitted; the reference list is partial.",
        omitted_references,
        "semantic_equations",
    );
    if omitted_references > 0 {
        diff.semantic.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
        add_limit(
            &mut diff.coverage.limits,
            "reference_limit",
            "Direct equation references were omitted; the comparison detail is partial.",
            omitted_references,
            "semantic_equations",
        );
    }

    let mut remaining_hunks = diff.semantic.budgets.source_hunks;
    for file in &mut diff.source_changes.files {
        let keep = file.hunks.len().min(remaining_hunks);
        remaining_hunks -= keep;
        let omitted = file.hunks.len() - keep;
        file.hunks.truncate(keep);
        omit_hunks(file, omitted, "source_hunk_limit");
    }

    let display = take_display_runs(&mut diff.semantic.rows);
    let limit = diff.semantic.budgets.serialized_output_bytes;
    let mut bytes = detail_bytes(diff);
    let mut omitted_rows = 0;
    let mut omitted_reference_bytes = 0;
    let mut omitted_hunk_bytes = 0;
    let mut omitted_highlights = 0;
    // Remove optional highlights first, retaining exact expression text.
    if bytes > limit {
        for row in &mut diff.semantic.rows {
            let old_size = json_bytes(row);
            for expression in &mut row.expressions {
                if ![&expression.before, &expression.after]
                    .into_iter()
                    .flatten()
                    .any(|side| side.runs.iter().any(|run| run.role != TokenRole::Unchanged))
                {
                    continue;
                }
                for side in [&mut expression.before, &mut expression.after]
                    .into_iter()
                    .flatten()
                {
                    side.runs = vec![TokenRun {
                        text: side.text.clone(),
                        role: TokenRole::Unchanged,
                    }];
                }
                expression.availability = Availability::LimitExceeded;
                expression.highlight_basis = HighlightBasis::None;
                expression.reason = Some("Serialized detail limit; exact expression text is retained without highlights.".into());
                omitted_highlights += 1;
            }
            bytes = bytes
                .saturating_sub(old_size)
                .saturating_add(json_bytes(row));
        }
    }
    while bytes > limit && !diff.semantic.references.is_empty() {
        let reference = diff.semantic.references.pop().expect("nonempty");
        bytes = bytes.saturating_sub(json_bytes(&reference));
        omitted_reference_bytes += 1;
    }
    for file in diff.source_changes.files.iter_mut().rev() {
        let mut omitted = 0;
        while bytes > limit && !file.hunks.is_empty() {
            let hunk = file.hunks.pop().expect("nonempty");
            bytes = bytes.saturating_sub(json_bytes(&hunk));
            omitted += 1;
        }
        omit_hunks(file, omitted, "serialized_output_limit");
        omitted_hunk_bytes += omitted;
    }
    while bytes > limit && !diff.semantic.rows.is_empty() {
        let row = diff.semantic.rows.pop().expect("nonempty");
        bytes = bytes.saturating_sub(json_bytes(&row));
        omitted_rows += 1;
    }
    add_limit(
        &mut diff.semantic.limits,
        "highlight_output_limit",
        "Some expression highlights were omitted by the serialized detail limit. Exact expression text remains available for retained rows.",
        omitted_highlights,
        "semantic_diff",
    );
    if omitted_highlights > 0 {
        diff.semantic.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
    }
    add_limit(
        &mut diff.semantic.limits,
        "serialized_output_limit",
        "Some model changes were omitted by the serialized detail limit.",
        omitted_rows,
        "semantic_diff",
    );
    add_limit(
        &mut diff.semantic.limits,
        "reference_output_limit",
        "References were omitted by the serialized detail limit.",
        omitted_reference_bytes,
        "semantic_equations",
    );
    if omitted_rows > 0 || omitted_reference_bytes > 0 || omitted_hunk_bytes > 0 {
        diff.semantic.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
        diff.coverage.limits.push(ComparisonLimit::new(
            "detail_output_partial",
            "Optional comparison detail was omitted by an output limit.",
            "semantic_diff",
        ));
    }
    // Recount only when repair changes a serialized pointer, row or limit.
    let mut final_bytes = if repair_reference_links(diff) {
        detail_bytes(diff)
    } else {
        bytes
    };
    let mut additional_rows = 0;
    while final_bytes > limit && !diff.semantic.rows.is_empty() {
        let row = diff.semantic.rows.pop().expect("nonempty");
        final_bytes = final_bytes.saturating_sub(json_bytes(&row));
        additional_rows += 1;
    }
    add_limit(
        &mut diff.semantic.limits,
        "serialized_output_limit",
        "Some model changes were omitted by the serialized detail limit.",
        additional_rows,
        "semantic_diff",
    );
    if additional_rows > 0 {
        diff.semantic.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
        // References to a condition-only equation cannot outlive its optional
        // semantic row. Removing each reference frees more bytes than its
        // row-link omission notice requires.
        if repair_reference_links(diff) {
            final_bytes = detail_bytes(diff);
        }
    }
    if diff
        .source_changes
        .files
        .iter()
        .any(|file| file.availability != Availability::Complete)
        && !diff.source_changes.files.is_empty()
    {
        diff.source_changes.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
    }
    restore_display_runs(diff, display, limit.saturating_sub(final_bytes));
}

struct DisplayRuns {
    row: usize,
    expression: usize,
    side: Side,
    runs: Vec<TokenRun>,
}

fn take_display_runs(rows: &mut [SemanticRow]) -> Vec<DisplayRuns> {
    let mut display = Vec::new();
    for (row, detail) in rows.iter_mut().enumerate() {
        for (expression, detail) in detail.expressions.iter_mut().enumerate() {
            for (side, value) in [
                (Side::Before, &mut detail.before),
                (Side::After, &mut detail.after),
            ] {
                if let Some(runs) = value.as_mut().and_then(|value| value.display_runs.take()) {
                    display.push(DisplayRuns {
                        row,
                        expression,
                        side,
                        runs,
                    });
                }
            }
        }
    }
    display
}

fn restore_display_runs(diff: &mut ModelDiff, display: Vec<DisplayRuns>, mut remaining: usize) {
    // Repaired links and their explanations take precedence over display data.
    for display in display {
        let Some(detail) = diff
            .semantic
            .rows
            .get_mut(display.row)
            .and_then(|row| row.expressions.get_mut(display.expression))
            .filter(|detail| detail.availability != Availability::LimitExceeded)
        else {
            continue;
        };
        let value = match display.side {
            Side::Before => &mut detail.before,
            Side::After => &mut detail.after,
        };
        if let Some(value) = value {
            let exact = json_bytes(value);
            value.display_runs = Some(display.runs);
            let extra = json_bytes(value).saturating_sub(exact);
            if extra <= remaining {
                remaining -= extra;
            } else {
                value.display_runs = None;
            }
        }
    }
}

fn repair_reference_links(diff: &mut ModelDiff) -> bool {
    if diff.semantic.references.is_empty()
        && diff.semantic.rows.iter().all(|r| r.references.is_empty())
    {
        return false;
    }
    let mut changed = false;
    let retained_rows: HashSet<_> = diff
        .semantic
        .rows
        .iter()
        .map(|row| row.pointer.as_str())
        .collect();
    let old_count = diff.semantic.references.len();
    diff.semantic.references.retain(|reference| {
        reference.equation_pointer == reference.pointer
            || retained_rows.contains(reference.equation_pointer.as_str())
    });
    let omitted = old_count - diff.semantic.references.len();
    if omitted > 0 {
        changed = true;
        diff.semantic.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
        for limits in [&mut diff.semantic.limits, &mut diff.coverage.limits] {
            add_limit(
                limits,
                "reference_target_output_limit",
                "References to omitted semantic equation rows were omitted; remaining reference targets are retained.",
                omitted,
                "semantic_equations",
            );
        }
    }
    let retained: HashMap<_, _> = diff
        .semantic
        .references
        .iter_mut()
        .enumerate()
        .map(|(index, reference)| {
            let pointer = format!("/semantic/references/{index}");
            changed |= pointer != reference.pointer;
            let old = std::mem::replace(&mut reference.pointer, pointer);
            (old, reference.pointer.clone())
        })
        .collect();
    for reference in &mut diff.semantic.references {
        if let Some(pointer) = retained.get(&reference.equation_pointer)
            && *pointer != reference.equation_pointer
        {
            changed = true;
            reference.equation_pointer.clone_from(pointer);
        }
    }
    for row in &mut diff.semantic.rows {
        let old_count = row.references.len();
        row.references.retain_mut(|pointer| {
            let Some(current) = retained.get(pointer) else {
                changed = true;
                return false;
            };
            if current != pointer {
                changed = true;
                pointer.clone_from(current);
            }
            true
        });
        add_limit(
            &mut row.limits,
            "references_partial",
            "Direct equation references for this row were omitted.",
            old_count - row.references.len(),
            "semantic_equations",
        );
    }
    changed
}
fn omit_hunks(file: &mut SourceFileChange, omitted: usize, code: &str) {
    if omitted == 0 {
        return;
    }
    file.omitted_hunks = Some(file.omitted_hunks.unwrap_or(0).saturating_add(omitted));
    file.availability = Availability::Partial;
    add_limit(
        &mut file.limits,
        code,
        "Source hunks were omitted; the captured-file text diff remains available when exact_text_available is true.",
        omitted,
        "source_changes",
    );
}
