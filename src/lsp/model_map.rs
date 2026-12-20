//! LSP locations and file-local presentation over the shared written model map.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Value, json};
use tower_lsp::lsp_types::*;

use crate::engine::analysis::source_inventory::{SourceInventory, SourceItem, SourceItemKind};
use crate::engine::analysis::timing::TimingAnalysis;
use crate::engine::analysis_configuration::SourceAvailability;
use crate::engine::language::expand::ExpandReport;
use crate::engine::language::model::{Model, StatementKind, WrittenDeclaration};
use crate::engine::language::span::{LineIndex, Span};
use crate::engine::workspace::Workspace;
use crate::engine::workspace::include_resolver::{is_virtual_uri, normalize_uri};
use crate::engine::workspace::model_map::{
    EquationOccurrence, SourceOccurrence, WrittenModelMap, WrittenSegment,
};
use crate::lsp::settings::PresentationSettings;
use std::sync::{Arc, Weak};

/// The client already owns the complete reply. Keep just enough to confirm
/// its projection is still current without retaining model data on its behalf.
#[derive(Default)]
pub(super) struct ModelInfoProofs {
    serial: u64,
    recent: std::collections::VecDeque<(String, ModelInfoProof)>,
}

pub(super) struct ModelInfoProof {
    model: Weak<Model>,
    report: Weak<ExpandReport>,
    context: [u8; 32],
}

impl ModelInfoProof {
    pub(super) fn capture(
        model: &Arc<Model>,
        report: &Arc<ExpandReport>,
        view: &WrittenView<'_>,
        metadata: &Value,
    ) -> Self {
        use sha2::{Digest, Sha256};
        // Navigation can change with the spelling of open URIs even if
        // file identities, versions and the effective model stay identical.
        let uris: BTreeMap<_, _> = view.known_uris.iter().collect();
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &(metadata, uris)).expect("model information metadata");
        Self {
            model: Arc::downgrade(model),
            report: Arc::downgrade(report),
            context: hash.finalize().into(),
        }
    }
}

impl ModelInfoProofs {
    pub(super) fn matches(&self, id: &str, proof: &ModelInfoProof) -> bool {
        self.recent.iter().any(|(key, old)| {
            key == id
                && old.model.ptr_eq(&proof.model)
                && old.report.ptr_eq(&proof.report)
                && old.context == proof.context
        })
    }
    pub(super) fn remember(&mut self, proof: ModelInfoProof) -> Option<String> {
        self.serial = self.serial.checked_add(1)?;
        let id = self.serial.to_string();
        if self.recent.len() >= 8 {
            self.recent.pop_front();
        }
        self.recent.push_back((id.clone(), proof));
        Some(id)
    }
}

pub(crate) struct WrittenView<'a> {
    pub uri: &'a Url,
    pub text: &'a str,
    pub model: &'a Model,
    pub map: &'a WrittenModelMap,
    pub workspace: Option<&'a Workspace>,
    pub authoritative: bool,
    pub final_types: bool,
    root_key: String,
    sources: RefCell<HashMap<String, SourceIndex<'a>>>,
    known_uris: HashMap<String, Url>,
}

struct SourceIndex<'a> {
    uri: Url,
    text: &'a str,
    index: Arc<LineIndex>,
}
struct StatementGroup {
    ids: Vec<usize>,
    range: Range,
    anchor: Option<Range>,
    members: Members,
}
#[derive(Default)]
struct Members {
    objects: Vec<usize>,
    children: Vec<usize>,
    declarations: Vec<usize>,
    equations: Vec<usize>,
}
struct EquationLeaf {
    label: String,
    range: Range,
    numbers: BTreeSet<usize>,
    dimensions: BTreeSet<Option<String>>,
    states: BTreeSet<&'static str>,
    copies: usize,
}

pub(crate) fn written_range(text: &str, span: Span) -> Option<Range> {
    text.get(span.start as usize..span.end as usize)?;
    Some(super::span_range(&LineIndex::written(text), text, span))
}

fn contains(parent: Range, child: Range) -> bool {
    parent.start <= child.start && child.end <= parent.end
}

#[allow(deprecated)]
fn symbol(
    name: String,
    detail: Option<String>,
    kind: SymbolKind,
    range: Range,
    selection: Range,
    children: Vec<DocumentSymbol>,
) -> DocumentSymbol {
    DocumentSymbol {
        name,
        detail,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range: selection,
        children: (!children.is_empty()).then_some(children),
    }
}

pub(super) fn range_key(range: Range) -> (u32, u32, u32, u32) {
    (
        range.start.line,
        range.start.character,
        range.end.line,
        range.end.character,
    )
}

fn declaration_icon(kind: &str) -> SymbolKind {
    match kind {
        "parameters" => SymbolKind::NUMBER,
        "varexo" | "varexo_det" => SymbolKind::FIELD,
        "external_function" => SymbolKind::FUNCTION,
        "heterogeneity_dimension" => SymbolKind::NAMESPACE,
        _ => SymbolKind::VARIABLE,
    }
}

fn declaration_detail(
    kind: &str,
    written_kind: &str,
    long_name: Option<&str>,
    tex_name: Option<&str>,
    preferences: &PresentationSettings,
) -> Option<String> {
    let mut details = Vec::new();
    if kind != written_kind {
        details.push(kind.to_owned());
    }
    if preferences.name_details.long_name
        && let Some(long) = long_name
    {
        details.push(format!(
            "Long name: {}",
            if long.is_empty() { "(empty)" } else { long }
        ));
    }
    if preferences.name_details.tex
        && let Some(tex) = tex_name
    {
        details.push(format!("TeX: ${tex}$"));
    }
    (!details.is_empty()).then(|| details.join(" · "))
}

#[cfg(test)]
thread_local! {
    static DISPLAY_ANCHORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Reuse written Outline labels over verified token positions in one display document.
pub(crate) fn preview_symbols(
    uri: &Url,
    text: &str,
    model: &Model,
    map: &WrittenModelMap,
    token_spans: &[Option<Span>],
    preferences: &PresentationSettings,
    authoritative: bool,
) -> Vec<DocumentSymbol> {
    if token_spans.len() != model.expanded_tokens.len() {
        return Vec::new();
    }
    let segment = |range: &std::ops::Range<usize>| -> Option<WrittenSegment> {
        if range.is_empty() {
            return None;
        }
        let first = token_spans.get(range.start)?.as_ref()?;
        let last = token_spans.get(range.end - 1)?.as_ref()?;
        Some(WrittenSegment {
            file: None,
            span: Span {
                start: first.start,
                end: last.end,
            },
        })
    };
    let source =
        |range: &std::ops::Range<usize>, anchor: &std::ops::Range<usize>| SourceOccurrence {
            segments: segment(range).into_iter().collect(),
            anchor: segment(anchor),
            origin_frames: Vec::new(),
        };
    // Only the Outline fields participate in display navigation. In
    // particular, no writes, type-event locations or origin stacks can
    // be copied from a written file to the layout's coordinate space.
    let (statement_objects, statement_children) =
        crate::engine::workspace::model_map::outline_occurrences(model, source);
    let display = WrittenModelMap {
        statement_objects,
        statement_children,
        statements: model
            .statements
            .iter()
            .map(|statement| {
                if statement.kind == StatementKind::Assignment {
                    SourceOccurrence::default()
                } else {
                    source(&statement.token_range, &statement.opener_range)
                }
            })
            .collect(),
        declarations: model
            .written_declarations
            .iter()
            .map(|declaration| source(&declaration.token_range, &declaration.token_range))
            .collect(),
        equations: map
            .equations
            .iter()
            .zip(&model.written_equations)
            .map(|(row, written)| EquationOccurrence {
                name: row.name.clone(),
                dimension: row.dimension.clone(),
                source: source(
                    &written.token_range,
                    &(written.token_range.start..written.token_range.start + 1),
                ),
                ..*row
            })
            .collect(),
        ..Default::default()
    };
    let view = WrittenView::new(uri, text, model, &display, None, authoritative, true);
    let mut symbols = view.symbols(preferences);
    let Some(document) = view.sources.into_inner().remove(&view.root_key) else {
        return symbols;
    };
    // Readable and source layouts emit in display order. A recovered token
    // can leave a hole. Keep the last token at a shared start, as before.
    let mut anchors = Vec::with_capacity(token_spans.len());
    anchors.extend(token_spans.iter().flatten().copied());
    if !anchors.is_sorted_by_key(|span| span.start) {
        anchors.sort_by_key(|span| span.start);
    }
    let anchor = |position: Position| -> Option<Range> {
        let start = document.index.offset_utf16(text, super::span_pos(position));
        let end = anchors.partition_point(|span| span.start <= start);
        let span = anchors[..end].last().filter(|span| span.start == start)?;
        #[cfg(test)]
        DISPLAY_ANCHORS.update(|n| n + 1);
        let range = super::span_range(&document.index, text, *span);
        (range.start == position).then_some(range)
    };
    fn select_token(rows: &mut [DocumentSymbol], anchor: &impl Fn(Position) -> Option<Range>) {
        for row in rows {
            if let Some(range) = anchor(row.selection_range.start)
                && contains(row.range, range)
            {
                row.selection_range = range;
            }
            if let Some(children) = &mut row.children {
                select_token(children, anchor);
            }
        }
    }
    // Whole equations can cross source regions. A single token keeps Go to written source usable.
    select_token(&mut symbols, &anchor);
    symbols
}

impl<'a> WrittenView<'a> {
    pub fn new(
        uri: &'a Url,
        text: &'a str,
        model: &'a Model,
        map: &'a WrittenModelMap,
        workspace: Option<&'a Workspace>,
        authoritative: bool,
        final_types: bool,
    ) -> Self {
        Self {
            uri,
            text,
            model,
            map,
            workspace,
            authoritative,
            final_types,
            root_key: normalize_uri(uri.as_str()),
            sources: RefCell::new(HashMap::new()),
            known_uris: HashMap::new(),
        }
    }

    pub fn with_known_uris<'b>(
        mut self,
        root: &'b Url,
        uris: impl IntoIterator<Item = &'b Url>,
    ) -> Self {
        // Own locations always use self.uri. No other URI can participate
        // when the complete written projection is confined to that root.
        if root == self.uri
            && self
                .workspace
                .is_some_and(|ws| ws.has_single_root_segment_at(&self.root_key))
        {
            return self;
        }
        for uri in uris.into_iter().chain(std::iter::once(root)) {
            self.known_uris
                .insert(normalize_uri(uri.as_str()), uri.clone());
        }
        self
    }

    pub fn native_ranges(&self, root: &Url) -> Vec<Range> {
        let root_key = normalize_uri(root.as_str());
        let before_line_ending = |offset: u32| {
            let bytes = self.text.as_bytes();
            let offset = offset as usize;
            if offset > 0 && bytes.get(offset - 1..=offset) == Some(b"\r\n") {
                (offset - 1) as u32
            } else {
                offset as u32
            }
        };
        self.map
            .native_ranges
            .iter()
            .filter(|segment| segment.file.as_deref().unwrap_or(&root_key) == self.root_key)
            .filter_map(|segment| {
                let span = Span {
                    start: before_line_ending(segment.span.start),
                    end: before_line_ending(segment.span.end),
                };
                if span.is_empty() {
                    return None;
                }
                self.location(&WrittenSegment { file: None, span })
                    .map(|location| location.range)
            })
            .collect()
    }

    fn location(&self, segment: &WrittenSegment) -> Option<Location> {
        let own = segment
            .file
            .as_ref()
            .is_none_or(|file| file == &self.root_key);
        let key = segment.file.as_deref().unwrap_or(&self.root_key);
        let mut sources = self.sources.borrow_mut();
        if let Some(source) = sources.get(key) {
            source
                .text
                .get(segment.span.start as usize..segment.span.end as usize)?;
            let start = source.index.position_utf16(source.text, segment.span.start);
            let end = source.index.position_utf16(source.text, segment.span.end);
            return Some(Location::new(
                source.uri.clone(),
                Range::new(
                    Position::new(start.line, start.character),
                    Position::new(end.line, end.character),
                ),
            ));
        }
        let (uri, text) = if own {
            (self.uri.clone(), self.text)
        } else {
            let file = segment.file.as_deref()?;
            let text = self.workspace?.source_for_normalized_key(file)?;
            let uri = self.known_uris.get(file).cloned().or_else(|| {
                if is_virtual_uri(file) {
                    Url::parse(file).ok()
                } else {
                    Url::from_file_path(file).ok()
                }
            })?;
            (uri, text)
        };
        text.get(segment.span.start as usize..segment.span.end as usize)?;
        let index = self.workspace.map_or_else(
            || Arc::new(LineIndex::written(text)),
            |workspace| workspace.written_index(key, text),
        );
        let start = index.position_utf16(text, segment.span.start);
        let end = index.position_utf16(text, segment.span.end);
        let range = Range::new(
            Position::new(start.line, start.character),
            Position::new(end.line, end.character),
        );
        sources.insert(
            key.to_string(),
            SourceIndex {
                uri: uri.clone(),
                text,
                index,
            },
        );
        Some(Location::new(uri, range))
    }

    fn local_locations(&self, source: &SourceOccurrence) -> Vec<Location> {
        source
            .segments
            .iter()
            .filter_map(|segment| self.location(segment))
            .filter(|location| location.uri == *self.uri)
            .collect()
    }

    /// Outline has one display extent per written file. Navigation and model
    /// facts keep the exact, disjoint source segments in source_json.
    fn outline_location(&self, source: &SourceOccurrence, require_owner: bool) -> Option<Location> {
        if require_owner {
            let owner = source.anchor.as_ref().or_else(|| source.segments.first())?;
            if self.location(owner)?.uri != *self.uri {
                return None;
            }
        }
        let mut locations = source
            .segments
            .iter()
            .filter_map(|segment| self.location(segment))
            .filter(|location| location.uri == *self.uri);
        let mut location = locations.next()?;
        for next in locations {
            location.range.start = location.range.start.min(next.range.start);
            location.range.end = location.range.end.max(next.range.end);
        }
        Some(location)
    }

    fn origin_frames(&self, source: &SourceOccurrence) -> Value {
        Value::Array(source.origin_frames.iter().map(|frame| json!({
            "kind": frame.kind, "variable": frame.variable, "value": frame.value,
            "segments": frame.segments.iter().filter_map(|segment| self.location(segment)).collect::<Vec<_>>()
        })).collect())
    }

    pub(crate) fn attach_local_origin(&self, source: &SourceOccurrence, row: &mut Value) {
        if let [segment] = source.segments.as_slice()
            && let Some(location) = self.location(segment)
        {
            row["origin"] = json!(location);
        }
        row["origin_frames"] = self.origin_frames(source);
    }

    fn source_json(
        &self,
        source: &SourceOccurrence,
        document_ranges: bool,
    ) -> (Value, Option<Location>) {
        let locations: Vec<_> = source
            .segments
            .iter()
            .filter_map(|segment| self.location(segment))
            .collect();
        let anchor = source
            .anchor
            .as_ref()
            .and_then(|segment| self.location(segment));
        // A single verified segment with a shared start needs just three
        // positions. Other files, joins and macro frames keep the full proof.
        let single = match locations.as_slice() {
            [location] if source.segments.len() == 1 => Some(location),
            _ => None,
        };
        let mut row = if document_ranges
            && let (Some(location), Some(head)) = (single, &anchor)
            && location.uri == *self.uri
            && head.uri == *self.uri
            && location.range.start == head.range.start
            && contains(location.range, head.range)
        {
            let Range { start, end } = location.range;
            let token = head.range.end;
            json!({"document_range":[start.line,start.character,end.line,end.character,token.line,token.character]})
        } else {
            json!({"location": single, "segments": locations, "anchor": anchor,
                "ambiguous": source.segments.len() != 1})
        };
        row["origin_frames"] = self.origin_frames(source);
        (row, anchor)
    }

    pub fn facts_json(&self, timing: Option<&TimingAnalysis>, document_ranges: bool) -> Value {
        let mut counted_by_statement: HashMap<usize, Vec<_>> = HashMap::new();
        for row in self.map.equations.iter().filter(|row| row.number.is_some()) {
            counted_by_statement
                .entry(row.statement_id)
                .or_default()
                .push(row);
        }
        let mut first = None;
        let statements: Vec<Value> = self
            .model
            .statements
            .iter()
            .zip(&self.map.statements)
            .map(|(statement, source)| {
                let (mut row, anchor) = self.source_json(source, document_ranges);
                if first.is_none() && statement.name == "model" {
                    first = anchor.clone();
                }
                row["id"] = json!(format!("s{}", statement.id));
                row["kind"] = json!(statement.kind.as_str());
                row["name"] = json!(statement.name);
                row["complete"] = json!(statement.complete);
                row["native"] = json!(statement.native);
                row["category"] = json!(statement.category);
                row["subtype"] = json!(statement.subtype);
                row["dimension"] = json!(statement.dimension);
                let counted = counted_by_statement
                    .get(&statement.id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let count_safe = counted.iter().all(|equation| {
                    equation.source.segments.len() == 1
                        && self.location(&equation.source.segments[0]).is_some()
                });
                let lens_safe = self.authoritative && statement.complete && anchor.is_some();
                row["lens_anchor"] = if lens_safe
                    && (statement.name == "model" || statement.kind == StatementKind::Declaration)
                {
                    json!(anchor)
                } else {
                    Value::Null
                };
                row["equation_count"] = if lens_safe && count_safe && statement.name == "model" {
                    json!(counted.len())
                } else {
                    Value::Null
                };
                row
            })
            .collect();
        let declarations: Vec<_> = self
            .model
            .written_declarations
            .iter()
            .zip(&self.map.declarations)
            .enumerate()
            .map(|(index, (written, source))| {
                let declaration = &written.declaration;
                let (mut row, _) = self.source_json(source, document_ranges);
                row["id"] = json!(format!("d{index}"));
                row["statement_id"] = json!(format!("s{}", written.statement_id));
                row["name"] = json!(self.model.name(declaration.name));
                row["written_kind"] = json!(written.written_kind);
                row["final_kind"] = json!(
                    self.authoritative
                        .then(|| self.model.final_symbol_kind(declaration.name))
                        .flatten()
                );
                row["long_name"] = json!(declaration.long_name);
                row["tex_name"] = json!(declaration.tex_name);
                row["log_transform"] = json!(declaration.log_transform);
                row["written_dimension"] = json!(
                    declaration
                        .heterogeneity
                        .map(|(name, _)| self.model.name(name))
                );
                row["dimension"] = json!(
                    self.authoritative
                        .then(|| self
                            .model
                            .final_heterogeneity(declaration)
                            .map(|name| self.model.name(name)))
                        .flatten()
                );
                row["timing"] = if self.authoritative {
                    timing
                        .and_then(|timing| timing.lookup(self.model.name(declaration.name)))
                        .map(|info| json!({"class":info.class.label(),"offsets":info.offsets}))
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                row
            })
            .collect();
        let mut has_named_equation = false;
        let equations: Vec<_> = if self.authoritative {
            self.map
                .equations
                .iter()
                .enumerate()
                .filter(|(_, equation)| {
                    // Invocation filtering removes numbers, but the named
                    // written equation can still seed a replacement filter.
                    has_named_equation |= !equation.local
                        && !equation.static_only
                        && equation.dimension.is_none()
                        && !equation.name.is_empty()
                        && matches!(equation.source.segments.as_slice(), [segment]
                            if segment.file.as_deref() == Some(self.root_key.as_str()));
                    equation.active && equation.number.is_some()
                })
                .map(|(index, equation)| {
                    let (mut row, _) = self.source_json(&equation.source, document_ranges);
                    row["id"] = json!(format!("e{}", equation.id));
                    row["statement_id"] = json!(format!("s{}", equation.statement_id));
                    row["block_id"] = json!(format!("s{}", equation.statement_id));
                    row["scope"] = json!(if equation.dimension.is_some() {
                        "dimension"
                    } else {
                        "aggregate"
                    });
                    row["number"] = json!(equation.number);
                    row["dimension"] = json!(equation.dimension);
                    row["name"] = json!(equation.name);
                    row["text"] = json!(self.model.written_equations[index].equation.text);
                    row
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut result = json!({"first_model_anchor":first,"has_named_equation":has_named_equation,
            "equation_numbering":"Dygnosis numbers before transformation"});
        // These arrays already own their JSON. Re-serializing them in json!
        // duplicated every nested location and macro frame on large models.
        result["statements"] = Value::Array(statements);
        result["declarations"] = Value::Array(declarations);
        result["equations"] = Value::Array(equations);
        result
    }

    fn declaration_symbol(
        &self,
        written: &WrittenDeclaration,
        location: Location,
        preferences: &PresentationSettings,
    ) -> DocumentSymbol {
        let declaration = &written.declaration;
        let kind = if self.final_types && self.authoritative {
            self.model
                .final_symbol_kind(declaration.name)
                .unwrap_or(&written.written_kind)
        } else {
            &written.written_kind
        };
        symbol(
            self.model.name(declaration.name).to_string(),
            declaration_detail(
                kind,
                &written.written_kind,
                declaration.long_name.as_deref(),
                declaration.tex_name.as_deref(),
                preferences,
            ),
            declaration_icon(kind),
            location.range,
            location.range,
            Vec::new(),
        )
    }

    pub fn symbols(&self, preferences: &PresentationSettings) -> Vec<DocumentSymbol> {
        let enabled = |section: &str| {
            preferences
                .outline
                .sections
                .iter()
                .any(|value| value == section)
        };
        // Group equal written segments before labelling equations: repeated
        // openers must carry every expansion's number, not the first one.
        let mut groups: BTreeMap<_, StatementGroup> = BTreeMap::new();
        for (statement, source) in self.model.statements.iter().zip(&self.map.statements) {
            if statement.kind == StatementKind::Assignment {
                continue;
            }
            if let Some(location) = self.outline_location(source, false) {
                let anchor = source
                    .anchor
                    .as_ref()
                    .and_then(|segment| self.location(segment))
                    .filter(|anchor| {
                        anchor.uri == *self.uri && contains(location.range, anchor.range)
                    })
                    .map(|anchor| anchor.range);
                let key = (
                    statement.kind.as_str(),
                    statement.name.clone(),
                    range_key(location.range),
                );
                groups
                    .entry(key)
                    .and_modify(|group| group.ids.push(statement.id))
                    .or_insert(StatementGroup {
                        ids: vec![statement.id],
                        range: location.range,
                        anchor,
                        members: Members::default(),
                    });
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by_key(|(_, group)| range_key(group.range));
        // One opener can run many times. Route its members in map order so
        // every execution contributes without rescanning every other group.
        let mut owners = vec![None; self.model.statements.len()];
        for (i, (_, group)) in groups.iter().enumerate() {
            for &id in &group.ids {
                if let Some(owner) = owners.get_mut(id) {
                    *owner = Some(i);
                }
            }
        }
        let owner = |id: usize| owners.get(id).copied().flatten();
        for (i, object) in self.map.statement_objects.iter().enumerate() {
            if let Some(owner) = owner(object.statement_id) {
                groups[owner].1.members.objects.push(i);
            }
        }
        if enabled("blocks") {
            for (i, child) in self.map.statement_children.iter().enumerate() {
                if let Some(owner) = owner(child.statement_id) {
                    groups[owner].1.members.children.push(i);
                }
            }
        }
        for (i, row) in self.model.written_declarations.iter().enumerate() {
            if let Some(owner) = owner(row.statement_id) {
                groups[owner].1.members.declarations.push(i);
            }
        }
        if enabled("equations") {
            for (i, row) in self.map.equations.iter().enumerate() {
                if let Some(owner) = owner(row.statement_id) {
                    groups[owner].1.members.equations.push(i);
                }
            }
        }
        let mut output = Vec::new();
        for (
            (kind, name, _),
            StatementGroup {
                ids,
                range,
                anchor,
                members,
            },
        ) in groups
        {
            let mut children = Vec::new();
            let mut seen: HashMap<_, Vec<usize>> = HashMap::new();
            let mut add_leaf = |child: DocumentSymbol| {
                // Different names or roles at one written location can coexist.
                let indices = seen
                    .entry((range_key(child.range), child.name.clone()))
                    .or_default();
                if !indices.iter().any(|&index| children[index] == child) {
                    indices.push(children.len());
                    children.push(child);
                }
            };
            let mut objects = members
                .objects
                .iter()
                .map(|&i| &self.map.statement_objects[i]);
            let object_names: BTreeSet<_> =
                objects.clone().map(|object| object.name.as_str()).collect();
            let object_target = objects.find_map(|object| {
                object
                    .source
                    .anchor
                    .as_ref()
                    .and_then(|segment| self.location(segment))
                    .filter(|location| location.uri == *self.uri && contains(range, location.range))
                    .map(|location| location.range)
            });
            if enabled("blocks") {
                for i in members.children {
                    let member = &self.map.statement_children[i];
                    for location in self
                        .local_locations(&member.source)
                        .into_iter()
                        .filter(|location| contains(range, location.range))
                    {
                        let selection = member
                            .source
                            .anchor
                            .as_ref()
                            .and_then(|segment| self.location(segment))
                            .filter(|target| {
                                target.uri == *self.uri && contains(location.range, target.range)
                            })
                            .map(|target| target.range)
                            .unwrap_or(Range::new(location.range.start, location.range.start));
                        let child = symbol(
                            member.name.clone(),
                            None,
                            SymbolKind::OBJECT,
                            location.range,
                            selection,
                            Vec::new(),
                        );
                        add_leaf(child);
                    }
                }
            }
            if (kind == "declaration" && enabled("declarations"))
                || (kind == "dimension" && enabled("dimensions"))
            {
                for &i in &members.declarations {
                    let declaration = &self.model.written_declarations[i];
                    let Some(source) = self.map.declarations.get(i) else {
                        continue;
                    };
                    for location in self
                        .local_locations(source)
                        .into_iter()
                        .filter(|location| contains(range, location.range))
                    {
                        let child = self.declaration_symbol(declaration, location, preferences);
                        add_leaf(child);
                    }
                }
            }
            if enabled("equations") {
                let mut rows: BTreeMap<_, EquationLeaf> = BTreeMap::new();
                for index in members.equations {
                    let row = &self.map.equations[index];
                    let written = &self.model.written_equations[index].equation;
                    let label = if !row.name.is_empty() {
                        row.name.clone()
                    } else if !written.lhs.is_empty() {
                        written.lhs.clone()
                    } else {
                        written.text.chars().take(60).collect()
                    };
                    for location in self
                        .outline_location(&row.source, true)
                        .into_iter()
                        .filter(|location| contains(range, location.range))
                    {
                        let item = rows
                            .entry((range_key(location.range), label.clone()))
                            .or_insert(EquationLeaf {
                                label: label.clone(),
                                range: location.range,
                                numbers: BTreeSet::new(),
                                dimensions: BTreeSet::new(),
                                states: BTreeSet::new(),
                                copies: 0,
                            });
                        item.copies += 1;
                        item.dimensions.insert(row.dimension.clone());
                        if self.authoritative
                            && preferences.outline.equation_numbers
                            && let Some(number) = row.number
                        {
                            item.numbers.insert(number);
                        }
                        if row.local {
                            item.states.insert("model-local definition");
                        } else if row.static_only {
                            item.states.insert("static-only equation");
                        } else if self.final_types && !row.active {
                            item.states.insert("removed equation");
                        }
                    }
                }
                for (
                    _,
                    EquationLeaf {
                        label,
                        range: row_range,
                        mut numbers,
                        dimensions,
                        states,
                        copies,
                    },
                ) in rows
                {
                    let multiple = dimensions.len() > 1
                        || (copies > 1 && (!states.is_empty() || numbers.len() < copies));
                    if multiple {
                        numbers.clear();
                    }
                    let number_label = if numbers.is_empty() {
                        String::new()
                    } else if numbers.len() > 1
                        && numbers.last().unwrap() - numbers.first().unwrap() + 1 == numbers.len()
                    {
                        format!(
                            "{}–{} · ",
                            numbers.first().unwrap(),
                            numbers.last().unwrap()
                        )
                    } else {
                        format!(
                            "{} · ",
                            numbers
                                .iter()
                                .map(usize::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    let detail = if multiple {
                        Some("multiple expansions".to_string())
                    } else if states.is_empty() {
                        None
                    } else {
                        Some(states.into_iter().collect::<Vec<_>>().join(" · "))
                    };
                    children.push(symbol(
                        format!("{number_label}{label}"),
                        detail,
                        SymbolKind::OPERATOR,
                        row_range,
                        row_range,
                        Vec::new(),
                    ));
                }
            }
            children.sort_by_key(|child| range_key(child.range));
            let dimensions: BTreeSet<_> =
                if kind == "declaration" && matches!(name.as_str(), "var" | "varexo") {
                    members
                        .declarations
                        .iter()
                        .map(|&i| &self.model.written_declarations[i])
                        .filter_map(|row| row.declaration.heterogeneity)
                        .map(|(dimension, _)| self.model.name(dimension))
                        .collect()
                } else {
                    ids.iter()
                        .filter_map(|id| self.model.statements[*id].dimension.as_deref())
                        .collect()
                };
            let show = match kind {
                "declaration" => enabled("declarations"),
                "dimension" => enabled("dimensions"),
                "block" => enabled("blocks") || (!dimensions.is_empty() && enabled("dimensions")),
                _ => enabled("commands"),
            };
            if show && !(kind == "block" && anchor.is_none()) {
                let title = if (name == "model"
                    || (kind == "declaration" && matches!(name.as_str(), "var" | "varexo")))
                    && dimensions.len() == 1
                {
                    format!("{name}(heterogeneity={})", dimensions.first().unwrap())
                } else if dimensions.len() > 1 || object_names.len() > 1 {
                    format!("{name} (multiple expansions)")
                } else if let Some(object) = object_names.first() {
                    format!("{name}({object})")
                } else {
                    name
                };
                let detail = if !self.authoritative
                    && kind == "block"
                    && ids
                        .iter()
                        .any(|id| self.model.statements[*id].name == "model")
                {
                    Some("recovered written structure".to_string())
                } else {
                    None
                };
                let icon = match kind {
                    "declaration" => SymbolKind::NAMESPACE,
                    "dimension" => SymbolKind::NAMESPACE,
                    "block" => SymbolKind::MODULE,
                    _ => SymbolKind::EVENT,
                };
                let row = symbol(
                    title,
                    detail,
                    icon,
                    range,
                    object_target
                        .filter(|_| object_names.len() == 1)
                        .or(anchor)
                        .or_else(|| children.first().map(|child| child.selection_range))
                        .unwrap_or(Range::new(range.start, range.start)),
                    children,
                );
                output.push(row);
            } else {
                output.extend(children);
            }
        }
        if enabled("declarations") {
            let macros = self
                .workspace
                .and_then(|workspace| workspace.source_document(self.uri.as_str(), &self.root_key))
                .and_then(|doc| doc.cached_macro_source());
            for (name, target, span, function) in
                crate::lsp::syntax_intel::macro_definitions(self.text, macros.as_deref())
            {
                if let (Some(range), Some(selection)) = (
                    self.location(&WrittenSegment { file: None, span })
                        .map(|location| location.range),
                    self.location(&WrittenSegment {
                        file: None,
                        span: target,
                    })
                    .map(|location| location.range),
                ) {
                    output.push(symbol(
                        name,
                        None,
                        if function {
                            SymbolKind::FUNCTION
                        } else {
                            SymbolKind::CONSTANT
                        },
                        range,
                        selection,
                        Vec::new(),
                    ));
                }
            }
        }
        output.sort_by_key(|row| range_key(row.range));
        output
    }
}

/// Merge written rows by their source locations. Accepted rows keep their
/// semantic labels and equation numbers; added rows retain literal metadata.
pub(crate) fn add_source_symbols(
    rows: &mut Vec<DocumentSymbol>,
    inventory: &SourceInventory,
    text: &str,
    index: &LineIndex,
    preferences: &PresentationSettings,
    availability: impl Fn(&SourceItem) -> SourceAvailability,
) {
    let enabled = |section: &str| {
        preferences
            .outline
            .sections
            .iter()
            .any(|value| value == section)
    };
    let range = |span: Span| super::span_range(index, text, span);
    struct OutlineRow {
        symbol: DocumentSymbol,
        availability: SourceAvailability,
    }
    fn flatten(mut row: DocumentSymbol, flat: &mut Vec<OutlineRow>) {
        let children = row.children.take();
        flat.push(OutlineRow {
            symbol: row,
            availability: SourceAvailability::Unknown,
        });
        if let Some(children) = children {
            for child in children {
                flatten(child, flat);
            }
        }
    }
    let mut flat = Vec::new();
    for row in rows.drain(..) {
        flatten(row, &mut flat);
    }
    let mut selections: BTreeMap<_, _> = flat
        .iter()
        .enumerate()
        .map(|(index, row)| (range_key(row.symbol.selection_range), index))
        .collect();
    let mut spans: BTreeMap<_, _> = flat
        .iter()
        .enumerate()
        .map(|(index, row)| (range_key(row.symbol.range), index))
        .collect();
    for item in &inventory.items {
        let show = match item.kind {
            SourceItemKind::Declaration | SourceItemKind::MacroDefinition => {
                enabled("declarations")
            }
            SourceItemKind::Block
            | SourceItemKind::Conditional
            | SourceItemKind::Branch
            | SourceItemKind::Loop => enabled("blocks"),
            SourceItemKind::Equation => enabled("equations"),
            SourceItemKind::Command => enabled("commands"),
            _ => false,
        };
        let selection = range(item.selection);
        let span = range(Span {
            start: item.span.start,
            end: item.branch_end.unwrap_or(item.span.end),
        });
        let state = availability(item);
        if let Some(&existing) = selections
            .get(&range_key(selection))
            .or_else(|| spans.get(&range_key(span)))
        {
            flat[existing].availability = state;
            continue;
        }
        if !show {
            continue;
        }
        let literal_candidate =
            item.kind == SourceItemKind::Declaration && item.span == item.selection;
        let detail = if matches!(
            item.kind,
            SourceItemKind::Conditional | SourceItemKind::Branch | SourceItemKind::Loop
        ) {
            Some(
                match state {
                    SourceAvailability::Active => "active",
                    SourceAvailability::Inactive => "inactive",
                    SourceAvailability::Mixed => "active in some expansions",
                    SourceAvailability::Unknown => "unknown",
                }
                .to_owned(),
            )
        } else if literal_candidate {
            let kind = item.written_kind.as_deref().unwrap_or("var");
            declaration_detail(
                kind,
                kind,
                item.declaration_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.long_name.as_deref()),
                item.declaration_metadata
                    .as_ref()
                    .and_then(|metadata| metadata.tex_name.as_deref()),
                preferences,
            )
        } else {
            None
        };
        let name = item
            .outline_name
            .clone()
            .or_else(|| item.name.clone())
            .unwrap_or_else(|| {
                text.get(item.span.start as usize..item.span.end as usize)
                    .unwrap_or("Source code")
                    .trim()
                    .chars()
                    .take(80)
                    .collect()
            });
        let name = if matches!(
            item.kind,
            SourceItemKind::Conditional | SourceItemKind::Branch | SourceItemKind::Loop
        ) {
            text.get(item.selection.start as usize..item.selection.end as usize)
                .unwrap_or(&name)
                .trim()
                .chars()
                .take(120)
                .collect()
        } else {
            name
        };
        let icon = match item.kind {
            SourceItemKind::Declaration if literal_candidate => {
                declaration_icon(item.written_kind.as_deref().unwrap_or("var"))
            }
            SourceItemKind::Declaration => SymbolKind::NAMESPACE,
            SourceItemKind::Equation => SymbolKind::OPERATOR,
            SourceItemKind::MacroDefinition if item.function => SymbolKind::FUNCTION,
            SourceItemKind::MacroDefinition => SymbolKind::CONSTANT,
            SourceItemKind::Command => SymbolKind::EVENT,
            _ => SymbolKind::MODULE,
        };
        let children = item
            .outline_children
            .iter()
            .filter_map(|child| {
                let child_range = range(child.span);
                let selection = range(child.selection);
                (contains(span, child_range) && contains(child_range, selection)).then(|| {
                    symbol(
                        child.name.clone(),
                        child.detail.clone(),
                        SymbolKind::OBJECT,
                        child_range,
                        selection,
                        Vec::new(),
                    )
                })
            })
            .collect();
        let selection = item.outline_selection.map(range).unwrap_or(selection);
        selections.insert(range_key(selection), flat.len());
        spans.insert(range_key(span), flat.len());
        flat.push(OutlineRow {
            symbol: symbol(name, detail, icon, span, selection, children),
            availability: state,
        });
    }
    // A single ordered stack groups only ranges that prove containment. It
    // avoids searching every existing Outline row for each source candidate.
    flat.sort_by_key(|row| {
        (
            row.symbol.range.start,
            std::cmp::Reverse(row.symbol.range.end),
        )
    });
    let mut stack: Vec<OutlineRow> = Vec::new();
    fn finish(
        stack: &mut Vec<OutlineRow>,
        output: &mut Vec<DocumentSymbol>,
        activity: super::settings::OutlineActivity,
    ) {
        let row = stack.pop().expect("nonempty Outline stack");
        // Filter as the existing tree stack closes each row. Keep a container
        // only when it matches or contains retained children.
        if !activity.includes(row.availability)
            && row.symbol.children.as_ref().is_none_or(Vec::is_empty)
        {
            return;
        }
        if let Some(parent) = stack.last_mut() {
            parent
                .symbol
                .children
                .get_or_insert_with(Vec::new)
                .push(row.symbol);
        } else {
            output.push(row.symbol);
        }
    }
    for row in flat {
        while stack.last().is_some_and(|parent| {
            parent.symbol.range == row.symbol.range
                || !contains(parent.symbol.range, row.symbol.range)
        }) {
            finish(&mut stack, rows, preferences.outline.activity);
        }
        stack.push(row);
    }
    while !stack.is_empty() {
        finish(&mut stack, rows, preferences.outline.activity);
    }
}

#[cfg(test)]
thread_local! { static LEAF_LOOKUPS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)}; }

pub(crate) fn common_leaves(views: Vec<Vec<DocumentSymbol>>) -> Vec<DocumentSymbol> {
    fn leaves(rows: Vec<DocumentSymbol>) -> Vec<DocumentSymbol> {
        rows.into_iter()
            .flat_map(|mut row| {
                if let Some(mut children) = row.children.take() {
                    // Shared includes flatten the tree, so declaration headings disappear.
                    if row.kind == SymbolKind::NAMESPACE {
                        for child in &mut children {
                            child.detail = Some(match child.detail.take() {
                                Some(detail) => format!("{} · {detail}", row.name),
                                None => row.name.clone(),
                            });
                        }
                    }
                    leaves(children)
                } else {
                    vec![row]
                }
            })
            .collect()
    }
    let mut views = views.into_iter().map(leaves);
    let Some(mut common) = views.next() else {
        return Vec::new();
    };
    #[derive(PartialEq, Eq)]
    struct Target<'a> {
        name: &'a str,
        kind: SymbolKind,
        range: Range,
        selection: Range,
    }
    impl std::hash::Hash for Target<'_> {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            // LSP SymbolKind only supports equality. Different kinds at
            // one written target share a hash but remain distinct keys.
            (self.name, range_key(self.range), range_key(self.selection)).hash(state);
        }
    }
    fn identity(row: &DocumentSymbol) -> Target<'_> {
        #[cfg(test)]
        LEAF_LOOKUPS.update(|n| n + 1);
        Target {
            name: &row.name,
            kind: row.kind,
            range: row.range,
            selection: row.selection_range,
        }
    }
    for view in views {
        if common.is_empty() {
            break;
        }
        // Keep the first occurrence of a repeated macro leaf, as in a
        // forward search. Borrow its label and release the index per owner.
        let mut by_target = HashMap::with_capacity(view.len());
        for other in &view {
            by_target.entry(identity(other)).or_insert(other);
        }
        common.retain_mut(|row| {
            if let Some(other) = by_target.get(&identity(row)) {
                if row.detail != other.detail {
                    row.detail = Some("several model roots".to_string());
                }
                true
            } else {
                false
            }
        });
    }
    common.sort_by_key(|row| range_key(row.range));
    common.dedup();
    common
}

/// Named declaration children share the engine's accepted binding/source proof.
/// Repeated executions at one literal source target create one Outline leaf.
pub(crate) fn add_binding_symbols(
    rows: &mut Vec<DocumentSymbol>,
    model: &crate::engine::analysis::symbols::SemanticModel,
    uri: &Url,
    text: &str,
    index: &LineIndex,
    preferences: &PresentationSettings,
) {
    fn present(rows: &[DocumentSymbol], name: &str, target: Range) -> bool {
        rows.iter().any(|row| {
            (row.name == name && row.selection_range == target)
                || row
                    .children
                    .as_ref()
                    .is_some_and(|children| present(children, name, target))
        })
    }
    fn insert(rows: &mut [DocumentSymbol], leaf: &DocumentSymbol) -> bool {
        let owner = rows
            .iter_mut()
            .filter(|row| contains(row.range, leaf.range))
            .min_by_key(|row| {
                (
                    row.range.end.line - row.range.start.line,
                    row.range
                        .end
                        .character
                        .saturating_sub(row.range.start.character),
                )
            });
        let Some(owner) = owner else {
            return false;
        };
        let children = owner.children.get_or_insert_with(Vec::new);
        if !insert(children, leaf) {
            children.push(leaf.clone());
            children.sort_by_key(|row| range_key(row.range));
        }
        true
    }
    let file = normalize_uri(uri.as_str());
    for entry in model.binding_inventory() {
        let (section, icon) = match entry.kind {
            "heterogeneity_dimension" => ("dimensions", SymbolKind::NAMESPACE),
            "database" => ("declarations", SymbolKind::NAMESPACE),
            "named_subsample" => ("commands", SymbolKind::CONSTANT),
            "trend_var" | "log_trend_var" => ("declarations", SymbolKind::VARIABLE),
            "external_function" => ("declarations", SymbolKind::FUNCTION),
            _ => continue,
        };
        if !preferences
            .outline
            .sections
            .iter()
            .any(|value| value == section)
        {
            continue;
        }
        let Some(binding) = entry.binding() else {
            continue;
        };
        let Some((target_file, span)) = &binding.declaration else {
            continue;
        };
        if target_file != &file {
            continue;
        }
        if text.get(span.start as usize..span.end as usize).is_none() {
            continue;
        }
        let range = super::span_range(index, text, *span);
        if present(rows, &binding.name, range) {
            continue;
        }
        let detail = binding
            .namespace
            .as_ref()
            .map(|namespace| format!("{} · {namespace}", binding.kind.replace('_', " ")))
            .unwrap_or_else(|| binding.kind.replace('_', " "));
        let leaf = symbol(
            binding.name.clone(),
            Some(detail),
            icon,
            range,
            range,
            Vec::new(),
        );
        if !insert(rows, &leaf) {
            rows.push(leaf);
        }
    }
    rows.sort_by_key(|row| range_key(row.range));
}

#[cfg(test)]
mod source_index_tests {
    use super::*;

    #[test]
    fn shared_leaves_match_exact_selections_once_per_owner() {
        // Macros can repeat the same spelling and range, even with different
        // details. Keep the first exact match and never rescan a whole view
        // for every declaration in a large shared include.
        for n in [32, 257, 1024] {
            let line = |i| Range::new(Position::new(i, 0), Position::new(i, 3));
            let leaves: Vec<_> = (0..n)
                .map(|i| {
                    symbol(
                        "var".into(),
                        Some("same".into()),
                        SymbolKind::VARIABLE,
                        line(i),
                        line(i),
                        Vec::new(),
                    )
                })
                .collect();
            let mut second = leaves.clone();
            second[1].kind = SymbolKind::FIELD;
            second[2].selection_range = line(0);
            second[3].name = "another".into();
            second[4].detail = None;
            second.reverse();
            let mut duplicate = leaves[0].clone();
            duplicate.detail = Some("later".into());
            second.push(duplicate);
            LEAF_LOOKUPS.set(0);
            let rows = common_leaves(vec![leaves.clone(), second, leaves]);
            let lines: Vec<_> = rows.iter().map(|r| r.selection_range.start.line).collect();
            assert_eq!(
                lines,
                (0..n).filter(|i| !(1..=3).contains(i)).collect::<Vec<_>>()
            );
            for row in rows {
                let detail = if row.range == line(4) {
                    "several model roots"
                } else {
                    "same"
                };
                assert_eq!(row.detail.as_deref(), Some(detail));
            }
            assert!(
                LEAF_LOOKUPS.get() <= 5 * n as usize,
                "{} comparisons for {n} names",
                LEAF_LOOKUPS.get()
            );
        }
    }

    #[test]
    fn written_locations_share_the_document_index() {
        // Guards first written-location projection constructing two line
        // indexes, or retaining a separate index despite an identical Doc.
        let uri = Url::parse("untitled:written-index.mod").unwrap();
        let mut workspace = Workspace::new();
        workspace.update_document(uri.as_str(), "var y;\r\nmodel; y=0; end;\r\n");
        let model = workspace.effective_model_snapshot(uri.as_str()).unwrap();
        let report = workspace.expand_report_snapshot(uri.as_str()).unwrap();
        let key = normalize_uri(uri.as_str());
        let source = workspace.source_document(uri.as_str(), &key).unwrap();
        let view = WrittenView::new(
            &uri,
            source.source(),
            &model,
            &report.model_map,
            Some(&workspace),
            true,
            true,
        );
        let segment = &report.model_map.declarations[0].segments[0];
        view.location(segment).unwrap();
        let sources = view.sources.borrow();
        assert!(Arc::ptr_eq(&sources[&key].index, &source.source_index()));
    }
}

#[cfg(test)]
mod named_outline_tests {
    use super::*;
    use crate::engine::analysis::source_inventory::SourceInventory;
    use crate::engine::language::macro_expr::MacroBudget;
    use crate::engine::language::macro_source::MacroSource;
    use crate::engine::macro_work::MacroWorkLimit;

    fn find<'a>(rows: &'a [DocumentSymbol], name: &str) -> Option<&'a DocumentSymbol> {
        rows.iter().find_map(|row| {
            (row.name == name)
                .then_some(row)
                .or_else(|| find(row.children.as_deref().unwrap_or_default(), name))
        })
    }

    fn count(rows: &[DocumentSymbol], name: &str) -> usize {
        rows.iter()
            .map(|row| {
                usize::from(row.name == name)
                    + count(row.children.as_deref().unwrap_or_default(), name)
            })
            .sum()
    }

    fn source_symbols(text: &str) -> Vec<DocumentSymbol> {
        let inventory = source_inventory(text);
        let mut rows = Vec::new();
        add_source_symbols(
            &mut rows,
            &inventory,
            text,
            &LineIndex::new(text),
            &PresentationSettings::default(),
            |_| SourceAvailability::Unknown,
        );
        rows
    }

    fn source_inventory(text: &str) -> SourceInventory {
        let source = MacroSource::build(Arc::new(text.to_owned()), &mut MacroBudget::new())
            .expect("macro source should build");
        SourceInventory::build_from_macro_source(source, None, MacroWorkLimit::default(), None)
            .expect("source inventory should build")
    }

    fn accepted_symbols(text: &str) -> Vec<DocumentSymbol> {
        let uri = Url::parse("untitled:named-accepted-outline.mod").unwrap();
        let mut workspace = Workspace::new();
        workspace.update_document(uri.as_str(), text.to_owned());
        let model = workspace
            .effective_model_snapshot(uri.as_str())
            .expect("model should parse");
        let report = workspace
            .expand_report_snapshot(uri.as_str())
            .expect("expansion report should exist");
        let source = workspace
            .source_document(uri.as_str(), &normalize_uri(uri.as_str()))
            .expect("source should exist");
        WrittenView::new(
            &uri,
            source.source(),
            &model,
            &report.model_map,
            Some(&workspace),
            true,
            true,
        )
        .symbols(&PresentationSettings::default())
    }

    const NAMED_BODY: &str = "database db;\nvar y; varexo e u; parameters beta; beta=.9;\nvar_model(model_name=vm);\ntrend_component_model(model_name=tm,targets=['law'],eqtags=['law']);\nvar_expectation_model(model_name=ve,expression=y);\npac_model(model_name=pm,discount=beta);\npac_target_info(pm); target y; component y; growth 1; end;\nshock_groups(name=business); supply=e; 'Demand shock'=u; end;\ninit2shocks(name=allocation); y,e; end;\noccbin_constraints; name 'floor'; bind y<0; relax y>0; end;\nstd(e).subsamples(early=2000Q1:2000Q2,late=2000Q3:2000Q4);\nmodel_local_variable temp; model; #temp=y; [name='law'] y=0; end;\n";

    #[test]
    fn preview_outline_selects_only_displayed_tokens_with_one_coordinate_index() {
        use crate::engine::language::span::INDEXED_BYTES;
        use crate::engine::preview::{preview_layout, preview_source};

        // Extra assignments can add thousands of tokens but no new Outline
        // entries. The equation must still select just the first identifier.
        let uri = Url::parse("untitled:preview-anchors.mod").unwrap();
        for count in [1, 23, 512] {
            let assignments = "p=1;".repeat(count);
            let text = format!(
                "var output; parameters p; {assignments}\r\nmodel; /* 🧮 */ output=p+1; end;\n"
            );
            let model = crate::parse(&text);
            let report = crate::engine::language::expand::expand_report(&text);
            let source = preview_source::source(&report, &model, &[], &[]).unwrap();
            let readable = preview_layout::readable(&report, &model).unwrap();
            for (text, spans) in [
                (&source.text, &source.token_spans),
                (&readable.text, &readable.token_spans),
            ] {
                INDEXED_BYTES.set(0);
                DISPLAY_ANCHORS.set(0);
                let rows = preview_symbols(
                    &uri,
                    text,
                    &model,
                    &report.model_map,
                    spans,
                    &PresentationSettings::default(),
                    true,
                );
                let indexed = INDEXED_BYTES.get();
                let symbols: usize = rows
                    .iter()
                    .map(|r| 1 + r.children.as_ref().map_or(0, Vec::len))
                    .sum();
                let block = rows.iter().find(|row| row.name == "model").unwrap();
                let child = &block.children.as_ref().unwrap()[0];
                let start = text.rfind("output").unwrap();
                let index = LineIndex::written(text);
                let span = Span::new(start, start + "output".len());
                assert_eq!(
                    child.selection_range,
                    super::super::span_range(&index, text, span)
                );
                assert!(contains(child.range, child.selection_range));
                assert!(
                    DISPLAY_ANCHORS.get() <= symbols,
                    "{} anchors for {symbols} symbols",
                    DISPLAY_ANCHORS.get()
                );
                assert_eq!(indexed, text.len());
            }
        }
    }

    #[test]
    fn outline_keeps_each_expansion_under_its_own_written_statement() {
        // Repeated executions share an opener. Mixing their statement IDs or
        // collapsing by range alone loses children or moves them to a neighbor.
        for count in [1, 3, 19] {
            for newline in ["\n", "\r\n"] {
                let mut text = String::from("// 😀\n");
                for id in 1..=count {
                    text.push_str(&format!(
                        "var v{id} z{id};\nparameters p{id};\np{id}={id};\n"
                    ));
                }
                text.push_str(&format!("@#for i in 1:{count}\nmodel;\n[name='eq@{{i}}'] v@{{i}}=p@{{i}};\nend;\n@#endfor\n"));
                let text = text.replace('\n', newline);
                let rows = accepted_symbols(&text);
                for id in 1..=count {
                    for (label, symbols) in [
                        ("var", vec![format!("v{id}"), format!("z{id}")]),
                        ("parameters", vec![format!("p{id}")]),
                    ] {
                        let row = rows
                            .iter()
                            .find(|row| {
                                row.name == label
                                    && row.range.start.line as usize
                                        == 3 * (id - 1) + 1 + usize::from(label == "parameters")
                            })
                            .unwrap();
                        let children = row.children.as_ref().unwrap();
                        assert_eq!(
                            children.iter().map(|child| &child.name).collect::<Vec<_>>(),
                            symbols.iter().collect::<Vec<_>>()
                        );
                        assert!(
                            children
                                .iter()
                                .all(|child| contains(row.range, child.range))
                        );
                    }
                }
                let block = find(&rows, "model").unwrap();
                let children = block.children.as_ref().unwrap();
                assert_eq!(children.len(), count);
                for id in 1..=count {
                    assert!(
                        children
                            .iter()
                            .any(|child| child.name.ends_with(&format!("· eq{id}"))
                                && contains(block.range, child.range)),
                        "{children:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn accepted_named_blocks_project_names_and_named_children() {
        // Guards dropping names retained by accepted parser records, or
        // treating shock and initialization mapping operands as object names.
        let rows = accepted_symbols(NAMED_BODY);
        for label in [
            "var_model(vm)",
            "trend_component_model(tm)",
            "var_expectation_model(ve)",
            "pac_model(pm)",
            "pac_target_info(pm)",
            "shock_groups(business)",
            "init2shocks(allocation)",
        ] {
            assert!(find(&rows, label).is_some(), "missing {label}");
        }
        for child in ["target y", "component y", "supply", "Demand shock", "floor"] {
            assert!(find(&rows, child).is_some(), "missing {child}");
        }
        let groups = find(&rows, "shock_groups(business)").unwrap();
        let group_names: Vec<_> = groups
            .children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|row| row.name.as_str())
            .collect();
        assert_eq!(group_names, ["supply", "Demand shock"]);
        for operand in ["e", "u"] {
            assert!(
                !group_names.contains(&operand),
                "unexpected named shock-group child {operand}"
            );
        }
        assert!(
            find(&rows, "init2shocks(allocation)")
                .unwrap()
                .children
                .as_deref()
                .is_none_or(|children| children.is_empty())
        );
    }

    #[test]
    fn source_outline_keeps_named_syntax_in_an_inactive_branch() {
        // Guards source-only Outline losing literal names or child structure
        // when execution excludes a complete macro branch.
        for branch in ["@#if 0\n", "@#if 1\n@#else\n", "@#if 1\n@#elseif 1\n"] {
            for newline in ["\n", "\r\n"] {
                let text = format!("{branch}{NAMED_BODY}@#endif\n").replace('\n', newline);
                let rows = source_symbols(&text);
                for label in [
                    "var_model(vm)",
                    "trend_component_model(tm)",
                    "var_expectation_model(ve)",
                    "pac_model(pm)",
                    "pac_target_info(pm)",
                    "shock_groups(business)",
                    "init2shocks(allocation)",
                ] {
                    assert!(find(&rows, label).is_some(), "missing {label}");
                }
                for child in [
                    "target y",
                    "component y",
                    "supply",
                    "Demand shock",
                    "floor",
                    "early",
                    "late",
                    "db",
                    "temp",
                ] {
                    assert!(find(&rows, child).is_some(), "missing {child}");
                }
                let group_names: Vec<_> = find(&rows, "shock_groups(business)")
                    .unwrap()
                    .children
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|row| row.name.as_str())
                    .collect();
                assert_eq!(group_names, ["supply", "Demand shock"]);
                for operand in ["e", "u"] {
                    assert!(!group_names.contains(&operand));
                }
                let inventory = source_inventory(&text);
                let local = inventory
                    .items
                    .iter()
                    .find(|item| {
                        item.kind == SourceItemKind::Equation
                            && item.name.as_deref() == Some("temp")
                    })
                    .expect("local definition source row");
                let rhs = local.local_definition.expect("local RHS span");
                assert_eq!(&text[rhs.start as usize..rhs.end as usize], "y");
            }
        }
    }

    #[test]
    fn source_interpolation_does_not_invent_a_named_model_identity() {
        // Guards inert placeholder text becoming a literal PAC model name
        // before macro execution supplies the interpolated value.
        for name in ["pm", "alternative", "p_2"] {
            for branch in ["@#if 0", "@#if 1\n@#else"] {
                let text = format!(
                    "@#define model_name = \"{name}\"\n{branch}\nparameters beta; beta=.9; pac_model(model_name=@{{model_name}},discount=beta);\n@#endif\n"
                );
                let rows = source_symbols(&text);
                assert!(find(&rows, "pac_model").is_some());
                assert!(find(&rows, &format!("pac_model({name})")).is_none());
            }
        }
    }

    #[test]
    fn accepted_and_source_outline_do_not_duplicate_named_children() {
        // Guards source projection adding a second child under an accepted
        // statement when both views describe the same literal source bytes.
        let mut rows = accepted_symbols(NAMED_BODY);
        let inventory = source_inventory(NAMED_BODY);
        add_source_symbols(
            &mut rows,
            &inventory,
            NAMED_BODY,
            &LineIndex::new(NAMED_BODY),
            &PresentationSettings::default(),
            |_| SourceAvailability::Unknown,
        );
        assert_eq!(count(&rows, "supply"), 1);
        assert_eq!(count(&rows, "Demand shock"), 1);
        let demand = find(&rows, "Demand shock").unwrap();
        let start = NAMED_BODY.find("'Demand shock'").unwrap();
        let expected =
            written_range(NAMED_BODY, Span::new(start, start + "'Demand shock'".len())).unwrap();
        assert_eq!(demand.selection_range, expected);
    }
}
