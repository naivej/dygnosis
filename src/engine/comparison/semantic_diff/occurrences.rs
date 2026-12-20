//! Conservative comparison of accepted facts within proven execution contexts.
//! Producer token claims prevent supporting Commands from owning a field twice.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Range;

use crate::engine::comparison::ModelDiff;
use crate::engine::language::model::{ExecutionStep, Model, Statement};

use super::*;

#[derive(Clone, Debug)]
pub struct FactField {
    pub name: String,
    pub label: String,
    pub value: FieldState,
    pub facet: ChangeFacet,
    pub is_expression: bool,
    /// False only when optional comparison work exhausted its budget. This is
    /// distinct from a real retained model value whose state is Unknown.
    pub comparison_available: bool,
}

impl FactField {
    pub fn new(name: &str, label: &str, value: FieldState, facet: ChangeFacet) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            value,
            facet,
            is_expression: false,
            comparison_available: true,
        }
    }
    pub fn expression(mut self) -> Self {
        self.is_expression = true;
        self
    }
    pub fn unavailable(mut self) -> Self {
        self.comparison_available = false;
        self
    }
}

#[derive(Clone, Debug)]
pub struct CapturedFact {
    pub family: SemanticFamily,
    pub role: String,
    /// Resolved, ordered target components. No source offset or parser index.
    pub key: Vec<String>,
    pub side: RowSide,
    pub fields: Vec<FactField>,
    /// Only ranges already owned by a named producer. They may include target
    /// tokens, but must not cover options whose values the producer omitted.
    pub claims: Vec<Range<usize>>,
    pub limits: Vec<ComparisonLimit>,
    pub count_unit: CountUnit,
    /// A one-sided default header adds no fact beyond its retained children.
    /// Keep it for paired option comparisons and for ownership claims.
    pub presence_implied_by_children: bool,
}

impl CapturedFact {
    pub fn new(family: SemanticFamily, role: &str, key: Vec<String>, side: RowSide) -> Self {
        Self {
            family,
            role: role.into(),
            key,
            side,
            fields: Vec::new(),
            claims: Vec::new(),
            limits: Vec::new(),
            count_unit: CountUnit::AcceptedOccurrence,
            presence_implied_by_children: false,
        }
    }
}

/// Statements can own thousands of equation bodies. Keep their disjoint
/// half-open intervals indexed by start, including when several producers
/// submit claims out of source order or repeat a smaller range.
type ClaimsByStatement = BTreeMap<usize, BTreeMap<usize, usize>>;

#[derive(Default)]
pub struct TokenClaims {
    /// Shared optional retained-expression traversal/materialization account.
    pub expression_work: super::expression_values::RetainedExpressionWork,
    before: ClaimsByStatement,
    after: ClaimsByStatement,
}

impl TokenClaims {
    pub fn with_expression_budget(detail_bytes: usize) -> Self {
        Self {
            expression_work: super::expression_values::RetainedExpressionWork::new(detail_bytes),
            ..Self::default()
        }
    }
    pub fn claim(&mut self, side: Side, statement_id: usize, mut range: Range<usize>) {
        let map = match side {
            Side::Before => &mut self.before,
            Side::After => &mut self.after,
        };
        if range.is_empty() {
            return;
        }
        let ranges = map.entry(statement_id).or_default();
        if let Some((&start, &end)) = ranges.range(..=range.start).next_back()
            && end >= range.start
        {
            if end >= range.end {
                return;
            }
            range.start = start;
        }
        while let Some((&start, &end)) = ranges.range(range.start..=range.end).next() {
            range.end = range.end.max(end);
            ranges.remove(&start);
        }
        ranges.insert(range.start, range.end);
    }
    fn for_statement(&self, side: Side, id: usize) -> Option<&BTreeMap<usize, usize>> {
        match side {
            Side::Before => self.before.get(&id),
            Side::After => self.after.get(&id),
        }
    }

    pub(super) fn ranges(&self, side: Side, id: usize) -> impl Iterator<Item = Range<usize>> + '_ {
        self.for_statement(side, id)
            .into_iter()
            .flatten()
            .map(|(&start, &end)| start..end)
    }

    pub fn contains(&self, side: Side, statement_id: usize, token: usize) -> bool {
        #[cfg(test)]
        TOKEN_LOOKUPS.update(|n| n + 1);
        self.for_statement(side, statement_id)
            .and_then(|ranges| ranges.range(..=token).next_back())
            .is_some_and(|(_, end)| token < *end)
    }
}

pub fn statement_text(model: &Model, range: Range<usize>) -> Option<String> {
    let tokens = model.expanded_tokens.get(range)?;
    Some(crate::engine::language::parser::join_lexemes(
        &model.source,
        tokens,
    ))
}

pub fn statement_side(model: &Model, id: usize, label: &str, scope: ComparisonScope) -> RowSide {
    let mut side = RowSide::named(label, scope.clone());
    if let Some(statement) = model
        .statements
        .get(id)
        .filter(|statement| statement.id == id)
    {
        side.occurrence = Some(statement.token_range.start);
        side.context = Some(StatementContext {
            kind: statement.kind.as_str().into(),
            name: statement.name.clone(),
            execution_order: execution_order(model, id),
            scope,
            pointer: None,
        });
        side.provenance = Some(OccurrenceProvenance {
            span: statement.keyword_span,
            parse_order: Some(statement.token_range.start),
            equation_id: None,
            statement_id: Some(id),
        });
    }
    side
}

#[cfg(test)]
thread_local! { static SCANNED_POSITIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub fn execution_order(model: &Model, id: usize) -> usize {
    if let Some(steps) = model.ordered_statement_steps() {
        return steps.get(id).copied().unwrap_or(id);
    }
    model
        .execution_steps
        .iter()
        .position(|step| {
            #[cfg(test)]
            SCANNED_POSITIONS.update(|n| n + 1);
            matches!(step, ExecutionStep::Statement(value) if *value == id)
        })
        .unwrap_or(id)
}

pub fn parent_at_order(model: &Model, order: usize) -> Option<usize> {
    let candidates = model.statement_candidates_at(order);
    if model.ordered_statement_steps().is_some() {
        return candidates.first().map(|s| s.id);
    }
    let mut parents = candidates.iter().filter(|statement| {
        #[cfg(test)]
        SCANNED_POSITIONS.update(|n| n + 1);
        statement.token_range.contains(&order)
    });
    let parent = parents.next()?;
    parents.next().is_none().then_some(parent.id)
}

/// Evidence for one side of a comparison. Every producer consults the same
/// executed positions. Owned models may have been edited since parsing, so
/// build this from the current facts and keep it only for this comparison.
pub struct CheckedModel<'a> {
    pub model: &'a Model,
    refused_local_parents: std::collections::HashSet<usize>,
    orders: Vec<usize>,
    written: Vec<u32>,
    // Sorted starts with the greatest end through each position.
    shape_ends: Vec<(usize, usize)>,
}

impl<'a> CheckedModel<'a> {
    fn new(model: &'a Model) -> Self {
        let mut result = Self {
            model,
            refused_local_parents: Default::default(),
            orders: Vec::new(),
            written: Vec::new(),
            shape_ends: Vec::new(),
        };
        for row in &model.written_equations {
            #[cfg(test)]
            SCANNED_POSITIONS.update(|n| n + 1);
            if row.equation.is_local
                && row
                    .equation
                    .lhs_expr
                    .is_none_or(|target| !model.valid_model_local_targets.contains(&target))
            {
                result.refused_local_parents.insert(row.statement_id);
            }
        }
        for refusal in &model.shape_refuses {
            if let Some(range) = &refusal.parse_execution {
                result.shape_ends.push((range.start, range.end));
            }
            result.orders.extend(refusal.parse_order);
        }
        result.shape_ends.sort_unstable();
        let mut end = 0;
        for (_, through) in &mut result.shape_ends {
            end = end.max(*through);
            *through = end;
        }

        // Repeated macro expansions share a span. Prefer all recorded
        // executions of that span. Only an unmapped issue has byte reach.
        let mut issues: HashMap<_, _> = model
            .parse_issues
            .iter()
            .map(|issue| (issue.span, false))
            .collect();
        for &(span, order) in &model.parse_issue_orders {
            #[cfg(test)]
            ISSUE_ORDER_VISITS.update(|n| n + 1);
            if let Some(mapped) = issues.get_mut(&span) {
                result.orders.push(order);
                *mapped = true;
            }
        }
        result.written.extend(
            issues
                .into_iter()
                .filter_map(|(span, mapped)| (!mapped).then_some(span.start)),
        );
        result.written.extend(
            model
                .const_fold_errors
                .iter()
                .map(|(span, _, _)| span.start),
        );
        for equation in &model.steady_state_equations {
            if equation.steady_state_targets.iter().any(|target| {
                !target.action_attempted || !model.steady_state_target_is_valid(target)
            }) {
                result.orders.push(equation.parse_order);
            }
        }
        result.orders.extend(
            model
                .histval
                .iter()
                .chain(&model.filter_initial_state)
                .filter(|entry| !entry.accepted_assignment)
                .map(|entry| entry.active_tokens.start),
        );
        result.orders.sort_unstable();
        result.written.sort_unstable();
        result
    }

    /// Presentation records can survive parser recovery. Withhold command
    /// claims and correspondence for them, retaining accepted child facts.
    pub fn accepts(&self, statement: &Statement) -> bool {
        let tokens = &statement.token_range;
        statement.complete
            && !statement.native
            && statement.name != "verbatim"
            && !self
                .model
                .constructor_refused_statements
                .contains(&statement.id)
            && !self.refused_local_parents.contains(&statement.id)
            && self
                .orders
                .get(self.orders.partition_point(|&p| p < tokens.start))
                .is_none_or(|&p| p >= tokens.end)
            && self
                .written
                .get(self.written.partition_point(|&p| p < statement.span.start))
                .is_none_or(|&p| p >= statement.span.end)
            && self.shape_ends[..self
                .shape_ends
                .partition_point(|&(start, _)| start < tokens.end)]
                .last()
                .is_none_or(|&(_, end)| end <= tokens.start)
    }
}

type Signature<'a> = (
    &'static str,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);
fn signature(statement: &Statement) -> Signature<'_> {
    (
        statement.kind.as_str(),
        &statement.name,
        statement.category.as_deref(),
        statement.subtype.as_deref(),
        statement.dimension.as_deref(),
    )
}

#[derive(Hash, PartialEq, Eq)]
enum StepKind<'a> {
    Statement(Signature<'a>),
    Native(&'a str),
}

// Most signatures and captured facts occur just once on each side.
type Positions = [smallvec::SmallVec<[usize; 1]>; 2];

fn step_tokens(model: &Model, index: usize) -> &[crate::engine::language::lexer::Token] {
    let ExecutionStep::Statement(id) = model.execution_steps[index] else {
        return &[];
    };
    model
        .expanded_tokens
        .get(model.statements[id].token_range.clone())
        .unwrap_or_default()
}

fn step_text(model: &Model, index: usize) -> String {
    #[cfg(test)]
    ANCHOR_JOINS.update(|n| n + 1);
    crate::engine::language::parser::join_lexemes(&model.source, step_tokens(model, index))
}

/// Equal token streams produce the same joined statement. Emitted native
/// lines have extra boundary rules, so leave them to the full joiner.
fn same_step(before: &Model, a: usize, after: &Model, b: usize) -> bool {
    #[cfg(test)]
    ANCHOR_COMPARISONS.update(|n| n + 1);
    let old = step_tokens(before, a);
    let new = step_tokens(after, b);
    old.len() == new.len()
        && old.iter().zip(new).all(|(x, y)| {
            x.lexeme.is_none()
                && y.lexeme.is_none()
                && x.kind == y.kind
                && x.glue_left == y.glue_left
                && x.text(&before.source) == y.text(&after.source)
        })
        || step_text(before, a) == step_text(after, b)
}

/// Paired IDs are private capture-local proof. Full unchanged execution text
/// supplies anchors, including native barriers. Unique signatures pair only
/// inside the same surrounding anchors; repeated changed contexts do not pair.
pub struct ParentPairs<'a> {
    pub before: CheckedModel<'a>,
    pub after: CheckedModel<'a>,
    pub before_to_after: BTreeMap<usize, usize>,
    after_to_before: BTreeMap<usize, usize>,
}

#[cfg(test)]
thread_local! {
    static PAIRING_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ISSUE_ORDER_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TOKEN_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static GROWN_STEP_LISTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static ANCHOR_COMPARISONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ANCHOR_JOINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> ParentPairs<'a> {
    pub fn new(before: &'a Model, after: &'a Model) -> Self {
        #[cfg(test)]
        PAIRING_RUNS.update(|runs| runs + 1);
        let before = CheckedModel::new(before);
        let after = CheckedModel::new(after);
        let pairs = Self::pair(&before, &after);
        Self {
            before,
            after,
            after_to_before: pairs.iter().map(|(&a, &b)| (b, a)).collect(),
            before_to_after: pairs,
        }
    }

    fn pair(old_model: &CheckedModel<'a>, new_model: &CheckedModel<'a>) -> BTreeMap<usize, usize> {
        let (before, after) = (old_model.model, new_model.model);
        // Group by borrowed signatures first. A unique calibration or block
        // with unchanged lexemes needs no rendered string on either side.
        let mut groups: HashMap<StepKind<'a>, Positions> = HashMap::new();
        let mut aligned = before.execution_steps.len() == after.execution_steps.len();
        let mut steps = |checked: &CheckedModel<'a>, side: usize| {
            let model = checked.model;
            model
                .execution_steps
                .iter()
                .enumerate()
                .map(|(i, step)| {
                    let (kind, accepted) = match step {
                        ExecutionStep::Statement(id) => {
                            let statement = &model.statements[*id];
                            (
                                StepKind::Statement(signature(statement)),
                                checked.accepts(statement).then_some(*id),
                            )
                        }
                        ExecutionStep::Opaque(span) => (
                            StepKind::Native(
                                model
                                    .source
                                    .get(span.start as usize..span.end as usize)
                                    .unwrap_or_default(),
                            ),
                            None,
                        ),
                    };
                    let positions = groups.entry(kind).or_default();
                    if aligned && side == 1 {
                        aligned = positions[0].get(positions[1].len()) == Some(&i)
                            && (matches!(step, ExecutionStep::Opaque(_))
                                || positions[0].len() == 1);
                    }
                    #[cfg(test)]
                    if positions[side].len() == positions[side].capacity() {
                        GROWN_STEP_LISTS.update(|n| n + 1);
                    }
                    positions[side].push(i);
                    // Until proven equal, distinct side labels never match.
                    (accepted, side)
                })
                .collect::<Vec<_>>()
        };
        let mut old = steps(old_model, 0);
        let mut new = steps(new_model, 1);
        // Every signature occurs once at the same position on both sides.
        // Native steps have identical text and positions. Any surviving
        // anchors must therefore be aligned. Even inside a changed region
        // the unique accepted counterparts are exactly the zipped pairs.
        if aligned {
            return old
                .into_iter()
                .zip(new)
                .filter_map(|((a, _), (b, _))| a.zip(b))
                .collect();
        }
        let mut anchors = Vec::new();
        let mut link = |[left, right]: &Positions| {
            if left.is_empty() || right.is_empty() {
                return;
            }
            // Use one equality label per joined text, including repetitions.
            // Only a single occurrence on each side can delimit a region.
            let label = left[0] + 2;
            for &i in left {
                old[i].1 = label;
            }
            for &i in right {
                new[i].1 = label;
            }
            if let ([a], [b]) = (&left[..], &right[..]) {
                anchors.push((*a, *b));
            }
        };
        for (kind, positions) in groups {
            let [left, right] = &positions;
            if left.is_empty() || right.is_empty() {
                continue;
            }
            if matches!(kind, StepKind::Native(_)) {
                link(&positions);
            } else if let ([a], [b]) = (&left[..], &right[..]) {
                if same_step(before, *a, after, *b) {
                    link(&positions);
                }
            } else {
                let mut by_text: HashMap<String, Positions> = HashMap::new();
                for (side, model) in [before, after].into_iter().enumerate() {
                    for &index in &positions[side] {
                        by_text.entry(step_text(model, index)).or_default()[side].push(index);
                    }
                }
                for equal in by_text.values() {
                    link(equal);
                }
            }
        }
        anchors.sort_unstable();
        // Crossing anchors represent order edits. They cannot delimit a proof
        // region, so retain only anchors whose order is unchanged on both sides.
        let mut suffix_min = vec![usize::MAX; anchors.len() + 1];
        for i in (0..anchors.len()).rev() {
            suffix_min[i] = suffix_min[i + 1].min(anchors[i].1);
        }
        let mut prefix_max = None;
        let anchors: Vec<_> = anchors
            .iter()
            .enumerate()
            .filter_map(|(i, &(a, b))| {
                let keep = prefix_max.is_none_or(|max| max < b) && b < suffix_min[i + 1];
                prefix_max = Some(prefix_max.map_or(b, |max: usize| max.max(b)));
                keep.then_some((a, b))
            })
            .collect();
        let mut pairs = BTreeMap::new();
        let mut starts = (0, 0);
        for (end_old, end_new) in anchors
            .iter()
            .copied()
            .chain(std::iter::once((old.len(), new.len())))
        {
            let left = &old[starts.0..end_old];
            let right = &new[starts.1..end_new];
            if left
                .iter()
                .map(|(_, text)| text)
                .eq(right.iter().map(|(_, text)| text))
            {
                for ((a, _), (b, _)) in left.iter().zip(right) {
                    if let (Some(a), Some(b)) = (a, b) {
                        pairs.insert(*a, *b);
                    }
                }
            } else {
                let mut groups: BTreeMap<Signature, Positions> = BTreeMap::new();
                for (model, list, side) in [(before, left, 0), (after, right, 1)] {
                    for (id, _) in list {
                        if let Some(id) = id {
                            groups.entry(signature(&model.statements[*id])).or_default()[side]
                                .push(*id);
                        }
                    }
                }
                for group in groups.values() {
                    if let ([a], [b]) = (&group[0][..], &group[1][..]) {
                        pairs.insert(*a, *b);
                    }
                }
            }
            if let (Some((Some(a), _)), Some((Some(b), _))) = (old.get(end_old), new.get(end_new)) {
                pairs.insert(*a, *b);
            }
            starts = (end_old.saturating_add(1), end_new.saturating_add(1));
        }
        pairs
    }
}

fn parent(fact: &CapturedFact) -> Option<usize> {
    fact.side.provenance.as_ref()?.statement_id
}

/// Reuse accepted parent correspondence for display and navigation, including unchanged
/// parents with no output row. This does not pair children or add token claims.
pub(super) fn populate_context(pairs: &ParentPairs<'_>, diff: &mut ModelDiff) {
    fn boundaries(checked: &CheckedModel<'_>) -> BTreeMap<usize, [String; 2]> {
        let model = checked.model;
        model
            .statements
            .iter()
            .filter_map(|statement| {
                let observable = statement.kind
                    == crate::engine::language::model::StatementKind::Command
                    && matches!(statement.name.as_str(), "varobs" | "varexobs");
                if (statement.kind != crate::engine::language::model::StatementKind::Block
                    && !observable)
                    || statement.token_range.len() > 10_000
                    || !checked.accepts(statement)
                {
                    return None;
                }
                Some((
                    statement.id,
                    [
                        statement_text(
                            model,
                            if observable {
                                statement.token_range.start..statement.token_range.start + 1
                            } else {
                                statement.opener_range.clone()
                            },
                        )?,
                        statement_text(
                            model,
                            statement
                                .token_range
                                .end
                                .checked_sub(if observable { 1 } else { 2 })?
                                ..statement.token_range.end,
                        )?,
                    ],
                ))
            })
            .collect()
    }
    let (before, after) = (pairs.before.model, pairs.after.model);
    let old = boundaries(&pairs.before);
    let new = boundaries(&pairs.after);
    for index in 0..diff.semantic.rows.len() {
        let row = &mut diff.semantic.rows[index];
        for (side, model, own, opposite, pairs) in [
            (&mut row.before, before, &old, &new, &pairs.before_to_after),
            (&mut row.after, after, &new, &old, &pairs.after_to_before),
        ] {
            let Some(side) = side else {
                continue;
            };
            let Some(id) = side
                .provenance
                .as_ref()
                .and_then(|proof| proof.statement_id)
                .or_else(|| {
                    // Legacy shock rows retain written spans rather than child
                    // execution receipts. A unique containing block can supply
                    // display and source context; it never pairs or claims a child.
                    if row.family != SemanticFamily::Shocks {
                        return None;
                    }
                    let span = side.provenance.as_ref()?.span;
                    let name = side.scope.block.as_deref()?.split('(').next()?;
                    let mut parents = model.statements.iter().filter(|statement| {
                        own.contains_key(&statement.id)
                            && statement.name == name
                            && statement.span.start <= span.start
                            && span.end <= statement.span.end
                    });
                    let parent = parents.next()?;
                    parents.next().is_none().then_some(parent.id)
                })
            else {
                continue;
            };
            side.counterpart_statement = pairs.get(&id).copied();
            if let Some(boundaries) = own.get(&id) {
                side.block_context = Some(BlockContext {
                    own: boundaries.clone(),
                    counterpart: pairs.get(&id).and_then(|id| opposite.get(id)).cloned(),
                });
            }
        }
        let old_context = row
            .before
            .as_ref()
            .and_then(|side| side.block_context.clone());
        let new_context = row
            .after
            .as_ref()
            .and_then(|side| side.block_context.clone());
        let mut expressions = std::mem::take(&mut row.expressions);
        for expression in &mut expressions {
            if expression.field == "statement_text" {
                super::equations::highlight_block_boundaries(
                    &mut diff.semantic,
                    expression,
                    old_context.as_ref(),
                    new_context.as_ref(),
                );
            }
        }
        diff.semantic.rows[index].expressions = expressions;
    }
}

type FactKey = (
    String,
    String,
    Vec<String>,
    String,
    Option<String>,
    Option<String>,
);
fn fact_key(fact: &CapturedFact) -> FactKey {
    (
        format!("{:?}", fact.family),
        fact.role.clone(),
        fact.key.clone(),
        fact.side.scope.domain.clone(),
        fact.side.scope.dimension.clone(),
        fact.side.scope.block.clone(),
    )
}
fn equal_facts(before: &CapturedFact, after: &CapturedFact) -> bool {
    before.fields.len() == after.fields.len()
        && before.fields.iter().zip(&after.fields).all(|(a, b)| {
            a.name == b.name
                && (!a.comparison_available || !b.comparison_available || a.value == b.value)
        })
}

/// Every named fact, including unchanged facts, claims its accepted producer
/// tokens. Locations, occurrence IDs and execution positions are not values.
pub fn compare_facts(
    pairs: &ParentPairs<'_>,
    mut old: Vec<CapturedFact>,
    mut new: Vec<CapturedFact>,
    diff: &mut ModelDiff,
    claims: &mut TokenClaims,
) {
    let (before, after) = (pairs.before.model, pairs.after.model);
    let first_row = diff.semantic.rows.len();
    for fact in old.iter().chain(&new) {
        for limit in &fact.limits {
            record_limit(diff, fact.family, limit.clone());
        }
    }
    for (facts, side, model) in [(&old, Side::Before, before), (&new, Side::After, after)] {
        for fact in facts {
            if let Some(id) = parent(fact)
                && let Some(statement) = model.statements.get(id)
            {
                for range in &fact.claims {
                    if statement.token_range.start <= range.start
                        && range.end <= statement.token_range.end
                    {
                        claims.claim(side, id, range.clone());
                    }
                }
            }
        }
    }
    let mut groups: BTreeMap<(Option<usize>, FactKey), Positions> = BTreeMap::new();
    let mut unproven = [Vec::new(), Vec::new()];
    for (facts, side) in [(&old, 0), (&new, 1)] {
        for (index, fact) in facts.iter().enumerate() {
            let id = (fact.count_unit != CountUnit::FinalFact)
                .then(|| parent(fact))
                .flatten()
                .and_then(|id| {
                    if side == 0 {
                        pairs.before_to_after.contains_key(&id).then_some(id)
                    } else {
                        pairs.after_to_before.get(&id).copied()
                    }
                });
            if id.is_some() || fact.count_unit == CountUnit::FinalFact {
                groups.entry((id, fact_key(fact))).or_default()[side].push(index);
            } else {
                unproven[side].push(index);
            }
        }
    }
    // Relative order among common unique facts is meaningful. Added/removed
    // siblings cannot manufacture an order edit by shifting display positions.
    let mut matched = Vec::new();
    for group in groups.values() {
        if let ([a], [b]) = (&group[0][..], &group[1][..]) {
            matched.push((*a, *b));
        }
    }
    let mut orders: BTreeMap<usize, [Vec<(usize, usize)>; 2]> = BTreeMap::new();
    for &(a, b) in &matched {
        if let Some(id) = parent(&old[a]) {
            let row = orders.entry(id).or_default();
            row[0].push((a, b));
            row[1].push((a, b));
        }
    }
    let mut changed_order = BTreeMap::new();
    for order in orders.values_mut() {
        order[0].sort_by_key(|(a, _)| *a);
        order[1].sort_by_key(|(_, b)| *b);
        let new_ranks: BTreeMap<_, _> = order[1]
            .iter()
            .enumerate()
            .map(|(rank, &pair)| (pair, rank))
            .collect();
        for (rank, &pair) in order[0].iter().enumerate() {
            let new_rank = new_ranks[&pair];
            if new_rank != rank {
                changed_order.insert(pair, (rank, new_rank));
            }
        }
    }
    for group in groups.values() {
        mask_budget_fields(&mut old, &mut new, group);
        if let ([a], [b]) = (&group[0][..], &group[1][..]) {
            emit(
                Some(&old[*a]),
                Some(&new[*b]),
                false,
                changed_order.get(&(*a, *b)).copied(),
                diff,
            );
        } else {
            let unchanged = group[0].len() == group[1].len()
                && group[0]
                    .iter()
                    .zip(&group[1])
                    .all(|(a, b)| equal_facts(&old[*a], &new[*b]));
            if !unchanged {
                emit_candidates(&old, &new, group, true, diff);
            }
        }
    }
    // Entire unchanged repeated sequences need no rows, without asserting a
    // pair for any changed occurrence. No ordinal pairing across changed runs.
    let mut unproven_groups: BTreeMap<FactKey, Positions> = BTreeMap::new();
    for (facts, indices, side) in [(&old, &unproven[0], 0), (&new, &unproven[1], 1)] {
        for &index in indices {
            unproven_groups.entry(fact_key(&facts[index])).or_default()[side].push(index);
        }
    }
    for group in unproven_groups.values() {
        mask_budget_fields(&mut old, &mut new, group);
        let unchanged = group[0].len() == group[1].len()
            && group[0]
                .iter()
                .zip(&group[1])
                .all(|(a, b)| equal_facts(&old[*a], &new[*b]));
        if unchanged {
            continue;
        }
        emit_candidates(&old, &new, group, false, diff);
    }
    diff.semantic.rows[first_row..].sort_by_key(|row| {
        let side = row.after.as_ref().or(row.before.as_ref());
        (
            side.and_then(|side| side.context.as_ref().map(|context| context.execution_order))
                .unwrap_or(usize::MAX),
            side.and_then(|side| side.occurrence).unwrap_or(usize::MAX),
        )
    });
    for (index, row) in diff.semantic.rows.iter_mut().enumerate().skip(first_row) {
        row.pointer = format!("/semantic/rows/{index}");
    }
}

fn mask_budget_fields(old: &mut [CapturedFact], new: &mut [CapturedFact], group: &Positions) {
    let names: std::collections::BTreeSet<_> = group[0]
        .iter()
        .map(|&index| &old[index])
        .chain(group[1].iter().map(|&index| &new[index]))
        .flat_map(|fact| &fact.fields)
        .filter(|field| !field.comparison_available)
        .map(|field| field.name.clone())
        .collect();
    for (facts, indices) in [(old, &group[0]), (new, &group[1])] {
        for &index in indices {
            for field in &mut facts[index].fields {
                if names.contains(&field.name) {
                    field.comparison_available = false;
                }
            }
        }
    }
}

fn emit_candidates(
    old: &[CapturedFact],
    new: &[CapturedFact],
    group: &Positions,
    proven_parent: bool,
    diff: &mut ModelDiff,
) {
    // Cancelling equal retained values establishes no occurrence pair. This
    // keeps unchanged controls out of an ambiguous changed candidate group.
    let fingerprint = |fact: &CapturedFact| {
        serde_json::to_vec(
            &fact
                .fields
                .iter()
                .filter(|field| field.comparison_available)
                .map(|field| (&field.name, &field.value))
                .collect::<Vec<_>>(),
        )
        .expect("typed finite comparison fields")
    };
    let mut candidates: BTreeMap<Vec<u8>, VecDeque<usize>> = BTreeMap::new();
    for &b in &group[1] {
        candidates
            .entry(fingerprint(&new[b]))
            .or_default()
            .push_back(b);
    }
    let mut remaining_old = Vec::new();
    for &a in &group[0] {
        if candidates
            .get_mut(&fingerprint(&old[a]))
            .and_then(VecDeque::pop_front)
            .is_none()
        {
            remaining_old.push(a);
        }
    }
    let mut remaining_new: Vec<_> = candidates.into_values().flatten().collect();
    remaining_new.sort_unstable();
    if remaining_old.is_empty() && remaining_new.is_empty() && proven_parent {
        // The paired parent proves the ordered sequence changed, while no
        // repeated target identifies an occurrence pair. Keep side occurrences
        // and an Order facet instead of inventing a paired field transition.
        for &a in &group[0] {
            emit(Some(&old[a]), None, true, None, diff);
            if let Some(row) = diff.semantic.rows.last_mut() {
                row.facets.push(ChangeFacet::Order);
            }
        }
        for &b in &group[1] {
            emit(None, Some(&new[b]), true, None, diff);
            if let Some(row) = diff.semantic.rows.last_mut() {
                row.facets.push(ChangeFacet::Order);
            }
        }
        return;
    }
    for a in remaining_old {
        emit(Some(&old[a]), None, !group[1].is_empty(), None, diff);
    }
    for b in remaining_new {
        emit(None, Some(&new[b]), !group[0].is_empty(), None, diff);
    }
}

fn emit(
    before: Option<&CapturedFact>,
    after: Option<&CapturedFact>,
    unpaired: bool,
    order_changed: Option<(usize, usize)>,
    diff: &mut ModelDiff,
) {
    if order_changed.is_none()
        && before
            .zip(after)
            .is_some_and(|(before, after)| equal_facts(before, after))
    {
        return;
    }
    let fact = after.or(before).expect("one fact side");
    if before.is_none() != after.is_none() && fact.presence_implied_by_children {
        return;
    }
    let mut row = SemanticRow::new(
        fact.family,
        match (before, after) {
            (Some(_), Some(_)) => ChangeKind::Changed,
            (Some(_), None) => ChangeKind::Removed,
            _ => ChangeKind::Added,
        },
        &fact.side.name,
    );
    row.count_unit = fact.count_unit;
    row.correspondence_uncertain = unpaired;
    let written_side = |fact: &CapturedFact| {
        let mut side = fact.side.clone();
        side.instruction_tokens = fact.claims.clone();
        side
    };
    row.before = before.map(written_side);
    row.after = after.map(written_side);
    row.fields.push(FieldChange::new(
        "role",
        "Role",
        before
            .map(|fact| FieldState::text(&fact.role))
            .unwrap_or_else(FieldState::absent),
        after
            .map(|fact| FieldState::text(&fact.role))
            .unwrap_or_else(FieldState::absent),
    ));
    let mut names = std::collections::BTreeSet::new();
    for field in before
        .into_iter()
        .chain(after)
        .flat_map(|fact| &fact.fields)
    {
        names.insert(field.name.clone());
    }
    for name in names {
        let a = before.and_then(|fact| fact.fields.iter().find(|field| field.name == name));
        let b = after.and_then(|fact| fact.fields.iter().find(|field| field.name == name));
        let field = b.or(a).expect("field on one side");
        let mut change = FieldChange::new(
            &name,
            &field.label,
            a.map(|field| field.value.clone())
                .unwrap_or_else(FieldState::absent),
            b.map(|field| field.value.clone())
                .unwrap_or_else(FieldState::absent),
        );
        let available = a
            .into_iter()
            .chain(b)
            .all(|field| field.comparison_available);
        if !available {
            change.changed = false;
            change.comparison_availability = Availability::LimitExceeded;
        }
        if change.changed && !row.facets.contains(&field.facet) {
            row.facets.push(field.facet);
        }
        if available && field.is_expression && (field_text(a).is_some() || field_text(b).is_some())
        {
            row.expressions.push(if unpaired {
                ExpressionDetail {
                    field: name.clone(),
                    before: field_text(a).map(ExpressionSide::plain),
                    after: field_text(b).map(ExpressionSide::plain),
                    highlight_basis: HighlightBasis::None,
                    availability: Availability::Complete,
                    reason: Some("Occurrence correspondence is not proven.".into()),
                }
            } else {
                super::equations::expression_detail(
                    &mut diff.semantic,
                    &name,
                    field_text(a),
                    field_text(b),
                )
            });
        }
        row.fields.push(change);
    }
    if let Some((before, after)) = order_changed {
        row.facets.push(ChangeFacet::Order);
        row.fields.push(FieldChange::new(
            "order",
            "Relative assignment order",
            FieldState::present(FieldValue::Integer(before as i64)),
            FieldState::present(FieldValue::Integer(after as i64)),
        ));
    }
    for limit in before
        .into_iter()
        .chain(after)
        .flat_map(|fact| &fact.limits)
    {
        if !row.limits.contains(limit) {
            row.limits.push(limit.clone());
        }
    }
    if unpaired {
        row.limits.push(ComparisonLimit::new("occurrence_correspondence_unpaired","Repeated targets or execution contexts have no proven cross-side correspondence; each occurrence remains a side fact.","semantic_occurrences"));
    }
    if before.is_some()
        && after.is_some()
        && order_changed.is_none()
        && row.fields.iter().all(|field| !field.changed)
    {
        return;
    }
    if row
        .expressions
        .iter()
        .any(|detail| detail.availability == Availability::LimitExceeded)
    {
        row.limits.push(ComparisonLimit::new("occurrence_token_alignment_limit","Token highlights for a retained field exceeded the shared comparison budget; exact text remains available.","semantic_occurrences"));
    }
    for limit in &row.limits {
        record_limit(diff, row.family, limit.clone());
    }
    diff.semantic.push_row(row);
}

pub(super) fn record_limit(diff: &mut ModelDiff, family: SemanticFamily, limit: ComparisonLimit) {
    let index = diff
        .coverage
        .families
        .iter()
        .position(|coverage| coverage.family == family)
        .unwrap_or_else(|| {
            diff.coverage.families.push(FamilyCoverage {
                family,
                availability: Availability::Complete,
                fields: Vec::new(),
                limits: Vec::new(),
            });
            diff.coverage.families.len() - 1
        });
    let coverage = &mut diff.coverage.families[index];
    coverage.availability = Availability::Partial;
    if !coverage
        .limits
        .iter()
        .any(|existing| existing.code == limit.code && existing.owner == limit.owner)
    {
        coverage.limits.push(limit.clone());
    }
    if !diff
        .semantic
        .limits
        .iter()
        .any(|existing| existing.code == limit.code && existing.owner == limit.owner)
    {
        diff.semantic.limits.push(limit.clone());
    }
    if !diff
        .coverage
        .limits
        .iter()
        .any(|existing| existing.code == limit.code && existing.owner == limit.owner)
    {
        diff.coverage.limits.push(limit);
    }
    diff.semantic.availability = Availability::Partial;
    diff.coverage.availability = Availability::Partial;
}

fn field_text(field: Option<&FactField>) -> Option<&str> {
    field.and_then(|field| match field.value.value.as_ref() {
        Some(FieldValue::Text(text)) => Some(text.as_str()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Straight containment checks are the reference for the indexed version.
    fn scanned_acceptance(model: &Model, statement: &Statement) -> bool {
        statement.complete
            && !statement.native
            && statement.name != "verbatim"
            && !model.constructor_refused_statements.contains(&statement.id)
            && !model.shape_refuses.iter().any(|refusal| {
                refusal.parse_execution.as_ref().is_some_and(|range| {
                    range.start < statement.token_range.end
                        && statement.token_range.start < range.end
                }) || refusal
                    .parse_order
                    .is_some_and(|order| statement.token_range.contains(&order))
            })
            && !model.const_fold_errors.iter().any(|(span, _, _)| {
                statement.span.start <= span.start && span.start < statement.span.end
            })
            && !model.parse_issues.iter().any(|issue| {
                let orders: Vec<_> = model
                    .parse_issue_orders
                    .iter()
                    .filter(|(span, _)| *span == issue.span)
                    .map(|(_, order)| *order)
                    .collect();
                if orders.is_empty() {
                    statement.span.start <= issue.span.start
                        && issue.span.start < statement.span.end
                } else {
                    orders
                        .into_iter()
                        .any(|order| statement.token_range.contains(&order))
                }
            })
            && !model
                .written_equations
                .iter()
                .filter(|row| row.statement_id == statement.id && row.equation.is_local)
                .any(|row| {
                    row.equation
                        .lhs_expr
                        .is_none_or(|target| !model.valid_model_local_targets.contains(&target))
                })
            && !model
                .steady_state_equations
                .iter()
                .filter(|equation| statement.token_range.contains(&equation.parse_order))
                .any(|equation| {
                    equation.steady_state_targets.iter().any(|target| {
                        !target.action_attempted || !model.steady_state_target_is_valid(target)
                    })
                })
            && !model
                .histval
                .iter()
                .chain(&model.filter_initial_state)
                .any(|entry| {
                    statement.token_range.contains(&entry.active_tokens.start)
                        && !entry.accepted_assignment
                })
    }

    fn scan(model: &Model) -> Vec<bool> {
        model
            .statements
            .iter()
            .map(|s| scanned_acceptance(model, s))
            .collect()
    }

    #[test]
    fn overlapping_rejections_use_the_full_executed_range() {
        // An inner refusal can end before an outer one. A later statement
        // still inside the outer range must not acquire a false pairing.
        use crate::engine::language::model::ShapeRefuse;
        for n in [3, 7, 27] {
            let mut model = crate::parse(&format!("parameters p; {} check;", "p=1;".repeat(n)));
            let assignment = &model.statements[1..=n];
            for i in 0..n {
                let mut issue = ShapeRefuse::new(assignment[i].span, "p", "value");
                let last = if i == 0 { n - 1 } else { i };
                issue.parse_execution =
                    Some(assignment[i].token_range.start..assignment[last].token_range.end);
                if i + 1 < n {
                    model.shape_refuses.push(issue);
                }
            }
            for _ in 0..2 {
                let indexed = CheckedModel::new(&model);
                let accepted = model
                    .statements
                    .iter()
                    .map(|s| indexed.accepts(s))
                    .collect::<Vec<_>>();
                assert_eq!(accepted, scan(&model));
                assert!(accepted[0] && accepted[n + 1]);
                assert!(accepted[1..=n].iter().all(|ok| !ok));
                model.shape_refuses.reverse();
            }
        }
    }

    #[test]
    fn recovered_statements_keep_their_executions_without_rescanning_the_issues() {
        // Several command refusals can share one written span. Do not
        // suppress neighbouring assignments or revisit every diagnostic
        // position separately for each issue in each statement.
        for count in [1, 4, 31] {
            let body = "p=1; steady=0; p=2;\n";
            for rows in [
                body.repeat(count),
                format!("@#for i in 1:{count}\n{body}@#endfor\n"),
            ] {
                let text = format!("parameters p;\n{rows}p=1/0; check;\n");
                let model = crate::engine::language::parser::parse_with_lines(&text, &[]);
                let all = |checked: &CheckedModel<'_>| {
                    checked
                        .model
                        .statements
                        .iter()
                        .map(|s| checked.accepts(s))
                        .collect::<Vec<_>>()
                };
                assert_eq!(model.parse_issue_orders.len(), count);
                let expected = scan(&model);
                assert!(expected.iter().filter(|v| **v).count() >= count * 2);
                assert!(expected.iter().filter(|v| !**v).count() >= count);
                ISSUE_ORDER_VISITS.set(0);
                let checked = CheckedModel::new(&model);
                assert_eq!(all(&checked), expected);
                assert_eq!(all(&checked), expected);
                assert!(
                    ISSUE_ORDER_VISITS.get() <= count,
                    "{} visits for {count} errors",
                    ISSUE_ORDER_VISITS.get()
                );
            }
        }
    }

    #[test]
    fn local_refusals_belong_only_to_the_expanded_parent() {
        // Checking every equation for each declaration made multiple-block
        // comparisons quadratic. Misplacing a refused local hides unrelated facts.
        for n in [1, 5, 23] {
            for local in ["#z=1;", "#p1=2;"] {
                let text = format!(
                    "@#for i in 1:{n}\nparameters p@{{i}};\nvar y@{{i}};\n@#endfor\nmodel; {local}\n@#for i in 1:{n}\ny@{{i}}=p@{{i}};\n@#endfor\nend;\n"
                );
                let model = crate::engine::language::parser::parse_with_lines(&text, &[]);
                let all = |checked: &CheckedModel<'_>| {
                    checked
                        .model
                        .statements
                        .iter()
                        .map(|s| checked.accepts(s))
                        .collect::<Vec<_>>()
                };
                let expected = scan(&model);
                assert!(!model.written_equations.is_empty());
                SCANNED_POSITIONS.set(0);
                let checked = CheckedModel::new(&model);
                assert_eq!(all(&checked), expected);
                assert!(
                    SCANNED_POSITIONS.get() <= model.written_equations.len(),
                    "{} inspections for {n} variables",
                    SCANNED_POSITIONS.get()
                );
            }
        }
    }

    #[test]
    fn lookup_keeps_execution_steps_distinct_from_expanded_token_positions() {
        // A scan per claim makes macro declaration comparisons quadratic.
        // Native steps shift ordinals but cannot own producer tokens.
        for n in [1, 5, 32] {
            let text = format!(
                "@#for i in 1:{n}\nparameters p@{{i}};\ndisp('native');\np@{{i}}=2;\n@#endfor\n"
            );
            let indexed = crate::engine::language::parser::parse_with_lines(&text, &[]);
            let mut owned = indexed.clone();
            assert!(indexed.execution_steps.len() > indexed.statements.len());
            SCANNED_POSITIONS.set(0);
            for (i, step) in indexed.execution_steps.iter().enumerate() {
                if let ExecutionStep::Statement(id) = step {
                    assert_eq!(execution_order(&indexed, *id), i);
                }
            }
            for order in 0..=indexed.expanded_tokens.len() {
                let expected = owned
                    .statements
                    .iter()
                    .find(|s| s.token_range.contains(&order))
                    .map(|s| s.id);
                assert_eq!(parent_at_order(&indexed, order), expected);
            }
            assert_eq!(SCANNED_POSITIONS.get(), 0);
            // Owned models may change their public fields after parsing.
            owned.statements[1].token_range = owned.statements[0].token_range.clone();
            assert_eq!(
                parent_at_order(&owned, owned.statements[0].token_range.start),
                None
            );
            owned
                .execution_steps
                .insert(0, ExecutionStep::Opaque(owned.statements[0].span));
            assert_eq!(execution_order(&owned, 0), 1);
        }
    }

    #[test]
    fn calibration_matching_does_not_render_the_unchanged_model() {
        // Aligned unique commands used to scan the entire model body
        // for anchors, even though changing a literal or trivia cannot
        // affect which accepted parents are paired.
        for width in [1, 9, 103] {
            let names: Vec<_> = (0..width).map(|i| format!("p{i}")).collect();
            for barrier in ["", "disp('native');\n"] {
                let source = |value, gap: &str| {
                    let assignments = names
                        .iter()
                        .enumerate()
                        .map(|(i, key)| {
                            let v = if i == 0 { value } else { 3 };
                            format!("{key}{gap}={gap}{v};\n")
                        })
                        .collect::<String>();
                    crate::parse(&format!(
                        "var y; parameters {};\n{assignments}{barrier}model; y={}; end;",
                        names.join(" "),
                        names.join(" + ")
                    ))
                };
                let before = source(1, "");
                for value in [1, 2] {
                    let after = source(value, " ");
                    GROWN_STEP_LISTS.set(0);
                    ANCHOR_JOINS.set(0);
                    ANCHOR_COMPARISONS.set(0);
                    let diff = crate::compare_models(&before, &after);
                    assert_eq!(diff.changed_parameter_values.len(), usize::from(value != 1));
                    assert!(
                        diff.semantic
                            .rows
                            .iter()
                            .all(|row| row.family == SemanticFamily::Parameters)
                    );
                    assert_eq!(ANCHOR_COMPARISONS.get(), 0, "width={width} {barrier:?}");
                    // Unique names need no separately allocated position lists.
                    assert_eq!(GROWN_STEP_LISTS.get(), 0, "width={width} {barrier:?}");
                    assert_eq!(ANCHOR_JOINS.get(), 0, "width={width} {barrier:?}");
                }
            }
        }
    }

    #[test]
    fn repeated_calibrations_need_matching_native_boundaries() {
        // The two assignments share a signature. Only an unchanged
        // native line in between lets each region prove a unique pair.
        for n in [1, 3, 17] {
            let names: Vec<_> = (0..n).map(|i| format!("p{i}")).collect();
            let make = |value, moved, label| {
                let writes = names
                    .iter()
                    .map(|name| format!("{name}={value};\n"))
                    .collect::<String>();
                let native = format!("disp('{label}');\n");
                let body = if moved {
                    format!("{native}{writes}{writes}")
                } else {
                    format!("{writes}{native}{writes}")
                };
                crate::parse(&format!("parameters {};\n{body}check;", names.join(" ")))
            };
            let before = make(1, false, "same");
            for (moved, label, expected) in [
                (false, "same", true),
                (true, "same", false),
                (false, "other", false),
            ] {
                let after = make(2, moved, label);
                let pairs = ParentPairs::new(&before, &after);
                let assignments: Vec<_> = before
                    .statements
                    .iter()
                    .filter(|s| s.assignment.is_some())
                    .collect();
                assert_eq!(assignments.len(), 2 * n);
                for a in assignments {
                    assert_eq!(
                        pairs.before_to_after.get(&a.id).copied(),
                        expected.then_some(a.id),
                        "{n} {label} {moved}"
                    );
                }
            }
        }
    }

    #[test]
    fn one_parent_proof_serves_all_change_families() {
        // Reconstructing parent matches separately for declarations, state,
        // commands and context kept joining and sorting the whole token stream.
        for n in [1, 3, 27] {
            for barrier in ["", "disp('native');\n"] {
                let make = |value| {
                    crate::parse(&format!(
                        "var y; parameters p; p={value};\n{barrier}model; y=p; end;\n{}",
                        "stoch_simul(order=1,nograph);\n".repeat(n)
                    ))
                };
                let before = make(1);
                for value in [1, 2] {
                    let after = make(value);
                    PAIRING_RUNS.set(0);
                    let diff = crate::compare_models(&before, &after);
                    assert_eq!(diff.changed_parameter_values.len(), usize::from(value != 1));
                    assert!(
                        !diff
                            .semantic
                            .rows
                            .iter()
                            .any(|row| row.family == SemanticFamily::Commands)
                    );
                    assert_eq!(PAIRING_RUNS.get(), 1, "repeated commands {n}, {barrier:?}");
                }
            }
        }
    }
    #[test]
    fn comparing_claimed_equations_does_not_query_ownership_for_each_token() {
        // An equation owns its semicolon. The linear flag belongs to its
        // named field. Neither should create a second Commands change.
        for n in [2, 13, 64] {
            let make = |option: &str, factor| {
                crate::parse(&format!(
                    "var y; model{option}; y={factor}{}; end;",
                    "+y(-1)".repeat(n)
                ))
            };
            let before = make("", 1);
            for option in ["", "(linear)"] {
                TOKEN_LOOKUPS.set(0);
                let diff = crate::compare_models(&before, &make(option, 2));
                let commands = diff
                    .semantic
                    .rows
                    .iter()
                    .filter(|row| row.family == SemanticFamily::Commands);
                assert_eq!(commands.count(), 0, "{option}");
                let flags = diff
                    .semantic
                    .rows
                    .iter()
                    .flat_map(|row| &row.fields)
                    .filter(|field| field.name == "is_linear" && field.changed)
                    .count();
                assert_eq!(flags, usize::from(!option.is_empty()), "{option}");
                assert_eq!(diff.changed_equations.len(), 1);
                assert!(
                    TOKEN_LOOKUPS.get() < n * 2,
                    "{} point lookups for {n} uses",
                    TOKEN_LOOKUPS.get()
                );
            }
        }
    }

    #[test]
    fn claims_are_the_exact_union_for_one_side_and_statement() {
        // Overlapping, adjacent or out of order claims may neither leak into
        // another statement nor leave a hole that creates a Commands change.
        for seed in 0..15usize {
            let mut claims = TokenClaims::default();
            let mut seen = [[[false; 64]; 3]; 2];
            for n in 0..90usize {
                let i = (n + seed) % 2;
                let id = (n + seed) % 3;
                let side = [Side::Before, Side::After][i];
                let start = (n * 17 + seed * 13) % 48;
                let end = start + (n * 7 + seed) % 16;
                claims.claim(side, id, start..end);
                seen[i][id][start..end].fill(true);
                for (s, side) in [Side::Before, Side::After].into_iter().enumerate() {
                    for (key, row) in seen[s].iter().enumerate() {
                        for (token, &owned) in row.iter().enumerate() {
                            assert_eq!(
                                claims.contains(side, key, token),
                                owned,
                                "seed {seed}, claim {n}, side {s}, key {key}, token {token}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn fact(value: FieldState, available: bool, flag: bool) -> CapturedFact {
        let mut fact = CapturedFact::new(
            SemanticFamily::Operations,
            "budget_control",
            vec!["control".into()],
            RowSide::named("control", ComparisonScope::global()),
        );
        fact.count_unit = CountUnit::FinalFact;
        let value =
            FactField::new("expression", "Expression", value, ChangeFacet::Expression).expression();
        fact.fields.push(if available {
            value
        } else {
            value.unavailable()
        });
        fact.fields.push(FactField::new(
            "flag",
            "Flag",
            FieldState::present(FieldValue::Boolean(flag)),
            ChangeFacet::Options,
        ));
        if !available {
            fact.limits.push(ComparisonLimit::new(
                "expression_tree_materialization_limit",
                "Expression comparison exceeded the test budget.",
                "semantic_family_expression_budget",
            ));
        }
        fact
    }
    #[test]
    fn budget_unavailable_value_is_not_a_model_edit() {
        let model = Model::default();
        let mut diff = crate::compare_models(&model, &model);
        compare_facts(
            &ParentPairs::new(&model, &model),
            vec![fact(FieldState::text("x+1"), true, false)],
            vec![fact(FieldState::unknown(), false, false)],
            &mut diff,
            &mut TokenClaims::default(),
        );
        assert!(diff.semantic.rows.is_empty());
        assert!(
            diff.coverage
                .limits
                .iter()
                .any(|limit| limit.code == "expression_tree_materialization_limit")
        );
    }
    #[test]
    fn budget_mask_preserves_other_field_changes_and_wire_availability() {
        let model = Model::default();
        let mut diff = crate::compare_models(&model, &model);
        compare_facts(
            &ParentPairs::new(&model, &model),
            vec![fact(FieldState::text("x+1"), true, false)],
            vec![fact(FieldState::unknown(), false, true)],
            &mut diff,
            &mut TokenClaims::default(),
        );
        assert_eq!(diff.semantic.rows.len(), 1);
        let row = &diff.semantic.rows[0];
        assert_eq!(row.facets, vec![ChangeFacet::Options]);
        assert!(row.expressions.is_empty());
        let expression = row
            .fields
            .iter()
            .find(|field| field.name == "expression")
            .unwrap();
        assert!(!expression.changed);
        assert_eq!(
            expression.comparison_availability,
            Availability::LimitExceeded
        );
        assert!(
            serde_json::to_string(expression)
                .unwrap()
                .contains("limit_exceeded")
        );
    }
    #[test]
    fn real_known_to_unknown_value_keeps_its_change() {
        let model = Model::default();
        let mut diff = crate::compare_models(&model, &model);
        compare_facts(
            &ParentPairs::new(&model, &model),
            vec![fact(FieldState::text("x+1"), true, false)],
            vec![fact(FieldState::unknown(), true, false)],
            &mut diff,
            &mut TokenClaims::default(),
        );
        assert_eq!(diff.semantic.rows.len(), 1);
        assert_eq!(diff.semantic.rows[0].facets, vec![ChangeFacet::Expression]);
        assert!(
            diff.semantic.rows[0]
                .fields
                .iter()
                .any(|field| field.name == "expression"
                    && field.changed
                    && field.comparison_availability == Availability::Complete)
        );
    }
}
