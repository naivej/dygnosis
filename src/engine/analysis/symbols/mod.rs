//! Accepted symbol bindings and complete source edits, independent of transports.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use super::model_locals::ModelLocals;
use super::source_inventory::SourceInventory;
use crate::engine::analysis_configuration::SourceAvailability;
use crate::engine::editing::refs::is_legal_ident;
use crate::engine::language::expr::ExprId;
use crate::engine::language::intern::Name;
use crate::engine::language::lexer::{Token, TokenKind};
use crate::engine::language::model::Model;
use crate::engine::language::span::Span;
use crate::engine::workspace::{SourceDocument, Workspace};

mod bindings;
mod named;
mod ordinary;
mod tags;

#[cfg(test)]
thread_local! {
    pub(crate) static REFERENCE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BINDING_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ACCEPTED_CALL_COLLECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static OWNED_ORIGINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static ORDINARY_SITE_BUILDS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static HASHED_SITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static SITE_NAME_LOOKUPS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

pub(crate) const SOURCE: Refusal = Refusal::new(
    "SOURCE_UNAVAILABLE",
    "Rename source is unavailable. Open the model root and its required includes.",
);
pub(crate) const MAPPING: Refusal = Refusal::new(
    "UNVERIFIED_TARGET",
    "Rename cannot verify a literal written target for every occurrence. Resolve generated names or incomplete source locations.",
);
pub(crate) const INCOMPLETE: Refusal = Refusal::new(
    "INCOMPLETE_INPUT",
    "Rename was withheld because required includes, parsing, or macro expansion are incomplete.",
);
pub(crate) const COLLISION: Refusal = Refusal::new(
    "NAME_COLLISION",
    "The new name is already declared in an affected model.",
);
pub(crate) const BINDING: Refusal = Refusal::new(
    "INCOMPATIBLE_BINDING",
    "Rename cannot verify one compatible symbol binding across all affected model owners.",
);
pub(crate) const IDENTIFIER: Refusal = Refusal::new(
    "INVALID_IDENTIFIER",
    "Rename requires a legal, non-reserved Dynare identifier.",
);
pub(crate) const BINDING_CAPTURE: Refusal = Refusal::new(
    "BINDING_CAPTURE",
    "The new name would bind existing unresolved uses in an affected scope. Choose a name that has no unresolved uses there.",
);
pub(crate) const ANALYSIS_PREVIEW: Refusal = Refusal::new(
    "ANALYSIS_PREVIEW_EDIT_UNSUPPORTED",
    "Rename is unavailable while a definition, branch or equation-selection analysis preview is selected. Reset Analysis Configuration before renaming. No edits were proposed.",
);
pub(crate) const CONDITIONAL_EDIT: Refusal = Refusal::new(
    "CONDITIONAL_EDIT_UNPROVEN",
    "Rename cannot verify whether an inactive or uncertain source occurrence is the same symbol or a conflict with the new name. No edits were proposed.",
);
const CONDITIONAL_INCLUDE: Refusal = Refusal::new(
    "CONDITIONAL_EDIT_UNPROVEN",
    "Rename cannot verify uses or name conflicts inside an include skipped by the selected macro conditions. That file was not read for this edit. No edits were proposed.",
);
const CONDITIONAL_GENERATED: Refusal = Refusal::new(
    "CONDITIONAL_EDIT_UNPROVEN",
    "Rename cannot verify the names produced by an inactive or uncertain macro substitution. No edits were proposed.",
);
const CONDITIONAL_SOURCE: Refusal = Refusal::new(
    "CONDITIONAL_EDIT_UNPROVEN",
    "Rename cannot verify conditional source because written-source inspection is incomplete. No edits were proposed.",
);

const CANCELLED: Refusal = Refusal::new(
    "CANCELLED",
    "Symbol analysis was cancelled; no symbol result or rename edits were returned.",
);

fn check_cancelled() -> Result<(), Refusal> {
    if crate::engine::control::cancelled() {
        Err(CANCELLED)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub code: &'static str,
    pub message: &'static str,
}

impl Refusal {
    const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LocalIdentity {
    name: Name,
    dimension: Option<Name>,
    declaration: Option<usize>,
    definition: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Identity {
    Ordinary,
    Named(usize),
    Local(LocalIdentity),
    Builtin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binding {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// The owner of a head-specific name, such as `subsamples(alpha)`.
    pub namespace: Option<String>,
    pub dimension: Option<String>,
    pub declaration: Option<(String, Span)>,
    pub definition: Option<(String, Span)>,
    identity: Identity,
}

impl Binding {
    pub fn is_ordinary(&self) -> bool {
        self.identity == Identity::Ordinary && ordinary::ordinary(&self.kind)
    }

    pub fn is_local(&self) -> bool {
        matches!(self.identity, Identity::Local(_))
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Selector<'a> {
    Name(&'a str),
    Target { file: &'a str, byte: u32 },
    Id(&'a str),
}

#[derive(Clone, Debug)]
pub(crate) struct SelectionError {
    pub reason: Refusal,
    pub candidates: Vec<Binding>,
}

#[derive(Clone, Debug)]
pub(crate) struct Reference {
    /// Expanded token order identifies repeated executions of one source site.
    pub order: usize,
    pub span: Span,
    pub written: Option<(String, Span)>,
    pub role: &'static str,
    pub dimension: Option<String>,
    pub declaration: bool,
}

/// An accepted execution site borrows its written file from the captured
/// model. Only projected results need owned paths or dimension names.
#[derive(Debug)]
pub(crate) struct OrdinarySite {
    name: Name,
    next: usize,
    pub order: usize,
    pub span: Span,
    pub declaration: bool,
    tag: Option<std::num::NonZeroUsize>,
}

impl OrdinarySite {
    fn tag_index(&self) -> Option<usize> {
        self.tag.map(|index| index.get() - 1)
    }

    pub(crate) fn written<'a>(&self, view: &'a SemanticModel) -> Option<(&'a str, Span)> {
        if let Some(index) = self.tag_index() {
            return view.tags[index]
                .written
                .as_ref()
                .map(|(file, span)| (file.as_str(), *span));
        }
        view.written_ref(self.span)
    }

    fn reference(&self, view: &SemanticModel) -> Reference {
        let (written, dimension) = match self.tag_index() {
            Some(index) => (view.tags[index].written.clone(), None),
            None => (
                view.written(self.span),
                view.reference_dimension(self.order),
            ),
        };
        Reference {
            order: self.order,
            span: self.span,
            written,
            role: if self.declaration {
                "declaration"
            } else if self.tag.is_some() {
                "tag_reference"
            } else {
                "use"
            },
            dimension,
            declaration: self.declaration,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Edit {
    pub file: String,
    pub span: Span,
    pub expected: String,
    pub replacement: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Rename {
    pub edits: Vec<Edit>,
    pub roots: Vec<String>,
}

/// One shared vector for occurrences. Prepending in reverse execution order
/// makes each name's chain follow the original tokens. Tags follow ordinary
/// tokens at equal order, as required by the stable reference sort.
#[derive(Debug)]
struct OrdinarySites {
    rows: Vec<OrdinarySite>,
    heads: Vec<usize>,
    sparse: HashMap<Name, usize>,
}

impl OrdinarySites {
    fn new(model: &Model, expected: usize) -> Self {
        let names = model.intern.len();
        let dense = names <= expected.saturating_mul(2).clamp(64, 131_072);
        Self {
            rows: Vec::with_capacity(expected),
            heads: vec![usize::MAX; if dense { names } else { 0 }],
            sparse: HashMap::new(),
        }
    }

    fn prepend(
        &mut self,
        name: Name,
        order: usize,
        span: Span,
        declaration: bool,
        tag: Option<usize>,
    ) {
        let index = self.rows.len();
        let next = if let Some(head) = self.heads.get_mut(name.index()) {
            std::mem::replace(head, index)
        } else {
            self.sparse.insert(name, index).unwrap_or(usize::MAX)
        };
        // Store a one-based tag ID to leave zero available for plain sites.
        let tag = tag.and_then(|i| std::num::NonZeroUsize::new(i + 1));
        self.rows.push(OrdinarySite {
            name,
            order,
            span,
            declaration,
            tag,
            next,
        });
    }

    fn for_name(&self, name: Name) -> impl Iterator<Item = &OrdinarySite> {
        let head = self
            .heads
            .get(name.index())
            .or_else(|| self.sparse.get(&name));
        std::iter::successors(head.and_then(|&i| self.rows.get(i)), |site| {
            self.rows.get(site.next)
        })
    }
}

#[derive(Default, Debug)]
pub(crate) struct OrdinaryFacts {
    declarations: OnceLock<ordinary::DeclarationFacts>,
    sites: OnceLock<OrdinarySites>,
}

/// One analyzed owner and its captured source identities. Acquisition,
/// coordinate conversion and validation of current inputs stay with callers.
pub(crate) struct SemanticModel {
    pub root: String,
    pub revision: String,
    pub model: Arc<Model>,
    pub complete: bool,
    pub sources: HashMap<String, String>,
    source_documents: BTreeMap<String, SourceDocument>,
    source_tokens: HashMap<String, OnceLock<SourceTokens>>,
    facts: ModelLocals,
    named: Vec<named::Fact>,
    direct_file: Option<String>,
    mappings: HashMap<Span, (usize, Span)>,
    mapping_files: Vec<String>,
    token_bounds: Vec<Span>,
    unique_starts: bool,
    tags: Vec<tags::Reference>,
    bindings: OnceLock<bindings::Inventory>,
    ordinary: OrdinaryFacts,
    accepted_calls: Vec<(ExprId, (usize, Span))>,
    call_sites: OnceLock<HashMap<String, Vec<Reference>>>,
    hover_values: OnceLock<HashMap<Name, f64>>,
    hover_timing: OnceLock<Arc<super::timing::TimingAnalysis>>,
    parse_stop: Option<usize>,
    accepted_events: crate::engine::diagnostics::parse_preflight::AcceptedEvents,
}

const TOKEN_BLOCK: usize = 64;

enum SourceTokens {
    Inventory {
        inventory: Arc<SourceInventory>,
        raw_targets: Option<OnceLock<Arc<Vec<Token>>>>,
        context_may_change_from: Option<u32>,
    },
    Lexed {
        tokens: Arc<Vec<Token>>,
        context_may_change_from: Option<u32>,
    },
}

impl SourceTokens {
    fn tokens(&self) -> Option<&[Token]> {
        match self {
            Self::Inventory { inventory, .. } => inventory
                .structure_complete()
                .then_some(inventory.lexical_tokens.as_slice()),
            Self::Lexed { tokens, .. } => Some(tokens),
        }
    }

    fn macro_may_change_context(&self, byte: u32) -> bool {
        let context_may_change_from = match self {
            Self::Inventory {
                context_may_change_from,
                ..
            }
            | Self::Lexed {
                context_may_change_from,
                ..
            } => context_may_change_from,
        };
        context_may_change_from.is_some_and(|start| start <= byte)
    }

    fn target_tokens(&self, doc: Option<&SourceDocument>) -> Option<&[Token]> {
        if let Self::Inventory {
            raw_targets: Some(cache),
            ..
        } = self
        {
            if cache.get().is_none() {
                let tokens = doc?.written_tokens();
                if crate::engine::control::cancelled() {
                    return None;
                }
                let _ = cache.set(tokens);
            }
            return cache.get().map(|tokens| tokens.as_slice());
        }
        self.tokens()
    }
}

#[cfg(any(test, feature = "mcp-perf"))]
thread_local! {
    pub(crate) static SEMANTIC_CAPTURES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl SemanticModel {
    pub fn capture(
        workspace: &mut Workspace,
        root: &str,
        revision: String,
    ) -> Result<Self, Refusal> {
        Self::capture_with_documents(workspace, root, revision, std::convert::identity)
    }

    pub(crate) fn capture_with_documents(
        workspace: &mut Workspace,
        root: &str,
        revision: String,
        prepare_document: fn(SourceDocument) -> SourceDocument,
    ) -> Result<Self, Refusal> {
        check_cancelled()?;
        #[cfg(any(test, feature = "mcp-perf"))]
        SEMANTIC_CAPTURES.with(|count| count.set(count.get() + 1));
        let model = workspace.effective_model_snapshot(root).ok_or(SOURCE)?;
        let includes_complete = workspace.includes_complete(root);
        let map_complete = workspace.expansion_complete(root, true).ok_or(SOURCE)?;
        let complete = includes_complete && map_complete;
        let accepted = crate::engine::analysis::named_callbacks::collect(&model);
        let parse_stop = accepted.refusal.as_ref().map(|stop| stop.order);
        let accepted_events =
            crate::engine::diagnostics::parse_preflight::accepted_symbol_events(&model, parse_stop);
        let facts = ModelLocals::collect_accepted(&model, parse_stop, &accepted_events);
        let named = named::collect(&model, &accepted);
        let accepted_calls = Self::collect_accepted_calls(&model, &accepted);
        check_cancelled()?;
        let origins = workspace.effective_origins(root).ok_or(SOURCE)?;
        // A copied full-file origin already covers every contained span,
        // including comments and EOF. Require agreement from both expansion
        // and splicing before omitting the per-token mappings.
        let full = Span::new(0, model.source.len());
        let direct_file = model
            .expanded_tokens
            .first()
            .filter(|token| match &token.emitted {
                Some(token) => matches!(token.source.origins.as_slice(),
                [only] if only.copied && only.frames.is_empty()
                    && only.written == full && only.emitted == full),
                None => {
                    model.parse_completed
                        && !model.macro_incomplete()
                        && model
                            .macro_source
                            .as_ref()
                            .is_some_and(|s| s.is_plain() && *s.normalized == model.source)
                }
            })
            .and_then(|_| origins.identity_file(full))
            .map(str::to_owned);
        // Map each span once and own the path once per file. The bounds are
        // deliberately conservative: any unmapped token keeps its block
        // eligible for the enclosing-origin fallback in written_ref.
        let mut mapping_files = Vec::new();
        let mut file_ids = HashMap::new();
        let mut mappings: HashMap<Span, (usize, Span)> = HashMap::new();
        let mut capture = |span: Span| -> Option<Span> {
            use std::collections::hash_map::Entry;
            if direct_file.is_some() && span.start <= span.end && span.end <= full.end {
                return Some(span);
            }
            Some(match mappings.entry(span) {
                Entry::Occupied(entry) => entry.get().1,
                Entry::Vacant(entry) => {
                    let (file, written) = origins.map_borrowed(span)?;
                    let id = file_ids.entry(file).or_insert_with(|| {
                        mapping_files.push(file.to_owned());
                        mapping_files.len() - 1
                    });
                    entry.insert((*id, written));
                    written
                }
            })
        };
        let mut token_bounds =
            Vec::with_capacity(model.expanded_tokens.len().div_ceil(TOKEN_BLOCK));
        let mut emitted_sources = HashSet::new();
        let mut previous = None;
        let mut unique_starts = true;
        for tokens in model.expanded_tokens.chunks(TOKEN_BLOCK) {
            let mut bounds = Span {
                start: u32::MAX,
                end: 0,
            };
            for token in tokens {
                check_cancelled()?;
                unique_starts &= previous.is_none_or(|start| start < token.span.start);
                previous = Some(token.span.start);
                if let Some(written) = capture(token.span) {
                    bounds.start = bounds.start.min(written.start);
                    bounds.end = bounds.end.max(written.end);
                } else {
                    bounds = Span {
                        start: 0,
                        end: u32::MAX,
                    };
                }
                if direct_file.is_none()
                    && let Some(emitted) = &token.emitted
                    && emitted_sources.insert(Arc::as_ptr(&emitted.source) as usize)
                {
                    for origin in emitted.source.origins.iter() {
                        check_cancelled()?;
                        capture(origin.written);
                    }
                }
            }
            token_bounds.push(bounds);
        }
        for span in model
            .symbol_type_events
            .iter()
            .map(|event| event.span)
            .chain(facts.declarations.iter().map(|row| row.span))
            .chain(facts.definitions.iter().map(|row| row.target_span))
            .chain(facts.uses.iter().map(|row| row.span))
        {
            check_cancelled()?;
            capture(span);
        }
        let mut files: HashSet<_> = mapping_files.iter().chain(&direct_file).cloned().collect();
        files.extend(workspace.input_stamps(root).into_keys());
        let source_documents = files
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter_map(|file| {
                workspace
                    .source_document(root, file)
                    .map(|document| (file.clone(), prepare_document(document)))
            })
            .collect();
        let sources: HashMap<_, _> = files
            .into_iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter_map(|file| {
                workspace
                    .source_for_normalized_key(&file)
                    .map(|text| (file, text.to_owned()))
            })
            .collect();
        let source_tokens = sources
            .keys()
            .map(|file| (file.clone(), OnceLock::new()))
            .collect();
        let mut result = Self {
            root: root.into(),
            revision,
            model,
            complete,
            sources,
            source_documents,
            source_tokens,
            facts,
            named,
            direct_file,
            mappings,
            mapping_files,
            token_bounds,
            unique_starts,
            tags: Vec::new(),
            bindings: OnceLock::new(),
            ordinary: OrdinaryFacts::default(),
            accepted_calls,
            call_sites: OnceLock::new(),
            hover_values: OnceLock::new(),
            hover_timing: OnceLock::new(),
            parse_stop,
            accepted_events,
        };
        result.tags = tags::collect(&result, &result.model);
        check_cancelled()?;
        Ok(result)
    }

    pub(crate) fn local_facts(&self) -> &ModelLocals {
        &self.facts
    }

    pub(crate) fn source_index(
        &self,
        file: &str,
    ) -> Option<Arc<crate::engine::language::span::LineIndex>> {
        self.source_documents
            .get(file)
            .map(SourceDocument::source_index)
    }

    /// Expansion order need not be source order. Skip only whole blocks
    /// outside the inclusive cursor interval, then check exact file and span.
    pub(crate) fn token_candidates(&self, range: Span) -> impl Iterator<Item = usize> {
        self.token_bounds
            .iter()
            .enumerate()
            .filter(move |(_, bounds)| bounds.start <= range.end && range.start <= bounds.end)
            .flat_map(|(i, _)| {
                let start = i * TOKEN_BLOCK;
                start..(start + TOKEN_BLOCK).min(self.model.expanded_tokens.len())
            })
    }

    /// Written spans use parser line endings and the original byte offsets.
    /// Inert inventories are borrowed only when no masking changes them.
    pub(crate) fn raw_source_tokens(&self, file: &str) -> Option<&[Token]> {
        self.source_tokens(file)?
            .target_tokens(self.source_documents.get(file))
    }

    pub fn written(&self, span: Span) -> Option<(String, Span)> {
        #[cfg(test)]
        OWNED_ORIGINS.set(OWNED_ORIGINS.get() + 1);
        self.written_ref(span)
            .map(|(file, span)| (file.to_owned(), span))
    }

    pub(crate) fn written_ref(&self, span: Span) -> Option<(&str, Span)> {
        if let Some(file) = self.direct_file.as_deref()
            && span.start <= span.end
            && span.end as usize <= self.model.source.len()
        {
            return Some((file, span));
        }
        if let Some(&(file, written)) = self.mappings.get(&span) {
            return Some((&self.mapping_files[file], written));
        }
        let (origin, (file, written)) = self
            .mappings
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter(|(origin, _)| origin.start <= span.start && span.end <= origin.end)
            .min_by_key(|(origin, _)| origin.end - origin.start)?;
        Some((
            &self.mapping_files[*file],
            Span {
                start: written.start + span.start - origin.start,
                end: written.start + span.end - origin.start,
            },
        ))
    }

    fn local_binding(&self, key: LocalIdentity) -> Binding {
        Binding {
            id: format!(
                "{}:{}:local:{}:{:?}:{:?}:{:?}",
                self.revision,
                self.root,
                self.model.name(key.name),
                key.dimension,
                key.declaration,
                key.definition
            ),
            name: self.model.name(key.name).into(),
            kind: "model_local_variable".into(),
            namespace: None,
            dimension: key.dimension.map(|name| self.model.name(name).into()),
            declaration: key
                .declaration
                .and_then(|id| self.written(self.facts.declarations[id].span)),
            definition: key
                .definition
                .and_then(|id| self.written(self.facts.definitions[id].target_span)),
            identity: Identity::Local(key),
        }
    }

    pub fn local_expression(&self, binding: &Binding) -> Option<&str> {
        let Identity::Local(key) = binding.identity else {
            return None;
        };
        let definition = self.facts.definitions.get(key.definition?)?;
        Some(
            self.model
                .written_equations
                .get(definition.equation_index)?
                .equation
                .rhs
                .as_str(),
        )
    }

    /// Plain overlays can transfer this syntax across a checked literal
    /// edit. Keep any partial callback decisions or view-specific tag
    /// positions local. Bindings, paths and values always belong to the view.
    fn ordinary_facts(&self) -> &OrdinaryFacts {
        let model = &self.model;
        if self.direct_file.is_some()
            && model.local_diagnostics.is_enabled()
            && self.complete
            && self.parse_stop.is_none()
            && self.tags.is_empty()
            && model.dotted_statements.is_empty()
            && model.semi_structural_commands.is_empty()
            && model.expanded_tokens.len() <= 65_536
            && model.source.len() <= 256 * 1024
        {
            return model.history.ordinary.get_or_init(Arc::default);
        }
        &self.ordinary
    }

    fn ordinary_declarations(&self) -> Option<&ordinary::DeclarationFacts> {
        if crate::engine::control::cancelled() {
            return None;
        }
        let declarations = &self.ordinary_facts().declarations;
        if declarations.get().is_none() {
            let facts = ordinary::DeclarationFacts::collect(self);
            check_cancelled().ok()?;
            let _ = declarations.set(facts);
        }
        declarations.get()
    }

    pub fn select(&self, selector: Selector<'_>) -> Result<Option<Binding>, SelectionError> {
        let target_name = match &selector {
            Selector::Target { file, byte } => {
                let name = self.target_name(file, *byte);
                if name.is_none()
                    && self
                        .source_tokens(file)
                        .is_some_and(|tokens| !tokens.macro_may_change_context(*byte))
                {
                    return Ok(None);
                }
                name
            }
            _ => None,
        };
        let name = match &selector {
            Selector::Target { .. } => target_name.as_deref(),
            Selector::Name(name) => Some(*name),
            Selector::Id(_) => None,
        };
        let candidates: Vec<_> = self
            .binding_candidates(name, matches!(selector, Selector::Target { .. }))
            .filter(|binding| match &selector {
                Selector::Name(_) => true,
                Selector::Id(id) => binding.id == *id,
                Selector::Target { file, byte } => {
                    if let Identity::Named(id) = binding.identity {
                        return named::owns_target(self, id, file, *byte);
                    }
                    if binding.identity == Identity::Ordinary && binding.kind != "external_function"
                    {
                        let contains = |(target, span): (&str, Span)| {
                            target == *file && span.start <= *byte && *byte < span.end
                        };
                        return self
                            .ordinary_references(binding)
                            .any(|site| site.written(self).is_some_and(contains))
                            || self
                                .call_site_inventory()
                                .and_then(|calls| calls.get(&binding.name))
                                .is_some_and(|sites| {
                                    sites.iter().any(|site| {
                                        site.written
                                            .as_ref()
                                            .is_some_and(|(target, span)| contains((target, *span)))
                                    })
                                });
                    }
                    self.references(binding, true).iter().any(|site| {
                        site.written.as_ref().is_some_and(|(target, span)| {
                            target == file && span.start <= *byte && *byte < span.end
                        })
                    })
                }
            })
            .cloned()
            .collect();
        match candidates.len() {
            0 => Ok(None),
            1 => Ok(candidates.into_iter().next()),
            _ => Err(SelectionError {
                reason: Refusal::new(
                    "AMBIGUOUS_SYMBOL",
                    "The selected name or written source has more than one symbol binding. Select a candidate binding or a source position in one scope.",
                ),
                candidates,
            }),
        }
    }

    fn target_name(&self, file: &str, byte: u32) -> Option<String> {
        if let Some(tag) = self.tags.iter().find(|tag| {
            tag.written.as_ref().is_some_and(|(target, span)| {
                target == file && span.start <= byte && byte < span.end
            })
        }) {
            return Some(tag.name.clone());
        }
        let source = self.sources.get(file)?;
        let tokens = self.raw_source_tokens(file)?;
        let token = tokens.get(tokens.partition_point(|token| token.span.end <= byte))?;
        if token.span.start > byte {
            return None;
        }
        if token.kind == TokenKind::Ident {
            return Some(token.text(source).into());
        }
        if token.kind != TokenKind::String {
            return None;
        }
        // External implementation declarations can be quoted. Only their
        // accepted inner name, not arbitrary quoted text, is a symbol target.
        self.model
            .symbol_type_events
            .iter()
            .enumerate()
            .take_while(|_| !crate::engine::control::cancelled())
            .find(|(index, event)| {
                self.accepted_events.contains(index)
                    && !event.changed
                    && event.kind.as_str() == "external_function"
                    && self
                        .written(self.external_name_span(event.span))
                        .is_some_and(|(target, span)| {
                            target == file && span.start <= byte && byte < span.end
                        })
            })
            .map(|(_, event)| self.model.name(event.name).into())
    }

    fn ordinary_references(&self, binding: &Binding) -> impl Iterator<Item = &OrdinarySite> {
        self.model
            .intern
            .lookup(&binding.name)
            .and_then(|name| {
                self.ordinary_site_inventory()
                    .map(|sites| sites.for_name(name))
            })
            .into_iter()
            .flatten()
            .take_while(|_| !crate::engine::control::cancelled())
    }

    pub fn references(&self, binding: &Binding, include_declaration: bool) -> Vec<Reference> {
        #[cfg(test)]
        REFERENCE_LOOKUPS.with(|count| count.set(count.get() + 1));
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        match binding.identity {
            Identity::Local(key) => self.local_sites(key, include_declaration),
            Identity::Named(id) => named::references(self, id, include_declaration),
            Identity::Ordinary => {
                if binding.kind == "external_function" {
                    return self.external_sites(binding, include_declaration);
                }
                let mut result = self
                    .ordinary_references(binding)
                    .filter(|site| include_declaration || !site.declaration)
                    .map(|site| site.reference(self))
                    .collect::<Vec<_>>();
                result.extend(self.call_sites(binding));
                result.sort_by_key(|site| site.order);
                result
            }
            Identity::Builtin => self.call_sites(binding),
        }
    }

    pub(crate) fn hover_timing(&self, word: &str) -> Option<&super::timing::TimingInfo> {
        if self.hover_timing.get().is_none() {
            let values = super::timing::TimingAnalysis::for_model(&self.model);
            check_cancelled().ok()?;
            let _ = self.hover_timing.set(values);
        }
        self.hover_timing.get()?.lookup(word)
    }

    pub(crate) fn hover_value(&self, word: &str) -> Option<f64> {
        let name = self.model.intern.lookup(word)?;
        if self.hover_values.get().is_none() {
            let values = super::model_info::hover_assigned_number_values(&self.model);
            check_cancelled().ok()?;
            let _ = self.hover_values.set(values);
        }
        self.hover_values.get()?.get(&name).copied()
    }

    pub(crate) fn semantic_tag_at(&self, order: usize, byte: u32) -> Option<(&str, Span)> {
        self.tags.iter().find_map(|site| {
            (site.order == Some(order)
                && site.within_token.start <= byte
                && byte < site.within_token.end)
                .then_some((site.name.as_str(), site.within_token))
        })
    }

    /// A written tag operand is a hover candidate. Selection still has to
    /// prove that the operand bound a variable in this execution.
    pub(crate) fn written_endogenous_operand_at(&self, file: &str, byte: u32) -> Option<Span> {
        let tokens = self.written_tokens(file)?;
        let at = tokens.partition_point(|token| token.span.end <= byte);
        let [key, equals, value] = tokens.get(at.checked_sub(2)?..=at)? else {
            return None;
        };
        let source = self.sources.get(file)?;
        if key.kind != TokenKind::Ident
            || !key.text(source).eq_ignore_ascii_case("endogenous")
            || equals.kind != TokenKind::Eq
            || value.kind != TokenKind::String
            || byte < value.span.start
        {
            return None;
        }
        let operand = value.text(source).strip_prefix('\'')?.strip_suffix('\'')?;
        let start = value.span.start + 1;
        let end = start + operand.len() as u32;
        (start <= byte && byte < end).then_some(Span { start, end })
    }

    /// The typed roles come from accepted named callbacks, trend declarations
    /// and external functions (including derivative and implicit names).
    pub(crate) fn may_have_typed_names(&self) -> bool {
        !self.named.is_empty()
            || !self.model.trend_vars.is_empty()
            || !self.model.external_function_names.is_empty()
    }

    /// A selected display token proves an execution occurrence, even when
    /// another copy maps to the same written bytes.
    pub(crate) fn typed_at_order(&self, order: usize, spelling: &str) -> Option<Option<Binding>> {
        let mut named = self
            .named
            .iter()
            .enumerate()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter(|(id, row)| row.name == spelling && named::owns_order(row, *id, order));
        if let Some((id, _)) = named.next() {
            return Some(named.next().is_none().then(|| named::binding(self, id)));
        }
        let name = self.model.intern.lookup(spelling)?;
        let kind = self.model.final_symbol_kind(name)?;
        if !matches!(kind, "external_function" | "trend_var" | "log_trend_var") {
            return None;
        }
        let binding = self
            .binding_candidates(Some(spelling), false)
            .find(|binding| {
                binding.identity == Identity::Ordinary
                    && binding.name == spelling
                    && binding.kind == kind
            })?;
        self.references(binding, true)
            .iter()
            .any(|reference| reference.order == order)
            .then(|| Some(binding.clone()))
    }

    /// All parser-owned ordinary-family sites in one cached traversal. Names
    /// are keys for joining binding metadata; equal text is never site proof.
    pub fn accepted_ordinary_sites(&self) -> impl Iterator<Item = (&str, &OrdinarySite)> {
        self.ordinary_site_inventory()
            .into_iter()
            .flat_map(|sites| sites.rows.iter().rev())
            .map(move |site| (self.model.name(site.name), site))
            .take_while(|_| !crate::engine::control::cancelled())
    }

    fn reference_dimension(&self, order: usize) -> Option<String> {
        // Both an aggregate body and a use outside a model have no dimension.
        if self.model.heterogeneous_models.is_empty() {
            return None;
        }
        super::model_locals::scope_at_order(&self.model, order)
            .flatten()
            .map(|name| self.model.name(name).into())
    }

    fn ordinary_site_inventory(&self) -> Option<&OrdinarySites> {
        check_cancelled().ok()?;
        let inventory = &self.ordinary_facts().sites;
        if inventory.get().is_none() {
            #[cfg(test)]
            ORDINARY_SITE_BUILDS.update(|n| n + 1);
            let roles = ordinary::site_roles(self);
            check_cancelled().ok()?;
            let tokens = &self.model.expanded_tokens;
            let through = self.parse_stop.unwrap_or(tokens.len()).min(tokens.len());
            let (sites, expected) = ordinary::SiteNames::collect(self, &roles[..through]);
            check_cancelled().ok()?;
            let mut result = OrdinarySites::new(&self.model, expected + self.tags.len());
            for (index, tag) in self.tags.iter().enumerate().rev() {
                if crate::engine::control::cancelled() {
                    return None;
                }
                if self
                    .parse_stop
                    .is_some_and(|stop| tag.declaration_order > stop)
                {
                    continue;
                }
                let Some(name) = self.model.intern.lookup(&tag.name) else {
                    continue;
                };
                result.prepend(
                    name,
                    tag.order.unwrap_or(tag.declaration_order),
                    tag.order
                        .map(|order| self.model.expanded_tokens[order].span)
                        .unwrap_or_default(),
                    tag.declaration,
                    Some(index),
                );
            }
            for (order, token) in tokens[..through].iter().enumerate().rev() {
                if crate::engine::control::cancelled() {
                    return None;
                }
                if token.kind != TokenKind::Ident || roles[order] == ordinary::TokenRole::Excluded {
                    continue;
                }
                if let Some(name) = sites.name(&self.model, order) {
                    result.prepend(
                        name,
                        order,
                        token.span,
                        roles[order] == ordinary::TokenRole::Declaration,
                        None,
                    );
                }
            }
            // Never publish an interrupted traversal into the shared view.
            check_cancelled().ok()?;
            let _ = inventory.set(result);
        }
        inventory.get()
    }

    fn collect_accepted_calls(
        model: &Model,
        accepted: &crate::engine::analysis::named_callbacks::Accepted,
    ) -> Vec<(ExprId, (usize, Span))> {
        #[cfg(test)]
        ACCEPTED_CALL_COLLECTIONS.with(|count| count.set(count.get() + 1));
        let owners: HashSet<_> = accepted
            .slots
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter_map(|index| match model.named_slots[*index].owner {
                crate::engine::language::model::NamedSlotOwner::ModelOperator(owner) => Some(owner),
                _ => None,
            })
            .collect();
        let mut result: Vec<_> = model
            .function_calls
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .filter(|call| {
                accepted
                    .refusal
                    .as_ref()
                    .is_none_or(|stop| call.callback_order <= stop.order)
            })
            .map(|call| (call.expr, (call.order, call.span)))
            .collect();
        result.extend(
            model
                .named_model_operator_exprs
                .iter()
                .take_while(|_| !crate::engine::control::cancelled())
                .filter(|(_, owner)| owners.contains(owner))
                .map(|(id, owner)| {
                    let row = &model.named_model_operators[*owner];
                    (*id, (row.keyword_order, row.operator_span))
                }),
        );
        // The binding inventory follows expression allocation order, not
        // keyword order (the arguments of an outer call come first). As
        // with the original keyed collection, the last receipt owns a call.
        if !crate::engine::control::cancelled() {
            result.sort_by_key(|(id, _)| id.allocation_order());
            result.dedup_by(|later, prior| {
                if later.0 != prior.0 {
                    return false;
                }
                prior.1 = later.1;
                true
            });
        }
        result
    }

    fn call_sites(&self, binding: &Binding) -> Vec<Reference> {
        let Some(inventory) = self.call_site_inventory() else {
            return Vec::new();
        };
        if binding.identity != Identity::Builtin {
            return inventory.get(&binding.name).cloned().unwrap_or_default();
        }
        let mut result: Vec<_> = inventory
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(&binding.name))
            .flat_map(|(_, sites)| sites.iter().cloned())
            .collect();
        result.sort_by_key(|site| site.order);
        result
    }

    fn call_site_inventory(&self) -> Option<&HashMap<String, Vec<Reference>>> {
        if crate::engine::control::cancelled() {
            return None;
        }
        if self.call_sites.get().is_none() {
            let mut result = HashMap::<String, Vec<Reference>>::new();
            for &(id, (order, span)) in &self.accepted_calls {
                if crate::engine::control::cancelled() {
                    return None;
                }
                use crate::engine::language::expr::ExprKind;
                let name = match self.model.exprs.get(id).kind {
                    ExprKind::Call { callee, .. } => self.model.name(callee),
                    ExprKind::Expectation { .. } => "EXPECTATION",
                    ExprKind::SteadyState { .. } => "STEADY_STATE",
                    _ => continue,
                };
                result.entry(name.into()).or_default().push(Reference {
                    order,
                    span,
                    written: self.written(span),
                    role: "call",
                    dimension: self.reference_dimension(order),
                    declaration: false,
                });
            }
            for sites in result.values_mut() {
                sites.sort_by_key(|site| site.order);
            }
            if crate::engine::control::cancelled() {
                return None;
            }
            let _ = self.call_sites.set(result);
        }
        self.call_sites.get()
    }

    fn external_sites(&self, binding: &Binding, include_declaration: bool) -> Vec<Reference> {
        let mut result = self.call_sites(binding);
        if include_declaration {
            result.extend(
                self.model
                    .symbol_type_events
                    .iter()
                    .enumerate()
                    .take_while(|_| !crate::engine::control::cancelled())
                    .filter(|(index, event)| {
                        self.accepted_events.contains(index)
                            && !event.changed
                            && event.kind.as_str() == "external_function"
                            && self.model.name(event.name) == binding.name
                    })
                    .filter_map(|(index, event)| {
                        let order = self
                            .model
                            .type_event_occurrences
                            .iter()
                            .find(|(id, _)| *id == index)?
                            .1
                            .start;
                        let span = self.external_name_span(event.span);
                        Some(Reference {
                            order,
                            span,
                            written: self.written(span),
                            role: "declaration",
                            dimension: None,
                            declaration: true,
                        })
                    }),
            );
        }
        result.sort_by_key(|site| site.order);
        result
    }

    fn external_name_span(&self, span: Span) -> Span {
        let Some(token) = self
            .model
            .expanded_tokens
            .iter()
            .find(|token| token.span == span && token.kind == TokenKind::String)
        else {
            return span;
        };
        let text = token.text(&self.model.source);
        if text.len() >= 2
            && matches!(text.as_bytes()[0], b'\'' | b'"')
            && text.as_bytes().first() == text.as_bytes().last()
        {
            Span {
                start: span.start + 1,
                end: span.end - 1,
            }
        } else {
            span
        }
    }

    fn local_sites(&self, key: LocalIdentity, include_declaration: bool) -> Vec<Reference> {
        let mut sites = Vec::new();
        if include_declaration {
            if let Some(id) = key.declaration {
                let row = &self.facts.declarations[id];
                sites.push((
                    row.span,
                    row.parse_order.saturating_sub(1),
                    "declaration",
                    true,
                ));
            }
            if let Some(id) = key.definition {
                let row = &self.facts.definitions[id];
                sites.push((row.target_span, row.parse_order, "definition", true));
            }
        }
        sites.extend(
            self.facts
                .uses
                .iter()
                .filter(|usage| {
                    usage.name == key.name
                        && usage.dimension == key.dimension
                        && usage.definition == key.definition
                        && usage.declaration == key.declaration
                })
                .map(|usage| (usage.span, usage.parse_order, "use", false)),
        );
        sites
            .into_iter()
            .map(|(span, order, role, declaration)| Reference {
                order,
                span,
                written: self.written(span),
                role,
                dimension: key.dimension.map(|name| self.model.name(name).into()),
                declaration,
            })
            .collect()
    }

    fn local_rename(
        &self,
        binding: &Binding,
        replacement: &str,
    ) -> Result<Vec<(String, Span)>, Refusal> {
        check_cancelled()?;
        let Identity::Local(key) = binding.identity else {
            return Err(BINDING);
        };
        if !self.complete {
            return Err(INCOMPLETE);
        }
        if !super::model_locals::is_local_name(replacement) {
            return Err(IDENTIFIER);
        }
        if replacement != binding.name
            && (self
                .model
                .symbol_type_events
                .iter()
                .any(|event| self.model.name(event.name) == replacement)
                || self.facts.definitions.iter().any(|definition| {
                    self.model.name(definition.name) == replacement
                        && definition.dimension == key.dimension
                }))
        {
            return Err(COLLISION);
        }
        let available_order = key
            .declaration
            .map(|id| self.facts.declarations[id].parse_order)
            .into_iter()
            .chain(
                key.definition
                    .map(|id| self.facts.definitions[id].end_order),
            )
            .min()
            .unwrap_or(0);
        if replacement != binding.name
            && self.model.model_expression_uses.iter().any(|usage| {
                self.model.name(usage.name) == replacement
                    && usage.parse_order >= available_order
                    && super::model_locals::scope_at_order(&self.model, usage.parse_order)
                        == Some(key.dimension)
                    && self
                        .model
                        .symbol_kind_in_context(usage.name, usage.context)
                        .is_none()
            })
        {
            return Err(BINDING_CAPTURE);
        }
        if self
            .facts
            .declarations
            .iter()
            .filter(|decl| decl.name == key.name)
            .count()
            > 1
            || key.declaration.is_some()
                && self.facts.definitions.iter().any(|definition| {
                    definition.name == key.name && definition.dimension != key.dimension
                })
        {
            return Err(BINDING);
        }
        let sites = self.local_sites(key, true);
        let mut targets = Vec::new();
        for site in &sites {
            if crate::engine::control::cancelled() {
                break;
            }
            let target = site.written.clone().ok_or(MAPPING)?;
            self.literal_identifier(&target, &binding.name)?;
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
        for (order, token) in self.model.expanded_tokens.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if self
                .written(token.span)
                .is_some_and(|target| targets.contains(&target))
                && !self.owns_local_execution(key, order)
            {
                return Err(BINDING);
            }
        }
        if targets.is_empty() {
            return Err(MAPPING);
        }
        check_cancelled()?;
        Ok(targets)
    }

    fn owns_local_execution(&self, key: LocalIdentity, order: usize) -> bool {
        key.declaration
            .is_some_and(|id| self.facts.declarations[id].parse_order == order + 1)
            || key.definition.is_some_and(|id| {
                let row = &self.facts.definitions[id];
                self.model.written_equations[row.equation_index]
                    .equation
                    .active_tokens
                    .contains(&order)
                    && self.model.expanded_tokens[order].span == row.target_span
            })
            || self.facts.uses.iter().any(|usage| {
                usage.parse_order == order
                    && usage.name == key.name
                    && usage.dimension == key.dimension
                    && usage.definition == key.definition
                    && usage.declaration == key.declaration
            })
    }

    fn literal_identifier(&self, target: &(String, Span), name: &str) -> Result<(), Refusal> {
        let source = self.sources.get(&target.0).ok_or(SOURCE)?;
        let tokens = self.written_tokens(&target.0).ok_or(MAPPING)?;
        let index = tokens.partition_point(|token| token.span.start < target.1.start);
        if source.get(target.1.start as usize..target.1.end as usize) != Some(name)
            || !tokens
                .get(index)
                .is_some_and(|token| token.kind == TokenKind::Ident && token.span == target.1)
        {
            return Err(MAPPING);
        }
        Ok(())
    }

    /// Reuse source syntax if a source feature already built it. Ordinary
    /// symbol reads and edits do not request an inert parse just for this proof.
    fn written_tokens(&self, file: &str) -> Option<&[Token]> {
        self.source_tokens(file)?.tokens()
    }

    fn source_tokens(&self, file: &str) -> Option<&SourceTokens> {
        let source = self.sources.get(file)?;
        let cached = self.source_tokens.get(file)?;
        if let Some(tokens) = cached.get() {
            return Some(tokens);
        }
        // Macro execution precedes the lexer and can change a later quote or
        // comment boundary or map a generated name to its own source anchor.
        // Retain this fact once; trivia at or after it needs semantic selection.
        let context_may_change_from = if file != self.root
            && file != crate::engine::workspace::include_resolver::normalize_uri(&self.root)
        {
            // Included fragments can inherit a quote or comment from another
            // file, even when this file contains no written macro token.
            Some(0)
        } else {
            self.source_documents
                .get(file)
                .and_then(SourceDocument::macro_source)
                .map(|source| {
                    source
                        .tokens
                        .iter()
                        .find(|token| {
                            matches!(
                                token.kind,
                                TokenKind::MacroDir
                                    | TokenKind::MacroInterp
                                    | TokenKind::MacroPrefix
                            )
                        })
                        .map(|token| token.span.start)
                })
                .unwrap_or(Some(0))
        };
        let tokens = self
            .source_documents
            .get(file)
            .and_then(SourceDocument::cached_inventory)
            .map(|inventory| {
                let raw_targets = (!inventory.structure_complete()
                    || inventory.original_tokens().is_none())
                .then(OnceLock::new);
                SourceTokens::Inventory {
                    inventory,
                    raw_targets,
                    context_may_change_from,
                }
            })
            .unwrap_or_else(|| SourceTokens::Lexed {
                tokens: self.source_documents.get(file).map_or_else(
                    || SourceDocument::uncached_written_tokens(source),
                    SourceDocument::written_tokens,
                ),
                context_may_change_from,
            });
        if crate::engine::control::cancelled() {
            return None;
        }
        let _ = cached.set(tokens);
        cached.get()
    }

    fn prove_conditional_edit(&self, name: &str, replacement: &str) -> Result<(), Refusal> {
        if !self.complete {
            // The binding-specific proof reports the existing incomplete cause.
            return Ok(());
        }
        for document in self.source_documents.values() {
            check_cancelled()?;
            if !document.has_conditional_source() {
                continue;
            }
            let inventory = document.inventory().ok_or(CONDITIONAL_SOURCE)?;
            check_cancelled()?;
            if !inventory.structure_complete() {
                return Err(CONDITIONAL_SOURCE);
            }
            for token in inventory.literal_identifiers() {
                check_cancelled()?;
                let written = token.text(document.source());
                if (written == name || written == replacement)
                    && document.availability(token.span) != SourceAvailability::Active
                {
                    return Err(CONDITIONAL_EDIT);
                }
            }
            // A dormant include or substitution can hide any name. Do not
            // acquire dormant files or execute alternatives to guess its uses.
            for token in inventory.macro_tokens.iter() {
                check_cancelled()?;
                let possible_names = token.kind == TokenKind::MacroInterp && !token.comment_context
                    || token.kind == TokenKind::MacroDir
                        && crate::engine::language::macro_expand::directive_name(
                            token.text(document.source()),
                        ) == "include";
                if possible_names
                    && !inventory.is_proven_native(token.span)
                    && document.availability(token.span) != SourceAvailability::Active
                {
                    return Err(if token.kind == TokenKind::MacroDir {
                        CONDITIONAL_INCLUDE
                    } else {
                        CONDITIONAL_GENERATED
                    });
                }
            }
            // These two quoted operands have a symbol role. Other strings,
            // including equation labels, do not become possible name uses.
            for tokens in inventory.lexical_tokens.windows(3) {
                check_cancelled()?;
                if tokens[0].kind != TokenKind::Ident
                    || tokens[1].kind != TokenKind::Eq
                    || tokens[2].kind != TokenKind::String
                    || inventory.is_proven_native(tokens[2].span)
                {
                    continue;
                }
                let key = tokens[0].text(document.source()).to_ascii_lowercase();
                if let Some(value) = tags::content(tokens[2].text(document.source()))
                    && let Some((_, written)) = tags::semantic_name(&key, value)
                    && (written == name || written == replacement)
                    && document.availability(tokens[2].span) != SourceAvailability::Active
                {
                    return Err(CONDITIONAL_EDIT);
                }
            }
        }
        check_cancelled()
    }
}

#[cfg(test)]
mod named_tests;
#[cfg(test)]
mod tests;

/// The caller supplies exactly the owners it checked. This closes over edited
/// sources within that set; equal spelling in an unrelated owner adds no edit.
pub(crate) fn rename(
    owners: &[impl std::borrow::Borrow<SemanticModel>],
    selected_owner: usize,
    binding: &Binding,
    replacement: &str,
) -> Result<Rename, Refusal> {
    check_cancelled()?;
    let selected = owners.get(selected_owner).ok_or(SOURCE)?.borrow();
    if !selected
        .binding_candidates(Some(&binding.name), false)
        .any(|current| current.id == binding.id)
    {
        return Err(Refusal::new(
            "INPUT_CHANGED",
            "The selected binding does not belong to the current source snapshot.",
        ));
    }
    if selected.model.is_analysis_preview() {
        return Err(ANALYSIS_PREVIEW);
    }
    if binding.identity != Identity::Builtin {
        selected.prove_conditional_edit(&binding.name, replacement)?;
    }
    let (mut targets, declaration, kind) = match binding.identity {
        Identity::Local(_) => (
            selected.local_rename(binding, replacement)?,
            binding
                .declaration
                .clone()
                .or_else(|| binding.definition.clone()),
            binding.kind.clone(),
        ),
        Identity::Ordinary => {
            let decision = ordinary::decision(selected, &binding.name, replacement)?;
            (
                decision.targets,
                Some(decision.declaration),
                decision.kind.into(),
            )
        }
        Identity::Named(id) => (
            named::rename(selected, id, replacement)?,
            binding.declaration.clone(),
            binding.kind.clone(),
        ),
        Identity::Builtin => {
            return Err(Refusal::new(
                "BUILTIN_SYMBOL",
                "Built-in function names cannot be renamed.",
            ));
        }
    };
    let mut affected = vec![selected_owner];
    let mut affected_bindings = HashMap::from([(selected_owner, binding.clone())]);
    loop {
        let mut added = false;
        for (index, owner) in owners.iter().enumerate() {
            let owner = owner.borrow();
            if crate::engine::control::cancelled() {
                break;
            }
            if affected.contains(&index)
                || !targets
                    .iter()
                    .any(|(file, _)| owner.sources.contains_key(file))
            {
                continue;
            }
            if owner.model.is_analysis_preview() {
                return Err(ANALYSIS_PREVIEW);
            }
            owner.prove_conditional_edit(&binding.name, replacement)?;
            let owner_targets = if binding.is_local() {
                let compatible: Vec<_> = owner
                    .binding_candidates(Some(&binding.name), false)
                    .filter(|other| {
                        other.is_local()
                            && other.name == binding.name
                            && other.dimension == binding.dimension
                            && other.declaration == binding.declaration
                            && other.definition == binding.definition
                            && (other.declaration.is_some() || other.definition.is_some())
                    })
                    .collect();
                if compatible.len() != 1 {
                    return Err(BINDING);
                }
                let other = compatible.into_iter().next().unwrap();
                let targets = owner.local_rename(other, replacement)?;
                affected_bindings.insert(index, other.clone());
                targets
            } else if matches!(binding.identity, Identity::Named(_)) {
                let mut compatible: Vec<_> = owner
                    .binding_candidates(Some(&binding.name), false)
                    .filter(|other| {
                        matches!(other.identity, Identity::Named(_))
                            && other.name == binding.name
                            && other.kind == kind
                            && other.declaration == declaration
                    })
                    .collect();
                if compatible.len() > 1 {
                    compatible.retain(|other| matches!(other.identity, Identity::Named(id) if owner.named[id].origin == id));
                }
                if compatible.len() != 1 {
                    return Err(BINDING);
                }
                let other = compatible.pop().unwrap();
                let Identity::Named(id) = other.identity else {
                    unreachable!()
                };
                let targets = named::rename(owner, id, replacement)?;
                affected_bindings.insert(index, other.clone());
                targets
            } else {
                let decision = ordinary::decision(owner, &binding.name, replacement)?;
                if declaration.as_ref() != Some(&decision.declaration) || kind != decision.kind {
                    return Err(BINDING);
                }
                decision.targets
            };
            for target in owner_targets {
                if crate::engine::control::cancelled() {
                    break;
                }
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
            affected.push(index);
            added = true;
        }
        if !added {
            break;
        }
    }
    let target_set: HashSet<_> = targets.iter().cloned().collect();
    for index in &affected {
        if crate::engine::control::cancelled() {
            break;
        }
        let owner = owners[*index].borrow();
        if let Some(other) = affected_bindings.get(index)
            && let Identity::Local(key) = other.identity
            && owner
                .model
                .expanded_tokens
                .iter()
                .enumerate()
                .any(|(order, token)| {
                    owner
                        .written(token.span)
                        .is_some_and(|target| target_set.contains(&target))
                        && !owner.owns_local_execution(key, order)
                })
        {
            return Err(BINDING);
        }
        if !tags::compatible(owner, &owner.model, &owner.tags, &target_set, &binding.name) {
            return Err(BINDING);
        }
    }
    targets.sort_by(|(left_file, left_span), (right_file, right_span)| {
        left_file
            .cmp(right_file)
            .then(left_span.start.cmp(&right_span.start))
            .then(left_span.end.cmp(&right_span.end))
    });
    if targets
        .windows(2)
        .any(|pair| pair[0].0 == pair[1].0 && pair[0].1.end > pair[1].1.start)
    {
        return Err(MAPPING);
    }
    let edits = targets
        .into_iter()
        .map(|(file, span)| Edit {
            file,
            span,
            expected: binding.name.clone(),
            replacement: replacement.into(),
        })
        .collect();
    check_cancelled()?;
    Ok(Rename {
        edits,
        roots: affected
            .into_iter()
            .map(|index| owners[index].borrow().root.clone())
            .collect(),
    })
}
