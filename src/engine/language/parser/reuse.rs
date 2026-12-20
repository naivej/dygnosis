//! Reuse a complete plain parse only when a change leaves its syntax intact.

use super::{Arc, ExprId, ExprKind, Model, Token, TokenKind};
use crate::engine::language::{lexer::parse_numeric_literal, macro_source::MacroSource};

struct ChangedNumber {
    assignment: usize,
    id: ExprId,
    value: f64,
}

type Changes = smallvec::SmallVec<[ChangedNumber; 1]>;

impl ChangedNumber {
    // The only changed bytes are digits of direct top-level parameter RHSs.
    // A direct number cannot have a parent expression. Parser consumers
    // of assignment values protect the entire prefix they have observed.
    fn find(model: &Model, old: &str, new: &str) -> Option<Changes> {
        if old.len() != new.len()
            || old.len() > 256 * 1024
            || !model.const_fold_errors.is_empty()
            || !model.opaque_tokens.is_empty()
            || model.parameter_input_count == model.param_assignments.len()
            || old.contains('@')
        {
            return None;
        }
        let mut cursor = 0;
        let mut changes = Changes::new();
        // Walk disjoint parts of the source. Each complete literal must
        // pass before the first write or a claim on the retained input.
        while old.as_bytes()[cursor..] != new.as_bytes()[cursor..] {
            if crate::engine::control::cancelled() {
                return None;
            }
            let i = old.as_bytes()[cursor..]
                .iter()
                .zip(&new.as_bytes()[cursor..])
                .position(|(a, b)| a != b)?;
            let change = Self::at(model, old, new, cursor + i)?;
            let span = model.exprs.get(change.id).span;
            if (span.start as usize) < cursor {
                return None;
            }
            cursor = span.end as usize;
            changes.push(change);
        }
        (!changes.is_empty()).then_some(changes)
    }

    fn at(model: &Model, old: &str, new: &str, first: usize) -> Option<Self> {
        let assignment = model
            .param_assignments
            .partition_point(|a| a.span.end as usize <= first);
        let row = model.param_assignments.get(assignment)?;
        if assignment < model.parameter_input_count || row.native {
            return None;
        }
        let id = row.expr?;
        let node = model.exprs.get(id);
        let [_, eq, number] = model.expanded_tokens.get(row.active_tokens.clone())? else {
            return None;
        };
        let syntax = model.assignment_syntax.get(&id)?;
        if !matches!(node.kind, ExprKind::Number)
            || !syntax.full_rhs
            || !syntax.written_plain_number
            || eq.kind != TokenKind::Eq
            || number.kind != TokenKind::Number
            || number.span != node.span
            || number.lexeme.is_some()
            || node.interned.is_none()
        {
            return None;
        }
        let range = node.span.start as usize..node.span.end as usize;
        let previous = old.get(range.clone())?;
        let next = new.get(range.clone())?;
        if !range.contains(&first)
            || previous != row.expression
            || !previous
                .bytes()
                .zip(next.bytes())
                .all(|(a, b)| a == b || a.is_ascii_digit() && b.is_ascii_digit())
        {
            return None;
        }
        let value = parse_numeric_literal(next).filter(|v| v.is_finite())?;
        Some(Self {
            assignment,
            id,
            value,
        })
    }

    fn apply(self, model: &mut Model, new: &str) {
        let span = model.exprs.get(self.id).span;
        let text = &new[span.start as usize..span.end as usize];
        model.param_assignments[self.assignment].expression = text.into();
        model.exprs.update_literal(self.id, self.value);
        model.numeric_literal_texts.insert(self.id, text.into());
        model.numeric_literals.insert(self.id, self.value);
        model.history.literal_edits.push(span);
    }

    fn invalidate_values(model: &mut Model) {
        model.local_diagnostics = Default::default();
        model.callbacks = Default::default();
        // Structural checks see the same numeric token, separators and
        // identifier runs. Never retain messages or edits quoting old text.
        model.parse_diagnostics.retain_if(Vec::is_empty);
        // Declaration sites, timing and companion mentions contain no
        // assignment values. Every identifier and its byte range still
        // matches. The workspace resolves the mentions against current files.
    }
}

/// Keep just the preceding model until the next standalone expansion.
/// Transfers require exclusive ownership. A retained MCP revision can
/// instead supply an independent copy after the same input checks.
pub(crate) struct ReusableBody {
    prior: Arc<Model>,
    changed: Changes,
    next: Arc<String>,
}

impl ReusableBody {
    pub(crate) fn candidate(model: &Arc<Model>, next: &Arc<String>) -> Option<Self> {
        let original = model.macro_source.as_ref()?;
        if !model.parse_completed
            || !model.parse_issues.is_empty()
            || !model.shape_refuses.is_empty()
            || model.macro_incomplete()
            || model.macro_discarded.is_some()
            || model.analysis_context.is_some()
            || model.invocation_analysis.is_some()
            || !original.is_plain()
        {
            return None;
        }
        let [.., last, eof] = &*model.expanded_tokens else {
            return None;
        };
        let statement = model.statements.last()?;
        let end = last.span.end as usize;
        if last.kind != TokenKind::Semi
            || eof.kind != TokenKind::Eof
            || !statement.complete
            || statement.native
            || statement.token_range.end != model.expanded_tokens.len() - 1
        {
            return None;
        }
        let changed = if original.original.get(..end)? == next.get(..end)? {
            Changes::new()
        } else {
            ChangedNumber::find(model, &original.original, next)?
        };
        // Keep the last code line intact. Appending code, an unterminated
        // block comment or a directive must re-enter the parser.
        let notes = |tail: &str| {
            // W060 checks for raw macro markers even inside comments.
            if tail.contains('@') {
                return false;
            }
            let mut lines = tail.split(['\r', '\n']);
            lines
                .next()
                .is_some_and(|s| s.trim_matches([' ', '\t']).is_empty())
                && lines.all(|line| {
                    let line = line.trim_start_matches([' ', '\t']);
                    line.is_empty() || line.starts_with("//") || line.starts_with('%')
                })
        };
        (notes(&original.original[end..]) && notes(&next[end..])).then(|| Self {
            prior: Arc::clone(model),
            changed,
            next: Arc::clone(next),
        })
    }

    /// The two snapshots share one retention lifetime. Only this path
    /// may copy immutable indices while the original is still in use.
    #[cfg(feature = "mcp-reuse")]
    pub(crate) fn fork_literal(
        model: &Arc<Model>,
        next: &Arc<String>,
        claim: impl FnOnce() -> bool,
    ) -> Option<Self> {
        if model.expanded_tokens.len() > 65_536 {
            return None;
        }
        let mut body = Self::candidate(model, next)?;
        if !body.changes_value() || !claim() {
            return None;
        }
        // Only the retained-input adapter copies. The editor still moves
        // exclusive syntax through the same token and work checks.
        body.prior = Arc::new(model.fork_for_literal());
        Some(body)
    }

    pub(crate) fn changes_value(&self) -> bool {
        !self.changed.is_empty()
    }

    pub(crate) fn prepare_lexer(&mut self, next: &mut MacroSource) {
        if !next.is_plain() || !Arc::ptr_eq(&self.next, &next.original) {
            return;
        }
        if self.changes_value() {
            if let Some(old) = self.prior.macro_source.as_ref() {
                next.reuse_plain_boundaries(old);
            }
        } else if let Some(model) = Arc::get_mut(&mut self.prior)
            && let Some(old) = model.macro_source.as_mut().and_then(Arc::get_mut)
        {
            let last = &model.expanded_tokens[model.expanded_tokens.len() - 2];
            next.move_plain_tokens(old, last.span);
        }
    }

    pub(super) fn recover(self, next: &MacroSource) -> Option<Model> {
        if !Arc::ptr_eq(&self.next, &next.original) {
            return None;
        }
        let mut model = Arc::try_unwrap(self.prior).ok()?;
        model.history.literal_edits.clear();
        if !self.changed.is_empty() {
            for change in self.changed {
                change.apply(&mut model, &next.normalized);
            }
            ChangedNumber::invalidate_values(&mut model);
        }
        Some(model)
    }

    // Native lines can retokenize the input. Match all parser offsets
    // before accepting the old syntax. Only EOF can move. A rejected body
    // is discarded, so any new emission receipts can be installed in place.
    pub(super) fn refresh_tokens(model: &mut Model, tokens: &[Token]) -> bool {
        let (Some((eof, body)), Some((old_eof, old_body))) =
            (tokens.split_last(), model.expanded_tokens.split_last_mut())
        else {
            return false;
        };
        if eof.kind != TokenKind::Eof || body.len() != old_body.len() {
            return false;
        }
        for (i, (new, old)) in body.iter().zip(old_body).enumerate() {
            if (i % 256 == 0 && crate::engine::control::cancelled())
                || new.kind != old.kind
                || new.span != old.span
                || new.lexeme != old.lexeme
                || new.expanded_adjacent_next != old.expanded_adjacent_next
                || new.glue_left != old.glue_left
                || new.comment_context != old.comment_context
            {
                return false;
            }
            if new.emitted.is_some()
                || old.emitted.is_some()
                || new.output_prepaid != old.output_prepaid
            {
                old.clone_from(new);
            }
        }
        old_eof.clone_from(eof);
        true
    }
}
