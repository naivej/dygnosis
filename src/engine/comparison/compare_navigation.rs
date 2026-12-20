//! Additive navigation for the existing structural comparison. Pairing is owned
//! by model_diff; every navigation id is a JSON pointer into that unchanged diff.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::engine::analysis_configuration::DirectiveKind;
use crate::engine::comparison::semantic_diff::{self, *};
use crate::engine::comparison::{EquationChange, IndexedEquation, ModelDiff, ShockSetting};
use crate::engine::language::lexer::TokenKind;
use crate::engine::language::macro_source::MacroSource;
use crate::engine::language::model::{AssignmentIndex, Model};
use crate::engine::language::span::{LineIndex, Span};
use crate::engine::workspace::Workspace;
use crate::engine::workspace::model_map::{SourceOccurrence, WrittenSegment};

// Resolve once, on the first span that needs projection. All rows on this
// side of the comparison refer to the same immutable joined input.
fn project_segments<'a>(
    workspace: &'a mut Workspace,
    root: &'a str,
) -> impl FnMut(Span) -> Vec<WrittenSegment> + 'a {
    let mut origins = None;
    move |span| {
        origins
            .get_or_insert_with(|| workspace.effective_origins(root))
            .as_ref()
            .map(|map| map.map_segments(span))
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Coordinates {
    Mcp,
    SnapshotMcp,
    SnapshotLsp,
}

#[derive(Clone)]
struct Target {
    occurrence_id: String,
    dimension: Option<String>,
    segments: Vec<WrittenSegment>,
}

/// Captured while the comparison models are current. Rendering never reads disk
/// or changes a workspace, so a target and revision belong to the same snapshot.
pub(crate) struct ComparisonInput {
    root_uri: Option<String>,
    root_key: String,
    revision: Option<String>,
    complete: bool,
    sources: BTreeMap<String, String>,
    line_indexes: BTreeMap<String, LineIndex>,
    macro_sources: BTreeMap<String, Arc<MacroSource>>,
    file_names: HashMap<String, String>,
    equations: BTreeMap<(Option<String>, usize), Target>,
    parameters: BTreeMap<String, Target>,
    symbols: BTreeMap<String, Target>,
    shocks: HashMap<usize, Target>,
    statements: BTreeMap<usize, Target>,
    context_openers: BTreeMap<usize, Target>,
    forecast_paths: BTreeMap<(usize, usize), [Vec<WrittenSegment>; 3]>,
    instructions: BTreeMap<String, Vec<Vec<WrittenSegment>>>,
    written_equations: BTreeMap<usize, (usize, usize, Target)>,
    declarations: BTreeMap<usize, (usize, Target)>,
    statement_ranges: BTreeMap<usize, std::ops::Range<usize>>,
    snapshot_id: Option<String>,
    snapshot_commit: Option<String>,
}

#[cfg(test)]
thread_local! { static OWNER_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Semantic pages can refer only to their retained rows and references.
/// Collect the whole snapshot's owners, including counterpart openers. The
/// structural wire also exposes unchanged names, so it requests all targets.
#[derive(Default)]
struct SemanticTargets<'a> {
    statements: HashSet<usize>,
    orders: HashSet<usize>,
    written_equations: HashSet<usize>,
    equations: HashSet<usize>,
    names: HashSet<&'a str>,
}

impl<'a> SemanticTargets<'a> {
    fn capture(diff: &'a ModelDiff, side: Side) -> Self {
        let mut targets = Self::default();
        for row in &diff.semantic.rows {
            let (own, other) = match side {
                Side::Before => (&row.before, &row.after),
                Side::After => (&row.after, &row.before),
            };
            if let Some(own) = own {
                targets.proof(own.provenance.as_ref());
                if matches!(
                    row.family,
                    SemanticFamily::Symbols | SemanticFamily::Parameters
                ) {
                    targets.names.insert(&row.name);
                }
                targets.equations.extend(own.equation_index);
            } else if let Some(other) = other {
                targets.statements.extend(other.counterpart_statement);
            }
        }
        for reference in &diff.semantic.references {
            if reference.side == side {
                targets.proof(reference.provenance.as_ref());
            }
        }
        targets
    }

    fn proof(&mut self, proof: Option<&OccurrenceProvenance>) {
        if let Some(proof) = proof {
            self.statements.extend(proof.statement_id);
            self.orders.extend(proof.parse_order);
            self.written_equations.extend(proof.equation_id);
        }
    }
}

impl ComparisonInput {
    pub(crate) fn for_semantic_diff(
        workspace: &mut Workspace,
        root: &str,
        root_uri: Option<&str>,
        revision: Option<String>,
        model: &Model,
        diff: &ModelDiff,
        side: Side,
    ) -> Self {
        let shocks = diff.shock_setup_changes.iter().map(|change| match side {
            Side::Before => change.before.as_ref(),
            Side::After => change.after.as_ref(),
        });
        let selection = SemanticTargets::capture(diff, side);
        Self::capture_targets(
            workspace,
            root,
            root_uri,
            revision,
            model,
            shocks,
            Some(&selection),
        )
        .with_written_facts(workspace, root, model, diff, side)
    }

    pub(crate) fn capture<'a>(
        workspace: &mut Workspace,
        root: &str,
        root_uri: Option<&str>,
        revision: Option<String>,
        model: &Model,
        shocks: impl Iterator<Item = Option<&'a ShockSetting>>,
    ) -> Self {
        Self::capture_targets(workspace, root, root_uri, revision, model, shocks, None)
    }

    fn capture_targets<'a>(
        workspace: &mut Workspace,
        root: &str,
        root_uri: Option<&str>,
        revision: Option<String>,
        model: &Model,
        shocks: impl Iterator<Item = Option<&'a ShockSetting>>,
        selected: Option<&SemanticTargets<'_>>,
    ) -> Self {
        let root_key = workspace.document_key(root);
        let report = workspace.capture_report(root);
        let complete = report
            .as_ref()
            .is_some_and(|report| report.complete() && report.map_complete())
            && workspace.includes_complete(root);
        // snapshot_sources normalizes each captured file once. Navigation can
        // render many references to that file without cloning or rescanning it.
        let sources = workspace.snapshot_sources(root);
        let line_indexes = sources
            .iter()
            .map(|(key, text)| (key.clone(), LineIndex::new(text)))
            .collect();
        let macro_sources = sources
            .keys()
            .filter_map(|key| {
                let source = workspace
                    .source_document(root, key)?
                    .cached_macro_source()?;
                Some((key.clone(), source))
            })
            .collect();
        let need_names = selected.is_none_or(|s| !s.names.is_empty());
        let mut assignment_owners = if need_names {
            vec![None; model.param_assignments.len()]
        } else {
            Vec::new()
        };
        let mut input = Self {
            root_uri: root_uri.map(str::to_owned),
            root_key,
            revision,
            complete,
            sources,
            line_indexes,
            macro_sources,
            file_names: HashMap::new(),
            equations: BTreeMap::new(),
            parameters: BTreeMap::new(),
            symbols: BTreeMap::new(),
            shocks: HashMap::new(),
            statements: BTreeMap::new(),
            context_openers: BTreeMap::new(),
            forecast_paths: BTreeMap::new(),
            instructions: BTreeMap::new(),
            written_equations: BTreeMap::new(),
            declarations: BTreeMap::new(),
            statement_ranges: model
                .statements
                .iter()
                .map(|statement| {
                    #[cfg(test)]
                    OWNER_VISITS.update(|total| total + 1);
                    if let Some(AssignmentIndex::Parameter(i)) = statement.assignment
                        && let Some(owner) = assignment_owners.get_mut(i)
                    {
                        owner.get_or_insert(statement.id);
                    }
                    (statement.id, statement.token_range.clone())
                })
                .filter(|(id, _)| selected.is_none_or(|s| s.statements.contains(id)))
                .collect(),
            snapshot_id: None,
            snapshot_commit: None,
        };
        let Some(report) = report.filter(|_| complete) else {
            return input;
        };
        let mut segments = project_segments(workspace, root);
        for id in 0..report.statement_count() {
            if selected.is_some_and(|s| !s.statements.contains(&id)) {
                continue;
            }
            if let Some(statement) = model
                .statements
                .get(id)
                .filter(|statement| statement.id == id)
                && let Some(source) = report.statement(id)
            {
                input.statements.insert(
                    id,
                    target(format!("s{id}"), &source, statement.dimension.clone()),
                );
                let opener_range =
                    if statement.kind == crate::engine::language::model::StatementKind::Block {
                        statement.opener_range.clone()
                    } else {
                        statement.token_range.start..statement.token_range.start + 1
                    };
                if let Some((first, last)) = model
                    .expanded_tokens
                    .get(opener_range)
                    .and_then(|tokens| tokens.first().zip(tokens.last()))
                {
                    input.context_openers.insert(
                        id,
                        Target {
                            occurrence_id: format!("s{id}:opener"),
                            dimension: statement.dimension.clone(),
                            segments: segments(crate::engine::language::span::Span::new(
                                first.span.start as usize,
                                last.span.end as usize,
                            )),
                        },
                    );
                }
            }
        }
        for (id, row) in report.equations().iter().enumerate() {
            if selected.is_some_and(|s| !s.written_equations.contains(&id)) {
                continue;
            }
            let Some(written) = model
                .written_equations
                .get(id)
                .filter(|written| written.statement_id == row.statement_id)
            else {
                continue;
            };
            input.written_equations.insert(
                id,
                (
                    row.statement_id,
                    written.equation.parse_order,
                    target(format!("e{}", row.id), &row.source, row.dimension.clone()),
                ),
            );
        }
        let mut declaration_sources = HashMap::with_capacity(
            selected.map_or(model.written_declarations.len(), |s| s.names.len()),
        );
        for (index, written) in model
            .written_declarations
            .iter()
            .take(report.declaration_count())
            .enumerate()
        {
            #[cfg(test)]
            OWNER_VISITS.update(|total| total + 1);
            if selected.is_none_or(|s| s.names.contains(model.name(written.declaration.name))) {
                declaration_sources
                    .entry((written.declaration.name, written.declaration.parse_order))
                    .or_insert(index);
            }
            if selected.is_some_and(|s| !s.orders.contains(&written.declaration.parse_order)) {
                continue;
            }
            let Some(source) = report.declaration(index) else {
                continue;
            };
            input.declarations.insert(
                written.declaration.parse_order,
                (
                    written.statement_id,
                    target(
                        format!("d{}", written.declaration.parse_order),
                        &source,
                        written
                            .declaration
                            .heterogeneity
                            .map(|(name, _)| model.name(name).to_owned()),
                    ),
                ),
            );
        }
        for row in report.equations() {
            if let Some(number) = row.number
                && selected.is_none_or(|s| s.equations.contains(&(number - 1)))
            {
                input.equations.insert(
                    (row.dimension.clone(), number - 1),
                    target(format!("e{}", row.id), &row.source, row.dimension.clone()),
                );
            }
        }
        if need_names {
            // Match the exact assignment index used by the structural last_assignment helper. A
            // later macro copy can share its written span and still be the winner.
            for (index, assignment) in model.param_assignments.iter().enumerate() {
                if selected.is_some_and(|s| !s.names.contains(model.name(assignment.name))) {
                    continue;
                }
                let name = model.name(assignment.name).to_owned();
                input.parameters.remove(&name);
                if let Some(id) = assignment_owners[index]
                    && let Some(source) = report.statement(id)
                {
                    input
                        .parameters
                        .insert(name, target(format!("s{id}"), &source, None));
                }
            }
            // The metadata comparison takes the first final declaration after this
            // same span ordering. Match its parse-order occurrence, never its name
            // or a repeated written span alone.
            let mut declarations =
                model.final_decls(&["var", "varexo", "varexo_det", "parameters"]);
            if let Some(selection) = selected {
                declarations.retain(|decl| selection.names.contains(model.name(decl.name)));
            }
            declarations.sort_by_key(|decl| (decl.span.start, decl.span.end));
            for decl in declarations {
                let name = model.name(decl.name).to_owned();
                if input.symbols.contains_key(&name) {
                    continue;
                }
                let source = declaration_sources
                    .get(&(decl.name, decl.parse_order))
                    .and_then(|&index| report.declaration(index))
                    .or_else(|| {
                        // A retyped implicit local has a proven type-event site,
                        // although no declaration keyword was written there.
                        let event = model
                            .type_event_occurrences
                            .iter()
                            .find(|(index, range)| {
                                let event = &model.symbol_type_events[*index];
                                !event.changed
                                    && event.name == decl.name
                                    && range.end == decl.parse_order
                            })?
                            .0;
                        report.type_event(event)
                    });
                if let Some(source) = source {
                    input.symbols.insert(
                        name,
                        target(
                            format!("d{}", decl.parse_order),
                            &source,
                            model
                                .final_heterogeneity(decl)
                                .map(|dimension| model.name(dimension).to_owned()),
                        ),
                    );
                }
            }
            for (name, parameter) in &mut input.parameters {
                parameter.dimension = input
                    .symbols
                    .get(name)
                    .and_then(|symbol| symbol.dimension.clone());
            }
        }
        for block in &model.conditional_forecast_paths {
            for row in &block.rows {
                let Some(order) = row.parse_order else {
                    continue;
                };
                if selected.is_some_and(|s| !s.orders.contains(&order)) {
                    continue;
                }
                let Some(parent) = model.statements.iter().find(|statement| {
                    statement.name == "conditional_forecast_paths"
                        && statement.token_range.contains(&order)
                }) else {
                    continue;
                };
                let Some(last) = model
                    .expanded_tokens
                    .get(order)
                    .filter(|token| token.kind == crate::engine::language::lexer::TokenKind::Semi)
                else {
                    continue;
                };
                let Some(opener) = model.expanded_tokens.get(parent.opener_range.clone()) else {
                    continue;
                };
                let Some(closer) = parent
                    .token_range
                    .end
                    .checked_sub(2)
                    .and_then(|start| model.expanded_tokens.get(start..parent.token_range.end))
                else {
                    continue;
                };
                let Some((first_open, last_open, first_close, last_close)) = opener
                    .first()
                    .zip(opener.last())
                    .zip(closer.first().zip(closer.last()))
                    .map(|((a, b), (c, d))| (a, b, c, d))
                else {
                    continue;
                };
                input.forecast_paths.insert(
                    (parent.id, order),
                    [
                        segments(crate::engine::language::span::Span::new(
                            first_open.span.start as usize,
                            last_open.span.end as usize,
                        )),
                        segments(crate::engine::language::span::Span::new(
                            row.span.start as usize,
                            last.span.end as usize,
                        )),
                        segments(crate::engine::language::span::Span::new(
                            first_close.span.start as usize,
                            last_close.span.end as usize,
                        )),
                    ],
                );
            }
        }
        for setting in shocks.flatten() {
            if let Some(span) = setting.source_span {
                input.shocks.insert(
                    setting.occurrence_id,
                    Target {
                        occurrence_id: format!("h{}", setting.occurrence_id),
                        dimension: setting.heterogeneity.clone(),
                        segments: segments(span),
                    },
                );
            }
        }
        input
    }

    pub(crate) fn source_input(&self, boundary: CaptureBoundary) -> CapturedSourceInput<'_> {
        CapturedSourceInput {
            input_id: self.snapshot_id.as_deref(),
            root_key: &self.root_key,
            sources: &self.sources,
            boundary,
        }
    }

    pub(crate) fn sources(&self) -> &BTreeMap<String, String> {
        &self.sources
    }

    /// Both current captures retain the same written-file identity as their key.
    /// No filename, suffix or text match supplies an include pair.
    pub(crate) fn same_file_pairs<'a>(&'a self, after: &'a Self) -> Vec<SourceFilePair<'a>> {
        self.sources
            .keys()
            .filter(|key| {
                *key != &self.root_key
                    && *key != &after.root_key
                    && after.sources.contains_key(*key)
            })
            .map(|key| SourceFilePair {
                before_key: key,
                after_key: key,
                proof: SourceIdentityProof::SameWrittenFileIdentity,
            })
            .collect()
    }

    fn proven_target(&self, proof: Option<&OccurrenceProvenance>) -> Option<&Target> {
        let proof = proof?;
        let parent = proof.statement_id?;
        let range = self.statement_ranges.get(&parent)?;
        if proof
            .parse_order
            .is_some_and(|order| !range.contains(&order))
        {
            return None;
        }
        if let Some(id) = proof.equation_id {
            let (owner, order, target) = self.written_equations.get(&id)?;
            return (*owner == parent && proof.parse_order.is_none_or(|given| given == *order))
                .then_some(target);
        }
        if let Some(order) = proof.parse_order
            && let Some((owner, declaration)) = self.declarations.get(&order)
        {
            return (*owner == parent).then_some(declaration);
        }
        self.statements.get(&parent)
    }

    /// The selected instruction supplies navigation; its block boundaries are
    /// display context. Accepted occurrence proof still owns the target identity.
    fn semantic_target(
        &self,
        pointer: &str,
        own: Option<&crate::engine::comparison::semantic_diff::RowSide>,
    ) -> Option<Target> {
        let proof = own?.provenance.as_ref()?;
        let target = self.proven_target(Some(proof))?;
        let parts = proof
            .parse_order
            .and_then(|order| self.forecast_paths.get(&(proof.statement_id?, order)))
            .map(|parts| parts.as_slice())
            .or_else(|| self.instructions.get(pointer).map(Vec::as_slice));
        let segments = parts
            .and_then(|parts| parts.get(if parts.len() == 3 { 1 } else { 0 }))
            .unwrap_or(&target.segments);
        Some(Target {
            segments: segments.clone(),
            occurrence_id: target.occurrence_id.clone(),
            dimension: target.dimension.clone(),
        })
    }

    fn row_target(&self, row: &SemanticRow, side: Side) -> Option<Target> {
        let own = match side {
            Side::Before => row.before.as_ref(),
            Side::After => row.after.as_ref(),
        }?;
        let pointer = row.pointer.as_str();
        if row.family == SemanticFamily::MacroContext {
            let span = own.provenance.as_ref()?.span;
            return Some(Target {
                occurrence_id: format!("macro:{}:{}", own.name, span.start),
                dimension: None,
                segments: vec![WrittenSegment {
                    file: Some(own.name.clone()),
                    span,
                }],
            });
        }
        let retained = match row.family {
            SemanticFamily::Equations => own
                .equation_index
                .and_then(|index| self.equations.get(&(own.scope.dimension.clone(), index))),
            SemanticFamily::Parameters => self.parameters.get(&row.name),
            SemanticFamily::Symbols if !pointer.starts_with("/semantic/rows/") => {
                self.symbols.get(&row.name)
            }
            SemanticFamily::Shocks if pointer.starts_with("/shock_setup_changes/") => {
                own.occurrence.and_then(|id| self.shocks.get(&id))
            }
            _ => None,
        };
        let mut target = retained
            .cloned()
            .or_else(|| self.semantic_target(pointer, Some(own)))?;
        target.dimension.clone_from(&own.scope.dimension);
        Some(target)
    }

    /// Select instructions from existing accepted producer receipts. Mapping is
    /// captured while the workspace is current; it never supplies correspondence.
    pub(crate) fn with_written_facts(
        mut self,
        workspace: &mut Workspace,
        root: &str,
        model: &Model,
        diff: &ModelDiff,
        side: Side,
    ) -> Self {
        let mut segments = project_segments(workspace, root);
        for row in &diff.semantic.rows {
            if !written_family(row.family) {
                continue;
            }
            let own = match side {
                Side::Before => &row.before,
                Side::After => &row.after,
            };
            let Some(own) = own else {
                continue;
            };
            let Some(parent) = own
                .provenance
                .as_ref()
                .and_then(|proof| proof.statement_id)
                .and_then(|id| model.statements.get(id))
            else {
                continue;
            };
            if parent.token_range.len() > 10_000 || own.instruction_tokens.is_empty() {
                continue;
            }
            let start = own
                .instruction_tokens
                .iter()
                .map(|range| range.start)
                .min()
                .unwrap();
            let mut end = own
                .instruction_tokens
                .iter()
                .map(|range| range.end)
                .max()
                .unwrap();
            if start < parent.token_range.start || end > parent.token_range.end || start >= end {
                continue;
            }
            let mut ranges = vec![parent.token_range.clone()];
            if parent.kind == crate::engine::language::model::StatementKind::Block
                && start >= parent.opener_range.end
            {
                let Some(close) = parent.token_range.end.checked_sub(2) else {
                    continue;
                };
                if end > close {
                    continue;
                }
                if model.expanded_tokens.get(end).is_some_and(|token| {
                    token.kind == crate::engine::language::lexer::TokenKind::Semi
                }) {
                    end += 1;
                }
                ranges = vec![
                    parent.opener_range.clone(),
                    start..end,
                    close..parent.token_range.end,
                ];
            }
            let parts = ranges
                .into_iter()
                .map(|range| {
                    let tokens = model.expanded_tokens.get(range)?;
                    let span = crate::engine::language::span::Span {
                        start: tokens.first()?.span.start,
                        end: tokens.last()?.span.end,
                    };
                    Some(segments(span))
                })
                .collect::<Option<Vec<_>>>();
            if let Some(parts) = parts {
                self.instructions.insert(row.pointer.clone(), parts);
            }
        }
        self
    }

    fn written_statement(
        &self,
        pointer: &str,
        own: Option<&crate::engine::comparison::semantic_diff::RowSide>,
    ) -> Option<Vec<&str>> {
        let own = own?;
        let proof = own.provenance.as_ref()?;
        let range = self.statement_ranges.get(&proof.statement_id?)?;
        if range.len() > 10_000 {
            return None;
        }
        let forecast = proof
            .parse_order
            .and_then(|order| self.forecast_paths.get(&(proof.statement_id?, order)));
        let parts = forecast
            .map(|parts| parts.as_slice())
            .or_else(|| self.instructions.get(pointer).map(Vec::as_slice));
        if let Some(parts) = parts {
            let file = parts
                .first()?
                .first()?
                .file
                .as_deref()
                .unwrap_or(&self.root_key);
            return parts
                .iter()
                .map(|part| {
                    let [segment] = part.as_slice() else {
                        return None;
                    };
                    if segment.file.as_deref().unwrap_or(&self.root_key) != file {
                        return None;
                    }
                    self.sources
                        .get(file)?
                        .get(segment.span.start as usize..segment.span.end as usize)
                        .map(str::trim_end)
                })
                .collect();
        }
        // Failed instruction selection must not expose unrelated block siblings.
        if !own.instruction_tokens.is_empty() {
            return None;
        }
        self.written_target(self.proven_target(Some(proof))?)
            .map(|text| vec![text])
    }

    fn written_target(&self, target: &Target) -> Option<&str> {
        let [segment] = target.segments.as_slice() else {
            return None;
        };
        let key = segment.file.as_deref().unwrap_or(&self.root_key);
        self.sources
            .get(key)?
            .get(segment.span.start as usize..segment.span.end as usize)
    }

    fn command_text(&self, statement: usize) -> Option<&str> {
        if self.statement_ranges.get(&statement)?.len() > 10_000 {
            return None;
        }
        self.written_target(self.statements.get(&statement)?)
    }

    pub(crate) fn with_snapshot_identity(mut self, input_id: &str, commit: Option<&str>) -> Self {
        self.snapshot_id = Some(input_id.to_owned());
        self.snapshot_commit = commit.map(str::to_owned);
        self
    }

    pub(crate) fn with_file_names<'a>(mut self, files: impl Iterator<Item = &'a String>) -> Self {
        for file in files {
            if self.sources.contains_key(file) {
                self.file_names.insert(file.clone(), file.clone());
            }
        }
        self
    }

    fn location(&self, segment: &WrittenSegment, coordinates: &Coordinates) -> Option<Value> {
        let key = segment.file.as_deref().unwrap_or(&self.root_key);
        let text = self.sources.get(key)?;
        text.get(segment.span.start as usize..segment.span.end as usize)?;
        if segment.span.is_empty() {
            return None;
        }
        let index = self.line_indexes.get(key)?;
        match coordinates {
            Coordinates::SnapshotMcp => {
                let start = index.position(text, segment.span.start);
                let end = index.position(text, segment.span.end);
                let mut location = json!({"input_id":self.snapshot_id, "file_key":key,
                    "line":start.line + 1, "column":start.character + 1,
                    "end_line":end.line + 1, "end_column":end.character + 1});
                if let Some(commit) = &self.snapshot_commit {
                    location["commit"] = json!(commit);
                }
                Some(location)
            }
            Coordinates::SnapshotLsp => {
                let start = index.position_utf16(text, segment.span.start);
                let end = index.position_utf16(text, segment.span.end);
                let mut location = json!({"input_id":self.snapshot_id, "file_key":key,
                    "range":{"start":{"line":start.line,"character":start.character},
                    "end":{"line":end.line,"character":end.character}}});
                if let Some(commit) = &self.snapshot_commit {
                    location["commit"] = json!(commit);
                }
                Some(location)
            }
            Coordinates::Mcp => {
                let start = index.position(text, segment.span.start);
                let end = index.position(text, segment.span.end);
                let file = if key == self.root_key {
                    self.root_uri.as_deref()
                } else {
                    Some(self.file_names.get(key).map(String::as_str).unwrap_or(key))
                };
                Some(
                    json!({"file": file, "line": start.line + 1, "column": start.character + 1,
                    "end_line": end.line + 1, "end_column": end.character + 1}),
                )
            }
        }
    }

    fn render(&self, target: Option<&Target>, coordinates: &Coordinates) -> Value {
        let Some(target) = target else {
            return Value::Null;
        };
        let locations: Vec<_> = target
            .segments
            .iter()
            .filter_map(|segment| self.location(segment, coordinates))
            .collect();
        if locations.is_empty() {
            return Value::Null;
        }
        json!({"occurrence_id": target.occurrence_id, "written_locations": locations,
            "domain": if target.dimension.is_some() { "heterogeneous" } else { "aggregate" }, "dimension": target.dimension})
    }

    fn envelope(&self) -> Value {
        if let Some(input_id) = &self.snapshot_id {
            return json!({"input_id":input_id,"root_file":self.root_key,"revision":self.revision,"complete":self.complete});
        }
        json!({"root_uri": self.root_uri, "revision": self.revision, "complete": self.complete})
    }
}

fn written_family(family: crate::engine::comparison::semantic_diff::SemanticFamily) -> bool {
    use crate::engine::comparison::semantic_diff::SemanticFamily;
    !matches!(
        family,
        SemanticFamily::Symbols
            | SemanticFamily::Parameters
            | SemanticFamily::Equations
            | SemanticFamily::Shocks
            | SemanticFamily::MacroContext
    )
}

/// Display context comes from verified captured source, after semantic comparison.
/// It never supplies token claims, pairing or additional model changes.
pub(crate) fn populate_written_statements(
    diff: &mut ModelDiff,
    before: &ComparisonInput,
    after: &ComparisonInput,
) {
    use crate::engine::comparison::semantic_diff::HighlightBasis;
    let mut remaining = diff
        .semantic
        .budgets
        .serialized_output_bytes
        .min(8 * 1024 * 1024);
    let mut highlight_limits = HashMap::new();
    let mut command_details: HashMap<_, usize> = HashMap::new();
    for index in 0..diff.semantic.rows.len() {
        let row = &diff.semantic.rows[index];
        let family = row.family;
        if !written_family(family)
            || row
                .expressions
                .iter()
                .any(|detail| detail.field == "statement_text")
        {
            continue;
        }
        let command = command_occurrence(row);
        let [old, new] = if let Some([old, new]) = command {
            [
                old.and_then(|id| before.command_text(id))
                    .map(|text| vec![text]),
                new.and_then(|id| after.command_text(id))
                    .map(|text| vec![text]),
            ]
        } else {
            [
                before.written_statement(&row.pointer, row.before.as_ref()),
                after.written_statement(&row.pointer, row.after.as_ref()),
            ]
        };
        if row.before.is_some() && old.is_none() || row.after.is_some() && new.is_none() {
            continue;
        }
        let size = |parts: &Option<Vec<&str>>| {
            parts.as_ref().map_or(0, |parts| {
                parts
                    .iter()
                    .map(|text| text.len())
                    .sum::<usize>()
                    .saturating_add(parts.len().saturating_sub(1))
            })
        };
        let bytes = size(&old).saturating_add(size(&new));
        if bytes > remaining {
            continue;
        }
        remaining -= bytes;
        let unpaired = row.correspondence_uncertain;
        let command = command.map(|pair| (pair, unpaired));
        let old_context = command
            .is_none()
            .then(|| row.before.as_ref()?.block_context.clone())
            .flatten();
        let new_context = command
            .is_none()
            .then(|| row.after.as_ref()?.block_context.clone())
            .flatten();
        let detail = if let Some(cached_row) = command.and_then(|key| command_details.get(&key)) {
            diff.semantic.rows[*cached_row]
                .expressions
                .last()
                .expect("cached command detail")
                .clone()
        } else {
            let old = old.map(|parts| parts.join("\n"));
            let new = new.map(|parts| parts.join("\n"));
            let mut detail = semantic_diff::equations::expression_detail(
                &mut diff.semantic,
                "statement_text",
                old.as_deref(),
                new.as_deref(),
            );
            if unpaired && detail.highlight_basis == HighlightBasis::PairedExpression {
                detail.highlight_basis = HighlightBasis::UnpairedTextOnly;
            }
            semantic_diff::equations::highlight_block_boundaries(
                &mut diff.semantic,
                &mut detail,
                old_context.as_ref(),
                new_context.as_ref(),
            );
            if let Some(key) = command {
                command_details.insert(key, index);
            }
            detail
        };
        if detail.availability == Availability::LimitExceeded {
            *highlight_limits.entry(family).or_insert(0) += 1;
        }
        diff.semantic.rows[index].expressions.push(detail);
    }
    if !highlight_limits.is_empty() {
        diff.semantic.availability = Availability::Partial;
        diff.coverage.availability = Availability::Partial;
        for coverage in &mut diff.coverage.families {
            if let Some(omitted) = highlight_limits.get(&coverage.family) {
                let mut limit = ComparisonLimit::new(
                    "written_statement_highlight_limit",
                    "Some written statements exceeded the highlighting budget. Exact statement text remains available.",
                    "written_statements",
                );
                limit.omitted = Some(*omitted);
                coverage.availability = Availability::Partial;
                coverage.limits.push(limit);
            }
        }
    }
}

fn target(occurrence_id: String, source: &SourceOccurrence, dimension: Option<String>) -> Target {
    Target {
        occurrence_id,
        dimension,
        segments: source.segments.clone(),
    }
}

/// Use captured file pairs for written macro edits. A file's original scan is
/// compared once, even if execution visited the same include more than once.
pub(crate) fn populate_source_comparison(
    diff: &mut ModelDiff,
    before: &ComparisonInput,
    after: &ComparisonInput,
    boundary: CaptureBoundary,
    pairs: &[SourceFilePair<'_>],
) {
    populate_written_statements(diff, before, after);
    if semantic_diff::populate_captured_sources(
        diff,
        before.source_input(boundary),
        after.source_input(boundary),
        pairs,
    )
    .is_ok()
    {
        populate_captured_macros(diff, before, after);
    }
    enforce_output_budget(diff);
}

fn populate_captured_macros(
    diff: &mut ModelDiff,
    before: &ComparisonInput,
    after: &ComparisonInput,
) {
    let mut remaining = diff
        .semantic
        .budgets
        .serialized_output_bytes
        .min(8 * 1024 * 1024);
    let mut omitted = 0;
    for file in &diff.source_changes.files {
        let (Some(old), Some(new)) = (&file.before, &file.after) else {
            continue;
        };
        let written = |input: &ComparisonInput, key: &str| {
            input
                .macro_sources
                .get(key)
                .filter(|source| {
                    source.syntax_refusal.is_none()
                        && source.normalized.as_str() == input.sources[key]
                })
                .cloned()
        };
        let Some((old_source, new_source)) =
            written(before, &old.file_key).zip(written(after, &new.file_key))
        else {
            omitted += 1;
            continue;
        };
        let Some((old_records, new_records)) = macro_records(&old_source, &mut remaining)
            .zip(macro_records(&new_source, &mut remaining))
        else {
            omitted += 1;
            continue;
        };
        compare_macro_records(
            &mut diff.semantic,
            [&old.file_key, &new.file_key],
            [&old_records, &new_records],
        );
    }
    if let Some(coverage) = diff
        .coverage
        .families
        .iter_mut()
        .find(|coverage| coverage.family == SemanticFamily::MacroContext)
    {
        coverage.fields.push("written_directives".into());
        if omitted > 0 {
            let mut limit = ComparisonLimit::new(
                "written_macro_records_unavailable",
                "Some paired files lack comparable written macro records. Captured file text remains available.",
                "macro_context",
            );
            limit.omitted = Some(omitted);
            coverage.availability = Availability::Partial;
            coverage.limits.push(limit.clone());
            diff.semantic.limits.push(limit);
        }
    }
}

#[derive(Clone, Copy)]
struct MacroRecord<'a> {
    text: &'a str,
    span: Span,
    name: Option<&'a str>,
}

fn macro_edits<'a, 'source>(
    [before, after]: [&'a [MacroRecord<'source>]; 2],
) -> Option<[&'a [MacroRecord<'source>]; 2]> {
    let prefix = before
        .iter()
        .zip(after)
        .take_while(|(old, new)| old.text == new.text)
        .count();
    if prefix == before.len() && prefix == after.len() {
        return None;
    }
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(old, new)| old.text == new.text)
        .count();
    Some([
        &before[prefix..before.len() - suffix],
        &after[prefix..after.len() - suffix],
    ])
}

fn compare_macro_records(
    diff: &mut SemanticDiff,
    files: [&str; 2],
    records: [&[MacroRecord<'_>]; 2],
) {
    let Some(edits) = macro_edits(records) else {
        return;
    };
    let candidates: HashSet<_> = edits
        .iter()
        .flat_map(|side| side.iter().filter_map(|record| record.name))
        .collect();
    if candidates.is_empty() {
        push_macro_change(diff, None, files, edits, edits);
        return;
    }
    let mut definitions = BTreeMap::<_, [Vec<_>; 2]>::new();
    for (side, records) in records.into_iter().enumerate() {
        for &record in records {
            if let Some(name) = record.name.filter(|name| candidates.contains(name)) {
                definitions.entry(name).or_default()[side].push(record);
            }
        }
    }
    let mut changes = Vec::new();
    for (&name, [before, after]) in &definitions {
        let records = [before.as_slice(), after.as_slice()];
        if let Some(edits) = macro_edits(records) {
            let first = edits[0].first().or_else(|| edits[1].first()).unwrap();
            changes.push((first.span.start, name, records, edits));
        }
    }
    changes.sort_unstable_by_key(|&(start, name, ..)| (start, name));
    let changed_names: HashSet<_> = changes.iter().map(|&(_, name, ..)| name).collect();
    for (_, name, records, edits) in changes {
        push_macro_change(diff, Some(name), files, records, edits);
    }
    if changed_names.is_empty() {
        push_macro_change(diff, None, files, edits, edits);
    } else {
        // Retain other edits and order changes after taking out the definitions
        // already described by name. Unchanged context contributes no row.
        let remaining = edits.map(|side| {
            side.iter()
                .copied()
                .filter(|record| record.name.is_none_or(|name| !changed_names.contains(name)))
                .collect::<Vec<_>>()
        });
        if let Some(edits) = macro_edits([&remaining[0], &remaining[1]]) {
            push_macro_change(diff, None, files, edits, edits);
        }
    }
}

fn push_macro_change(
    diff: &mut SemanticDiff,
    name: Option<&str>,
    [before_file, after_file]: [&str; 2],
    [before, after]: [&[MacroRecord<'_>]; 2],
    [old_edit, new_edit]: [&[MacroRecord<'_>]; 2],
) {
    let change = match (name, before.is_empty(), after.is_empty()) {
        (Some(_), true, _) => ChangeKind::Added,
        (Some(_), _, true) => ChangeKind::Removed,
        _ => ChangeKind::Changed,
    };
    let side = |file: &str, first: Option<&MacroRecord<'_>>| {
        let mut side = RowSide::named(file, ComparisonScope::global());
        side.provenance = first.map(|record| OccurrenceProvenance {
            span: record.span,
            parse_order: None,
            equation_id: None,
            statement_id: None,
        });
        side
    };
    let state = |records: &[MacroRecord<'_>]| {
        FieldState::present(FieldValue::List(
            records
                .iter()
                .map(|record| FieldValue::Text(record.text.into()))
                .collect(),
        ))
    };
    let mut row = SemanticRow::new(
        SemanticFamily::MacroContext,
        change,
        name.unwrap_or("Written macro context"),
    );
    let [old, new] = [old_edit, new_edit]
        .map(|edits| edits.iter().map(|record| record.text).collect::<Vec<_>>());
    let mut aligned = Vec::new();
    let available = old.is_empty()
        || new.is_empty()
        || diff.charge_token_alignment(old.len().saturating_add(1), new.len().saturating_add(1))
            == Availability::Complete;
    if available {
        semantic_diff::align_lines(&old, &new, &mut aligned);
    }
    let expression = |edits: &[&str], omitted_role| {
        let text = edits.join("\n");
        if !available {
            return ExpressionSide::plain(&text);
        }
        let runs = aligned
            .iter()
            .filter(|(role, _)| *role != omitted_role)
            .enumerate()
            .map(|(index, (role, line))| TokenRun {
                text: if index == 0 {
                    (*line).into()
                } else {
                    format!("\n{line}")
                },
                role: *role,
            })
            .collect();
        ExpressionSide {
            text,
            runs,
            display_runs: None,
        }
    };
    row.expressions.push(ExpressionDetail {
        field: "written_directives".into(),
        before: (change != ChangeKind::Added).then(|| expression(&old, TokenRole::Added)),
        after: (change != ChangeKind::Removed).then(|| expression(&new, TokenRole::Removed)),
        highlight_basis: if available {
            HighlightBasis::PairedExpression
        } else {
            HighlightBasis::None
        },
        availability: if available {
            Availability::Complete
        } else {
            Availability::LimitExceeded
        },
        reason: (!available).then(|| {
            "Macro code exceeded the highlighting budget. Exact text remains available.".into()
        }),
    });
    let first_edit = |role| {
        if available {
            aligned
                .iter()
                .take_while(|(entry, _)| *entry != role)
                .filter(|(entry, _)| *entry == TokenRole::Unchanged)
                .count()
        } else {
            0
        }
    };
    if change != ChangeKind::Added {
        row.before = Some(side(
            before_file,
            old_edit.get(first_edit(TokenRole::Removed)),
        ));
    }
    if change != ChangeKind::Removed {
        row.after = Some(side(after_file, new_edit.get(first_edit(TokenRole::Added))));
    }
    row.facets.push(ChangeFacet::Options);
    row.fields.push(FieldChange::new(
        "written_directives",
        "Macro code",
        row.before
            .as_ref()
            .map_or_else(FieldState::absent, |_| state(old_edit)),
        row.after
            .as_ref()
            .map_or_else(FieldState::absent, |_| state(new_edit)),
    ));
    diff.push_row(row);
}

fn macro_records<'a>(
    source: &'a MacroSource,
    remaining: &mut usize,
) -> Option<Vec<MacroRecord<'a>>> {
    let mut result = Vec::new();
    let mut sites = source.sites.iter().peekable();
    for token in source.tokens.iter() {
        if crate::engine::control::cancelled() {
            return None;
        }
        if matches!(token.kind, TokenKind::MacroDir | TokenKind::MacroInterp) {
            let text = token.text(&source.normalized);
            let text = if token.kind == TokenKind::MacroDir {
                semantic_diff::comments::macro_argument(text).trim_end()
            } else {
                text
            };
            *remaining = remaining.checked_sub(text.len().saturating_add(48))?;
            while sites
                .peek()
                .is_some_and(|site| site.directive_span.start < token.span.start)
            {
                sites.next();
            }
            let name = sites
                .peek()
                .filter(|site| {
                    site.directive_span == token.span
                        && matches!(
                            site.kind,
                            DirectiveKind::Definition | DirectiveKind::FunctionDefinition
                        )
                })
                .and_then(|site| site.name.as_deref());
            result.push(MacroRecord {
                text,
                span: token.span,
                name,
            });
        }
    }
    Some(result)
}

pub(crate) fn navigation_json(
    diff: &ModelDiff,
    before: &ComparisonInput,
    after: &ComparisonInput,
    coordinates: Coordinates,
) -> Value {
    let mut builder = Rows {
        before,
        after,
        coordinates,
        rows: Vec::new(),
    };
    for (list, names, old, new) in [
        ("added_endogenous", &diff.added_endogenous, false, true),
        ("removed_endogenous", &diff.removed_endogenous, true, false),
        ("common_endogenous", &diff.common_endogenous, true, true),
        ("added_exogenous", &diff.added_exogenous, false, true),
        ("removed_exogenous", &diff.removed_exogenous, true, false),
        ("common_exogenous", &diff.common_exogenous, true, true),
        ("added_parameters", &diff.added_parameters, false, true),
        ("removed_parameters", &diff.removed_parameters, true, false),
        ("common_parameters", &diff.common_parameters, true, true),
    ] {
        for (index, name) in names.iter().enumerate() {
            builder.symbol(&format!("/{list}/{index}"), name, old, new);
        }
    }
    for (index, change) in diff.changed_parameter_values.iter().enumerate() {
        builder.push(json!({"id": format!("/changed_parameter_values/{index}"), "kind": "parameter", "name": change.name}),
            before.parameters.get(&change.name), after.parameters.get(&change.name));
    }
    for (index, change) in diff.symbols_changed.iter().enumerate() {
        builder.symbol(
            &format!("/symbols_changed/{index}"),
            &change.name,
            true,
            true,
        );
    }
    builder.equations(
        "",
        &diff.added_equations,
        &diff.removed_equations,
        &diff.changed_equations,
    );
    builder.unmatched("", &diff.unmatched_same_name);
    for (index, dimension) in diff.heterogeneous_equations.iter().enumerate() {
        let prefix = format!("/heterogeneous_equations/{index}");
        builder.equations(
            &prefix,
            &dimension.added,
            &dimension.removed,
            &dimension.changed,
        );
        builder.unmatched(&prefix, &dimension.unmatched_same_name);
    }
    for (index, change) in diff.shock_setup_changes.iter().enumerate() {
        builder.push(json!({"id": format!("/shock_setup_changes/{index}"), "kind": "shock", "form": change.form,
            "role": change.role, "name": change.target, "dimension": change.before.as_ref().or(change.after.as_ref()).and_then(|setting| setting.heterogeneity.as_deref())}),
            change.before.as_ref().and_then(|setting| before.shocks.get(&setting.occurrence_id)),
            change.after.as_ref().and_then(|setting| after.shocks.get(&setting.occurrence_id)));
    }
    // Legacy pointers already have their original navigation shape. Independently
    // owned semantic/context rows resolve only private accepted occurrence proof.
    let mut ids: std::collections::BTreeSet<_> = builder
        .rows
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect();
    for row in &diff.semantic.rows {
        if !ids.insert(row.pointer.clone()) {
            continue;
        }
        let old = before.semantic_target(&row.pointer, row.before.as_ref());
        let new = after.semantic_target(&row.pointer, row.after.as_ref());
        builder.push(
            json!({"id":row.pointer,"kind":"semantic","family":row.family,"name":row.name}),
            old.as_ref(),
            new.as_ref(),
        );
    }
    // A missing child can navigate to its proven counterpart parent without
    // inventing a child occurrence or changing the structural row's side presence.
    let contexts: HashMap<_, _> = diff
        .semantic
        .rows
        .iter()
        .filter_map(|row| {
            let opener = |missing: bool,
                          present: Option<&crate::engine::comparison::semantic_diff::RowSide>,
                          input: &ComparisonInput| {
                let context = present.filter(|_| missing).and_then(|side| {
                    let target = input.context_openers.get(&side.counterpart_statement?)?;
                    // Like direct symbol targets, context targets use the row's
                    // scope even when the written declaration has another scope.
                    Some(Target {
                        dimension: side.scope.dimension.clone(),
                        ..target.clone()
                    })
                });
                input.render(context.as_ref(), &builder.coordinates)
            };
            let old = opener(row.before.is_none(), row.after.as_ref(), before);
            let new = opener(row.after.is_none(), row.before.as_ref(), after);
            (!old.is_null() || !new.is_null())
                .then(|| (row.pointer.as_str(), json!({"before":old,"after":new})))
        })
        .collect();
    for row in &mut builder.rows {
        if let Some(context) = row["id"].as_str().and_then(|id| contexts.get(id)) {
            // Retain the original wire name for compatible extension clients.
            row["block_openers"] = context.clone();
        }
    }
    for reference in &diff.semantic.references {
        if !ids.insert(reference.pointer.clone()) {
            continue;
        }
        let proof = reference.provenance.as_ref();
        builder.push(json!({"id":reference.pointer,"kind":"reference","name":reference.symbol,"equation_pointer":reference.equation_pointer}),
            (reference.side == Side::Before).then(|| before.proven_target(proof)).flatten(),
            (reference.side == Side::After).then(|| after.proven_target(proof)).flatten());
    }
    json!({"schema_version": if matches!(builder.coordinates, Coordinates::SnapshotLsp | Coordinates::SnapshotMcp) { 2 } else { 1 }, "before": before.envelope(), "after": after.envelope(), "rows": builder.rows})
}

pub(crate) struct PreparedComparison {
    pub diff: ModelDiff,
    pub before: ComparisonInput,
    pub after: ComparisonInput,
}

/// The snapshot indices include every retained row, even when only one page is returned.
pub(crate) struct SemanticWire<'a> {
    pub before: &'a ComparisonInput,
    pub after: &'a ComparisonInput,
    coordinates: Coordinates,
    rows: &'a [SemanticRow],
    pointers: OnceCell<HashMap<&'a str, String>>,
}

impl<'a> SemanticWire<'a> {
    pub fn new(
        diff: &'a ModelDiff,
        before: &'a ComparisonInput,
        after: &'a ComparisonInput,
        coordinates: Coordinates,
    ) -> Self {
        Self {
            before,
            after,
            coordinates,
            rows: &diff.semantic.rows,
            pointers: OnceCell::new(),
        }
    }

    fn pointers(&self) -> &HashMap<&'a str, String> {
        self.pointers.get_or_init(|| {
            self.rows
                .iter()
                .enumerate()
                .map(|(index, row)| (row.pointer.as_str(), format!("/semantic/rows/{index}")))
                .collect()
        })
    }

    pub fn row_pointer(&self, row: &SemanticRow) -> &str {
        &self.pointers()[row.pointer.as_str()]
    }

    pub fn row(&self, row: &SemanticRow) -> Value {
        let mut value = serde_json::to_value(row).expect("serializable comparison row");
        let id = self.row_pointer(row);
        value["pointer"] = json!(id);
        value["statement_group"] = json!(command_group(row));
        for side in ["before", "after"] {
            if let Some(context) = value[side]
                .get_mut("context")
                .and_then(Value::as_object_mut)
                && let Some(pointer) = context.get_mut("pointer")
                && let Some(owner) = pointer.as_str()
            {
                *pointer = json!(self.pointers().get(owner));
            }
        }
        value
    }

    pub fn row_locations(&self, row: &SemanticRow) -> [Value; 2] {
        [
            self.before.render(
                self.before.row_target(row, Side::Before).as_ref(),
                &self.coordinates,
            ),
            self.after.render(
                self.after.row_target(row, Side::After).as_ref(),
                &self.coordinates,
            ),
        ]
    }

    pub fn row_navigation(&self, row: &SemanticRow, locations: [Value; 2]) -> Value {
        let [before, after] = locations;
        let mut target = json!({"id":self.row_pointer(row), "kind":"semantic",
            "family":row.family,"name":row.name,"before":before,"after":after});
        let opener = |missing: bool,
                      present: Option<&super::semantic_diff::RowSide>,
                      input: &ComparisonInput| {
            let mapped = present.filter(|_| missing).and_then(|side| {
                let target = input.context_openers.get(&side.counterpart_statement?)?;
                Some(Target {
                    dimension: side.scope.dimension.clone(),
                    ..target.clone()
                })
            });
            input.render(mapped.as_ref(), &self.coordinates)
        };
        let old = opener(row.before.is_none(), row.after.as_ref(), self.before);
        let new = opener(row.after.is_none(), row.before.as_ref(), self.after);
        if !old.is_null() || !new.is_null() {
            target["block_openers"] = json!({"before":old,"after":new});
        }
        target
    }

    fn equation_pointer<'b>(&'b self, reference: &'b EquationReference) -> &'b str {
        self.pointers()
            .get(reference.equation_pointer.as_str())
            .unwrap_or(&reference.pointer)
    }

    pub fn reference(&self, reference: &EquationReference) -> Value {
        let mut value = serde_json::to_value(reference).expect("serializable reference");
        value["equation_pointer"] = json!(self.equation_pointer(reference));
        value
    }

    pub fn reference_navigation(&self, reference: &EquationReference) -> Value {
        let proof = reference.provenance.as_ref();
        json!({
            "id":reference.pointer, "kind":"reference", "name":reference.symbol,
            "equation_pointer":self.equation_pointer(reference),
            "before":self.before.render((reference.side == Side::Before).then(|| self.before.proven_target(proof)).flatten(), &self.coordinates),
            "after":self.after.render((reference.side == Side::After).then(|| self.after.proven_target(proof)).flatten(), &self.coordinates)
        })
    }

    pub fn navigation(&self, rows: Vec<Value>) -> Value {
        json!({"schema_version":if matches!(self.coordinates, Coordinates::SnapshotLsp | Coordinates::SnapshotMcp) { 2 } else { 1 },
            "before":self.before.envelope(), "after":self.after.envelope(), "rows":rows})
    }
}

/// Publish one comparison owner per retained semantic fact in the editor snapshot.
pub(crate) fn semantic_wire(
    diff: &ModelDiff,
    before: &ComparisonInput,
    after: &ComparisonInput,
    coordinates: Coordinates,
) -> (Value, Value) {
    let wire = SemanticWire::new(diff, before, after, coordinates);
    let summary = comparison_summary(diff);
    let rows: Vec<_> = diff.semantic.rows.iter().map(|row| wire.row(row)).collect();
    let references: Vec<_> = diff
        .semantic
        .references
        .iter()
        .map(|reference| wire.reference(reference))
        .collect();
    let navigation = diff
        .semantic
        .rows
        .iter()
        .map(|row| wire.row_navigation(row, wire.row_locations(row)))
        .chain(
            diff.semantic
                .references
                .iter()
                .map(|reference| wire.reference_navigation(reference)),
        )
        .collect();
    (
        json!({
            "comparison_versions":{"semantic":3,"source_changes":2,"coverage":1},
            "semantic": semantic_section(diff, &summary, rows, references),
            "source_changes": source_section(diff, &diff.source_changes.files),
            "coverage":diff.coverage, "summary":summary
        }),
        wire.navigation(navigation),
    )
}

pub(crate) fn semantic_section(
    diff: &ModelDiff,
    summary: &Value,
    rows: Vec<Value>,
    references: Vec<Value>,
) -> Value {
    json!({"schema_version":3,"availability":summary["semantic_availability"],
        "budgets":diff.semantic.budgets,"limits":diff.semantic.limits,"rows":rows,"references":references})
}

pub(crate) fn source_section(diff: &ModelDiff, files: impl serde::Serialize) -> Value {
    let source = &diff.source_changes;
    json!({"schema_version":2,"availability":source.availability,"files":files,
        "limits":source.limits,"root_text":source.root_text,"executed_includes":source.executed_includes})
}

fn command_occurrence(row: &SemanticRow) -> Option<[Option<usize>; 2]> {
    use super::semantic_diff::RowSide;
    fn command_id(side: &RowSide) -> Option<usize> {
        if side.context.as_ref()?.kind != "command" {
            return None;
        }
        side.provenance.as_ref()?.statement_id
    }
    match (row.before.as_ref(), row.after.as_ref()) {
        (Some(old), Some(new)) if old.context.as_ref()?.name == new.context.as_ref()?.name => {
            Some([Some(command_id(old)?), Some(command_id(new)?)])
        }
        // A fact can be added or removed inside a paired command. Inherit the
        // parent's proven counterpart, or keep the key on the present side only.
        (Some(old), None) => Some([Some(command_id(old)?), old.counterpart_statement]),
        (None, Some(new)) => Some([new.counterpart_statement, Some(command_id(new)?)]),
        _ => None,
    }
}

fn command_group(row: &SemanticRow) -> Option<String> {
    let [before, after] =
        command_occurrence(row)?.map(|id| id.map_or(String::new(), |id| id.to_string()));
    Some(format!("{before}:{after}"))
}

pub(crate) fn comparison_summary(diff: &ModelDiff) -> Value {
    use ComparisonEffect::*;
    let mut issues = Vec::new();
    for (family, limits) in diff
        .coverage
        .families
        .iter()
        .map(|family| (Some(family.family), family.limits.as_slice()))
        .chain(std::iter::once((None, diff.semantic.limits.as_slice())))
    {
        for limit in limits {
            if let Some(effect) = semantic_effect(&limit.code)
                && !issues.iter().any(|issue: &ComparisonIssue<'_>| {
                    issue.limit == limit && (family.is_none() || issue.family == family)
                })
            {
                issues.push(ComparisonIssue {
                    effect,
                    family,
                    file: None,
                    limit,
                });
            }
        }
    }
    let model_complete = !issues
        .iter()
        .any(|issue| matches!(issue.effect, ModelRows | Pairing));
    let reference_complete =
        model_complete && !issues.iter().any(|issue| issue.effect == References);
    let semantic_availability = if issues.is_empty() {
        Availability::Complete
    } else {
        Availability::Partial
    };
    let paired_files = diff
        .source_changes
        .files
        .iter()
        .filter(|file| file.correspondence != SourceCorrespondence::Unpaired)
        .count();
    let unpaired_files = diff.source_changes.files.len() - paired_files;
    let pairing = ComparisonLimit {
        code: "source_correspondence_unproved".into(),
        reason: "Some captured files have no proven counterpart. Their exact text is available on the captured side.".into(),
        omitted: (unpaired_files > 0).then_some(unpaired_files),
        owner: "source_changes".into(),
    };
    if unpaired_files > 0 {
        issues.push(ComparisonIssue {
            effect: Pairing,
            family: None,
            file: None,
            limit: &pairing,
        });
    }
    for limit in &diff.source_changes.limits {
        issues.push(ComparisonIssue {
            effect: CapturedText,
            family: None,
            file: None,
            limit,
        });
    }
    for file in &diff.source_changes.files {
        for limit in &file.limits {
            issues.push(ComparisonIssue {
                effect: TextHunks,
                family: None,
                file: file
                    .after
                    .as_ref()
                    .or(file.before.as_ref())
                    .map(|side| side.file_key.as_str()),
                limit,
            });
        }
    }
    let file_count = diff.source_changes.files.len();
    let files_complete =
        diff.source_changes.root_text != RootText::Unavailable && unpaired_files == 0;
    json!({
        "semantic_rows":model_complete.then_some(diff.semantic.rows.len()),
        "available_semantic_rows":diff.semantic.rows.len(),
        "source_files":files_complete.then_some(file_count),
        "available_source_files":file_count,
        "reference_membership_complete":reference_complete,
        "semantic_availability":semantic_availability,
        "source_availability":diff.source_changes.availability,
        "root_text":diff.source_changes.root_text,
        "executed_includes":diff.source_changes.executed_includes,
        "paired_file_changes":paired_files, "unpaired_files":unpaired_files,
        "issues":issues
    })
}

struct Rows<'a> {
    before: &'a ComparisonInput,
    after: &'a ComparisonInput,
    coordinates: Coordinates,
    rows: Vec<Value>,
}

impl Rows<'_> {
    fn push(&mut self, mut row: Value, before: Option<&Target>, after: Option<&Target>) {
        row["before"] = self.before.render(before, &self.coordinates);
        row["after"] = self.after.render(after, &self.coordinates);
        self.rows.push(row);
    }

    fn symbol(&mut self, id: &str, name: &str, old: bool, new: bool) {
        self.push(
            json!({"id": id, "kind": "symbol", "name": name}),
            old.then(|| self.before.symbols.get(name)).flatten(),
            new.then(|| self.after.symbols.get(name)).flatten(),
        );
    }

    fn single_equation(&mut self, id: String, row: &IndexedEquation, old: bool) {
        let key = (row.dimension.clone(), row.index);
        self.push(
            json!({"id": id, "kind": "equation", "domain": row.domain, "dimension": row.dimension,
            "index_old": old.then_some(row.index), "index_new": (!old).then_some(row.index)}),
            old.then(|| self.before.equations.get(&key)).flatten(),
            (!old).then(|| self.after.equations.get(&key)).flatten(),
        );
    }

    fn equations(
        &mut self,
        prefix: &str,
        added: &[IndexedEquation],
        removed: &[IndexedEquation],
        changed: &[EquationChange],
    ) {
        let suffix = if prefix.is_empty() { "_equations" } else { "" };
        for (index, row) in added.iter().enumerate() {
            self.single_equation(format!("{prefix}/added{suffix}/{index}"), row, false);
        }
        for (index, row) in removed.iter().enumerate() {
            self.single_equation(format!("{prefix}/removed{suffix}/{index}"), row, true);
        }
        for (index, row) in changed.iter().enumerate() {
            self.push(json!({"id": format!("{prefix}/changed{suffix}/{index}"), "kind": "equation", "domain": row.domain,
                "dimension": row.dimension, "index_old": row.index_old, "index_new": row.index_new}),
                self.before.equations.get(&(row.dimension.clone(), row.index_old)),
                self.after.equations.get(&(row.dimension.clone(), row.index_new)));
        }
    }

    fn unmatched(&mut self, prefix: &str, groups: &[crate::engine::comparison::UnmatchedSameName]) {
        for (index, group) in groups.iter().enumerate() {
            for (side, rows, old) in [
                ("removed", &group.removed, true),
                ("added", &group.added, false),
            ] {
                for (row_index, row) in rows.iter().enumerate() {
                    self.single_equation(
                        format!("{prefix}/unmatched_same_name/{index}/{side}/{row_index}"),
                        row,
                        old,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::comparison::semantic_diff::{
        ChangeKind, ComparisonScope, RowSide, SemanticFamily, SemanticRow,
    };

    #[test]
    fn semantic_navigation_retains_only_reachable_targets() {
        // A small change should not copy the entire workspace's jump table.
        // A missing parent, declaration, equation copy or reference must not
        // silently substitute a nearby target when building a later page.
        for n in [4, 30] {
            let root = "proof:main";
            let model = format!(
                "parameters p; p=1;\n@#for i in 1:{n}\nvar x@{{i}};\n@#endfor\nmodel;\n@#for i in 1:{n}\n[name='eq@{{i}}'] x@{{i}}=p;\n@#endfor\nend;\nstoch_simul(order=1);"
            );
            for (from, to) in [
                ("", ""),
                ("p=1;", "p=2;"),
                ("=p;", "=p+1;"),
                ("order=1", "order=2,nograph"),
                ("x@{i}", "y@{i}"),
                ("var x@{i};", "var x@{i} (long_name='Income');"),
                ("stoch_simul(order=1);", ""),
            ] {
                let build = |text: &str| {
                    let mut ws = Workspace::new();
                    ws.update_document(root, text);
                    let parsed = ws.get_effective_model(root).unwrap().clone();
                    (ws, parsed)
                };
                let (mut left, a) = build(&model);
                let (mut right, b) = build(&model.replace(from, to));
                use crate::engine::comparison::ComparisonModel;
                let diff = crate::engine::comparison::compare_captured_models(
                    ComparisonModel::new(&a, None),
                    ComparisonModel::new(&b, None),
                    None,
                    None,
                );
                let capture = |ws: &mut Workspace, model: &Model, side| {
                    let all =
                        ComparisonInput::capture(ws, root, None, None, model, std::iter::empty())
                            .with_written_facts(ws, root, model, &diff, side);
                    let selected = ComparisonInput::for_semantic_diff(
                        ws, root, None, None, model, &diff, side,
                    );
                    (all, selected)
                };
                let (old, selected_old) = capture(&mut left, &a, Side::Before);
                let (new, selected_new) = capture(&mut right, &b, Side::After);
                let render = |before: &ComparisonInput, after: &ComparisonInput| {
                    let mut result = diff.clone();
                    populate_written_statements(&mut result, before, after);
                    semantic_wire(&result, before, after, Coordinates::Mcp)
                };
                assert_eq!(
                    render(&old, &new),
                    render(&selected_old, &selected_new),
                    "{n}, {from} -> {to}"
                );
                if from.is_empty() {
                    assert!(old.symbols.len() >= n);
                    assert!(selected_old.statements.is_empty() && selected_old.symbols.is_empty());
                    assert!(
                        selected_new.equations.is_empty() && selected_new.declarations.is_empty()
                    );
                } else {
                    assert!(!diff.semantic.rows.is_empty(), "{n}, {from} -> {to}");
                }
            }
        }
    }

    #[test]
    fn repeated_writes_and_declarations_keep_their_exact_navigation_owners_in_one_pass() {
        // Searching the statement and declaration lists from scratch for each
        // name was quadratic. A name-only index can choose an earlier macro copy.
        use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
        let path =
            std::env::temp_dir().join(format!("comparison owners #{}.mod", std::process::id()));
        let root = path.to_str().unwrap();
        let mut lookup_cost = None;
        for n in [2, 9, 100] {
            let source = format!(
                "parameters p;\n@#for i in 1:{n}\nparameters q@{{i}};\np = @{{i}}; q@{{i}} = p;\n@#endfor\n"
            );
            let mut workspace = Workspace::new();
            workspace.update_document(root, &source);
            let model = workspace.get_effective_model(root).unwrap().clone();
            OWNER_VISITS.set(0);
            PATH_LOOKUPS.set(0);
            let input = ComparisonInput::capture(
                &mut workspace,
                root,
                None,
                None,
                &model,
                std::iter::empty(),
            );
            // The same captured file must not be reopened for every opener.
            let lookups = PATH_LOOKUPS.get();
            assert_eq!(
                lookups,
                *lookup_cost.get_or_insert(lookups),
                "{n} variables"
            );
            for name in std::iter::once(String::from("p")).chain((1..=n).map(|i| format!("q{i}"))) {
                let winner = model
                    .param_assignments
                    .iter()
                    .rposition(|row| model.name(row.name) == name)
                    .unwrap();
                let owner = model
                    .statements
                    .iter()
                    .find(
                        |s| matches!(s.assignment,Some(AssignmentIndex::Parameter(i)) if i==winner),
                    )
                    .unwrap();
                let decl = model
                    .written_declarations
                    .iter()
                    .find(|d| model.name(d.declaration.name) == name)
                    .unwrap();
                assert_eq!(
                    input.parameters[&name].occurrence_id,
                    format!("s{}", owner.id)
                );
                assert_eq!(
                    input.symbols[&name].occurrence_id,
                    format!("d{}", decl.declaration.parse_order)
                );
            }
            assert!(
                OWNER_VISITS.get() <= model.statements.len() + model.written_declarations.len(),
                "{} owner checks for {n} variables",
                OWNER_VISITS.get()
            );
        }
    }

    #[test]
    fn semantic_targets_require_consistent_private_occurrence_proof() {
        let source = "parameters p; p=1; var y z; model; y=p; z=y; end;";
        let mut workspace = Workspace::new();
        workspace.update_document("proof:root", source);
        let model = workspace.get_effective_model("proof:root").unwrap().clone();
        let input = ComparisonInput::capture(
            &mut workspace,
            "proof:root",
            None,
            None,
            &model,
            std::iter::empty::<Option<&ShockSetting>>(),
        );
        let written = &model.written_equations[0];
        let proof = OccurrenceProvenance {
            span: written.equation.span,
            parse_order: Some(written.equation.parse_order),
            equation_id: Some(0),
            statement_id: Some(written.statement_id),
        };
        let mut diff = crate::engine::comparison::compare_models(&model, &model);
        for (name, retained) in [
            ("valid", Some(proof.clone())),
            (
                "invalid_equation",
                Some(OccurrenceProvenance {
                    equation_id: Some(999),
                    ..proof.clone()
                }),
            ),
            (
                "wrong_parent",
                Some(OccurrenceProvenance {
                    statement_id: Some(0),
                    ..proof.clone()
                }),
            ),
            (
                "wrong_order",
                Some(OccurrenceProvenance {
                    parse_order: Some(usize::MAX),
                    ..proof.clone()
                }),
            ),
            (
                "wrong_equation_order_same_parent",
                Some(OccurrenceProvenance {
                    parse_order: Some(model.written_equations[1].equation.parse_order),
                    ..proof.clone()
                }),
            ),
            ("display_only", None),
        ] {
            let mut side = RowSide::named(name, ComparisonScope::aggregate());
            side.equation_index = Some(0);
            side.occurrence = Some(written.equation.parse_order);
            side.provenance = retained;
            let mut row = SemanticRow::new(SemanticFamily::Equations, ChangeKind::Added, name);
            row.after = Some(side);
            diff.semantic.push_row(row);
        }
        let navigation = navigation_json(&diff, &input, &input, Coordinates::Mcp);
        let rows: Vec<_> = navigation["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["kind"] == "semantic")
            .collect();
        assert_eq!(rows.len(), 6);
        assert!(rows[0]["after"].is_object());
        assert!(rows[1..].iter().all(|row| row["after"].is_null()));
    }

    #[test]
    fn written_declaration_target_keeps_dimension_before_retyping() {
        let source =
            "heterogeneity_dimension d; var(heterogeneity=d) y; change_type(parameters) y;";
        let mut workspace = Workspace::new();
        workspace.update_document("proof:root", source);
        let model = workspace.get_effective_model("proof:root").unwrap().clone();
        let written = model
            .written_declarations
            .iter()
            .find(|written| model.name(written.declaration.name) == "y")
            .unwrap();
        assert!(model.final_heterogeneity(&written.declaration).is_none());
        let input = ComparisonInput::capture(
            &mut workspace,
            "proof:root",
            None,
            None,
            &model,
            std::iter::empty::<Option<&ShockSetting>>(),
        );
        let target = input
            .proven_target(Some(&OccurrenceProvenance {
                span: written.declaration.span,
                parse_order: Some(written.declaration.parse_order),
                equation_id: None,
                statement_id: Some(written.statement_id),
            }))
            .unwrap();
        assert_eq!(target.dimension.as_deref(), Some("d"));
        assert_eq!(input.symbols["y"].dimension, None);
    }
}
