//! Workspace index for `@#include` resolution, companion records, and the
//! effective model.
//!
//! Overlay (editor/MCP in-memory text) beats disk. Include and companion
//! records are stored here. This module does not emit diagnostic codes.

mod analysis_context;
pub mod check_walk;
pub mod companion;
#[cfg(test)]
mod configuration_refresh_tests;
#[cfg(test)]
mod configuration_tests;
pub mod include_resolver;
mod include_trace;
mod input_read;
pub mod model_map;
mod report;
pub(crate) use report::ReportSnapshot;
mod source_declarations;
pub(crate) use source_declarations::DeclarationLookup;
mod source_structure;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

static INPUT_GENERATION: AtomicU64 = AtomicU64::new(1);
/// Input provenance keeps this fixed byte bound when macro work is increased.
const INPUT_FILE_BYTE_CAP: usize = 1_000_000;

fn source_selection() -> AnalysisSelection {
    static SOURCE: OnceLock<AnalysisSelection> = OnceLock::new();
    SOURCE
        .get_or_init(|| AnalysisSelection {
            configuration_id: AnalysisConfiguration::default().configuration_id(),
            name: None,
            preview: false,
            invocation_scope: "explicit_macro_inputs",
        })
        .clone()
}

fn analysis_configuration_id(
    root_analyses: &HashMap<String, Arc<ResolvedAnalysis>>,
    key: &str,
) -> String {
    root_analyses
        .get(key)
        .map(|analysis| analysis.selection.configuration_id.clone())
        .unwrap_or_else(|| source_selection().configuration_id)
}

use self::companion::{CompanionKind, CompanionRecord};
use crate::engine::analysis::source_inventory::SourceInventory;
use crate::engine::analysis_configuration::*;
use crate::engine::language::expand::{ExpandReport, MapRequest, NavigationSource, SpliceSegment};
use crate::engine::language::macro_expand::{IncompleteReason, MacroEvalError};
use crate::engine::language::macro_expr::MacroBudget;
use crate::engine::language::macro_source::MacroSource;
use crate::engine::language::model::Model;
use crate::engine::language::span::Span;
use crate::engine::macro_work::MacroWorkLimit;
use crate::engine::workspace::include_resolver::{
    Candidates, aliases_current, is_virtual_uri, normalize_separators, normalize_uri, path_key,
    resolve_include_path, resolve_scoped_include_path, uri_to_path,
};

/// Resolved `@#include` in the file that contains the directive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedInclude {
    pub filename: String,
    pub span: Span,
    pub path: PathBuf,
}

/// Unresolved `@#include`. Nested misses use the original-file (root) span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedInclude {
    /// Literal nested target (not decorated).
    pub filename: String,
    pub span: Span,
    /// Basename of the nested file that named this target. `None` on a root miss.
    pub included_from: Option<String>,
    /// Directories that were searched for this include.
    pub searched: Vec<String>,
    /// Actual written site and executed caller chain, separate from the root anchor.
    pub site: IncludeSite,
    pub chain: Vec<IncludeSite>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncludeSite {
    pub file: String,
    pub span: Span,
}

/// Include graph results for one root document. No diagnostic codes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IncludeRecords {
    pub resolved: Vec<ResolvedInclude>,
    pub unresolved: Vec<UnresolvedInclude>,
}

/// Only the standalone parse of these exact document bytes uses this gate.
/// Parsing runs outside the mutex. A cancelled or panicking producer leaves
/// no value and releases readers to try again with their own allowance.
#[derive(Default)]
struct DocumentParse {
    running: Mutex<bool>,
    finished: std::sync::Condvar,
    #[cfg(test)]
    waiter: OnceLock<std::sync::mpsc::Sender<()>>,
}

struct Parsing<'a>(&'a DocumentParse);

impl Drop for Parsing<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.finished.notify_all();
    }
}

impl DocumentParse {
    fn wait(&self, flag: Option<&AtomicBool>) -> Option<std::sync::MutexGuard<'_, bool>> {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if *running && let Some(waiter) = self.waiter.get() {
            let _ = waiter.send(());
        }
        while *running {
            // Each request keeps its own cancellation flag.
            if let Some(flag) = flag {
                if crate::engine::control::flag_cancelled(Some(flag)) {
                    return None;
                }
                running = self
                    .finished
                    .wait_timeout(running, std::time::Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            } else {
                running = self
                    .finished
                    .wait(running)
                    .unwrap_or_else(|e| e.into_inner());
            }
        }
        Some(running)
    }

    fn begin(&self, flag: Option<&AtomicBool>) -> Option<Parsing<'_>> {
        *self.wait(flag)? = true;
        Some(Parsing(self))
    }
}

use crate::engine::analysis::SnapshotCache;

/// A digit edit moves the syntax to the next generation. Keep only local
/// facts for the exact old input. File lookups and projections run again.
struct PreviousChecks {
    source: Arc<MacroSource>,
    limit: MacroWorkLimit,
    positions: SnapshotCache<Vec<crate::engine::diagnostics::Diagnostic>>,
    callbacks: SnapshotCache<crate::engine::analysis::named_callbacks::Accepted>,
    sites: SnapshotCache<companion::CompanionSites>,
}

enum PreviousEdit {
    Syntax(Arc<Model>),
    Checks(Box<PreviousChecks>),
}

struct PreviousBody {
    syntax: crate::engine::language::parser::ReusableBody,
    written: Option<Arc<SourceInventory>>,
    restored: Option<Box<PreviousChecks>>,
}

/// Evidence of the exact pair that passed the parser's value-only test.
#[cfg(feature = "mcp-reuse")]
pub(crate) struct LiteralEdit {
    before: Weak<Model>,
    after: Weak<Doc>,
}

struct Doc {
    source: Arc<String>,
    source_index: crate::engine::language::span::SourceLines,
    model: OnceLock<Arc<Model>>,
    parsing: DocumentParse,
    previous: Mutex<Option<PreviousBody>>,
    source_inventory: Mutex<Vec<(MacroWorkLimit, Arc<SourceInventory>)>>,
    macro_source: Mutex<Option<Arc<MacroSource>>>,
    previous_lexer: Weak<MacroSource>,
    work_limit: MacroWorkLimit,
    overlay: bool,
    input_generation: u64,
}

impl Doc {
    fn new(
        source: Arc<String>,
        work_limit: MacroWorkLimit,
        overlay_generation: Option<u64>,
    ) -> Self {
        Self {
            source,
            source_index: Default::default(),
            model: OnceLock::new(),
            parsing: DocumentParse::default(),
            previous: Mutex::new(None),
            source_inventory: Mutex::new(Vec::new()),
            macro_source: Mutex::new(None),
            previous_lexer: Weak::new(),
            work_limit,
            overlay: overlay_generation.is_some(),
            input_generation: overlay_generation.unwrap_or_default(),
        }
    }

    fn source_index(&self) -> Arc<crate::engine::language::span::LineIndex> {
        Arc::clone(self.source_index.get_or_init(|| {
            Arc::new(crate::engine::language::span::LineIndex::written(
                &self.source,
            ))
        }))
    }
    fn source_digest(&self) -> String {
        use sha2::{Digest, Sha256};
        if let Some(source) = self
            .macro_source
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            return source.source_revision.clone();
        }
        if let Some(source) = self
            .model
            .get()
            .and_then(|model| model.macro_source.as_ref())
        {
            return source.source_revision.clone();
        }
        format!("{:x}", Sha256::digest(self.source.as_bytes()))
    }

    fn macro_source(&self, budget: &mut MacroBudget) -> Result<Arc<MacroSource>, MacroEvalError> {
        budget.spend_work(1)?;
        let mut cached = self
            .macro_source
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(source) = cached.as_ref() {
            return Ok(Arc::clone(source));
        }
        if let Some(source) = self
            .model
            .get()
            .and_then(|model| model.macro_source.as_ref())
        {
            *cached = Some(Arc::clone(source));
            return Ok(Arc::clone(source));
        }
        let mut source = MacroSource::build_with_lines(
            Arc::clone(&self.source),
            budget,
            Arc::clone(&self.source_index),
        )?;
        debug_assert!(source.work_used <= budget.work_limit().get());
        // Both written requests and the parser use the new source. Move
        // eligible tokens before either can start a duplicate scan.
        if let Some(previous) = self
            .previous
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            && let Some(source) = Arc::get_mut(&mut source)
        {
            previous.syntax.prepare_lexer(source);
        } else if let Some(previous) = self.previous_lexer.upgrade()
            && let Some(source) = Arc::get_mut(&mut source)
        {
            source.reuse_plain_boundaries(&previous);
        }
        *cached = Some(Arc::clone(&source));
        Ok(source)
    }
    /// Folding and source intelligence share one bounded written-source pass.
    /// Snapshot readers also share this lock, so concurrent requests do not
    /// build the same inventory twice. A cancelled build is never published.
    fn source_inventory(
        &self,
        cancellation: Option<Arc<AtomicBool>>,
    ) -> Option<Arc<SourceInventory>> {
        self.source_inventory_with_limit(self.work_limit, cancellation)
    }

    fn source_inventory_with_limit(
        &self,
        work_limit: MacroWorkLimit,
        cancellation: Option<Arc<AtomicBool>>,
    ) -> Option<Arc<SourceInventory>> {
        if crate::engine::control::flag_cancelled(cancellation.as_deref()) {
            return None;
        }
        let mut cached = self
            .source_inventory
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if crate::engine::control::flag_cancelled(cancellation.as_deref()) {
            return None;
        }
        if let Some((_, inventory)) = cached.iter().find(|(limit, _)| *limit == work_limit) {
            return Some(Arc::clone(inventory));
        }
        let source = self.macro_source(&mut MacroBudget::with_limit(
            work_limit,
            cancellation.clone(),
        ));
        let inventory = Arc::new(match source {
            Ok(source) => SourceInventory::build_from_macro_source(
                source,
                Some(&|| {
                    // For a plain stream the reader can either join the
                    // parser or recover an already parsed body before the
                    // diagnostic worker arrives. Never start a cold parse
                    // here for an unrelated branch or allowance.
                    if work_limit != self.work_limit {
                        return None;
                    }
                    let ready = self.parsing.wait(cancellation.as_deref())?;
                    if let Some(model) = self.model.get() {
                        return Some(Arc::clone(model));
                    }
                    if self
                        .previous
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_none()
                    {
                        return None;
                    }
                    drop(ready);
                    self.model(cancellation.clone()).cloned()
                }),
                work_limit,
                cancellation.clone(),
            )?,
            Err(error) => {
                if crate::engine::control::flag_cancelled(cancellation.as_deref()) {
                    return None;
                }
                SourceInventory::unavailable(match error {
                    MacroEvalError::Limit("iteration work")=>"Written source inspection reached the work allowance; source rows and guarded macro targets are unavailable.".into(),
                    MacroEvalError::Limit(limit)=>format!("Written source inspection stopped at the {limit} limit; source rows and guarded macro targets are unavailable."),
                    _=>format!("Written source inspection is unavailable: {error:?}"),
                })
            }
        });
        if crate::engine::control::flag_cancelled(cancellation.as_deref()) {
            return None;
        }
        if cached.len() >= 2 {
            cached.remove(0);
        }
        cached.push((work_limit, Arc::clone(&inventory)));
        Some(inventory)
    }

    /// An acquired include needs only its source for execution in its parent.
    /// Parse it independently only when a standalone document query needs it.
    fn model(&self, cancellation: Option<Arc<AtomicBool>>) -> Option<&Arc<Model>> {
        self.model_capturing(cancellation, None)
    }

    fn model_capturing(
        &self,
        cancellation: Option<Arc<AtomicBool>>,
        capture: Option<&mut Option<crate::engine::language::macro_expand::CompletedMacroTrace>>,
    ) -> Option<&Arc<Model>> {
        let budget = MacroBudget::with_limit(self.work_limit, cancellation);
        let flag = budget.cancellation();
        if crate::engine::control::flag_cancelled(flag.as_deref()) {
            return None;
        }
        if let Some(model) = self.model.get() {
            return Some(model);
        }
        let producer = self.parsing.begin(flag.as_deref())?;
        self.build_model(producer, budget, capture)
    }

    fn build_model(
        &self,
        _producer: Parsing<'_>,
        mut budget: MacroBudget,
        capture: Option<&mut Option<crate::engine::language::macro_expand::CompletedMacroTrace>>,
    ) -> Option<&Arc<Model>> {
        let flag = budget.cancellation();
        if crate::engine::control::flag_cancelled(flag.as_deref()) {
            return None;
        }
        if let Some(model) = self.model.get() {
            return Some(model);
        }
        let source = self.macro_source(&mut budget).ok()?;
        let previous = self
            .previous
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let (previous, restored, written) = match previous {
            Some(p) => (Some(p.syntax), p.restored, p.written),
            None => (None, None, None),
        };
        let mut model = crate::engine::language::parser::parse_configured_capturing(
            &self.source,
            &[],
            &[],
            &mut budget,
            None,
            crate::engine::language::parser::ParseReuse {
                source: Some(source),
                previous,
                keep_model_names: true,
            },
            capture,
        );
        // A canceled parser can retain unfinished facts without a macro reason.
        // Shared document caches must publish only an uninterrupted parse.
        if crate::engine::control::flag_cancelled(flag.as_deref()) {
            return None;
        }
        // Only unprojected checks of the exact same plain input can
        // survive undo. Disk, macro and configured results stay separate.
        if self.overlay
            && model
                .macro_source
                .as_ref()
                .is_some_and(|source| source.is_plain())
        {
            if let Some(check) = restored
                && model.parse_completed
                && !model.macro_incomplete()
            {
                model.local_diagnostics = check.positions;
                model.callbacks = check.callbacks;
                model.companion_sites = check.sites;
            }
            model.local_diagnostics.enable();
        }
        // A concurrent source reader may already hold the inventory
        // lock while waiting for this parse. Let it finish independently.
        if let Some(prior) = written
            && let Ok(mut cache) = self.source_inventory.try_lock()
            && cache.is_empty()
            && let Some(rows) = SourceInventory::after_literal_edit(prior, &model)
        {
            if crate::engine::control::flag_cancelled(flag.as_deref()) {
                return None;
            }
            cache.push((self.work_limit, rows));
        }
        let _ = self.model.set(crate::engine::analysis::snapshot(model));
        self.model.get()
    }

    fn with_work_limit(&self, work_limit: MacroWorkLimit) -> Self {
        let source = self
            .macro_source
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .or_else(|| {
                self.model
                    .get()
                    .and_then(|model| model.macro_source.clone())
            });
        Self {
            source: Arc::clone(&self.source),
            source_index: self.source_index.clone(),
            model: OnceLock::new(),
            parsing: DocumentParse::default(),
            previous: Mutex::new(None),
            source_inventory: Mutex::new(
                self.source_inventory
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone(),
            ),
            macro_source: Mutex::new(source),
            previous_lexer: Weak::new(),
            work_limit,
            overlay: self.overlay,
            input_generation: self.input_generation,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SourceDocument {
    doc: Arc<Doc>,
    work_limit: MacroWorkLimit,
    cancellation: Option<Arc<AtomicBool>>,
    file: String,
    availability_index: Arc<MacroAvailabilityIndex>,
    complete: bool,
}

impl SourceDocument {
    /// Only equal spans have a proven execution ordering in the availability index.
    pub(crate) fn execution_contexts(
        &self,
        byte: u32,
        count: usize,
    ) -> Vec<Arc<MacroExecutionContext>> {
        if !self.complete || count == 0 {
            return Vec::new();
        }
        let span = Span {
            start: byte,
            end: byte.saturating_add(1),
        };
        let mut regions = self
            .availability_index
            .matching(&self.file, span)
            .filter(|r| r.active);
        let Some(first) = regions.next() else {
            return Vec::new();
        };
        let mut rows = vec![Arc::clone(&first.context)];
        for row in regions {
            if rows.len() >= count || row.span != first.span || crate::engine::control::cancelled()
            {
                return Vec::new();
            }
            rows.push(Arc::clone(&row.context));
        }
        if rows.len() != count {
            return Vec::new();
        }
        rows.reverse();
        rows
    }

    /// A retained semantic view must use the control of the request reading
    /// its lazy inventories, even after the capturing worker has stopped.
    pub(crate) fn use_current_request(mut self) -> Self {
        self.cancellation = None;
        self
    }
    fn cancellation(&self) -> Option<Arc<AtomicBool>> {
        self.cancellation
            .clone()
            .or_else(crate::engine::control::current)
    }
    pub(crate) fn source(&self) -> &str {
        &self.doc.source
    }
    pub(crate) fn source_index(&self) -> Arc<crate::engine::language::span::LineIndex> {
        self.doc.source_index()
    }
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.doc, &other.doc) && self.work_limit == other.work_limit
    }
    pub(crate) fn inventory(&self) -> Option<Arc<SourceInventory>> {
        self.doc
            .source_inventory_with_limit(self.work_limit, self.cancellation())
    }
    pub(crate) fn cached_inventory(&self) -> Option<Arc<SourceInventory>> {
        self.doc
            .source_inventory
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|(limit, _)| *limit == self.work_limit)
            .map(|(_, inventory)| Arc::clone(inventory))
    }
    pub(crate) fn macro_source(&self) -> Option<Arc<MacroSource>> {
        self.doc
            .macro_source(&mut MacroBudget::with_limit(
                self.work_limit,
                self.cancellation(),
            ))
            .ok()
    }
    pub(crate) fn cached_macro_source(&self) -> Option<Arc<MacroSource>> {
        self.doc
            .macro_source
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    /// A raw query never builds an inert parse or requests macro execution.
    pub(crate) fn written_tokens(&self) -> Arc<Vec<crate::engine::language::lexer::Token>> {
        if let Some(inventory) = self.cached_inventory()
            && let Some(tokens) = inventory.original_tokens()
        {
            return Arc::clone(tokens);
        }
        // Comments, strings and directives must end at the same lines as
        // in the parser. A lone CR becomes one LF, preserving byte offsets.
        match self.cached_macro_source() {
            Some(source) => source.raw_tokens(&source.normalized),
            None => Self::uncached_written_tokens(self.source()),
        }
    }
    pub(crate) fn uncached_written_tokens(
        text: &str,
    ) -> Arc<Vec<crate::engine::language::lexer::Token>> {
        let normalized = crate::engine::language::parser::normalized_source(text);
        Arc::new(crate::engine::language::lexer::tokenize(&normalized))
    }
    pub(crate) fn has_conditional_source(&self) -> bool {
        self.macro_source().is_none_or(|source| {
            source.tokens.iter().any(|token| {
                token.kind == crate::engine::language::lexer::TokenKind::MacroDir
                    && matches!(
                        crate::engine::language::macro_expand::directive_name(
                            token.text(&source.normalized)
                        ),
                        "if" | "ifdef" | "ifndef" | "for"
                    )
            })
        })
    }
    pub(crate) fn availability(&self, span: Span) -> SourceAvailability {
        self.availability_index
            .summary(&self.file, span, self.complete)
    }
    pub(crate) fn inactive_spans(&self) -> impl Iterator<Item = Span> + '_ {
        self.availability_index
            .inactive_spans(&self.file, self.complete)
    }
}

/// One joined include source and its written-file map. The model, expand view,
/// and diagnostic locations all read this same snapshot until invalidation.
struct SplicedSource {
    text: String,
    segments: Vec<SpliceSegment>,
    /// Leftover include-directive indent / line endings for source layout.
    gaps: Vec<crate::engine::language::macro_expand::SourceLayoutGap>,
    includes_complete: bool,
    navigation_available: bool,
    include_search: Vec<PathBuf>,
    /// A bound reached before joined text could be allocated or scanned.
    limit: Option<IncompleteReason>,
    /// Written cause before include splicing, which may stop before this file is joined.
    limit_site: Option<IncludeSite>,
    stop_chain: Vec<IncludeSite>,
    /// First refusal in a separately read macro file, before joined parsing.
    refusal: Option<crate::engine::language::macro_expand::MacroFileRefusal>,
    /// Actual text and debug messages emitted before an incomplete execution.
    emitted_prefix: Option<String>,
    macro_messages: Vec<crate::engine::language::macro_expand::MacroMessage>,
    execution_inputs: Option<Arc<MacroExecutionInputs>>,
    macro_source: Option<Arc<MacroSource>>,
    #[cfg(test)]
    macro_source_preparation_work: usize,
    macro_complete: bool,
    applications: Vec<u64>,
    application_failures: HashMap<usize, String>,
    availability_index: Arc<MacroAvailabilityIndex>,
    availability_cause: Option<String>,
    acquired_include_sites: HashSet<(String, Span)>,
    include_trace: include_trace::Trace,
    #[cfg(test)]
    work_used: usize,
}

impl SplicedSource {
    fn navigation(&self) -> NavigationSource<'_> {
        if self.navigation_available {
            NavigationSource::Mapped {
                text: &self.text,
                segments: &self.segments,
            }
        } else {
            NavigationSource::Unavailable
        }
    }

    /// A single root segment at line one has the same line coordinates as
    /// an independent parse, and cannot inject an evaluation or hide a gap.
    fn is_root_segment(&self, key: &str) -> bool {
        let [segment] = self.segments.as_slice() else {
            return false;
        };
        self.gaps.is_empty()
            && segment.file.as_deref() == Some(key)
            && segment.spliced == Span::new(0, self.text.len())
            && segment.origin == segment.spliced
            && segment.line == 1
            && segment.evaluation.is_none()
    }

    // The splicer keeps original lone CR bytes while the parser and
    // expansion renderer both consume the same normalized LF bytes.
    fn plain_original(&self, source: &MacroSource) -> bool {
        source.is_plain() && *source.original == self.text
    }
}

enum TraceOwner {
    Joined(Weak<SplicedSource>),
    Original(Weak<MacroSource>),
}

struct PendingMacroTrace {
    root: String,
    owner: TraceOwner,
    limit: MacroWorkLimit,
    trace: crate::engine::language::macro_expand::CompletedMacroTrace,
}

impl PendingMacroTrace {
    fn original(
        root: &str,
        model: &Model,
        trace: crate::engine::language::macro_expand::CompletedMacroTrace,
    ) -> Option<Self> {
        Some(Self {
            root: root.to_owned(),
            owner: TraceOwner::Original(Arc::downgrade(model.macro_source.as_ref()?)),
            limit: model.macro_work_limit,
            trace,
        })
    }

    fn matches(&self, spliced: &Arc<SplicedSource>, limit: MacroWorkLimit) -> bool {
        if self.limit != limit {
            return false;
        }
        match &self.owner {
            TraceOwner::Joined(owner) => owner.ptr_eq(&Arc::downgrade(spliced)),
            // Disk loading can precede include discovery. An unchanged,
            // unconfigured root must still own the exact scanned input.
            TraceOwner::Original(owner) => {
                spliced.execution_inputs.is_none()
                    && spliced.limit.is_none()
                    && spliced.refusal.is_none()
                    && spliced.is_root_segment(&self.root)
                    && spliced.macro_source.as_ref().is_some_and(|source| {
                        owner.ptr_eq(&Arc::downgrade(source))
                            && (*source.normalized == spliced.text
                                || spliced.plain_original(source))
                    })
            }
        }
    }
}

/// Immutable written origins for a batch of locations in one analyzed input.
/// Acquiring the map resolves the root once; projecting spans does no file IO.
pub(crate) struct EffectiveOrigins(Arc<SplicedSource>);

impl EffectiveOrigins {
    /// A single copied segment must own both the bytes and the EOF anchor.
    pub(crate) fn identity_file(&self, full: Span) -> Option<&str> {
        match self.0.segments.as_slice() {
            [only] if only.spliced == full && only.origin == full && full.end > 0 => {
                only.file.as_deref()
            }
            _ => None,
        }
    }

    pub(crate) fn visit_written_in(&self, file: &str, span: Span, mut visit: impl FnMut(Span)) {
        let segments = &self.0.segments;
        let first = segments.partition_point(|segment| segment.spliced.end <= span.start);
        for segment in &segments[first..] {
            if segment.spliced.start >= span.end {
                break;
            }
            if segment.file.as_deref() == Some(file)
                && let Some(written) = segment.written_intersection(span)
            {
                visit(written);
            }
        }
    }

    pub(crate) fn copied_in(&self, file: &str, span: Span) -> Option<Span> {
        let segments = &self.0.segments;
        let segment = segments.get(segments.partition_point(|s| s.spliced.end <= span.start))?;
        if segment.file.as_deref() != Some(file)
            || span.end > segment.spliced.end
            || segment.spliced.end - segment.spliced.start
                != segment.origin.end - segment.origin.start
        {
            return None;
        }
        let delta = span.start - segment.spliced.start;
        Some(Span {
            start: segment.origin.start + delta,
            end: segment.origin.start + delta + span.end - span.start,
        })
    }

    pub(crate) fn map_segments(
        &self,
        span: Span,
    ) -> Vec<crate::engine::workspace::model_map::WrittenSegment> {
        crate::engine::language::expand::map_written_segments(&self.0.segments, span)
    }

    pub(crate) fn map(&self, span: Span) -> Option<(String, Span)> {
        self.map_borrowed(span)
            .map(|(file, span)| (file.to_owned(), span))
    }

    pub(crate) fn map_borrowed(&self, span: Span) -> Option<(&str, Span)> {
        let segments = &self.0.segments;
        // Splicing appends ordered, non-overlapping ranges. Empty evaluation
        // markers share their insertion point but never own a source byte.
        let index = segments.partition_point(|s| s.spliced.end <= span.start);
        let segment = segments
            .get(index)
            .filter(|s| span.start >= s.spliced.start && span.start < s.spliced.end)
            .or_else(|| {
                segments
                    .last()
                    .filter(|s| span.start == s.spliced.end && s.spliced.start < s.spliced.end)
            })?;
        let file = segment.file.as_deref()?;
        let delta = span.start.saturating_sub(segment.spliced.start);
        let len = span.end.saturating_sub(span.start);
        Some((
            file,
            Span {
                start: segment.origin.start + delta,
                end: segment.origin.start + delta + len,
            },
        ))
    }
}

type SplicedPieces = (
    String,
    Vec<SpliceSegment>,
    Vec<crate::engine::language::macro_expand::SourceLayoutGap>,
);

#[derive(Clone, Debug)]
struct IncludeHit {
    path: String,
    resolved: bool,
    iterations: Vec<(Span, usize)>,
    call: usize,
    parent_calls: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct IncludeIteration {
    frame: usize,
    input: String,
}

/// Executed resolutions of one written include directive.
#[derive(Clone, Debug, Default)]
struct SitePlan {
    hits: Vec<IncludeHit>,
    /// Missing or not certain. The directive stays in the spliced text.
    unresolved: bool,
}

#[derive(Default)]
struct IncludeTargets {
    trace: include_trace::Trace,
    sites: HashMap<(String, Span), SitePlan>,
    acquired_sites: HashSet<(String, Span)>,
    override_provenance: bool,
    loop_occurrences: Vec<crate::engine::language::macro_expand::MacroLoopOccurrence>,
    /// First failed splice occurrence, retained while errors unwind to the root.
    splice_failure: RefCell<Option<(IncludeSite, Option<usize>)>>,
}

fn note_unresolved(targets: &mut IncludeTargets, site: (String, Span)) {
    targets.sites.entry(site).or_default().unresolved = true;
}

fn note_resolved(
    targets: &mut IncludeTargets,
    site: (String, Span),
    path: String,
    event: &crate::engine::language::macro_expand::MacroFileEvent<'_>,
    resolved: bool,
) {
    let plan = targets.sites.entry(site).or_default();
    plan.hits.push(IncludeHit {
        path,
        resolved,
        iterations: event.iterations.to_vec(),
        call: event.call,
        parent_calls: event.parent_calls.to_vec(),
    });
}

/// End of the earliest missing include. A taken miss stops the root,
/// including a miss inside `@#if` or `@#for`.
fn fatal_include_cut(records: &IncludeRecords) -> Option<u32> {
    records.unresolved.iter().map(|item| item.span.end).min()
}

struct IncludeWalk {
    records: IncludeRecords,
    proof: crate::engine::language::macro_expand::MacroFileProof,
    targets: IncludeTargets,
    search: Vec<PathBuf>,
}

struct RetainedRoot {
    root: String,
    configuration_id: String,
    paths: Vec<PathBuf>,
    work_limit: MacroWorkLimit,
    guards: BTreeMap<String, InputFile>,
    model: Arc<Model>,
    source: Arc<SplicedSource>,
    expansion: Option<Arc<ReportSnapshot>>,
    records: IncludeRecords,
    companions: Option<Arc<[CompanionRecord]>>,
    candidates: Candidates,
    owners: HashSet<String>,
    retained_bytes: usize,
}

/// Proofs own exactly the bytes that were observed. An overlay can share its
/// immutable document text. A disk read retains the original encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InputBytes {
    Overlay(Arc<String>),
    Disk(Arc<Vec<u8>>),
}

impl std::ops::Deref for InputBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Overlay(source) => source.as_bytes(),
            Self::Disk(bytes) => bytes.as_slice(),
        }
    }
}

impl Hash for InputBytes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Keep the same revision for identical bytes across open and close.
        self[..].hash(state);
    }
}

impl InputBytes {
    fn decoded(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Overlay(source) => std::borrow::Cow::Borrowed(source.as_str()),
            Self::Disk(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => std::borrow::Cow::Borrowed(text),
                Err(_) => std::borrow::Cow::Owned(bytes.iter().copied().map(char::from).collect()),
            },
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct InputFile {
    overlay: bool,
    bytes: Option<InputBytes>,
    exists: bool,
    directory: bool,
    identity: Option<String>,
    length: Option<u64>,
    modified: Option<std::time::SystemTime>,
    overlay_generation: Option<u64>,
}

impl InputFile {
    fn matches_source(&self, source: &str) -> bool {
        self.bytes
            .as_deref()
            .is_some_and(|bytes| match std::str::from_utf8(bytes) {
                Ok(text) => text == source,
                Err(_) => bytes.iter().copied().map(char::from).eq(source.chars()),
            })
    }

    pub(crate) fn captured_bytes(&self) -> usize {
        if self.directory {
            return 0;
        }
        self.length
            .and_then(|length| usize::try_from(length).ok())
            .unwrap_or_else(|| self.bytes.as_deref().map_or(0, <[u8]>::len))
    }
}

pub(crate) struct SourceLookup {
    known: HashSet<String>,
    aliases: HashMap<String, Option<String>>,
}

pub(crate) struct SourceIncludeLookup {
    root: String,
    paths: Vec<PathBuf>,
    lookup: SourceLookup,
    budget: MacroBudget,
    candidate_work: usize,
}

#[cfg(test)]
thread_local! {
    pub(crate) static SOURCE_LOOKUP_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static ROOT_SNAPSHOTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static INPUT_REVISION_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "mcp-perf"))]
thread_local! {
    pub(crate) static INPUT_FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Checked source and lookup fact. Missing candidates and directories have no
/// text digest; regular source files have a digest of their original UTF-8 text.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputGuard {
    pub file: String,
    pub exists: bool,
    pub directory: bool,
    pub identity: Option<String>,
    pub text_sha256: Option<String>,
    pub byte_sha256: Option<String>,
    pub length: Option<u64>,
}

/// Compact provenance retained by workspace reports after parsed caches expire.
#[derive(Default)]
pub(crate) struct InputStamps {
    files: BTreeMap<String, u64>,
    aliases: BTreeMap<String, String>,
    root: String,
    work_limit: MacroWorkLimit,
}

impl InputStamps {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }
    pub(crate) fn into_keys(self) -> impl Iterator<Item = String> {
        self.files.into_keys()
    }
}

/// Supplied snapshots keep all exact names and immutable document bodies.
/// A mutation, including applying an edit proposal, detaches the index first.
#[derive(Clone, Default)]
struct Documents(Arc<HashMap<String, Arc<Doc>>>);

impl std::ops::Deref for Documents {
    type Target = HashMap<String, Arc<Doc>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Documents {
    fn insert(&mut self, key: String, doc: Arc<Doc>) {
        Arc::make_mut(&mut self.0).insert(key, doc);
    }
}

impl std::ops::DerefMut for Documents {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

/// URI/path-keyed document index plus include graph walks.
#[derive(Default)]
pub struct Workspace {
    input_read: Weak<Mutex<input_read::ReadMemo>>,
    // Pair-local immutable body reuse. These keys do not enter include lookup
    // until that side independently selects them under its own source policy.
    comparison_reuse: HashMap<String, Arc<Doc>>,
    source_projections: Vec<source_structure::SourceProjection>,
    source_declarations: Vec<source_declarations::CachedSource>,
    retained_roots: Vec<RetainedRoot>,
    // Only the live editor owns an undo candidate, never worker snapshots.
    previous_edit: Option<(String, PreviousEdit)>,
    docs: Documents,
    search_paths: Vec<PathBuf>,
    root_search_paths: HashMap<String, Vec<PathBuf>>,
    default_macro_work_limit: MacroWorkLimit,
    root_macro_work_limits: HashMap<String, MacroWorkLimit>,
    root_analyses: HashMap<String, Arc<ResolvedAnalysis>>,
    virtual_roots: HashSet<String>,
    unnamed_roots: HashSet<String>,
    // Retain input provenance when model/source caches are cleared.
    dependency_candidates: HashMap<String, Candidates>,
    input_snapshots: HashMap<String, BTreeMap<String, InputFile>>,
    include_owners: HashMap<String, HashSet<String>>,
    diagnostic_roots: Option<Arc<[String]>>,
    effective: HashMap<String, Arc<Model>>,
    spliced: HashMap<String, Arc<SplicedSource>>,
    expand: HashMap<String, Arc<ReportSnapshot>>,
    macro_trace: Option<PendingMacroTrace>,
    records: HashMap<String, IncludeRecords>,
    companions: HashMap<String, Arc<[CompanionRecord]>>,
    /// When set, document text and `@#include` targets come only from overlays.
    overlay_only: bool,
    /// Request cancellation; absent for existing editor and comparison calls.
    cancellation: Option<Arc<AtomicBool>>,
    source_limits: Option<(usize, usize, usize)>,
    acquisition_limit: Option<&'static str>,
    pub(crate) snapshot_lookup:
        Option<crate::engine::comparison::compare_snapshots::SnapshotLookup>,
}

impl Workspace {
    pub(crate) fn validate_comparison_inputs(
        &self,
        root: &str,
        after: &Workspace,
        after_root: &str,
        common_current: bool,
        limits: (usize, usize),
        captured_guards: Option<(&[InputGuard], &[InputGuard])>,
    ) -> Result<(), ConfigurationError> {
        let before_key = self.document_key(root);
        let after_key = after.document_key(after_root);
        let old = self.input_snapshots.get(&before_key);
        let new = after.input_snapshots.get(&after_key);
        let (mut files, mut bytes) = (0usize, 0usize);
        for (input, previous) in [(old, None), (new, old.filter(|_| common_current))] {
            for (file, fact) in input.into_iter().flatten() {
                if self.cancelled() || after.cancelled() {
                    return Err(ConfigurationError::new(
                        "CANCELLED",
                        "Comparison input validation was cancelled. No comparison facts were produced.",
                    ));
                }
                if let Some(previous) = previous.and_then(|previous| previous.get(file)) {
                    if previous != fact {
                        return Err(ConfigurationError::new(
                            "INPUT_CHANGED",
                            "Shared current source bytes or lookup facts changed between the two captures. Refresh the comparison.",
                        ));
                    }
                    continue;
                }
                if captured_guards.is_none() {
                    files = files.saturating_add(1);
                    bytes = bytes.saturating_add(fact.captured_bytes());
                }
                if files > limits.0 || bytes > limits.1 {
                    return Err(ConfigurationError::new(
                        "CAPTURE_LIMIT",
                        "The comparison's source and lookup union exceeds its file or byte allowance. No comparison facts were produced.",
                    ));
                }
            }
        }
        // The overlap above has identical inputs. Observe its disk paths once
        // at this boundary and still check both independently loaded texts.
        let shared_disk =
            old.filter(|_| common_current && !self.overlay_only && !after.overlay_only);
        if !self.aliases_current_at(&before_key)
            || !after.aliases_current_at(&after_key)
            || !self.snapshot_matches(old, None)
            || !after.snapshot_matches(new, shared_disk)
        {
            return Err(ConfigurationError::new(
                "INPUT_CHANGED",
                "Comparison inputs changed while reading them. Refresh the comparison.",
            ));
        }
        if let Some((before_guards, after_guards)) = captured_guards {
            if before_guards.len() > limits.0 || after_guards.len() > limits.0 {
                return Err(ConfigurationError::new(
                    "CAPTURE_LIMIT",
                    "The comparison's source and lookup union exceeds its file or byte allowance. No comparison facts were produced.",
                ));
            }
            // MCP can capture additional explicit owners. Its retained guard
            // sets cover those inputs without acquiring or analysing them again.
            let previous: BTreeMap<_, _> = before_guards
                .iter()
                .map(|guard| (guard.file.as_str(), guard))
                .collect();
            for (workspace, selected, guards, earlier) in [
                (self, old, before_guards, None),
                (
                    after,
                    new,
                    after_guards,
                    common_current.then_some(&previous),
                ),
            ] {
                for guard in guards {
                    if self.cancelled() || after.cancelled() {
                        return Err(ConfigurationError::new(
                            "CANCELLED",
                            "Comparison input validation was cancelled. No comparison facts were produced.",
                        ));
                    }
                    if let Some(prior) =
                        earlier.and_then(|earlier| earlier.get(guard.file.as_str()))
                    {
                        if *prior != guard {
                            return Err(ConfigurationError::new(
                                "INPUT_CHANGED",
                                "Shared current source bytes or lookup facts changed between the two captures. Refresh the comparison.",
                            ));
                        }
                    } else {
                        files = files.saturating_add(1);
                        bytes = bytes.saturating_add(if guard.directory {
                            0
                        } else {
                            guard
                                .length
                                .and_then(|length| usize::try_from(length).ok())
                                .unwrap_or(0)
                        });
                        if files > limits.0 || bytes > limits.1 {
                            return Err(ConfigurationError::new(
                                "CAPTURE_LIMIT",
                                "The comparison's source and lookup union exceeds its file or byte allowance. No comparison facts were produced.",
                            ));
                        }
                    }
                    // Selected-root guards were rechecked above. Check only
                    // extra-owner facts, plus large files needing content proof.
                    if (selected.is_none_or(|selected| !selected.contains_key(&guard.file))
                        || guard.exists && !guard.directory && guard.byte_sha256.is_none())
                        && !workspace.source_guards_are_current(std::slice::from_ref(guard))
                    {
                        return Err(ConfigurationError::new(
                            "INPUT_CHANGED",
                            "Comparison inputs changed while reading them. Refresh the comparison.",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn input_snapshot(&self, root: &str) -> Option<&BTreeMap<String, InputFile>> {
        let key = self.document_key(root);
        self.input_snapshots.get(&key)
    }

    pub(crate) fn comparison_inputs_match(&self, root: &str, live: &Workspace) -> bool {
        !self.cancelled()
            && self.input_snapshot_is_current(root)
            && self.input_snapshot(root).is_some_and(|guards| {
                guards
                    .iter()
                    .all(|(file, fact)| !self.cancelled() && live.input_file(file) == *fact)
            })
    }

    /// Only an already parsed standalone overlay can seed an edited
    /// supplied document. Spliced models and disk inputs are ineligible.
    #[cfg(feature = "mcp-reuse")]
    pub(crate) fn supplied_body_for_edit(&self, root: &str) -> Option<Weak<Model>> {
        if !self.overlay_only || self.snapshot_lookup.is_some() {
            return None;
        }
        let doc = self.docs.get(root)?;
        doc.model.get().map(Arc::downgrade)
    }

    /// The caller must hold both owners for the lifetime of the new
    /// workspace. Check the edit outside the connection lock, then claim
    /// its exact predecessor before sharing any of its allocations.
    #[cfg(feature = "mcp-reuse")]
    pub(crate) fn reuse_literal_edit(
        &mut self,
        root: &str,
        previous: &Arc<Model>,
        claim: impl FnOnce() -> bool,
    ) -> Option<LiteralEdit> {
        if !self.overlay_only || self.snapshot_lookup.is_some() || self.cancelled() {
            return None;
        }
        let target = self.docs.get_mut(root)?;
        let doc = Arc::get_mut(target)?;
        if doc.work_limit != previous.macro_work_limit || doc.model.get().is_some() {
            return None;
        }
        let syntax = crate::engine::language::parser::ReusableBody::fork_literal(
            previous,
            &doc.source,
            claim,
        )?;
        doc.previous = Mutex::new(Some(PreviousBody {
            syntax,
            written: None,
            restored: None,
        }));
        Some(LiteralEdit {
            before: Arc::downgrade(previous),
            after: Arc::downgrade(target),
        })
    }

    /// Retain only immutable bodies from a completed, policy-compatible input.
    /// A fallback body never participates in include candidate selection.
    pub(crate) fn reuse_comparison_sources(&mut self, previous: &Workspace, root: &str) {
        if self.cancelled()
            || self.overlay_only != previous.overlay_only
            || self.snapshot_lookup.is_some()
            || previous.snapshot_lookup.is_some()
        {
            return;
        }
        let Some(guards) = previous.input_snapshot(root) else {
            return;
        };
        let mut bytes = 0usize;
        let (byte_limit, file_limit) = self
            .source_limits
            .map(|(_, bytes, files)| (bytes, files))
            .unwrap_or((16 * 1024 * 1024, 100_000));
        for key in guards.keys() {
            if self.cancelled() {
                break;
            }
            let Some(doc) = previous.docs.get(key) else {
                continue;
            };
            bytes = bytes.saturating_add(doc.source.len());
            if bytes > byte_limit || self.comparison_reuse.len() >= file_limit {
                break;
            }
            if let Some(current) = self.docs.get_mut(key) {
                if current.source == doc.source && current.overlay == doc.overlay {
                    *current = Arc::clone(doc);
                } else if current.source.len() == doc.source.len()
                    && let Some(raw) = doc
                        .model
                        .get()
                        .and_then(|model| model.macro_source.as_ref())
                    && let Some(current) = Arc::get_mut(current)
                {
                    current.previous_lexer = Arc::downgrade(raw);
                }
            } else if !self.overlay_only && !doc.overlay {
                self.comparison_reuse.insert(key.clone(), Arc::clone(doc));
            }
        }
    }

    fn retain_root_result(&mut self, key: &str) -> Option<RetainedRoot> {
        if !self.effective.contains_key(key) || !self.spliced.contains_key(key) || self.cancelled()
        {
            return None;
        }
        self.input_revision(key)?;
        let model = self.effective.get(key)?.clone();
        let source = self.spliced.get(key)?.clone();
        let guards = self.input_snapshots.get(key)?.clone();
        let retained_bytes = source
            .text
            .len()
            .saturating_add(model.source.len())
            .saturating_add(
                self.input_aliases_at(key)
                    .into_iter()
                    .flatten()
                    .map(|(name, target)| name.len() + target.len())
                    .sum::<usize>(),
            )
            .saturating_add(
                model
                    .macro_source
                    .as_ref()
                    .map_or(0, |source| source.cached_bytes()),
            )
            .saturating_add(
                model
                    .expanded_tokens
                    .capacity()
                    .saturating_mul(std::mem::size_of::<crate::engine::language::lexer::Token>()),
            )
            .saturating_add(
                model
                    .expanded_tokens
                    .iter()
                    .map(|token| token.lexeme.as_ref().map_or(0, String::len))
                    .sum::<usize>(),
            )
            .saturating_add(
                guards
                    .values()
                    .map(|guard| guard.bytes.as_deref().map_or(0, <[u8]>::len))
                    .sum::<usize>(),
            );
        // Count and retained text/token/input payload have independent ceilings.
        // Oversized models remain usable as the active result without retention.
        if retained_bytes > 16 * 1024 * 1024 {
            return None;
        }
        Some(RetainedRoot {
            root: key.to_owned(),
            configuration_id: model.analysis_selection().configuration_id.clone(),
            paths: self.root_paths(key).to_vec(),
            work_limit: self.work_limit_for_key(key),
            guards,
            model,
            source,
            expansion: self.expand.get(key).cloned(),
            records: self.records.get(key).cloned().unwrap_or_default(),
            companions: self.companions.get(key).cloned(),
            candidates: self
                .dependency_candidates
                .get(key)
                .cloned()
                .unwrap_or_default(),
            owners: self.include_owners.get(key).cloned().unwrap_or_default(),
            retained_bytes,
        })
    }

    fn restore_root_result(&mut self, key: &str, configuration_id: &str) {
        let Some(index) = self.retained_roots.iter().position(|entry| {
            entry.root == key
                && entry.configuration_id == configuration_id
                && entry.paths == self.root_paths(key)
                && entry.work_limit == self.work_limit_for_key(key)
        }) else {
            return;
        };
        let retained = self.retained_roots.remove(index);
        if self.cancelled()
            || !aliases_current(&retained.candidates.aliases)
            || retained
                .guards
                .iter()
                .any(|(file, state)| self.input_file(file) != *state)
        {
            return;
        }
        self.effective.insert(key.to_owned(), retained.model);
        self.spliced.insert(key.to_owned(), retained.source);
        if let Some(expansion) = retained.expansion {
            self.expand.insert(key.to_owned(), expansion);
        }
        self.records.insert(key.to_owned(), retained.records);
        if let Some(companions) = retained.companions {
            self.companions.insert(key.to_owned(), companions);
        }
        self.input_snapshots.insert(key.to_owned(), retained.guards);
        self.dependency_candidates
            .insert(key.to_owned(), retained.candidates);
        self.include_owners.insert(key.to_owned(), retained.owners);
    }
    pub(crate) fn source_document(
        &self,
        root: &str,
        normalized_file: &str,
    ) -> Option<SourceDocument> {
        let key = self.document_key(root);
        self.source_document_at(&key, normalized_file)
    }

    pub(crate) fn source_document_at(
        &self,
        key: &str,
        normalized_file: &str,
    ) -> Option<SourceDocument> {
        let source = self.spliced.get(key);
        Some(SourceDocument {
            doc: Arc::clone(self.docs.get(normalized_file)?),
            work_limit: self.work_limit_for_key(key),
            cancellation: self.cancellation.clone(),
            file: normalized_file.to_owned(),
            availability_index: source
                .map(|source| Arc::clone(&source.availability_index))
                .unwrap_or_default(),
            complete: source.is_some_and(|source| source.macro_complete),
        })
    }

    pub fn root_analysis_configuration(&self, root: &str) -> Arc<AnalysisConfiguration> {
        // A workspace status request asks once for every selected root. No
        // path (including a freshly retargeted alias) can match an empty map.
        if self.root_analyses.is_empty() {
            return Arc::default();
        }
        let key = self.document_key(root);
        self.root_analyses
            .get(&key)
            .map(|analysis| Arc::new(analysis.choices.clone()))
            .unwrap_or_default()
    }

    /// Last accepted target names, in configuration order, without executing stale inputs.
    pub fn root_analysis_override_names(&self, root: &str) -> Vec<Option<String>> {
        let key = self.document_key(root);
        self.root_analyses
            .get(&key)
            .map(|analysis| {
                analysis
                    .overrides
                    .iter()
                    .map(|operation| operation.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Last accepted branch labels, without scanning or executing current source.
    pub(crate) fn root_analysis_override_branch_labels(&self, root: &str) -> Vec<Option<String>> {
        let key = self.document_key(root);
        self.root_analyses
            .get(&key)
            .map(|analysis| {
                analysis
                    .overrides
                    .iter()
                    .map(|operation| operation.branch_label.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn checked_analysis(
        &mut self,
        key: &str,
    ) -> Result<Option<Arc<ResolvedAnalysis>>, ConfigurationError> {
        let Some(analysis) = self.root_analyses.get(key).cloned() else {
            return Ok(None);
        };
        let mut budget = self.macro_budget(key);
        for selected in &analysis.overrides {
            let target = selected.operation.target();
            // Root choices outlive the bounded document cache. Reacquire only
            // a missing explicit target, using the same source policy and
            // limits as the original acquisition; a changed digest stays stale.
            if !self.docs.contains_key(&selected.file) {
                self.source_for_key(&selected.file, &mut budget)
                    .map_err(expression_error)?;
            }
            let doc = self.docs.get(&selected.file).ok_or_else(|| {
                ConfigurationError::new(
                    "ANALYSIS_TARGET_MISSING",
                    "The override's source file is no longer available.",
                )
                .at(target)
            })?;
            let source = doc.macro_source(&mut budget).map_err(expression_error)?;
            if source.source_revision != target.source_revision {
                return Err(ConfigurationError::new("ANALYSIS_TARGET_STALE","The override's source changed. Select the written directive again or reset the analysis configuration.").at(target));
            }
        }
        Ok(Some(analysis))
    }

    pub fn analysis_selection(&mut self, root: &str) -> AnalysisSelectionState {
        let key = self.document_key(root);
        self.analysis_selection_at(&key)
    }

    fn analysis_selection_at(&mut self, key: &str) -> AnalysisSelectionState {
        let selection = self
            .root_analyses
            .get(key)
            .map(|analysis| analysis.selection.clone())
            .unwrap_or_else(source_selection);
        match self.checked_analysis(key) {
            Ok(_) => AnalysisSelectionState::Selected(selection),
            Err(cause) => AnalysisSelectionState::Stale { selection, cause },
        }
    }

    pub fn set_root_analysis_configuration(
        &mut self,
        root: &str,
        choices: AnalysisConfiguration,
    ) -> Result<AnalysisSelection, ConfigurationError> {
        self.set_root_analysis_configuration_with_paths(root, choices, None)
    }

    /// Validate choices once, then commit them and optional root include paths
    /// together. A refused change preserves both accepted inputs.
    pub fn set_root_analysis_configuration_with_paths(
        &mut self,
        root: &str,
        choices: AnalysisConfiguration,
        paths: Option<Vec<PathBuf>>,
    ) -> Result<AnalysisSelection, ConfigurationError> {
        let key = self.ensure_loaded(root).ok_or_else(|| {
            ConfigurationError::new("ROOT_NOT_FOUND", "The model root is unavailable.")
        })?;
        let mut budget = self.macro_budget(&key);
        if let Some(paths) = &paths {
            charge(
                &mut budget,
                paths.iter().fold(1usize, |bytes, path| {
                    bytes
                        .saturating_add(path.as_os_str().len())
                        .saturating_add(1)
                }),
            )?;
        }
        let paths = paths.map(|paths| append_unique(&[], &paths));
        let paths_changed = paths
            .as_ref()
            .is_some_and(|paths| self.root_search_paths.get(&key) != Some(paths));
        if let Some(current) = self
            .root_analyses
            .get(&key)
            .filter(|current| current.choices == choices && !paths_changed)
            .cloned()
        {
            self.checked_analysis(&key)?;
            return Ok(current.selection.clone());
        }
        // Reapplying the default selection cannot displace an unnamed source
        // analysis. It still goes through the ordinary validation and budget.
        let previous_result =
            if !paths_changed && choices.is_source() && !self.root_analyses.contains_key(&key) {
                None
            } else {
                self.retain_root_result(&key)
            };
        charge(&mut budget, 1)?;
        let initial = choices.validate_initial(&mut budget)?;
        let mut overrides = Vec::new();
        let mut by_file: HashMap<String, HashMap<Span, usize>> = HashMap::new();
        for operation in &choices.overrides {
            let target = operation.target();
            let file = match &target.file {
                None if self.unnamed_roots.contains(&key) => key.clone(),
                Some(file) if !self.unnamed_roots.contains(&key) => {
                    self.include_key(&uri_to_path(file))
                }
                _ => {
                    return Err(ConfigurationError::new(
                        "ANALYSIS_TARGET_MISSING",
                        "The target file identity does not match this named or unnamed source.",
                    )
                    .at(target));
                }
            };
            self.source_for_inspection(&key, &file, &mut budget)?
                .0
                .ok_or_else(|| {
                    ConfigurationError::new(
                        "ANALYSIS_TARGET_MISSING",
                        "The override source file is unavailable under this source policy.",
                    )
                    .at(target)
                })?;
            let source = self
                .docs
                .get(&file)
                .expect("acquired target")
                .macro_source(&mut budget)
                .map_err(expression_error)?;
            let mut selected = resolve_override(operation, file.clone(), &source, &mut budget)?;
            // Presentation borrows a valid index; it never starts a source scan.
            selected.source_line = self.docs.get(&file).and_then(|doc| {
                doc.source_index.get().map(|index| {
                    index
                        .position(&doc.source, selected.directive_span.start)
                        .line
                        + 1
                })
            });
            if by_file
                .entry(file)
                .or_default()
                .insert(selected.directive_span, overrides.len())
                .is_some()
            {
                return Err(ConfigurationError::new(
                    "ANALYSIS_TARGET_CONFLICT",
                    "More than one override selects the same written directive.",
                )
                .at(target));
            }
            overrides.push(selected);
        }
        // All target reads and expression checks complete before selection changes.
        charge(&mut budget, 1)?;
        let selection = AnalysisSelection {
            configuration_id: choices.configuration_id(),
            name: choices.name.clone(),
            preview: choices.is_preview(),
            invocation_scope: if choices.equation_selection.is_some() {
                "explicit_macro_and_equation_inputs"
            } else {
                "explicit_macro_inputs"
            },
        };
        let previous = self
            .root_analyses
            .get(&key)
            .map(|analysis| analysis.selection.configuration_id.as_str());
        let unchanged = !paths_changed
            && (previous == Some(selection.configuration_id.as_str())
                || previous.is_none() && choices.is_source());
        if let Some(paths) = paths {
            self.root_search_paths.insert(key.clone(), paths);
            if !self.overlay_only && is_virtual_uri(root) {
                self.virtual_roots.insert(key.clone());
            }
        }
        if choices.is_source() && choices.name.is_none() {
            self.root_analyses.remove(&key);
        } else {
            self.root_analyses.insert(
                key.clone(),
                Arc::new(ResolvedAnalysis {
                    choices,
                    selection: selection.clone(),
                    initial,
                    overrides,
                    by_file: by_file
                        .into_iter()
                        .map(|(file, sites)| (file, Arc::new(sites)))
                        .collect(),
                }),
            );
        }
        if !unchanged {
            self.invalidate_root(&key);
            self.restore_root_result(&key, &selection.configuration_id);
            if let Some(previous) = previous_result {
                self.retained_roots.retain(|entry| {
                    entry.root != key || entry.configuration_id != previous.configuration_id
                });
                while self.retained_roots.len() >= 2
                    || self
                        .retained_roots
                        .iter()
                        .map(|entry| entry.retained_bytes)
                        .sum::<usize>()
                        .saturating_add(previous.retained_bytes)
                        > 16 * 1024 * 1024
                {
                    if self.retained_roots.is_empty() {
                        break;
                    }
                    self.retained_roots.remove(0);
                }
                self.retained_roots.push(previous);
            }
        } else {
            self.refresh_model_analysis_label(&key);
        }
        Ok(selection)
    }

    // A display-name change does not invalidate parser facts. The replacement
    // snapshot leaves previous Arc<Model> captures unchanged.
    fn refresh_model_analysis_label(&mut self, key: &str) {
        let Some(model) = self.effective.get(key) else {
            return;
        };
        let desired = self.root_analyses.get(key);
        let selection = desired.map(|analysis| &analysis.selection);
        if selection == Some(model.analysis_selection())
            || selection.is_none() && model.analysis_context.is_none()
        {
            return;
        }
        let context = desired.map(|analysis| {
            Arc::new(MacroExecutionInputs {
                analysis: Arc::clone(analysis),
                sites: model
                    .analysis_context
                    .as_ref()
                    .map(|context| Arc::clone(&context.sites))
                    .unwrap_or_default(),
            })
        });
        Arc::make_mut(self.effective.get_mut(key).expect("captured model")).analysis_context =
            context;
    }

    pub fn analysis_metadata(
        &mut self,
        root: &str,
    ) -> Result<Arc<AnalysisMetadata>, ConfigurationError> {
        let key = self.ensure_loaded(root).ok_or_else(|| {
            ConfigurationError::new("ROOT_NOT_FOUND", "The model root is unavailable.")
        })?;
        // Refresh closed inputs before capturing receipts or completeness.
        // Otherwise a newly rebuilt revision can label an old execution trace.
        let revision = self.input_revision(root).ok_or_else(|| {
            self.checked_analysis(&key).err().unwrap_or_else(|| {
                ConfigurationError::new("ROOT_NOT_FOUND", "The model inputs are unavailable.")
            })
        })?;
        let analysis = self.checked_analysis(&key)?;
        let complete = self
            .get_effective_model(root)
            .map(|model| {
                model.macro_incomplete_span.is_none()
                    && crate::engine::workspace::model_map::parser_complete(model)
            })
            .unwrap_or(false);
        let source = self.spliced_source(&key);
        let configuration = analysis
            .as_ref()
            .map(|analysis| analysis.choices.clone())
            .unwrap_or_default();
        let selection = analysis
            .as_ref()
            .map(|analysis| analysis.selection.clone())
            .unwrap_or_else(source_selection);
        let overrides = configuration
            .overrides
            .iter()
            .enumerate()
            .map(|(index, operation)| {
                let count = source.applications.get(index).copied().unwrap_or(0);
                let failure = source.application_failures.get(&index);
                let application = if count > 0 {
                    OverrideApplication::Applied
                } else if source.macro_complete {
                    OverrideApplication::NotReached
                } else {
                    OverrideApplication::Unknown
                };
                let cause = failure.cloned().or_else(|| match application {
                    OverrideApplication::NotReached => None,
                    OverrideApplication::Unknown => {
                        Some("Macro expansion stopped before application could be checked.".into())
                    }
                    _ if !source.macro_complete => Some(
                        "Applied in the reached prefix; later applications are unknown.".into(),
                    ),
                    _ => None,
                });
                let name = analysis
                    .as_ref()
                    .and_then(|analysis| analysis.overrides.get(index))
                    .and_then(|resolved| resolved.name.clone());
                let branch_label = analysis
                    .as_ref()
                    .and_then(|analysis| analysis.overrides.get(index))
                    .and_then(|resolved| resolved.branch_label.clone());
                OverrideReceipt {
                    operation: operation.clone(),
                    name,
                    branch_label,
                    source_line: analysis
                        .as_ref()
                        .and_then(|analysis| analysis.overrides.get(index))
                        .and_then(|resolved| resolved.source_line),
                    application,
                    known_execution_count: count,
                    execution_count: source.macro_complete.then_some(count),
                    cause,
                }
            })
            .collect();
        Ok(Arc::new(AnalysisMetadata {
            selection,
            configuration,
            revision,
            macro_complete: source.macro_complete,
            model_complete: complete,
            overrides,
        }))
    }
    /// Isolated editor snapshot that preserves this root's include settings.
    pub(crate) fn snapshot_with_root_settings(&self, uri: &str) -> Self {
        self.isolated_root(uri, None, None)
    }

    /// A proposal can describe a shared file as the root. Preserve the other
    /// checked sources so their include walks still see the proposed bytes.
    /// These extra disk documents have no independent proof for later reads
    /// and must never be imported into the reusable request snapshot.
    pub(crate) fn snapshot_for_proposal<'a>(
        &self,
        owner: &str,
        checked: impl IntoIterator<Item = &'a String>,
    ) -> Self {
        let mut snapshot = self.snapshot_with_root_settings(owner);
        if !self.overlay_only
            && self
                .diagnostic_roots
                .as_ref()
                .is_some_and(|roots| roots.len() > 1)
        {
            for key in checked {
                if !snapshot.docs.contains_key(key)
                    && let Some(doc) = self.docs.get(key)
                {
                    snapshot.docs.insert(key.clone(), Arc::clone(doc));
                }
            }
        }
        snapshot
    }

    /// Owned editor snapshot. Parsed overlays and joined source are immutable
    /// and shared; disk IO and root analysis happen on the receiving worker.
    pub(crate) fn snapshot_for_root(&self, uri: &str, search_paths: Vec<PathBuf>) -> Self {
        self.isolated_root(uri, Some(search_paths), None)
    }

    pub(crate) fn snapshot_for_root_with_limit(
        &self,
        uri: &str,
        search_paths: Vec<PathBuf>,
        work_limit: MacroWorkLimit,
    ) -> Self {
        self.isolated_root(uri, Some(search_paths), Some(work_limit))
    }

    fn isolated_root(
        &self,
        uri: &str,
        paths: Option<Vec<PathBuf>>,
        limit: Option<MacroWorkLimit>,
    ) -> Self {
        let key = self.document_key(uri);
        #[cfg(test)]
        ROOT_SNAPSHOTS.with(|count| count.set(count.get() + 1));
        let prior_paths = self.root_paths(&key);
        let prior_limit = self.work_limit_for_key(&key);
        let search_paths = paths.unwrap_or_else(|| prior_paths.to_vec());
        let work_limit = limit.unwrap_or(prior_limit);
        let reuse_joined = prior_paths == search_paths.as_slice() && prior_limit == work_limit;
        let candidates = self.input_snapshots.get(&key);
        let selected_targets = self
            .root_analyses
            .get(&key)
            .map(|analysis| &analysis.by_file);
        let mut snapshot = Self::new();
        snapshot.default_macro_work_limit = self.default_macro_work_limit;
        snapshot.root_macro_work_limits = self.root_macro_work_limits.clone();
        snapshot.root_analyses = self.root_analyses.clone();
        snapshot.overlay_only = self.overlay_only;
        snapshot.diagnostic_roots = self.diagnostic_roots.clone();
        snapshot.virtual_roots = self.virtual_roots.clone();
        snapshot.unnamed_roots = self.unnamed_roots.clone();
        snapshot.cancellation = self.cancellation.clone();
        snapshot.source_limits = self.source_limits;
        snapshot.comparison_reuse = self.comparison_reuse.clone();
        snapshot.source_declarations = self.source_declarations.clone();
        snapshot.docs = if self.overlay_only && self.docs.values().all(|doc| doc.overlay) {
            self.docs.clone()
        } else {
            Documents(Arc::new(
                self.docs
                    .iter()
                    .filter(|(path, doc)| {
                        doc.overlay
                            || path.as_str() == key
                            || candidates.is_some_and(|files| files.contains_key(*path))
                            || selected_targets.is_some_and(|files| files.contains_key(*path))
                    })
                    .map(|(path, doc)| (path.clone(), Arc::clone(doc)))
                    .collect(),
            ))
        };
        if let Some(inputs) = candidates {
            snapshot.input_snapshots.insert(key.clone(), inputs.clone());
        }
        if let Some(candidates) = self.dependency_candidates.get(&key) {
            snapshot
                .dependency_candidates
                .insert(key.clone(), candidates.clone());
        }
        snapshot.set_paths_at(uri, &key, &search_paths);
        snapshot.search_paths = search_paths;
        snapshot.set_limit_at(&key, work_limit);
        // Only import work after the new scope and allowance are fixed.
        let reuse_parser_cache = reuse_joined
            && self.effective.get(&key).is_some_and(|model| {
                model.analysis_selection().configuration_id
                    == analysis_configuration_id(&self.root_analyses, &key)
            });
        if reuse_parser_cache {
            if let Some(source) = self.spliced.get(&key) {
                snapshot.spliced.insert(key.clone(), Arc::clone(source));
            }
            if let Some(model) = self.effective.get(&key) {
                snapshot.effective.insert(key.clone(), model.clone());
            }
            if let Some(report) = self.expand.get(&key) {
                snapshot.expand.insert(key.clone(), report.clone());
            }
            // Copy resolution only with the selected root's guard set.
            // input_revision rechecks all missing and resolved candidates
            // and discards these records on any change of target or bytes.
            if candidates.is_some()
                && let Some(companions) = self.companions.get(&key)
            {
                snapshot
                    .companions
                    .insert(key.clone(), Arc::clone(companions));
            }
            if let Some(records) = self.records.get(&key) {
                if let Some(owners) = self.include_owners.get(&key) {
                    snapshot.include_owners.insert(key.clone(), owners.clone());
                }
                snapshot.records.insert(key, records.clone());
            }
        }
        snapshot
    }

    /// Bound heavyweight editor caches without dropping input provenance.
    /// Open overlay documents are always retained.
    pub(crate) fn retain_analysis_roots(&mut self, roots: &HashSet<String>) {
        if self
            .macro_trace
            .as_ref()
            .is_some_and(|pending| !roots.contains(&pending.root))
        {
            self.macro_trace = None;
        }
        self.effective.retain(|root, _| roots.contains(root));
        self.spliced.retain(|root, _| roots.contains(root));
        self.expand.retain(|root, _| roots.contains(root));
        self.records.retain(|root, _| roots.contains(root));
        self.companions.retain(|root, _| roots.contains(root));
        let mut files = HashSet::<&String>::new();
        for root in roots {
            if let Some(inputs) = self.input_snapshots.get(root) {
                files.extend(inputs.keys());
            }
            if let Some(analysis) = self.root_analyses.get(root) {
                files.extend(analysis.by_file.keys());
            }
        }
        self.docs
            .retain(|key, doc| doc.overlay || roots.contains(key) || files.contains(key));
        self.input_snapshots.retain(|root, _| roots.contains(root));
        // These lightweight maps preserve owner/dependency provenance after
        // model and full-byte snapshots are evicted.
        self.root_search_paths
            .retain(|root, _| roots.contains(root));
        self.root_macro_work_limits.retain(|root, _| {
            roots.contains(root) || self.docs.get(root).is_some_and(|doc| doc.overlay)
        });
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_cancellation(&mut self, cancellation: Arc<AtomicBool>) {
        self.cancellation = Some(cancellation);
    }

    #[cfg(feature = "mcp-reuse")]
    pub(crate) fn clear_request_cancellation(&mut self) {
        self.cancellation = None;
    }

    pub(crate) fn cancellation(&self) -> Option<Arc<AtomicBool>> {
        self.cancellation.clone()
    }

    pub(crate) fn check_cancelled(&self) -> Result<(), crate::engine::control::Cancelled> {
        if self.cancelled() {
            Err(crate::engine::control::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Unnamed supplied text has no identity for file-location checks.
    pub(crate) fn set_unnamed_root(&mut self, root: &str) {
        self.virtual_roots.insert(root.to_owned());
        self.unnamed_roots.insert(root.to_owned());
    }

    /// Bounds apply before root reads, include reads and candidate capture.
    pub(crate) fn set_source_limits(
        &mut self,
        file_bytes: usize,
        total_bytes: usize,
        files: usize,
    ) {
        self.invalidate_read(None);
        self.source_limits = Some((file_bytes, total_bytes, files));
    }

    pub(crate) fn acquisition_limit(&self) -> Option<&'static str> {
        self.acquisition_limit
    }

    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Overlay workspace. Include lookup does not read file bodies from disk.
    ///
    /// Keys are stored as given. This path does not canonicalize, lowercase,
    /// or change the supplied key. Lookup resolves slash, `.` and `..` aliases.
    pub(crate) fn overlay_documents(files: &BTreeMap<String, String>) -> Self {
        Self::overlay_documents_with_control(files, None)
    }

    pub(crate) fn overlay_documents_with_control(
        files: &BTreeMap<String, String>,
        cancellation: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self::overlay_documents_with_work_limit(files, cancellation, MacroWorkLimit::default())
    }

    pub(crate) fn overlay_documents_with_work_limit(
        files: impl IntoIterator<Item = (impl AsRef<str>, impl Into<String>)>,
        cancellation: Option<Arc<AtomicBool>>,
        work_limit: MacroWorkLimit,
    ) -> Self {
        let mut ws = Self {
            overlay_only: true,
            cancellation,
            default_macro_work_limit: work_limit,
            ..Self::default()
        };
        for (name, content) in files {
            if ws.cancelled() {
                break;
            }
            ws.insert_overlay(name.as_ref(), content.into());
        }
        ws
    }

    /// Another root of the same supplied batch starts without any execution
    /// settings or lookup results from its sibling.
    pub(crate) fn supplied_batch_workspace(&self) -> Self {
        debug_assert!(self.overlay_only && self.snapshot_lookup.is_none());
        debug_assert!(self.docs.values().all(|doc| doc.overlay));
        Self {
            docs: self.docs.clone(),
            default_macro_work_limit: self.default_macro_work_limit,
            overlay_only: true,
            ..Self::default()
        }
    }

    /// Fixed tree lookup. Neither include candidates nor text use disk fallback.
    pub(crate) fn snapshot_documents_with_limit(
        input: &crate::engine::comparison::compare_snapshots::GitSnapshotInput,
        manifest: Arc<
            BTreeMap<String, crate::engine::comparison::compare_snapshots::ManifestEntry>,
        >,
        work_limit: MacroWorkLimit,
    ) -> Self {
        let mut workspace = Self {
            overlay_only: true,
            default_macro_work_limit: work_limit,
            search_paths: input.search_paths.iter().map(PathBuf::from).collect(),
            snapshot_lookup: Some(
                crate::engine::comparison::compare_snapshots::SnapshotLookup {
                    repository_path: tower_lsp::lsp_types::Url::parse(&input.repository_uri)
                        .ok()
                        .map(|uri| {
                            if uri.scheme() == "file" {
                                uri_to_path(&input.repository_uri)
                                    .to_string_lossy()
                                    .replace('\\', "/")
                            } else {
                                uri_to_path(&format!("file://{}", uri.path()))
                                    .to_string_lossy()
                                    .replace('\\', "/")
                            }
                        })
                        .unwrap_or_else(|| input.repository_uri.replace('\\', "/")),
                    manifest,
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        use crate::engine::comparison::compare_snapshots::{SnapshotFailure, SourceFact};
        for (key, fact) in &input.sources {
            match fact {
                // MacroSource owns normalization and source-offset transport.
                // The overlay retains the original bytes for input guards.
                SourceFact::Text { text } => workspace.insert_overlay(key, text.clone()),
                SourceFact::Failure { code, message } => {
                    workspace
                        .snapshot_lookup
                        .as_mut()
                        .expect("historical lookup")
                        .failures
                        .insert(
                            key.clone(),
                            SnapshotFailure::new(code, message, Some(key.clone())),
                        );
                }
            }
        }
        workspace
    }

    pub(crate) fn snapshot_sources(&self, root: &str) -> BTreeMap<String, String> {
        self.snapshot_texts(root)
            .map(|(key, text)| {
                (
                    key,
                    crate::engine::language::parser::normalize_newlines(text),
                )
            })
            .collect()
    }

    /// Written sources before line-ending normalization, in resolver order.
    pub(crate) fn snapshot_texts(
        &self,
        root: &str,
    ) -> impl Iterator<Item = (String, &Arc<String>)> {
        let key = self.document_key(root);
        std::iter::once(key.clone())
            .chain(self.records.get(&key).into_iter().flat_map(|records| {
                records
                    .resolved
                    .iter()
                    .map(|record| self.include_key(&record.path))
            }))
            .filter_map(|key| self.docs.get(&key).map(|doc| (key, &doc.source)))
    }

    pub(crate) fn has_snapshot_source(&self, root: &str, file: &str) -> bool {
        if !self.docs.contains_key(file) {
            return false;
        }
        let key = self.document_key(root);
        key == file
            || self.records.get(&key).is_some_and(|records| {
                records
                    .resolved
                    .iter()
                    .any(|record| self.include_key(&record.path) == file)
            })
    }

    pub(crate) fn snapshot_search_paths(&self, root: &str) -> Vec<String> {
        let key = self.document_key(root);
        self.root_paths(&key)
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    fn overlay_generation(&self, key: &str, source: &str) -> u64 {
        self.docs
            .get(key)
            .filter(|doc| doc.source.as_str() == source)
            .map(|doc| doc.input_generation)
            .unwrap_or_else(|| INPUT_GENERATION.fetch_add(1, Ordering::Relaxed))
    }

    /// Store one overlay under `key` exactly. No disk and no path folding.
    fn insert_overlay(&mut self, key: &str, source: String) {
        self.invalidate_read(None);
        let input_generation = self.overlay_generation(key, &source);
        self.docs.insert(
            key.to_string(),
            Arc::new(Doc::new(
                Arc::new(source),
                self.work_limit_for_key(key),
                Some(input_generation),
            )),
        );
        self.effective.clear();
        self.spliced.clear();
        self.macro_trace = None;
        self.expand.clear();
        self.records.clear();
        self.companions.clear();
    }

    pub fn with_search_paths(search_paths: Vec<PathBuf>) -> Self {
        Self {
            search_paths,
            ..Self::default()
        }
    }

    /// In-memory overlay. Beats disk for this key.
    pub fn update_document(&mut self, uri: &str, source: impl Into<String>) {
        let key = self.document_key(uri);
        self.update_document_at(key, source.into(), false);
    }

    pub(crate) fn update_document_at(&mut self, key: String, source: String, keep_for_undo: bool) {
        if self
            .docs
            .get(&key)
            .is_some_and(|doc| doc.overlay && *doc.source == source)
        {
            return;
        }
        let input_generation = self.overlay_generation(&key, &source);
        let mut source = Arc::new(source);
        let work_limit = self.work_limit_for_key(&key);
        let old = self
            .docs
            .get(&key)
            .filter(|doc| doc.overlay && doc.work_limit == work_limit)
            .and_then(|doc| doc.model.get());
        let mut restored_check = None;
        let restored = match self
            .previous_edit
            .take()
            .filter(|(file, _)| keep_for_undo && *file == key)
        {
            Some((_, PreviousEdit::Syntax(model)))
                if model.macro_work_limit == work_limit
                    && model
                        .macro_source
                        .as_ref()
                        .is_some_and(|raw| raw.original == source) =>
            {
                Some(model)
            }
            Some((_, PreviousEdit::Checks(check)))
                if check.limit == work_limit && check.source.original == source =>
            {
                source = Arc::clone(&check.source.original);
                restored_check = Some(check);
                None
            }
            _ => None,
        };
        let previous = old.filter(|_| restored.is_none()).and_then(|model| {
            crate::engine::language::parser::ReusableBody::candidate(model, &source)
        });
        if keep_for_undo
            && let Some(model) = old
            && model.parse_completed
            && !model.macro_incomplete()
            && model.source.len() <= 256 * 1024
            && model.expanded_tokens.capacity() <= 65536
            && let Some(raw) = model.macro_source.as_ref().filter(|raw| raw.is_plain())
        {
            let undo = match &previous {
                None => Some(PreviousEdit::Syntax(Arc::clone(model))),
                Some(body) if body.changes_value() => {
                    Some(PreviousEdit::Checks(Box::new(PreviousChecks {
                        source: Arc::clone(raw),
                        limit: work_limit,
                        positions: model.local_diagnostics.completed().unwrap_or_default(),
                        callbacks: model.callbacks.completed().unwrap_or_default(),
                        sites: model.companion_sites.completed().unwrap_or_default(),
                    })))
                }
                _ => None,
            };
            self.previous_edit = undo.map(|undo| (key.clone(), undo));
        }
        let mut doc = Doc::new(source, work_limit, Some(input_generation));
        if let Some(model) = restored {
            if let Some(raw) = &model.macro_source {
                doc.source_index = Arc::clone(&raw.lines);
            }
            doc.model = OnceLock::from(model);
        }
        if let Some(check) = &restored_check {
            doc.source_index = Arc::clone(&check.source.lines);
            doc.macro_source = Mutex::new(Some(Arc::clone(&check.source)));
        }
        doc.previous = Mutex::new(previous.map(|syntax| {
            // Keep only the preceding bounded, plain coefficient edit.
            // Never delay a change for a busy source presentation request.
            let written = if syntax.changes_value() {
                self.docs.get(&key).and_then(|doc| {
                    let rows = doc.source_inventory.try_lock().ok()?;
                    rows.iter()
                        .find(|(limit, _)| *limit == work_limit)
                        .map(|(_, inventory)| Arc::clone(inventory))
                })
            } else {
                None
            };
            PreviousBody {
                syntax,
                written,
                restored: restored_check,
            }
        }));
        self.docs.insert(key.clone(), Arc::new(doc));
        self.invalidate_document_input(&key);
    }

    fn invalidate_document_input(&mut self, key: &str) {
        if self
            .macro_trace
            .as_ref()
            .is_some_and(|pending| pending.root == key)
        {
            self.macro_trace = None;
        }
        // A complete input snapshot proves which other roots can use this
        // file. Unproven roots keep conservative invalidation.
        let roots: HashSet<_> = self
            .effective
            .keys()
            .chain(self.spliced.keys())
            .chain(self.expand.keys())
            .chain(self.records.keys())
            .chain(self.companions.keys())
            .cloned()
            .collect();
        for root in roots {
            if root == key
                || self
                    .input_snapshots
                    .get(&root)
                    .is_none_or(|inputs| inputs.contains_key(key))
            {
                self.invalidate_root(&root);
            }
        }
    }

    /// Drop this document so a later load can read disk again.
    ///
    /// Invalidates roots that used this input, including missing-file lookups.
    /// Roots without a proven input snapshot remain conservative.
    pub fn remove_document(&mut self, uri: &str) {
        self.discard_document(uri, false);
    }

    /// Invalidate a disk input. An open editor buffer still owns its source,
    /// and the existing input guards still check its disk identity.
    pub(crate) fn invalidate_disk_document(&mut self, uri: &str) {
        self.discard_document(uri, true);
    }

    fn discard_document(&mut self, uri: &str, keep_overlay: bool) {
        let key = self.document_key(uri);
        if keep_overlay && self.docs.get(&key).is_some_and(|doc| doc.overlay) {
            return;
        }
        self.remove_document_at(&key);
    }

    /// Drop the actual overlay, even if its original URI now points elsewhere.
    pub(crate) fn remove_document_at(&mut self, key: &str) {
        self.docs.remove(key);
        self.previous_edit.take_if(|(file, _)| file == key);
        self.invalidate_document_input(key);
    }

    /// Read `path` from disk (utf-8, then latin-1) unless an overlay exists.
    pub fn load_from_disk(&mut self, path: &Path) -> Option<&Model> {
        let key = path_key(path);
        if self.docs.get(&key).is_some_and(|d| d.overlay) {
            return self
                .docs
                .get(&key)
                .and_then(|d| d.model(self.cancellation.clone()).map(Arc::as_ref));
        }
        if self.overlay_only {
            return None;
        }
        let source = if let Some((file_limit, total_limit, file_count)) = self.source_limits {
            let metadata = std::fs::metadata(path).ok()?;
            let used: usize = self.docs.values().map(|doc| doc.source.len()).sum();
            if metadata.len() > file_limit as u64
                || metadata.len() > total_limit.saturating_sub(used) as u64
                || self.docs.len() >= file_count
            {
                self.acquisition_limit =
                    Some("Source acquisition limit reached before reading a model file");
                return None;
            }
            let file = std::fs::File::open(path).ok()?;
            let mut bytes = Vec::new();
            file.take(file_limit as u64 + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() > file_limit {
                self.acquisition_limit = Some("Source file byte limit reached");
                return None;
            }
            let source = String::from_utf8(bytes)
                .unwrap_or_else(|error| error.into_bytes().into_iter().map(char::from).collect());
            if source.len() > file_limit || source.len() > total_limit.saturating_sub(used) {
                self.acquisition_limit = Some("Decoded source byte limit reached");
                return None;
            }
            source
        } else {
            read_text(path)?
        };
        if self.cancelled() {
            return None;
        }
        let mut trace = None;
        let model = crate::engine::language::parser::parse_configured_capturing(
            &source,
            &[],
            &[],
            &mut self.macro_budget(&key),
            None,
            crate::engine::language::parser::ParseReuse {
                keep_model_names: true,
                ..Default::default()
            },
            Some(&mut trace),
        );
        let pending = trace.and_then(|trace| PendingMacroTrace::original(&key, &model, trace));
        self.docs.insert(
            key.clone(),
            Arc::new(Doc {
                source_index: model
                    .macro_source
                    .as_ref()
                    .map(|raw| Arc::clone(&raw.lines))
                    .unwrap_or_default(),
                model: OnceLock::from(crate::engine::analysis::snapshot(model)),
                ..Doc::new(Arc::new(source), self.work_limit_for_key(&key), None)
            }),
        );
        self.invalidate_document_input(&key);
        if pending.is_some() {
            self.macro_trace = pending;
        }
        self.docs
            .get(&key)
            .and_then(|d| d.model(self.cancellation.clone()).map(Arc::as_ref))
    }

    pub fn add_search_path(&mut self, path: PathBuf) {
        self.invalidate_read(None);
        if !self.search_paths.iter().any(|p| p == &path) {
            self.search_paths.push(path);
        }
        self.effective.clear();
        self.spliced.clear();
        self.macro_trace = None;
        self.expand.clear();
        self.records.clear();
        self.companions.clear();
    }

    /// Set one root's paths without changing any other root or the CLI/MCP defaults.
    pub fn set_root_search_paths(&mut self, uri: &str, paths: Vec<PathBuf>) {
        let key = self.document_key(uri);
        self.set_paths_at(uri, &key, &paths);
    }

    /// Settings and an edit must apply to the same observed file identity.
    pub(crate) fn configure_editor_root(
        &mut self,
        uri: &str,
        key: &str,
        paths: &[PathBuf],
        limit: MacroWorkLimit,
    ) {
        self.set_paths_at(uri, key, paths);
        self.set_limit_at(key, limit);
    }

    fn set_paths_at(&mut self, uri: &str, key: &str, paths: &[PathBuf]) {
        if !self.overlay_only && is_virtual_uri(uri) {
            self.virtual_roots.insert(key.to_owned());
        }
        let paths = append_unique(&[], paths);
        if self.root_search_paths.get(key) == Some(&paths) {
            return;
        }
        self.root_search_paths.insert(key.to_owned(), paths);
        self.invalidate_root(key);
    }

    fn invalidate_root(&mut self, key: &str) {
        self.invalidate_read(Some(key));
        self.effective.remove(key);
        self.spliced.remove(key);
        if self
            .macro_trace
            .as_ref()
            .is_some_and(|pending| pending.root == key)
        {
            self.macro_trace = None;
        }
        self.expand.remove(key);
        self.records.remove(key);
        self.companions.remove(key);
    }

    pub(crate) fn root_may_use_at(&self, root: &str, changed: &str) -> bool {
        root == changed
            || self
                .input_snapshots
                .get(root)
                .is_none_or(|inputs| inputs.contains_key(changed))
    }

    pub(crate) fn has_single_root_segment_at(&self, key: &str) -> bool {
        self.spliced
            .get(key)
            .is_some_and(|source| source.is_root_segment(key))
    }

    pub(crate) fn has_joined_source_at(&self, root: &str) -> bool {
        self.spliced.contains_key(root)
    }

    pub(crate) fn known_include_files(&self, root: &str) -> HashSet<String> {
        self.include_owners
            .get(&self.document_key(root))
            .cloned()
            .unwrap_or_default()
    }

    /// Import a completed editor snapshot after its caller validated current
    /// overlay versions and settings. Disk guards were checked by the worker.
    pub(crate) fn adopt_root_analysis(&mut self, root: &str, mut source: Self) {
        let key = self.document_key(root);
        self.invalidate_read(Some(&key));
        let files: HashSet<_> = source
            .input_snapshots
            .get(&key)
            .into_iter()
            .flat_map(|inputs| inputs.keys().cloned())
            .collect();
        for file in files {
            if let Some(doc) = source.docs.remove(&file) {
                if self.docs.get(&file).is_some_and(|current| current.overlay) {
                    continue;
                }
                let work_limit = self.work_limit_for_key(&file);
                let doc = if doc.work_limit == work_limit {
                    doc
                } else {
                    Arc::new(doc.with_work_limit(work_limit))
                };
                self.docs.insert(file, doc);
            }
        }
        let adopt_parser_cache = analysis_configuration_id(&source.root_analyses, &key)
            == analysis_configuration_id(&self.root_analyses, &key);
        macro_rules! adopt {
            ($($field:ident),+ $(,)?) => { $(
                if let Some(value) = source.$field.remove(&key) {
                    self.$field.insert(key.clone(), value);
                }
            )+ };
        }
        if adopt_parser_cache {
            // A changed dependency can replace the joined source without
            // producing preview rows. Never keep the former root's map.
            if let Some(spliced) = source.spliced.get(&key)
                && !self
                    .spliced
                    .get(&key)
                    .is_some_and(|old| Arc::ptr_eq(old, spliced))
            {
                self.expand.remove(&key);
            }
            if let Some(trace) = source.macro_trace.take().filter(|trace| trace.root == key) {
                self.macro_trace = Some(trace);
            }
            adopt!(effective, spliced, expand, records, companions);
        }
        adopt!(input_snapshots, dependency_candidates, include_owners);
    }

    fn root_paths(&self, key: &str) -> &[PathBuf] {
        self.root_search_paths
            .get(key)
            .map(Vec::as_slice)
            .unwrap_or(&self.search_paths)
    }

    /// Configure a request workspace before any source is parsed.
    pub fn set_default_macro_work_limit(&mut self, work_limit: MacroWorkLimit) {
        if self.default_macro_work_limit == work_limit {
            return;
        }
        self.invalidate_read(None);
        self.default_macro_work_limit = work_limit;
        let changed: Vec<_> = self
            .docs
            .iter()
            .filter_map(|(key, doc)| {
                let selected = self.work_limit_for_key(key);
                (doc.work_limit != selected)
                    .then(|| (key.clone(), Arc::new(doc.with_work_limit(selected))))
            })
            .collect();
        self.docs.extend(changed);
        self.effective.clear();
        self.spliced.clear();
        self.macro_trace = None;
        self.expand.clear();
        self.records.clear();
        self.companions.clear();
    }

    pub fn root_macro_work_limit(&self, uri: &str) -> MacroWorkLimit {
        let key = self.document_key(uri);
        self.work_limit_for_key(&key)
    }

    fn work_limit_for_key(&self, key: &str) -> MacroWorkLimit {
        self.root_macro_work_limits
            .get(key)
            .copied()
            .unwrap_or(self.default_macro_work_limit)
    }

    /// Changing one root's allowance cannot reuse its old standalone parse.
    pub fn set_root_macro_work_limit(&mut self, uri: &str, work_limit: MacroWorkLimit) {
        let key = self.document_key(uri);
        self.set_limit_at(&key, work_limit);
    }

    fn set_limit_at(&mut self, key: &str, work_limit: MacroWorkLimit) {
        let previous = self.work_limit_for_key(key);
        self.root_macro_work_limits
            .insert(key.to_owned(), work_limit);
        if previous == work_limit {
            return;
        }
        if let Some(doc) = self.docs.get(key) {
            self.docs
                .insert(key.to_owned(), Arc::new(doc.with_work_limit(work_limit)));
        }
        self.invalidate_root(key);
    }

    fn macro_budget(&self, key: &str) -> MacroBudget {
        MacroBudget::with_limit(self.work_limit_for_key(key), self.cancellation.clone())
    }

    /// Observe disk changes without replacing editor overlays. Missing search
    /// candidates are inputs too: creating one can change an include's owner.
    pub fn input_revision(&mut self, uri: &str) -> Option<String> {
        if self.cancelled() || crate::engine::control::cancelled() {
            return None;
        }
        let key = self.document_key(uri);
        if let Some(revision) = self.read_revision(&key) {
            return Some(revision);
        }
        #[cfg(test)]
        INPUT_REVISION_CHECKS.with(|checks| checks.set(checks.get() + 1));
        let previous = self.input_snapshots.get(&key);
        let mut changed = Vec::new();
        let mut fresh_root = false;
        for (path, state) in previous.into_iter().flatten() {
            let current = self.input_file(path);
            if current != *state {
                // An explicit disk reload can already own the new bytes.
                // Its standalone parse depends on text, not file identity.
                if path == &key
                    && let Some(doc) = self.docs.get(path).filter(|doc| !doc.overlay)
                {
                    fresh_root = current.matches_source(&doc.source);
                }
                changed.push(path.clone());
            }
        }
        // Another retained root can still own a target document after this
        // root's input snapshot was evicted. Validate that cached text before
        // capturing a new guard; fresh disk bytes must not label old text.
        if !self.overlay_only
            && let Some(analysis) = self.root_analyses.get(&key)
        {
            for path in analysis.by_file.keys() {
                if self.cancelled() {
                    return None;
                }
                if previous.is_some_and(|inputs| inputs.contains_key(path)) {
                    continue;
                }
                if let Some(doc) = self.docs.get(path).filter(|doc| !doc.overlay) {
                    let current = self.input_file(path);
                    if !current.matches_source(&doc.source) {
                        changed.push(path.clone());
                    }
                }
            }
        }
        // A scoped editor read independently checks the full snapshot again
        // after projection. Reuse the bytes just verified above for unchanged
        // candidates. Newly acquired inputs still need their first observation.
        let checked = changed.is_empty() && self.input_read.upgrade().is_some();
        if !changed.is_empty() || !self.aliases_current_at(&key) {
            for path in changed {
                if !(fresh_root && path == key)
                    && self.docs.get(&path).is_some_and(|doc| !doc.overlay)
                {
                    self.docs.remove(&path);
                }
            }
            // Re-resolve all dependencies and rebuild the revision. An
            // original trace still has to match the newly joined source.
            let original = self.macro_trace.take_if(|pending| {
                fresh_root
                    && pending.root == key
                    && matches!(pending.owner, TraceOwner::Original(_))
            });
            self.invalidate_root(&key);
            if original.is_some() {
                self.macro_trace = original;
            }
        }
        // Keep the same root for guards, settings, includes, companions and
        // the model. Only an absent or invalidated root needs acquisition.
        let key = if self.docs.contains_key(&key) {
            key
        } else if let Some(loaded) = self.ensure_loaded(uri) {
            loaded
        } else {
            self.include_owners.remove(&key);
            return None;
        };
        self.checked_analysis(&key).ok()?;
        self.include_records_at(&key)?;
        self.companion_records_at(&key)?;
        let resolved_inputs: Vec<_> =
            self.records
                .get(&key)
                .into_iter()
                .flat_map(|records| records.resolved.iter().map(|record| record.path.clone()))
                .chain(
                    self.companions.get(&key).into_iter().flat_map(|records| {
                        records.iter().filter_map(|record| record.path.clone())
                    }),
                )
                .collect();
        let resolved_keys: Vec<_> = resolved_inputs
            .iter()
            .map(|path| self.include_key(path))
            .collect();
        self.dependency_candidates
            .entry(key.clone())
            .or_default()
            .keys
            .extend(resolved_keys);
        if self.overlay_only && !self.virtual_roots.contains(&key) {
            let loader_names: Vec<_> = self
                .effective_model_at(&key)
                .into_iter()
                .flat_map(|model| model.load_params_file.iter().map(|(name, _)| name.clone()))
                .collect();
            for name in loader_names {
                // Parameter loaders use only the root's sibling directory.
                self.record_candidates(&key, &name, &[]);
            }
        }
        if !self.overlay_only && !self.virtual_roots.contains(&key) {
            // These checks read directory existence and a loader file outside
            // include/companion resolution. They are revision inputs too.
            let paths: Vec<_> = self
                .effective_model_at(&key)
                .into_iter()
                .flat_map(|model| {
                    model.load_params_file.iter().map(|(name, _)| {
                        let path = PathBuf::from(name);
                        if path.is_absolute() {
                            path
                        } else {
                            Path::new(&key).parent().unwrap_or(Path::new("")).join(path)
                        }
                    })
                })
                .collect();
            let directories = self
                .spliced
                .get(&key)
                .into_iter()
                .flat_map(|source| source.include_search.iter());
            let candidates = self.dependency_candidates.entry(key.clone()).or_default();
            for path in paths.iter().chain(directories) {
                candidates.observe(path);
            }
        }
        let mut files = self
            .dependency_candidates
            .get(&key)
            .map(|candidates| candidates.keys.clone())
            .unwrap_or_default();
        if let Some(analysis) = self.root_analyses.get(&key) {
            files.extend(
                analysis
                    .overrides
                    .iter()
                    .map(|selected| selected.file.clone()),
            );
        }
        files.insert(key.clone());
        if let Some((file_limit, total_limit, file_count)) = self.source_limits {
            if files.len() > file_count {
                self.acquisition_limit = Some("Source lookup candidate count limit reached");
                return None;
            }
            let mut bytes = 0usize;
            for path in &files {
                if self.cancelled() {
                    return None;
                }
                let length = if let Some(doc) = self.docs.get(path) {
                    doc.source.len() as u64
                } else if self.overlay_only {
                    0
                } else {
                    std::fs::metadata(path)
                        .ok()
                        .filter(|metadata| metadata.is_file())
                        .map_or(0, |metadata| metadata.len())
                };
                if length > file_limit as u64 || length > total_limit.saturating_sub(bytes) as u64 {
                    self.acquisition_limit =
                        Some("Source byte limit reached before capturing input guards");
                    return None;
                }
                bytes += length as usize;
            }
        }
        let previous = self.input_snapshots.get(&key).filter(|_| checked);
        let snapshot: BTreeMap<_, _> = files
            .into_iter()
            .map(|path| {
                let state = previous
                    .and_then(|inputs| inputs.get(&path))
                    .cloned()
                    .unwrap_or_else(|| self.input_file(&path));
                (path, state)
            })
            .collect();
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hash);
        self.root_paths(&key).hash(&mut hash);
        self.work_limit_for_key(&key).hash(&mut hash);
        self.root_analyses
            .get(&key)
            .map(|analysis| &analysis.selection.configuration_id)
            .hash(&mut hash);
        // Revisions describe analysis inputs, not whether identical text came
        // from disk or an editor overlay. Keep that mode in snapshot equality
        // so cache invalidation and source ownership still observe transitions.
        for (path, state) in &snapshot {
            path.hash(&mut hash);
            state.bytes.hash(&mut hash);
            state.exists.hash(&mut hash);
            state.directory.hash(&mut hash);
            state.identity.hash(&mut hash);
            state.length.hash(&mut hash);
            state.modified.hash(&mut hash);
            state.overlay_generation.hash(&mut hash);
        }
        if let Some(aliases) = self.input_aliases_at(&key) {
            aliases.hash(&mut hash);
        }
        let revision = format!("{:016x}", hash.finish());
        self.input_snapshots.insert(key.clone(), snapshot);
        self.remember_read_revision(key, revision.clone());
        Some(revision)
    }

    /// Guards use the exact candidates already selected by the engine. Hosts
    /// must not repeat the include lookup algorithm to build a revision.
    pub(crate) fn input_guards(&self, uri: &str) -> Vec<InputGuard> {
        use sha2::{Digest, Sha256};
        let key = self.document_key(uri);
        self.input_snapshots
            .get(&key)
            .into_iter()
            .flat_map(|files| files.iter())
            .map(|(file, state)| {
                // The text and file guards are identical for UTF-8. Only the
                // legacy byte-to-character fallback needs a second digest.
                let (byte_sha256, text_sha256) = if let Some(bytes) = &state.bytes {
                    let raw = match bytes {
                        InputBytes::Overlay(text)
                            if let Some(doc) = self.docs.get(file)
                                && Arc::ptr_eq(&doc.source, text) =>
                        {
                            doc.source_digest()
                        }
                        _ => format!("{:x}", Sha256::digest(&bytes[..])),
                    };
                    let text = match bytes.decoded() {
                        std::borrow::Cow::Borrowed(_) => raw.clone(),
                        std::borrow::Cow::Owned(decoded) => {
                            format!("{:x}", Sha256::digest(decoded.as_bytes()))
                        }
                    };
                    (Some(raw), Some(text))
                } else {
                    (None, self.docs.get(file).map(|doc| doc.source_digest()))
                };
                InputGuard {
                    file: file.clone(),
                    exists: state.exists,
                    directory: state.directory,
                    identity: state.identity.clone(),
                    text_sha256,
                    byte_sha256,
                    length: state.length,
                }
            })
            .collect()
    }

    /// Exact native input candidates. Clients must not repeat the source lookup rules.
    pub(crate) fn input_candidate_paths(&self, uri: &str) -> Vec<PathBuf> {
        let root = self.document_key(uri);
        self.input_snapshots
            .get(&root)
            .into_iter()
            .flat_map(|snapshot| snapshot.keys())
            .filter(|key| !is_virtual_uri(key))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .collect()
    }

    pub(crate) fn input_stamps(&self, uri: &str) -> InputStamps {
        let root = self.document_key(uri);
        let files = self
            .input_snapshots
            .get(&root)
            .into_iter()
            .flat_map(|snapshot| snapshot.iter())
            .map(|(path, state)| {
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                state.hash(&mut hash);
                (path.clone(), hash.finish())
            })
            .collect();
        InputStamps {
            files,
            aliases: self.input_aliases_at(&root).cloned().unwrap_or_default(),
            work_limit: self.work_limit_for_key(&root),
            root,
        }
    }

    /// This validation reads disk and must run on the background worker.
    pub(crate) fn inputs_match(&self, stamps: &InputStamps) -> bool {
        !stamps.files.is_empty()
            && self.root_macro_work_limit(&stamps.root) == stamps.work_limit
            && aliases_current(&stamps.aliases)
            && stamps.files.iter().all(|(path, expected)| {
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                self.input_file(path).hash(&mut hash);
                hash.finish() == *expected
            })
    }

    fn input_file(&self, key: &str) -> InputFile {
        #[cfg(any(test, feature = "mcp-perf"))]
        INPUT_FILE_READS.with(|reads| reads.set(reads.get() + 1));
        if let Some(doc) = self.docs.get(key).filter(|doc| doc.overlay) {
            InputFile {
                overlay: true,
                bytes: (doc.source.len() <= INPUT_FILE_BYTE_CAP)
                    .then(|| InputBytes::Overlay(Arc::clone(&doc.source))),
                exists: true,
                directory: false,
                identity: if self.overlay_only || is_virtual_uri(key) {
                    None
                } else {
                    include_resolver::file_identity(Path::new(key))
                },
                length: Some(doc.source.len() as u64),
                modified: None,
                overlay_generation: (doc.source.len() > INPUT_FILE_BYTE_CAP)
                    .then_some(doc.input_generation),
            }
        } else {
            if self.overlay_only {
                let prefix = format!("{}/", overlay_key(key).trim_end_matches('/'));
                let directory = self
                    .docs
                    .keys()
                    .any(|file| overlay_key(file).starts_with(&prefix));
                return InputFile {
                    overlay: false,
                    bytes: None,
                    exists: directory,
                    directory,
                    identity: None,
                    length: None,
                    modified: None,
                    overlay_generation: None,
                };
            }
            if is_virtual_uri(key) {
                return InputFile::default();
            }
            // Missing include and companion candidates are themselves inputs.
            // Observe absence once per check. The next independent observation
            // must still see creation, replacement or a change of file kind.
            let metadata = match std::fs::metadata(key) {
                Ok(metadata) => Some(metadata),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return InputFile::default();
                }
                Err(_) => None,
            };
            InputFile {
                overlay: false,
                bytes: if metadata
                    .as_ref()
                    .is_some_and(|value| value.is_dir() || value.len() > INPUT_FILE_BYTE_CAP as u64)
                {
                    None
                } else {
                    read_input_bytes(Path::new(key)).map(|bytes| InputBytes::Disk(Arc::new(bytes)))
                },
                exists: metadata.is_some(),
                directory: metadata.as_ref().is_some_and(|metadata| metadata.is_dir()),
                identity: include_resolver::file_identity(Path::new(key)),
                length: metadata.as_ref().map(std::fs::Metadata::len),
                modified: metadata
                    .as_ref()
                    .filter(|value| value.len() > INPUT_FILE_BYTE_CAP as u64)
                    .and_then(|value| value.modified().ok()),
                overlay_generation: None,
            }
        }
    }

    /// Validate a result against the exact files observed by input_revision.
    /// Also catch a disk write between loading a parsed source and hashing it.
    pub(crate) fn input_snapshot_is_current(&self, uri: &str) -> bool {
        self.input_snapshot_is_current_at(&self.document_key(uri))
    }

    // A recorded key is the identity of the snapshot being validated.
    // Resolving it again could select another open document after a
    // filesystem change. Check each original input's current identity.
    fn input_snapshot_is_current_at(&self, key: &str) -> bool {
        self.aliases_current_at(key) && self.snapshot_matches(self.input_snapshots.get(key), None)
    }

    pub(crate) fn input_aliases_at(&self, key: &str) -> Option<&BTreeMap<String, String>> {
        self.dependency_candidates
            .get(key)
            .map(|candidates| &candidates.aliases)
            .filter(|aliases| !aliases.is_empty())
    }

    fn aliases_current_at(&self, key: &str) -> bool {
        self.input_aliases_at(key).is_none_or(aliases_current)
    }

    fn snapshot_matches(
        &self,
        snapshot: Option<&BTreeMap<String, InputFile>>,
        checked_disk: Option<&BTreeMap<String, InputFile>>,
    ) -> bool {
        let Some(snapshot) = snapshot else {
            return false;
        };
        snapshot.iter().all(|(key, state)| {
            let document = self.docs.get(key);
            let shared = checked_disk.is_some_and(|files| files.contains_key(key))
                && !state.overlay
                && !document.is_some_and(|doc| doc.overlay);
            if !shared && self.input_file(key) != *state {
                return false;
            }
            let Some(document) = document else {
                return true;
            };
            let Some(bytes) = state.bytes.as_ref() else {
                return document.source.len() > INPUT_FILE_BYTE_CAP
                    && state.length == Some(document.source.len() as u64);
            };
            matches!(bytes, InputBytes::Overlay(text) if Arc::ptr_eq(text, &document.source))
                || state.matches_source(&document.source)
        })
    }

    /// Known compilation-unit owners from resolved include edges. Retained
    /// across cache invalidation so an editor edit does not lose root context.
    pub fn owner_roots(&self, uri: &str) -> Vec<String> {
        let key = self.document_key(uri);
        self.owner_roots_at(&key)
    }

    pub(crate) fn owner_roots_at(&self, key: &str) -> Vec<String> {
        let mut roots: Vec<_> = self
            .include_owners
            .iter()
            .filter(|(root, included)| root.as_str() != key && included.contains(key))
            .map(|(root, _)| root.clone())
            .collect();
        roots.sort();
        roots
    }

    fn record_candidates(&mut self, root: &str, filename: &str, paths: &[PathBuf]) {
        let candidates = self.source_candidate_keys(root, filename, paths);
        self.dependency_candidates
            .entry(root.to_owned())
            .or_default()
            .keys
            .extend(candidates);
    }

    fn source_candidate_keys(&self, root: &str, filename: &str, paths: &[PathBuf]) -> Vec<String> {
        if self.virtual_roots.contains(root) {
            return Vec::new();
        }
        if self.overlay_only {
            let candidates = self.overlay_candidates(root, filename, paths);
            let candidates: Vec<_> = candidates
                .into_iter()
                .map(|candidate| self.overlay_match_key(&candidate).unwrap_or(candidate))
                .collect();
            return candidates;
        }
        let name = PathBuf::from(normalize_separators(filename));
        include_resolver::source_candidates(root, &name, paths)
            .map(|path| path_key(&path))
            .collect()
    }

    pub fn get_model(&self, uri: &str) -> Option<&Model> {
        let key = self.document_key(uri);
        self.docs
            .get(&key)
            .and_then(|d| d.model(self.cancellation.clone()).map(Arc::as_ref))
    }

    pub(crate) fn model_snapshot(&self, uri: &str) -> Option<Arc<Model>> {
        let key = self.document_key(uri);
        self.docs
            .get(&key)?
            .model(self.cancellation.clone())
            .cloned()
    }

    pub fn get_source(&self, uri: &str) -> Option<&str> {
        self.shared_source(uri).map(|source| source.as_str())
    }

    pub(crate) fn shared_source(&self, uri: &str) -> Option<&Arc<String>> {
        self.docs
            .get(&self.document_key(uri))
            .map(|doc| &doc.source)
    }

    /// Inspect an acquired file without changing its execution ownership or
    /// reading dormant includes. The inventory is independent of root choices.
    pub(crate) fn source_inventory(&self, uri: &str) -> Option<Arc<SourceInventory>> {
        let key = self.document_key(uri);
        self.docs
            .get(&key)?
            .source_inventory(self.cancellation.clone())
    }

    /// Presentation of a previous inspection must not start new source work.
    pub(crate) fn cached_source_inventory(&self, uri: &str) -> Option<Arc<SourceInventory>> {
        let key = self.document_key(uri);
        self.docs
            .get(&key)?
            .source_inventory
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|(limit, _)| *limit == self.work_limit_for_key(&key))
            .map(|(_, inventory)| Arc::clone(inventory))
    }

    /// Source-map keys are already normalized; no repeat path lookup is needed.
    pub(crate) fn source_for_normalized_key(&self, key: &str) -> Option<&str> {
        self.docs.get(key).map(|document| document.source.as_str())
    }

    /// Retain the captured bytes and their lazy index together, without
    /// retaining the parser, inventory or rest of the workspace.
    pub(crate) fn written_input(
        &self,
        key: &str,
    ) -> Option<(Arc<String>, crate::engine::language::span::SourceLines)> {
        let doc = self.docs.get(key)?;
        Some((Arc::clone(&doc.source), Arc::clone(&doc.source_index)))
    }

    /// Share the document index only for the exact captured bytes. A report
    /// may carry a different revision or an entry outside the document cache.
    pub(crate) fn written_index(
        &self,
        key: &str,
        text: &str,
    ) -> Arc<crate::engine::language::span::LineIndex> {
        if let Some(document) = self.docs.get(key)
            && document.source.as_str() == text
        {
            return document.source_index();
        }
        Arc::new(crate::engine::language::span::LineIndex::written(text))
    }

    /// Borrow acquired bytes and any normalized-newline index built for them.
    pub(crate) fn source_with_cached_index(
        &self,
        key: &str,
    ) -> Option<(&str, Option<&crate::engine::language::span::LineIndex>)> {
        let document = self.docs.get(key)?;
        Some((
            document.source.as_str(),
            document.source_index.get().map(Arc::as_ref),
        ))
    }

    /// Whether this workspace represents only caller-supplied map entries.
    pub(crate) fn is_overlay_only(&self) -> bool {
        self.overlay_only
    }

    /// Supplied map keys are exact caller spellings. Only a disk-backed
    /// workspace may convert a document identity through a host path.
    pub(crate) fn document_key(&self, uri: &str) -> String {
        if self.overlay_only {
            uri.to_owned()
        } else {
            normalize_uri(uri)
        }
    }

    pub(crate) fn is_virtual_root(&self, uri: &str) -> bool {
        if self.virtual_roots.is_empty() {
            false
        } else if self.overlay_only {
            self.virtual_roots.contains(uri)
        } else {
            self.virtual_roots.contains(&normalize_uri(uri))
        }
    }

    /// A virtual directory exists when a supplied file has that directory as
    /// a key prefix. This never asks whether the host directory exists.
    pub(crate) fn overlay_directory_exists(&self, including_key: &str, raw: &str) -> bool {
        let directory = overlay_includepath_key(including_key, raw);
        if directory.is_empty() {
            return self.docs.contains_key(including_key);
        }
        let prefix = format!("{}/", directory.trim_end_matches('/'));
        self.docs
            .keys()
            .any(|key| overlay_key(key).starts_with(&prefix))
    }

    /// File content beside a map root, for commands that read a named file.
    pub(crate) fn overlay_beside_source(&self, root_key: &str, name: &str) -> Option<&str> {
        let name = overlay_key(name);
        let key = if overlay_absolute(&name) {
            name
        } else if let Some(parent) = overlay_parent(root_key) {
            overlay_join(&parent, &name)
        } else {
            name
        };
        let supplied = self.overlay_match_key(&key)?;
        self.docs.get(&supplied).map(|doc| doc.source.as_str())
    }

    /// A supplied workspace can contain unrelated models. Only the selected
    /// roots are candidates for a diagnostic about the active file's owners.
    pub(crate) fn set_diagnostic_roots(&mut self, roots: &[String]) {
        self.diagnostic_roots = Some(Arc::from(roots));
    }

    pub(crate) fn possible_include_parents(&self, child: &str) -> Vec<String> {
        let possible = |(key, doc): (&String, &Arc<Doc>)| {
            if key == child {
                return false;
            }
            // A completed plain macro scan proves the absence of *any*
            // directive. Do not start a separate scan just for this check.
            let plain =
                doc.model
                    .get()
                    .and_then(|model| model.macro_source.as_ref())
                    .is_some_and(|source| source.is_plain())
                    || doc.macro_source.try_lock().is_ok_and(|source| {
                        source.as_ref().is_some_and(|source| source.is_plain())
                    });
            !plain
        };
        match &self.diagnostic_roots {
            Some(roots) => roots
                .iter()
                .filter(|key| self.docs.get(*key).is_some_and(|doc| possible((key, doc))))
                .cloned()
                .collect(),
            None => self
                .docs
                .iter()
                .filter(|&pair| possible(pair))
                .map(|(key, _)| key.clone())
                .collect(),
        }
    }

    /// Use the targets established by this walk only. Eviction leaves owner
    /// provenance behind, so require the corresponding live records first.
    pub(crate) fn executed_includes(&mut self, root: &str) -> Option<&HashSet<String>> {
        let key = self.ensure_loaded(root)?;
        if !self.records.contains_key(&key) {
            self.spliced_source(&key);
        }
        self.include_owners.get(&key)
    }

    /// Loaded document keys (normalized paths).
    pub fn document_uris(&self) -> Vec<String> {
        self.docs.keys().cloned().collect()
    }

    /// Parse of the joined source: executed include bodies replace directives;
    /// required unresolved edges stay empty. Dormant sites remain for
    /// the ordinary macro branch/loop expansion to skip.
    pub fn get_effective_model(&mut self, uri: &str) -> Option<&Model> {
        let key = self.ensure_loaded(uri)?;
        self.effective_model_at(&key).map(Arc::as_ref)
    }

    pub(crate) fn effective_model_snapshot(&mut self, root: &str) -> Option<Arc<Model>> {
        let key = self.ensure_loaded(root)?;
        self.effective_model_at(&key).cloned()
    }

    fn effective_model_at(&mut self, key: &str) -> Option<&Arc<Model>> {
        self.checked_analysis(key).ok()?;
        if !self.effective.contains_key(key) {
            let spliced = self.spliced_source(key);
            let fatal = self.records.get(key).and_then(|records| {
                let span = records.unresolved.first().map(|item| item.span)?;
                Some(span)
            });
            let same_root = if spliced.is_root_segment(key)
                && self.root_analyses.get(key).is_none_or(|analysis| {
                    analysis.choices.defines.is_empty() && analysis.choices.overrides.is_empty()
                }) {
                let model = self.standalone_model_for_splice(key, &spliced)?;
                let same = model.source == spliced.text
                    || model
                        .macro_source
                        .as_ref()
                        .zip(spliced.macro_source.as_ref())
                        .is_some_and(|(original, joined)| {
                            Arc::ptr_eq(original, joined)
                                && *original.normalized == model.source
                                && spliced.plain_original(joined)
                        });
                same.then_some(model)
            } else {
                None
            };
            if fatal.is_none()
                && spliced.limit.is_none()
                && spliced.refusal.is_none()
                && self
                    .root_analyses
                    .get(key)
                    .is_none_or(|analysis| analysis.choices.equation_selection.is_none())
                && let Some(model) = &same_root
            {
                self.effective.insert(key.to_owned(), Arc::clone(model));
                self.refresh_model_analysis_label(key);
                return self.effective.get(key);
            }
            // A one-segment unchanged root already has the same parser input,
            // original lines and macro evaluation context. Reuse its facts.
            let mut parsing_budget = self.macro_budget(key);
            let mut trace = None;
            let mut model = if let Some(model) = same_root {
                model.as_ref().clone()
            } else {
                let lines: Vec<_> = spliced
                    .segments
                    .iter()
                    .map(|segment| (segment.spliced, segment.line))
                    .collect();
                let evaluations = crate::engine::language::expand::splice_evaluations_configured(
                    &spliced.segments,
                    spliced
                        .execution_inputs
                        .as_ref()
                        .is_some_and(|inputs| inputs.analysis.selection.preview),
                );
                let capture = (fatal.is_none()
                    && spliced.limit.is_none()
                    && spliced.refusal.is_none()
                    && spliced.macro_source.is_some()
                    && !self.expand.contains_key(key))
                .then_some(&mut trace);
                crate::engine::language::parser::parse_configured_capturing(
                    &spliced.text,
                    &lines,
                    &evaluations,
                    &mut parsing_budget,
                    spliced.execution_inputs.clone(),
                    crate::engine::language::parser::ParseReuse {
                        source: spliced.macro_source.clone(),
                        previous: None,
                        keep_model_names: true,
                    },
                    capture,
                )
            };
            if let Some(trace) = trace {
                self.macro_trace = Some(PendingMacroTrace {
                    root: key.to_owned(),
                    owner: TraceOwner::Joined(Arc::downgrade(&spliced)),
                    limit: parsing_budget.work_limit(),
                    trace,
                });
            }
            if let Some(span) = fatal {
                model.macro_incomplete_span.get_or_insert(span);
            }
            if let Some(reason) = &spliced.limit {
                // The retained prefix is not a complete macro program. Its
                // missing closers and undefined child bindings are not errors
                // in the written file; the resource reason owns this stop.
                model.macro_type_errors.clear();
                model.incomplete_reasons.clear();
                model.macro_incomplete_span.get_or_insert(reason.span);
                model.incomplete_reasons.push(reason.clone());
            }
            if let Some((file, written, code, message)) = &spliced.refusal {
                let span = spliced
                    .segments
                    .iter()
                    .find_map(|segment| {
                        (segment.file.as_deref() == Some(file.as_str())
                            && written.start >= segment.origin.start
                            && written.start <= segment.origin.end)
                            .then(|| {
                                Span::new(
                                    (segment.spliced.start + written.start - segment.origin.start)
                                        as usize,
                                    (segment.spliced.start + written.end.min(segment.origin.end)
                                        - segment.origin.start)
                                        as usize,
                                )
                            })
                    })
                    .unwrap_or_default();
                if !model
                    .macro_type_errors
                    .iter()
                    .any(|(_, existing, text)| existing == code && text == message)
                {
                    model.macro_type_errors = vec![(span, *code, message.clone())];
                }
                model.macro_incomplete_span.get_or_insert(span);
                model.incomplete_reasons.clear();
            }
            if let Some(selection) = self
                .root_analyses
                .get(key)
                .and_then(|analysis| analysis.choices.equation_selection.as_ref())
                .cloned()
            {
                model.analysis_context = spliced.execution_inputs.clone();
                crate::engine::analysis::equation_selection::apply(
                    &mut model,
                    &selection,
                    &mut parsing_budget,
                );
            }
            self.effective
                .insert(key.to_owned(), crate::engine::analysis::snapshot(model));
        }
        self.refresh_model_analysis_label(key);
        self.effective.get(key)
    }

    pub(crate) fn effective_model_is_cached(&self, root: &str, model: &Arc<Model>) -> bool {
        let key = self.document_key(root);
        self.effective
            .get(&key)
            .is_some_and(|cached| Arc::ptr_eq(cached, model))
    }

    /// Map one span in the include-spliced model back to the active root file.
    /// Included-file spans have no location in the root and return `None`.
    pub(crate) fn map_effective_span_to_root(&mut self, uri: &str, span: Span) -> Option<Span> {
        let key = self.ensure_loaded(uri)?;
        let spliced = self.spliced_source(&key);
        let segments = &spliced.segments;
        let segment = segments.iter().find(|segment| {
            segment.spliced.start <= span.start
                && span.end <= segment.spliced.end
                && segment.file.as_deref() == Some(key.as_str())
        })?;
        let delta = span.start - segment.spliced.start;
        Some(Span {
            start: segment.origin.start + delta,
            end: segment.origin.start + delta + (span.end - span.start),
        })
    }

    /// Map a span in the include-spliced model to the physical file that owns
    /// its start. `None` when no segment owns that start, or the segment has
    /// no file. Callers must not treat that as the root file.
    pub(crate) fn map_effective_origin(&mut self, uri: &str, span: Span) -> Option<(String, Span)> {
        self.effective_origins(uri)?.map(span)
    }

    pub(crate) fn effective_origins(&mut self, uri: &str) -> Option<EffectiveOrigins> {
        let key = self.ensure_loaded(uri)?;
        Some(EffectiveOrigins(self.spliced_source(&key)))
    }

    pub(crate) fn retained_effective_origins(&self, root: &str) -> Option<EffectiveOrigins> {
        let key = self.document_key(root);
        self.spliced.get(&key).cloned().map(EffectiveOrigins)
    }

    pub(crate) fn retained_effective_model(&self, root: &str) -> Option<&Model> {
        let key = self.document_key(root);
        self.effective.get(&key).map(Arc::as_ref)
    }

    /// Literal joined-source positions for a written cursor. Repeated include
    /// executions remain separate; generated or resized segments supply no proof.
    pub(crate) fn effective_positions(&mut self, uri: &str, file: &str, byte: u32) -> Vec<u32> {
        let Some(key) = self.ensure_loaded(uri) else {
            return Vec::new();
        };
        let spliced = self.spliced_source(&key);
        let mut positions: Vec<_> = spliced
            .segments
            .iter()
            .filter(|segment| {
                segment.file.as_deref() == Some(file)
                    && segment.spliced.end - segment.spliced.start
                        == segment.origin.end - segment.origin.start
                    && segment.origin.start <= byte
                    && byte <= segment.origin.end
            })
            .map(|segment| segment.spliced.start + byte - segment.origin.start)
            .collect();
        positions.sort_unstable();
        positions.dedup();
        positions
    }

    /// A completed trace already proves expansion completed. Symbol
    /// requests additionally need the exact parser stream and accepted
    /// callbacks. Keep the pending trace for navigation and Outline.
    pub(crate) fn expansion_complete(
        &mut self,
        uri: &str,
        require_model_map: bool,
    ) -> Option<bool> {
        let key = self.ensure_loaded(uri)?;
        self.checked_analysis(&key).ok()?;
        crate::engine::control::run(self.cancellation.clone(), || {
            if !self.expand.contains_key(&key)
                && self.pending_proves_completion(&key, require_model_map)
            {
                return Some(true);
            }
            if crate::engine::control::cancelled() {
                return None;
            }
            let report = self.checked_root_report(&key, true)?;
            Some(report.complete() && (!require_model_map || report.map_complete()))
        })
        .ok()?
    }

    fn pending_proves_completion(&self, key: &str, require_model_map: bool) -> bool {
        let (Some(pending), Some(spliced), Some(model)) = (
            self.macro_trace.as_ref().filter(|trace| trace.root == key),
            self.spliced.get(key),
            self.effective.get(key),
        ) else {
            return false;
        };
        if spliced.limit.is_some()
            || spliced.refusal.is_some()
            || spliced.emitted_prefix.is_some()
            || !self
                .records
                .get(key)
                .is_some_and(|r| r.unresolved.is_empty())
            || model
                .invocation_analysis
                .as_ref()
                .is_some_and(|a| a.failure.is_some())
            || !pending.matches(spliced, self.work_limit_for_key(key))
        {
            return false;
        }
        let Some(tokens) = pending.trace.checked_tokens(&mut self.macro_budget(key)) else {
            return false;
        };
        // A configured preview can reparse and refuse a selection. Require
        // proof of the exact parser input before skipping that work too.
        if !require_model_map && spliced.execution_inputs.is_none() {
            return true;
        }
        let source = match spliced.macro_source.as_ref() {
            Some(scan) if *scan.original == spliced.text => {
                std::borrow::Cow::Borrowed(scan.normalized.as_str())
            }
            _ => crate::engine::language::parser::normalized_source(&spliced.text),
        };
        crate::engine::language::expand::same_completed_parser_input(
            model,
            &source,
            tokens,
            pending.limit,
        ) && model_map::parser_complete(model)
    }

    pub fn expand_report(&mut self, uri: &str) -> Option<&ExpandReport> {
        let key = self.ensure_loaded(uri)?;
        self.expand_report_at(&key).map(Arc::as_ref)
    }

    pub(crate) fn expand_report_snapshot(&mut self, root: &str) -> Option<Arc<ExpandReport>> {
        let key = self.ensure_loaded(root)?;
        self.expand_report_at(&key).cloned()
    }

    fn expand_report_at(&mut self, key: &str) -> Option<&Arc<ExpandReport>> {
        self.checked_analysis(key).ok()?;
        Some(self.checked_root_report(key, false)?.full())
    }

    fn checked_root_report(&mut self, key: &str, inspect: bool) -> Option<&Arc<ReportSnapshot>> {
        if !self.expand.contains_key(key) {
            // Selection needs the already-owned joined model's Parse/Check
            // facts. Build that owner first instead of parsing Source in the
            // report path and losing the invocation's membership.
            if self
                .root_analyses
                .get(key)
                .is_some_and(|analysis| analysis.choices.equation_selection.is_some())
            {
                self.effective_model_at(key)?;
            }
            let spliced = self.spliced_source(key);
            let work_limit = self.work_limit_for_key(key);
            // The joined snapshot owns the source, line map and replay inputs.
            // The parser completed with the same cap and a smaller starting
            // allowance. Empty map spans cannot supply a written line.
            let trace = if self
                .macro_trace
                .as_ref()
                .is_some_and(|pending| pending.root == key)
            {
                self.macro_trace.take().and_then(|pending| {
                    pending
                        .matches(&spliced, work_limit)
                        .then_some(pending.trace)
                })
            } else {
                None
            };
            let incomplete = self
                .records
                .get(key)
                .map(|records| !records.unresolved.is_empty())
                .unwrap_or(false);
            let mut direct = None;
            let mut report =
                crate::engine::language::expand::expand_report_from_spliced_configured(
                    &spliced.text,
                    &spliced.segments,
                    Some(&spliced.navigation()),
                    self.cancellation.clone(),
                    work_limit,
                    self.effective.get(key).map(Arc::as_ref),
                    spliced.execution_inputs.clone(),
                    spliced.macro_source.clone(),
                    trace,
                    if inspect {
                        MapRequest::Inspect(&mut direct)
                    } else {
                        MapRequest::Full
                    },
                )
                .ok()?;
            if spliced.limit.is_some() || spliced.refusal.is_some() {
                report.complete = false;
                report.navigation_complete = false;
                report.n_equations = 0;
                report.navigation.clear();
                report.origins.clear();
                report.aggregate_origins.clear();
                report.heterogeneous_origins.clear();
            }
            if incomplete {
                report.complete = false;
                report.n_equations = 0;
            }
            if let Some(prefix) = &spliced.emitted_prefix {
                report.effective_text =
                    crate::engine::language::expand::compact_emitted_prefix(prefix);
                report.macro_messages = spliced.macro_messages.clone();
                report.navigation_complete = false;
                report.navigation.clear();
                report.origins.clear();
            }
            self.expand.insert(
                key.to_owned(),
                Arc::new(ReportSnapshot::captured(report, direct)),
            );
        }
        self.expand.get(key)
    }

    /// Independently verified written portions of any include-spliced span.
    pub fn map_effective_segments(
        &mut self,
        uri: &str,
        span: Span,
    ) -> Vec<crate::engine::workspace::model_map::WrittenSegment> {
        self.effective_origins(uri)
            .map(|origins| origins.map_segments(span))
            .unwrap_or_default()
    }

    /// Transitively included files (root excluded).
    pub fn resolve_all_includes(&mut self, uri: &str) -> HashMap<String, Model> {
        let root_key = self.ensure_loaded(uri);
        let records = self.include_records(uri).cloned().unwrap_or_default();
        let mut out = HashMap::new();
        let mut seen = HashSet::new();
        for resolved in &records.resolved {
            let key = self.include_key(&resolved.path);
            if root_key.as_deref() == Some(key.as_str()) || !seen.insert(key.clone()) {
                continue;
            }
            if let Some(model) = self.model_for_key(&key).cloned() {
                out.insert(key, model);
            }
        }
        out
    }

    pub fn find_unresolved_includes(&mut self, uri: &str) -> Vec<UnresolvedInclude> {
        self.include_records(uri)
            .map(|r| r.unresolved.clone())
            .unwrap_or_default()
    }

    /// Executed include records (written spans, resolved targets and misses).
    pub fn include_records(&mut self, uri: &str) -> Option<&IncludeRecords> {
        let key = self.ensure_loaded(uri)?;
        self.include_records_at(&key)
    }

    fn include_records_at(&mut self, key: &str) -> Option<&IncludeRecords> {
        if !self.records.contains_key(key) {
            self.spliced_source(key);
        }
        self.records.get(key)
    }

    /// Whether expansion of executed includes is proven complete.
    pub fn includes_complete(&mut self, uri: &str) -> bool {
        let Some(key) = self.ensure_loaded(uri) else {
            return false;
        };
        self.spliced_source(&key).includes_complete
    }

    /// Companion records for the root `.mod` (convention + named mentions).
    pub fn companion_records(&mut self, uri: &str) -> Option<&[CompanionRecord]> {
        let key = self.ensure_loaded(uri)?;
        self.companion_records_at(&key)
    }

    fn companion_records_at(&mut self, key: &str) -> Option<&[CompanionRecord]> {
        if self.unnamed_roots.contains(key) {
            return Some(&[]);
        }
        if !self.companions.contains_key(key) {
            let records = self.build_companions(key);
            self.companions.insert(key.to_owned(), records.into());
        }
        self.companions.get(key).map(AsRef::as_ref)
    }

    fn ensure_loaded(&mut self, uri: &str) -> Option<String> {
        if self.overlay_only {
            return self.docs.contains_key(uri).then(|| uri.to_string());
        }
        let key = normalize_uri(uri);
        if self.docs.contains_key(&key) {
            return Some(key);
        }
        if is_virtual_uri(uri) {
            return None;
        }
        let path = uri_to_path(uri);
        if path.exists() {
            if let Some(doc) = self.comparison_reuse.remove(&key) {
                self.docs.insert(key.clone(), doc);
                return Some(key);
            }
            self.load_from_disk(&path)?;
            return Some(path_key(&path));
        }
        None
    }

    fn model_for_key(&mut self, key: &str) -> Option<&Model> {
        if self.docs.contains_key(key) {
            return self
                .docs
                .get(key)
                .and_then(|d| d.model(self.cancellation.clone()).map(Arc::as_ref));
        }
        if self.overlay_only {
            return None;
        }
        let path = PathBuf::from(key);
        if path.exists() {
            self.load_from_disk(&path)?;
        }
        self.docs
            .get(key)
            .and_then(|d| d.model(self.cancellation.clone()).map(Arc::as_ref))
    }

    /// Refresh an explicitly inspected closed file without making it an
    /// executed input. Editor overlays and snapshot source policies still win.
    fn source_for_inspection(
        &mut self,
        root: &str,
        key: &str,
        budget: &mut MacroBudget,
    ) -> Result<(Option<Arc<String>>, InputGuard), ConfigurationError> {
        use crate::engine::analysis_configuration::expression_error;
        if self.overlay_only || self.docs.get(key).is_some_and(|doc| doc.overlay) {
            let text = self.source_for_key(key, budget).map_err(expression_error)?;
            let state = self.input_file(key);
            let guard = InputGuard {
                file: key.to_owned(),
                exists: state.exists,
                directory: state.directory,
                identity: state.identity,
                text_sha256: None,
                byte_sha256: None,
                length: state.length,
            };
            return Ok((text, guard));
        }
        let length = std::fs::metadata(key)
            .ok()
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        self.check_source_size(key, length)
            .map_err(expression_error)?;
        let acquired =
            read_include_text_inner(&PathBuf::from(key), budget, true).map_err(expression_error)?;
        let (current, guard) = match acquired {
            Some((text, guard)) => (Some(text), guard.expect("inspection guard")),
            None => {
                let state = self.input_file(key);
                (
                    None,
                    InputGuard {
                        file: key.to_owned(),
                        exists: state.exists,
                        directory: state.directory,
                        identity: state.identity,
                        text_sha256: None,
                        byte_sha256: None,
                        length: state.length,
                    },
                )
            }
        };
        let changed = match (&current, self.docs.get(key)) {
            (Some(text), Some(doc)) => text != doc.source.as_str(),
            (None, None) => false,
            _ => true,
        };
        if !changed {
            return Ok((self.docs.get(key).map(|doc| Arc::clone(&doc.source)), guard));
        }
        let affected: HashSet<String> = self
            .input_snapshots
            .iter()
            .filter(|(_, inputs)| inputs.contains_key(key))
            .map(|(owner, _)| owner.clone())
            .chain(
                self.root_analyses
                    .iter()
                    .filter(|(_, analysis)| {
                        analysis.overrides.iter().any(|choice| choice.file == key)
                    })
                    .map(|(owner, _)| owner.clone()),
            )
            .chain(self.include_owners.get(key).into_iter().flatten().cloned())
            .collect();
        self.docs.remove(key);
        let source = current.map(|text| {
            let source = Arc::new(text);
            self.docs.insert(
                key.to_owned(),
                Arc::new(Doc::new(
                    Arc::clone(&source),
                    self.work_limit_for_key(root),
                    None,
                )),
            );
            source
        });
        for owner in &affected {
            self.invalidate_root(owner);
        }
        if affected.contains(root) {
            return Err(ConfigurationError::new(
                "SOURCE_INPUT_CHANGED",
                "An inspected source file changed after the analysis was captured. Retry the source request to use the current files.",
            ));
        }
        Ok((source, guard))
    }

    fn check_source_size(&mut self, key: &str, length: u64) -> Result<(), MacroEvalError> {
        if let Some((file_limit, total_limit, file_count)) = self.source_limits {
            let used: usize = self
                .docs
                .iter()
                .filter(|(file, _)| file.as_str() != key)
                .map(|(_, doc)| doc.source.len())
                .sum();
            if length > file_limit as u64
                || length > total_limit.saturating_sub(used) as u64
                || (!self.docs.contains_key(key) && self.docs.len() >= file_count)
            {
                self.acquisition_limit =
                    Some("Source acquisition limit reached before reading an include");
                return Err(MacroEvalError::Limit("source acquisition"));
            }
        }
        Ok(())
    }

    fn source_for_key(
        &mut self,
        key: &str,
        budget: &mut MacroBudget,
    ) -> Result<Option<Arc<String>>, MacroEvalError> {
        if self.cancelled() {
            return Err(MacroEvalError::Limit("request cancelled"));
        }
        let length = self
            .docs
            .get(key)
            .map(|doc| doc.source.len() as u64)
            .or_else(|| {
                (!self.overlay_only)
                    .then(|| std::fs::metadata(key).ok().map(|metadata| metadata.len()))
                    .flatten()
            })
            .unwrap_or(0);
        self.check_source_size(key, length)?;
        if let Some(doc) = self.docs.get(key) {
            budget.spend_work(1)?;
            return Ok(Some(Arc::clone(&doc.source)));
        }
        if self.overlay_only {
            if let Some(lookup) = &mut self.snapshot_lookup {
                lookup.request(key);
            }
            return Ok(None);
        }
        if let Some(doc) = self.comparison_reuse.remove(key) {
            budget.spend_work(1)?;
            let source = Arc::clone(&doc.source);
            self.docs.insert(key.to_owned(), doc);
            return Ok(Some(source));
        }
        let path = PathBuf::from(key);
        let Some(source) = read_include_text(&path, budget)? else {
            return Ok(None);
        };
        budget.spend_work(1)?;
        let source = Arc::new(source);
        let returned = Arc::clone(&source);
        self.docs.insert(
            key.to_string(),
            Arc::new(Doc::new(source, self.work_limit_for_key(key), None)),
        );
        // Acquiring immutable text alone does not change any root's executed
        // inputs. Existing negative lookup guards still detect external edits.
        Ok(Some(returned))
    }

    fn known_keys(&self) -> HashSet<String> {
        self.docs.keys().cloned().collect()
    }

    fn configured_search(&self, root: &str, extra: &[PathBuf]) -> Vec<PathBuf> {
        append_unique(self.root_paths(root), extra)
    }

    pub(crate) fn source_include_lookup(
        &mut self,
        root: &str,
    ) -> Result<SourceIncludeLookup, ConfigurationError> {
        let key = self.ensure_loaded(root).ok_or_else(|| {
            ConfigurationError::new("ROOT_NOT_FOUND", "The model root is unavailable.")
        })?;
        let mut budget = self.macro_budget(&key);
        // An inactive edge cannot borrow paths added in another branch.
        let paths = self.root_paths(&key);
        charge(
            &mut budget,
            paths.iter().map(|p| p.as_os_str().len() + 1).sum(),
        )?;
        let paths = paths.to_vec();
        let lookup = self.source_lookup(&mut budget).map_err(expression_error)?;
        let candidate_work = paths.iter().fold(1usize, |bytes, path| {
            bytes
                .saturating_add(path.as_os_str().len())
                .saturating_add(1)
        });
        Ok(SourceIncludeLookup {
            root: key,
            paths,
            lookup,
            budget,
            candidate_work,
        })
    }

    pub(crate) fn source_include_target(
        &mut self,
        request: &mut SourceIncludeLookup,
        file: &str,
        span: Span,
        literal: Option<&str>,
    ) -> Result<Option<String>, ConfigurationError> {
        if let Some(model) = self.spliced.get(&request.root) {
            if model.include_trace.routes_limited {
                return Ok(None);
            }
            let mut targets = model.include_trace.targets(file, span);
            if let Some(first) = targets.next() {
                return Ok(first
                    .filter(|_| targets.all(|v| v == first))
                    .map(str::to_owned));
            }
            if model
                .availability_index
                .matching(file, span)
                .any(|r| r.active)
            {
                return Ok(None);
            }
        }
        let Some(literal) = literal else {
            return Ok(None);
        };
        let fallback = if self.root_search_paths.contains_key(&request.root) || self.overlay_only {
            0
        } else {
            request.lookup.known.len()
        };
        charge(
            &mut request.budget,
            literal
                .len()
                .saturating_mul(request.paths.len().saturating_add(2))
                .saturating_add(request.root.len())
                .saturating_add(request.candidate_work)
                .saturating_add(fallback)
                .saturating_add(1),
        )?;
        let result = self.resolve_source_target_with_paths(
            &request.root,
            literal,
            &request.paths,
            &request.lookup,
        );
        charge(&mut request.budget, 1)?;
        Ok(result)
    }

    /// Existing acquired macro scans suffice for a literal browsing relation;
    /// no written inventory or configured availability projection is needed.
    pub(crate) fn source_include_sources(
        &self,
        request: &mut SourceIncludeLookup,
    ) -> Result<Vec<(String, Arc<MacroSource>)>, ConfigurationError> {
        charge(&mut request.budget, request.root.len().saturating_add(1))?;
        let mut keys = HashSet::from([request.root.clone()]);
        if let Some(records) = self.records.get(&request.root) {
            for record in &records.resolved {
                charge(
                    &mut request.budget,
                    record.path.as_os_str().len().saturating_add(1),
                )?;
                let key = if self.overlay_only {
                    let candidate = overlay_path_key(&record.path);
                    request
                        .lookup
                        .aliases
                        .get(&candidate)
                        .cloned()
                        .flatten()
                        .unwrap_or(candidate)
                } else {
                    path_key(&record.path)
                };
                keys.insert(key);
            }
        }
        let mut files = Vec::new();
        for key in keys {
            charge(&mut request.budget, key.len().saturating_add(1))?;
            if let Some(doc) = self.docs.get(&key) {
                files.push((
                    key,
                    doc.macro_source(&mut request.budget)
                        .map_err(expression_error)?,
                ));
            }
        }
        Ok(files)
    }

    /// Inspect a literal source edge with the existing lookup policy, without
    /// adding executed dependencies, owners, or negative execution candidates.
    fn source_lookup(&self, budget: &mut MacroBudget) -> Result<SourceLookup, MacroEvalError> {
        budget.spend_work(self.docs.keys().fold(1usize, |bytes, key| {
            bytes
                .saturating_add(key.len().saturating_mul(3))
                .saturating_add(1)
        }))?;
        #[cfg(test)]
        SOURCE_LOOKUP_BUILDS.with(|builds| builds.set(builds.get() + 1));
        let known = self.known_keys();
        let mut aliases: HashMap<String, Option<String>> = HashMap::new();
        for key in &known {
            aliases
                .entry(overlay_key(key))
                .and_modify(|entry| *entry = None)
                .or_insert_with(|| Some(key.clone()));
        }
        Ok(SourceLookup { known, aliases })
    }

    fn resolve_source_target(
        &mut self,
        root: &str,
        name: &str,
        extra_paths: &[PathBuf],
        lookup: &SourceLookup,
    ) -> Option<String> {
        let paths = self.configured_search(root, extra_paths);
        self.resolve_source_target_with_paths(root, name, &paths, lookup)
    }

    fn resolve_source_target_with_paths(
        &mut self,
        root: &str,
        name: &str,
        paths: &[PathBuf],
        lookup: &SourceLookup,
    ) -> Option<String> {
        if self.snapshot_lookup.is_some() {
            return self.snapshot_include_key(root, name, paths);
        }
        if self.virtual_roots.contains(root) {
            return None;
        }
        if self.overlay_only {
            return self
                .overlay_candidates(root, name, paths)
                .into_iter()
                .find_map(|candidate| lookup.aliases.get(&candidate).cloned().flatten());
        }
        let resolved = if self.root_search_paths.contains_key(root) {
            resolve_scoped_include_path(name, root, paths, Some(&lookup.known))
        } else {
            resolve_include_path(name, root, paths, Some(&lookup.known))
        };
        resolved.map(|path| self.include_key(&path))
    }

    fn resolve_filename(
        &mut self,
        root_key: &str,
        filename: &str,
        active_search: &[PathBuf],
        trace: &mut include_trace::Trace,
    ) -> Option<PathBuf> {
        if self.snapshot_lookup.is_some() {
            let paths = self.configured_search(root_key, active_search);
            return self
                .snapshot_include_key(root_key, filename, &paths)
                .map(PathBuf::from);
        }
        if self.virtual_roots.contains(root_key) {
            return None;
        }
        if self.overlay_only {
            let paths = self.configured_search(root_key, active_search);
            let mut indices = vec![];
            let candidates =
                self.overlay_candidates_indexed(root_key, filename, &paths, |i| indices.push(i));
            let mut selected = None;
            for (i, candidate) in indices.into_iter().zip(&candidates) {
                selected = self.overlay_match_key(candidate);
                trace.attempt(Path::new(candidate), &paths, i, selected.is_some());
                if selected.is_some() {
                    break;
                }
            }
            self.dependency_candidates
                .entry(root_key.to_owned())
                .or_default()
                .keys
                .extend(candidates);
            return selected.map(PathBuf::from);
        }
        let paths = self.configured_search(root_key, active_search);
        self.resolve_host_file(root_key, filename, &paths, &[], Some(trace))
    }

    /// Resolve the ordered names and watch every explicit candidate, even
    /// those shadowed by the first match. A scoped file never falls back to a
    /// suffix search through other roots' unsaved documents.
    fn resolve_host_file(
        &mut self,
        root: &str,
        name: &str,
        paths: &[PathBuf],
        suffixes: &[&str],
        mut trace: Option<&mut include_trace::Trace>,
    ) -> Option<PathBuf> {
        let including = root;
        let scoped = self.root_search_paths.contains_key(root);
        let guards = self
            .dependency_candidates
            .entry(root.to_owned())
            .or_default();
        let mut selected = None;
        let known = std::cell::OnceCell::new();
        let mut visit = |filename: &str| {
            let relative = PathBuf::from(normalize_separators(filename));
            let candidates = include_resolver::source_candidates(including, &relative, paths);
            // Extensionless directory inputs and foreign drives have different
            // search and observation paths in the general resolver.
            if scoped && include_resolver::file_candidates_match(including, &relative) {
                for (i, path) in candidates.enumerate() {
                    if selected.is_none() && !filename.is_empty() {
                        selected = include_resolver::resolve_and_record(&path, guards, |key| {
                            self.docs.contains_key(key)
                        });
                        if let Some(trace) = trace.as_deref_mut() {
                            trace.attempt(&path, paths, i, selected.is_some());
                        }
                    } else {
                        guards.observe(&path);
                    }
                }
            } else {
                for path in candidates {
                    guards.observe(&path);
                }
                if selected.is_none() {
                    let known = known.get_or_init(|| self.docs.keys().cloned().collect());
                    selected = if scoped {
                        resolve_scoped_include_path(filename, including, paths, Some(known))
                    } else {
                        resolve_include_path(filename, including, paths, Some(known))
                    };
                }
            }
        };
        visit(name);
        if Path::new(name).extension().is_none() {
            for suffix in suffixes {
                visit(&format!("{name}{suffix}"));
            }
        }
        selected
    }

    /// Workspace key for a resolved include. Overlay keys stay as stored.
    fn include_key(&self, path: &Path) -> String {
        if self.overlay_only {
            let candidate = overlay_path_key(path);
            self.overlay_match_key(&candidate).unwrap_or(candidate)
        } else {
            path_key(path)
        }
    }

    fn snapshot_include_key(
        &mut self,
        including_key: &str,
        filename: &str,
        paths: &[PathBuf],
    ) -> Option<String> {
        use crate::engine::comparison::compare_snapshots::tree_parent;
        if filename.is_empty() {
            return None;
        }
        let lookup = self.snapshot_lookup.as_mut().expect("snapshot lookup");
        let mut candidates = vec![lookup.path(tree_parent(including_key), filename)];
        candidates.extend(
            paths
                .iter()
                .map(|path| lookup.path(&path.to_string_lossy(), filename)),
        );
        for candidate in candidates {
            let Some(candidate) = candidate else {
                lookup.refuse(
                    filename,
                    "Historical include leaves the selected repository",
                );
                return None;
            };
            if lookup.contains(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    /// Resolve separator aliases to one supplied key. Ambiguous aliases do
    /// not establish a file identity for a map-only compilation unit.
    fn overlay_match_key(&self, candidate: &str) -> Option<String> {
        let mut matched = None;
        for key in self.docs.keys() {
            if overlay_key(key) == candidate {
                if matched.is_some() {
                    return None;
                }
                matched = Some(key.clone());
            }
        }
        matched
    }

    fn overlay_candidates(
        &self,
        including_key: &str,
        filename: &str,
        active_search: &[PathBuf],
    ) -> Vec<String> {
        self.overlay_candidates_indexed(including_key, filename, active_search, |_| {})
    }
    fn overlay_candidates_indexed(
        &self,
        including_key: &str,
        filename: &str,
        active_search: &[PathBuf],
        mut retained: impl FnMut(usize),
    ) -> Vec<String> {
        let name = overlay_key(filename);
        if name.is_empty() {
            return Vec::new();
        }
        let mut candidates = Vec::new();
        retained(0);
        if overlay_absolute(&name) {
            candidates.push(name);
        } else {
            match overlay_parent(including_key) {
                Some(parent) => candidates.push(overlay_join(&parent, &name)),
                None => candidates.push(name.clone()),
            }
            for (i, dir) in active_search.iter().enumerate() {
                let candidate = overlay_join(&overlay_path_key(dir), &name);
                if !candidates.contains(&candidate) {
                    retained(i + 1);
                    candidates.push(candidate);
                }
            }
        }
        candidates
    }

    /// Match the explicit sibling/search-folder candidates to exact supplied keys.
    fn overlay_include_key(
        &self,
        including_key: &str,
        filename: &str,
        search: &[PathBuf],
    ) -> Option<String> {
        self.overlay_candidates(including_key, filename, search)
            .into_iter()
            .find_map(|candidate| self.overlay_match_key(&candidate))
    }

    fn resolve_companion_from_root(
        &mut self,
        root_key: &str,
        name: &str,
        extra_suffixes: &[&str],
    ) -> Option<PathBuf> {
        if self.virtual_roots.contains(root_key) {
            return None;
        }
        let joined = self.spliced_source(root_key);
        if self.overlay_only {
            let paths = self.configured_search(root_key, &joined.include_search);
            self.record_candidates(root_key, name, &paths);
            if let Some(key) = self.overlay_include_key(root_key, name, &paths) {
                return Some(PathBuf::from(key));
            }
            if Path::new(name).extension().is_some() {
                return None;
            }
            for suffix in extra_suffixes {
                self.record_candidates(root_key, &format!("{name}{suffix}"), &paths);
                if let Some(key) =
                    self.overlay_include_key(root_key, &format!("{name}{suffix}"), &paths)
                {
                    return Some(PathBuf::from(key));
                }
            }
            return None;
        }
        let mut paths = self.root_paths(root_key).to_vec();
        let directories: Vec<_> = joined
            .include_search
            .iter()
            .filter(|path| path.is_dir())
            .cloned()
            .collect();
        paths = append_unique(&paths, &directories);
        self.resolve_host_file(root_key, name, &paths, extra_suffixes, None)
    }

    fn standalone_model_for_splice(
        &mut self,
        key: &str,
        spliced: &Arc<SplicedSource>,
    ) -> Option<Arc<Model>> {
        let doc = self.docs.get(key)?;
        let mut trace = None;
        let capture = (spliced.is_root_segment(key)
            && spliced.execution_inputs.is_none()
            && spliced.limit.is_none()
            && spliced.refusal.is_none()
            && !self.expand.contains_key(key))
        .then_some(&mut trace);
        let model = Arc::clone(doc.model_capturing(self.cancellation.clone(), capture)?);
        if let Some(trace) = trace {
            self.macro_trace = PendingMacroTrace::original(key, &model, trace);
        }
        Some(model)
    }

    fn build_companions(&mut self, root_key: &str) -> Vec<CompanionRecord> {
        let spliced = self.spliced_source(root_key);
        let Some(root) = self.docs.get(root_key).map(|doc| doc.source.clone()) else {
            return Vec::new();
        };
        let cut = self.records.get(root_key).and_then(fatal_include_cut);
        let (cut_source, model) = if self.root_analyses.contains_key(root_key) {
            let Some(model) = self.effective_model_at(root_key).cloned() else {
                return Vec::new();
            };
            (None, model)
        } else if let Some(cut) = cut {
            let text = root[..(cut as usize).min(root.len())].to_string();
            let model = Arc::new(crate::engine::language::parser::parse_with_budget(
                &text,
                &mut self.macro_budget(root_key),
            ));
            (Some(text), model)
        } else {
            let Some(model) = self.standalone_model_for_splice(root_key, &spliced) else {
                return Vec::new();
            };
            (None, model)
        };
        let source = cut_source.as_deref().unwrap_or(&model.source);
        let stem = Path::new(root_key)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let convention = [
            (
                CompanionKind::SteadyStateFile,
                format!("{stem}_steadystate.m"),
            ),
            (
                CompanionKind::PriorRestrictions,
                format!("{stem}_prior_restrictions.m"),
            ),
            (CompanionKind::RunScript, format!("run_{stem}.m")),
        ];
        let identity = if self.overlay_only {
            companion::CompanionIdentity::Supplied
        } else {
            companion::CompanionIdentity::Host
        };
        let completed = self.macro_trace.as_ref().and_then(|pending| {
            let original = model.macro_source.as_deref()?;
            if cut.is_none()
                && pending.root == root_key
                && matches!(pending.owner, TraceOwner::Original(_))
                && pending.matches(&spliced, model.macro_work_limit)
            {
                pending.trace.companion_tokens(original)
            } else {
                None
            }
        });
        let sites = companion::sites(source, &model, completed);
        companion::harvest(source, &sites, &convention, identity, |name, extra| {
            self.resolve_companion_from_root(root_key, name, extra)
        })
    }

    /// Resolve files only when the shared macro walker executes their site.
    fn walk_graph(&mut self, root_key: &str) -> IncludeWalk {
        self.dependency_candidates.remove(root_key);
        let mut records = IncludeRecords::default();
        let mut targets = IncludeTargets::default();
        let mut active_search = Vec::new();
        let mut seen_sites = HashSet::new();
        let mut budget = self.macro_budget(root_key);
        let source = match self
            .docs
            .get(root_key)
            .expect("loaded root")
            .macro_source(&mut budget)
        {
            Ok(source) => source,
            Err(error) => {
                return IncludeWalk {
                    records,
                    proof: crate::engine::language::macro_expand::failed_macro_file_proof(
                        root_key, error, budget,
                    ),
                    targets,
                    search: active_search,
                };
            }
        };
        let analysis = self.root_analyses.get(root_key).cloned();
        targets.override_provenance = analysis.as_ref().is_some_and(|analysis| {
            analysis
                .overrides
                .iter()
                .any(|choice| matches!(choice.operation, AnalysisOverride::Definition { .. }))
        });
        let mut proof = crate::engine::language::macro_expand::walk_macro_source_with_budget(
            root_key,
            &source,
            budget,
            analysis,
            |mut event| {
                if event.failure.is_some() {
                    targets.trace.route(&event, None);
                    targets.trace.begin(&mut event, "", 0);
                    return None;
                }
                if !event.certain {
                    if matches!(
                        event.directive,
                        crate::engine::language::macro_expand::MacroFileDirective::Include(_)
                    ) {
                        targets.trace.route(&event, None);
                        note_unresolved(&mut targets, (event.file.to_string(), event.span));
                    }
                    return None;
                }
                if let crate::engine::language::macro_expand::MacroFileDirective::IncludePath(
                    path,
                ) = event.directive
                {
                    if let Some(lookup) = &mut self.snapshot_lookup {
                        let Some(directory) = lookup.path(
                            crate::engine::comparison::compare_snapshots::tree_parent(root_key),
                            path,
                        ) else {
                            lookup.refuse(
                                path,
                                "Historical include folder leaves the selected repository",
                            );
                            return None;
                        };
                        if path.is_empty() || !lookup.directory_exists(&directory) {
                            return None;
                        }
                        active_search = append_unique(&active_search, &[PathBuf::from(directory)]);
                        return Some(crate::engine::language::macro_expand::MacroFileLoad::Path);
                    }
                    // A refusal still records the missing directory for E304.
                    // Retain its written route before resolving a directory link.
                    let added = if path.is_empty() {
                        PathBuf::new()
                    } else {
                        let candidates = self
                            .dependency_candidates
                            .entry(root_key.to_owned())
                            .or_default();
                        if self.overlay_only {
                            let added = PathBuf::from(overlay_includepath_key(root_key, path));
                            candidates.keys.insert(overlay_path_key(&added));
                            added
                        } else {
                            candidates.observe(&written_includepath(root_key, path))
                        }
                    };
                    let valid = if self.overlay_only {
                        !path.is_empty() && self.overlay_directory_exists(root_key, path)
                    } else {
                        !path.is_empty() && added.is_dir()
                    };
                    if !valid {
                        return None;
                    }
                    targets.trace.path(&added, event.file, event.span);
                    active_search = append_unique(&active_search, &[added]);
                    return Some(crate::engine::language::macro_expand::MacroFileLoad::Path);
                }
                let crate::engine::language::macro_expand::MacroFileDirective::Include(filename) =
                    event.directive
                else {
                    return None;
                };
                let filename = filename.to_string();
                let site = (event.file.to_string(), event.span);
                let root_span = event
                    .parents
                    .first()
                    .map(|(_, span)| *span)
                    .unwrap_or(event.span);
                targets
                    .trace
                    .begin(&mut event, &filename, self.root_paths(root_key).len());
                let Some(path) =
                    self.resolve_filename(root_key, &filename, &active_search, &mut targets.trace)
                else {
                    targets.trace.route(&event, None);
                    note_resolved(&mut targets, site.clone(), filename.clone(), &event, false);
                    note_unresolved(&mut targets, site);
                    if seen_sites.insert((event.file.to_string(), event.span)) {
                        let mut searched = Vec::new();
                        if let Some(parent) = Path::new(root_key).parent() {
                            searched.push(parent.display().to_string());
                        }
                        for path in self.configured_search(root_key, &active_search) {
                            let display = path.display().to_string();
                            if !searched.contains(&display) {
                                searched.push(display);
                            }
                        }
                        records.unresolved.push(UnresolvedInclude {
                            filename: filename.clone(),
                            span: root_span,
                            included_from: (!event.parents.is_empty())
                                .then(|| file_basename(event.file)),
                            searched,
                            site: IncludeSite {
                                file: event.file.to_string(),
                                span: event.span,
                            },
                            chain: event
                                .parents
                                .iter()
                                .map(|(file, span)| IncludeSite {
                                    file: file.clone(),
                                    span: *span,
                                })
                                .collect(),
                        });
                    }
                    return None;
                };
                let target = self.include_key(&path);
                targets.trace.selected(&target);
                note_resolved(&mut targets, site.clone(), target.clone(), &event, true);
                if !records.resolved.iter().any(|record| record.path == path) {
                    records.resolved.push(ResolvedInclude {
                        filename,
                        span: event.span,
                        path,
                    });
                }
                let read = self.source_for_key(&target, event.budget);
                targets
                    .trace
                    .route(&event, matches!(&read, Ok(Some(_))).then_some(&target));
                let _source = match read {
                    Ok(Some(source)) => source,
                    Ok(None) => return None,
                    Err(MacroEvalError::Limit(limit)) => {
                        return Some(crate::engine::language::macro_expand::MacroFileLoad::Limit(
                            limit,
                        ));
                    }
                    Err(_) => {
                        return Some(crate::engine::language::macro_expand::MacroFileLoad::Limit(
                            "iteration work",
                        ));
                    }
                };
                targets.trace.acquired();
                targets.acquired_sites.insert(site);
                let source = match self
                    .docs
                    .get(&target)
                    .expect("acquired include")
                    .macro_source(event.budget)
                {
                    Ok(source) => source,
                    Err(MacroEvalError::Limit(name)) => {
                        return Some(crate::engine::language::macro_expand::MacroFileLoad::Limit(
                            name,
                        ));
                    }
                    Err(_) => return None,
                };
                Some(
                    crate::engine::language::macro_expand::MacroFileLoad::Source {
                        file: target,
                        source,
                    },
                )
            },
        );
        targets.loop_occurrences = std::mem::take(&mut proof.loop_occurrences);
        let included = records
            .resolved
            .iter()
            .map(|record| self.include_key(&record.path))
            .filter(|file| file != root_key)
            .collect();
        self.include_owners.insert(root_key.to_string(), included);
        IncludeWalk {
            records,
            proof,
            targets,
            search: active_search,
        }
    }

    fn spliced_source(&mut self, key: &str) -> Arc<SplicedSource> {
        if let Some(source) = self.spliced.get(key) {
            return Arc::clone(source);
        }
        // Loading an executed include can invalidate other roots. Publish the
        // records and joined source only after the ordered walk has finished.
        let IncludeWalk {
            records,
            mut proof,
            targets,
            search: include_search,
        } = self.walk_graph(key);
        let result = self.splice_with_map(
            key,
            &proof.sites,
            &targets,
            &mut Vec::new(),
            None,
            &mut proof.budget,
        );
        let (pieces, mut splice_limit) = match result {
            Ok(pieces) => (pieces, None),
            Err(MacroEvalError::Limit(limit)) => {
                let span = proof
                    .sites
                    .iter()
                    .filter_map(|(file, span)| (file == key).then_some(*span))
                    .min_by_key(|span| span.start)
                    .unwrap_or_default();
                (self.splice_limit_prefix(key, span), Some((span, limit)))
            }
            Err(_) => (
                self.splice_limit_prefix(key, Span::default()),
                Some((Span::default(), "iteration work")),
            ),
        };
        let (text, segments, gaps) = pieces;
        let mut preparation_budget = self.macro_budget(key);
        let macro_source = if self
            .docs
            .get(key)
            .is_some_and(|doc| doc.source.as_str() == text)
        {
            self.docs
                .get(key)
                .expect("loaded root")
                .macro_source(&mut proof.budget)
        } else {
            preparation_budget
                .spend_work(text.len().max(1))
                .and_then(|()| {
                    let source = Arc::new(text.clone());
                    if proof.complete && splice_limit.is_none() && records.unresolved.is_empty() {
                        MacroSource::from_completed_splice(source, &mut preparation_budget)
                    } else {
                        MacroSource::build(source, &mut preparation_budget)
                    }
                })
        };
        #[cfg(test)]
        let macro_source_preparation_work =
            preparation_budget.work_limit().get() - preparation_budget.remaining_work();
        let macro_source = match macro_source {
            Ok(source) => Some(source),
            Err(MacroEvalError::Limit(name)) => {
                splice_limit.get_or_insert((Span::default(), name));
                None
            }
            Err(_) => None,
        };
        let execution_inputs = match self
            .root_analyses
            .get(key)
            .map(|analysis| {
                crate::engine::language::expand::map_execution_inputs(
                    Arc::clone(analysis),
                    &segments,
                    &mut proof.budget,
                )
            })
            .transpose()
        {
            Ok(inputs) => inputs,
            Err(MacroEvalError::Limit(name)) => {
                splice_limit.get_or_insert((Span::default(), name));
                None
            }
            Err(_) => None,
        }; // Execution errors precede the work needed to join their retained text.
        // A later splice stop must not replace an earlier refusal or miss.
        let actual_limit = proof
            .limit
            .as_ref()
            .map(|(file, span, limit)| {
                (
                    IncludeSite {
                        file: file.clone(),
                        span: *span,
                    },
                    *limit,
                    proof
                        .stop_chain
                        .iter()
                        .map(|(file, span)| IncludeSite {
                            file: file.clone(),
                            span: *span,
                        })
                        .collect(),
                )
            })
            .or_else(|| {
                if proof.refusal.is_some() || !records.unresolved.is_empty() {
                    return None;
                }
                let (span, limit) = splice_limit?;
                let failure = targets.splice_failure.borrow();
                let site = failure
                    .as_ref()
                    .map(|(site, _)| site.clone())
                    .unwrap_or(IncludeSite {
                        file: key.to_string(),
                        span,
                    });
                let call = failure.as_ref().and_then(|(_, call)| *call);
                let chain = Self::splice_call_chain(&targets, call);
                Some((site, limit, chain))
            });
        let limit_site = actual_limit.as_ref().map(|(site, _, _)| site.clone());
        let stop_chain = actual_limit
            .as_ref()
            .map(|(_, _, chain)| chain.clone())
            .unwrap_or_else(|| {
                proof
                    .stop_chain
                    .iter()
                    .map(|(file, span)| IncludeSite {
                        file: file.clone(),
                        span: *span,
                    })
                    .collect()
            });
        let limit = actual_limit.map(|(site, limit, _)| {
            let span = if site.file == key {
                site.span
            } else {
                proof
                    .sites
                    .iter()
                    .filter_map(|(file, span)| (file == key).then_some(*span))
                    .min_by_key(|span| span.start)
                    .unwrap_or_default()
            };
            IncompleteReason {
                span,
                code: "I211",
                message: crate::engine::language::macro_expand::i211_limit_message(
                    limit,
                    proof.budget.work_limit(),
                ),
                limit_name: Some(limit),
                limit_ceiling: proof.budget.limit_ceiling(limit),
            }
        });
        let targets_complete = targets
            .sites
            .values()
            .all(|plan| !plan.unresolved && !plan.hits.is_empty());
        let navigation_available = proof.complete && targets_complete && limit.is_none();
        // Include availability is separate from macro syntax/evaluation. An
        // executed malformed file still needs its normal diagnostics. The
        // original file walk owns availability: the joined buffer can retain
        // dormant includes and synthetic headers whose values are metadata.
        // Model/preview expansion checks that buffer with the same metadata.
        let includes_complete = records.unresolved.is_empty()
            && targets_complete
            && limit.is_none()
            && (proof.complete
                || macro_source.as_ref().is_some_and(|source| {
                    !source.tokens.iter().any(|token| {
                        token.kind == crate::engine::language::lexer::TokenKind::MacroDir
                            && crate::engine::language::macro_expand::directive_name(
                                token.text(&source.normalized),
                            )
                            .eq_ignore_ascii_case("include")
                    })
                }));
        let incomplete_execution = !proof.complete || !includes_complete || limit.is_some();
        let availability: Arc<[MacroAvailabilityRegion]> = proof.availability.into();
        let (availability_index, availability_cause) =
            match MacroAvailabilityIndex::build(Arc::clone(&availability), &mut proof.budget) {
                Ok(index) => (index, None),
                Err(error) => (
                    Arc::default(),
                    Some(match error {
                        MacroEvalError::Limit("request cancelled")=>"Source availability indexing was cancelled. Written source rows remain available, but configured availability is unknown.".into(),
                        MacroEvalError::Limit("iteration work")=>format!("Source availability indexing reached its work allowance of {} work units. Written source rows remain available, but configured availability is unknown.",proof.budget.work_limit().get()),
                        MacroEvalError::Limit(limit)=>format!("Source availability indexing reached the {limit} limit. Written source rows remain available, but configured availability is unknown."),
                        _=>"Source availability could not be indexed. Written source rows remain available, but configured availability is unknown.".into(),
                    }),
                ),
            };
        let acquired_include_sites = targets.acquired_sites;
        let source = Arc::new(SplicedSource {
            #[cfg(test)]
            work_used: proof.budget.work_limit().get() - proof.budget.remaining_work(),
            text,
            segments,
            gaps,
            includes_complete,
            navigation_available,
            include_search,
            limit,
            limit_site,
            stop_chain,
            refusal: proof.refusal,
            emitted_prefix: incomplete_execution.then_some(proof.output),
            macro_messages: proof.messages,
            execution_inputs,
            macro_source,
            #[cfg(test)]
            macro_source_preparation_work,
            macro_complete: proof.complete,
            applications: proof.applications,
            application_failures: proof.application_failures,
            availability_index,
            availability_cause,
            acquired_include_sites,
            include_trace: targets.trace,
        });
        self.records.insert(key.to_string(), records);
        self.spliced.insert(key.to_string(), Arc::clone(&source));
        source
    }

    /// Written ownership of the first macro refusal, independent of a splice.
    pub(crate) fn macro_file_refusal(
        &mut self,
        uri: &str,
    ) -> Option<crate::engine::language::macro_expand::MacroFileRefusal> {
        let key = self.ensure_loaded(uri)?;
        self.spliced_source(&key).refusal.clone()
    }

    /// Written cause and include chain for one incomplete result. Evaluator
    /// stops can be outside the retained splice, so their receipt owns location.
    pub(crate) fn incomplete_cause_origin(
        &mut self,
        root: &str,
        span: Span,
        code: &str,
    ) -> (Option<IncludeSite>, Vec<IncludeSite>) {
        let Some(key) = self.ensure_loaded(root) else {
            return (None, Vec::new());
        };
        let source = self.spliced_source(&key);
        if code == "I211"
            && let Some(site) = &source.limit_site
        {
            return (Some(site.clone()), source.stop_chain.clone());
        }
        if let Some((file, written, actual, _)) = &source.refusal
            && *actual == code
        {
            return (
                Some(IncludeSite {
                    file: file.clone(),
                    span: *written,
                }),
                source.stop_chain.clone(),
            );
        }
        if code == "E061"
            && let Some(miss) = self
                .records
                .get(&key)
                .and_then(|records| records.unresolved.iter().find(|miss| miss.span == span))
        {
            return (Some(miss.site.clone()), miss.chain.clone());
        }
        (self.mapped_incomplete_origin(root, span), Vec::new())
    }

    pub(crate) fn mapped_incomplete_origin(
        &mut self,
        root: &str,
        span: Span,
    ) -> Option<IncludeSite> {
        let key = self.ensure_loaded(root)?;
        let source = self.spliced_source(&key);
        self.map_effective_origin(root, span)
            .map(|(file, mut written)| {
                // A span that crosses splice pieces has no continuous written end,
                // even when its first byte maps to a valid root-file position.
                let continuous = source.segments.iter().any(|segment| {
                    segment.file.as_deref() == Some(file.as_str())
                        && segment.spliced.start <= span.start
                        && span.end <= segment.spliced.end
                        && written.end <= segment.origin.end
                });
                if !continuous {
                    let first_character = self
                        .docs
                        .get(&file)
                        .and_then(|document| {
                            let source = crate::engine::language::parser::normalize_newlines(
                                &document.source,
                            );
                            source
                                .get(written.start as usize..)?
                                .chars()
                                .next()
                                .map(char::len_utf8)
                        })
                        .unwrap_or(0);
                    written.end = written.start + first_character as u32;
                }
                IncludeSite {
                    file,
                    span: written,
                }
            })
    }

    pub(crate) fn macro_file_limit(
        &mut self,
        root: &str,
    ) -> Option<(IncludeSite, IncompleteReason, Vec<IncludeSite>)> {
        let key = self.ensure_loaded(root)?;
        let source = self.spliced_source(&key);
        Some((
            source.limit_site.clone()?,
            source.limit.clone()?,
            source.stop_chain.clone(),
        ))
    }

    /// Retain a small written prefix when an include cannot be safely joined.
    fn splice_limit_prefix(&self, key: &str, span: Span) -> SplicedPieces {
        let Some(source) = self.docs.get(key).map(|doc| doc.source.as_str()) else {
            return (String::new(), Vec::new(), Vec::new());
        };
        let end = (span.end as usize).min(source.len());
        let end = if end <= crate::engine::language::macro_expr::STRING_CAP {
            end
        } else {
            0
        };
        let text = source[..end].to_string();
        let segments = if end == 0 {
            Vec::new()
        } else {
            vec![SpliceSegment {
                spliced: Span::new(0, end),
                file: Some(key.to_string()),
                origin: Span::new(0, end),
                line: 1,
                evaluation: None,
            }]
        };
        (text, segments, Vec::new())
    }

    /// Spliced offsets where the next byte belongs to a different written file.
    pub(crate) fn source_file_cuts(&mut self, uri: &str) -> Vec<u32> {
        let Some(key) = self.ensure_loaded(uri) else {
            return Vec::new();
        };
        let spliced = self.spliced_source(&key);
        let mut cuts = Vec::new();
        let mut previous = None;
        for segment in &spliced.segments {
            if segment.spliced.is_empty() {
                continue;
            }
            if previous.is_some() && previous != Some(segment.file.as_deref()) {
                cuts.push(segment.spliced.start);
            }
            previous = Some(segment.file.as_deref());
        }
        cuts
    }

    /// Spliced spans owned by executed includes, not the root file.
    pub(crate) fn source_include_spans(
        &mut self,
        uri: &str,
    ) -> Vec<crate::engine::language::span::Span> {
        let Some(key) = self.ensure_loaded(uri) else {
            return Vec::new();
        };
        let spliced = self.spliced_source(&key);
        spliced
            .segments
            .iter()
            .filter(|segment| {
                !segment.spliced.is_empty()
                    && segment
                        .file
                        .as_deref()
                        .is_some_and(|file| file != key.as_str())
            })
            .map(|segment| segment.spliced)
            .collect()
    }

    /// Leftover include-directive ranges for the source-layout preview.
    pub(crate) fn source_layout_gaps(
        &mut self,
        uri: &str,
    ) -> Vec<crate::engine::language::macro_expand::SourceLayoutGap> {
        let Some(key) = self.ensure_loaded(uri) else {
            return Vec::new();
        };
        self.spliced_source(&key).gaps.clone()
    }

    /// Written line of each spliced piece, for save-text line numbers.
    pub(crate) fn source_line_segments(
        &mut self,
        uri: &str,
    ) -> Vec<(crate::engine::language::span::Span, u32)> {
        let Some(key) = self.ensure_loaded(uri) else {
            return Vec::new();
        };
        self.spliced_source(&key)
            .segments
            .iter()
            .filter(|segment| !segment.spliced.is_empty())
            .map(|segment| (segment.spliced, segment.line))
            .collect()
    }

    /// Evaluate original expressions at the points removed by include splicing.
    pub(crate) fn source_evaluations(
        &mut self,
        uri: &str,
    ) -> Vec<crate::engine::language::macro_expand::MacroReplay> {
        let Some(key) = self.ensure_loaded(uri) else {
            return Vec::new();
        };
        let source = self.spliced_source(&key);
        crate::engine::language::expand::splice_evaluations_configured(
            &source.segments,
            source
                .execution_inputs
                .as_ref()
                .is_some_and(|inputs| inputs.analysis.selection.preview),
        )
    }

    fn splice_call_chain(targets: &IncludeTargets, call: Option<usize>) -> Vec<IncludeSite> {
        let Some(call) = call else {
            return Vec::new();
        };
        let Some(hit) = targets
            .sites
            .values()
            .flat_map(|plan| &plan.hits)
            .find(|hit| hit.call == call)
        else {
            return Vec::new();
        };
        hit.parent_calls
            .iter()
            .copied()
            .chain(std::iter::once(call))
            .filter_map(|call| {
                targets.sites.iter().find_map(|((file, span), plan)| {
                    plan.hits
                        .iter()
                        .any(|hit| hit.call == call)
                        .then(|| IncludeSite {
                            file: file.clone(),
                            span: *span,
                        })
                })
            })
            .collect()
    }

    /// Splice only executed sites, using the targets selected in execution order.
    /// Dormant directives stay in place so ordinary branch expansion skips them.
    fn splice_with_map(
        &self,
        key: &str,
        sites: &HashSet<(String, Span)>,
        targets: &IncludeTargets,
        stack: &mut Vec<String>,
        call: Option<usize>,
        budget: &mut MacroBudget,
    ) -> Result<SplicedPieces, MacroEvalError> {
        let result = self.splice_call_with_map(key, sites, targets, stack, call, budget);
        if result.is_err() {
            targets.splice_failure.borrow_mut().get_or_insert_with(|| {
                (
                    IncludeSite {
                        file: key.to_string(),
                        span: Span::new(
                            0,
                            self.docs.get(key).map(|doc| doc.source.len()).unwrap_or(0),
                        ),
                    },
                    call,
                )
            });
        }
        result
    }

    fn splice_call_with_map(
        &self,
        key: &str,
        sites: &HashSet<(String, Span)>,
        targets: &IncludeTargets,
        stack: &mut Vec<String>,
        call: Option<usize>,
        budget: &mut MacroBudget,
    ) -> Result<SplicedPieces, MacroEvalError> {
        let Some(source) = self.docs.get(key).map(|document| document.source.as_str()) else {
            return Ok((String::new(), Vec::new(), Vec::new()));
        };
        budget.spend_work(sites.len().saturating_add(1))?;
        if !sites.iter().any(|(file, _)| file == key) {
            // No executed include can change this file's text. Copy the
            // immutable leaf once instead of running replacement assembly.
            budget.spend_work(source.len().saturating_add(key.len()).saturating_add(1))?;
            let span = Span::new(0, source.len());
            return Ok((
                source.to_owned(),
                vec![SpliceSegment {
                    spliced: span,
                    file: Some(key.to_owned()),
                    origin: span,
                    line: 1,
                    evaluation: None,
                }],
                Vec::new(),
            ));
        }
        if stack.len() > crate::engine::language::macro_expr::EXEC_DEPTH_CAP {
            return Err(MacroEvalError::Limit("execution depth"));
        }
        budget.spend_work(source.len().max(1))?;
        stack.push(key.to_string());
        let mut replacements = Vec::new();
        let mut seen_spans = HashSet::new();
        let mut claimed_loops: Vec<Span> = Vec::new();
        let mut series = Vec::new();
        budget.spend_work(sites.len().max(1))?;
        let written_sites = written_include_sites(key, sites);
        for span in &written_sites {
            let Some(plan) = targets.sites.get(&(key.to_string(), *span)) else {
                continue;
            };
            let hits: Vec<_> = hits_for_call(plan, call).collect();
            if hits.is_empty() {
                continue;
            }
            let mut varies = false;
            for hit in hits.iter().skip(1) {
                if !Self::same_call_shape(hits[0], hit, targets, 0, budget)? {
                    varies = true;
                    break;
                }
            }
            if varies {
                series.push(*span);
            }
        }
        let mut grouped: Vec<Span> = Vec::new();
        for &span in &series {
            budget.spend_work(grouped.len() + claimed_loops.len() + 1)?;
            if grouped.contains(&span) {
                continue;
            }
            if claimed_loops
                .iter()
                .any(|claimed| claimed.start <= span.start && span.end <= claimed.end)
            {
                continue;
            }
            let loops =
                crate::engine::language::macro_expand::loops_containing(source, span, budget)?;
            let Some(outer) = loops.first() else {
                let site = (key.to_string(), span);
                let Some(plan) = targets.sites.get(&site) else {
                    continue;
                };
                let hits: Vec<_> = hits_for_call(plan, call).collect();
                let (body, mut segments, gaps) =
                    self.concat_include_hits(&hits, sites, targets, stack, budget)?;
                prepend_evaluation(&mut segments, key, source, span, budget)?;
                replacements.push((span, body, segments, gaps));
                seen_spans.insert(span);
                grouped.push(span);
                continue;
            };
            let for_span = Span::new(outer.header.start as usize, outer.closer.end as usize);
            budget.spend_work(series.len().max(1))?;
            let group: Vec<Span> = series
                .iter()
                .copied()
                .filter(|site| for_span.start <= site.start && site.end <= for_span.end)
                .collect();
            let (body, segments, gaps) = self.unroll_loop_includes(
                key,
                source,
                &loops,
                sites,
                targets,
                stack,
                call,
                &[],
                budget,
            )?;
            replacements.push((for_span, body, segments, gaps));
            claimed_loops.push(for_span);
            seen_spans.insert(for_span);
            for site in group {
                seen_spans.insert(site);
                grouped.push(site);
            }
        }
        budget.spend_work(sites.len().saturating_mul(claimed_loops.len() + 2).max(1))?;
        let stable_sites: Vec<Span> = written_sites
            .iter()
            .copied()
            .filter(|span| !seen_spans.contains(span))
            .filter(|span| {
                !claimed_loops
                    .iter()
                    .any(|claimed| claimed.start <= span.start && span.end <= claimed.end)
            })
            .collect();
        for span in stable_sites {
            seen_spans.insert(span);
            let site = (key.to_string(), span);
            let Some(plan) = targets.sites.get(&site) else {
                continue;
            };
            let Some(hit) = hits_for_call(plan, call).next() else {
                continue;
            };
            if !hit.resolved {
                continue;
            }
            let (body, mut segments, gaps) =
                self.splice_with_map(&hit.path, sites, targets, stack, Some(hit.call), budget)?;
            prepend_evaluation(&mut segments, key, source, span, budget)?;
            replacements.push((span, body, segments, gaps));
        }
        stack.pop();
        apply_replacements_mapped(source, replacements, Some(key.to_string()), budget)
    }

    fn concat_include_hits(
        &self,
        hits: &[&IncludeHit],
        sites: &HashSet<(String, Span)>,
        targets: &IncludeTargets,
        stack: &mut Vec<String>,
        budget: &mut MacroBudget,
    ) -> Result<SplicedPieces, MacroEvalError> {
        let mut text = String::new();
        let mut segments = Vec::new();
        let mut gaps = Vec::new();
        for hit in hits {
            let (body, nested, nested_gaps) =
                self.splice_with_map(&hit.path, sites, targets, stack, Some(hit.call), budget)?;
            budget.spend_work(body.len() + nested.len() + nested_gaps.len() + 1)?;
            let offset = text.len() as u32;
            for mut segment in nested {
                segment.spliced.start += offset;
                segment.spliced.end += offset;
                if segment.spliced.start < segment.spliced.end || segment.evaluation.is_some() {
                    segments.push(segment);
                }
            }
            for gap in nested_gaps {
                gaps.push(gap.shift(offset));
            }
            text.push_str(&body);
            if !text.ends_with('\n') {
                text.push('\n');
            }
        }
        Ok((text, segments, gaps))
    }

    #[allow(clippy::too_many_arguments)]
    fn unroll_loop_includes(
        &self,
        key: &str,
        source: &str,
        loops: &[crate::engine::language::macro_expand::ContainingLoop],
        sites: &HashSet<(String, Span)>,
        targets: &IncludeTargets,
        stack: &mut Vec<String>,
        call: Option<usize>,
        context: &[(Span, usize)],
        budget: &mut MacroBudget,
    ) -> Result<SplicedPieces, MacroEvalError> {
        let Some(outer) = loops.first() else {
            return Ok((String::new(), Vec::new(), Vec::new()));
        };
        if budget.exec_depth >= crate::engine::language::macro_expr::EXEC_DEPTH_CAP {
            return Err(MacroEvalError::Limit("execution depth"));
        }
        budget.exec_depth += 1;
        let keys = iteration_keys(key, outer.header, targets, call, context, budget)?;
        let mut text = String::new();
        let mut segments = Vec::new();
        let mut gaps = Vec::new();
        push_evaluation(&mut segments, 0, key, source, outer.header, budget)?;
        for iteration in keys {
            push_loop_input(
                &mut segments,
                text.len(),
                key,
                source,
                outer.header,
                &iteration.input,
                budget,
            )?;
            push_generated(
                &mut text,
                &mut segments,
                &one_shot_header_budget(&outer.variables, budget)?,
                key,
                outer.header,
                source,
                budget,
            )?;
            self.copy_loop_body(
                key,
                source,
                outer.body_start,
                outer.body_end,
                outer.header,
                iteration.frame,
                context,
                sites,
                targets,
                stack,
                call,
                &mut text,
                &mut segments,
                &mut gaps,
                budget,
            )?;
            push_generated(
                &mut text,
                &mut segments,
                "@#endfor\n",
                key,
                outer.closer,
                source,
                budget,
            )?;
        }
        if targets.override_provenance {
            // Close the private provenance scope for this original loop. The
            // replay key stack also distinguishes recursive include visits.
            let marker = crate::engine::language::macro_expand::FOR_END_ORIGIN_PREFIX;
            budget.spend_work(key.len().saturating_add(marker.len()).saturating_add(1))?;
            segments.push(SpliceSegment {
                spliced: Span::new(text.len(), text.len()),
                file: Some(key.to_owned()),
                origin: outer.header,
                line: segments.first().map_or(1, |segment| segment.line),
                evaluation: Some(marker.to_owned()),
            });
        }
        budget.exec_depth -= 1;
        Ok((text, segments, gaps))
    }

    /// Compare executed occurrences, not filenames. A recursive invocation may
    /// reach a different target or stop before a site reached by its caller.
    fn same_call_shape(
        left: &IncludeHit,
        right: &IncludeHit,
        targets: &IncludeTargets,
        depth: usize,
        budget: &mut MacroBudget,
    ) -> Result<bool, MacroEvalError> {
        budget.spend_work(left.path.len() + right.path.len() + targets.sites.len() + 1)?;
        if left.path != right.path || left.resolved != right.resolved {
            return Ok(false);
        }
        if depth > crate::engine::language::macro_expr::EXEC_DEPTH_CAP {
            return Err(MacroEvalError::Limit("execution depth"));
        }
        // Reconstructed loops carry evaluated inputs in private replay points.
        // Identical target paths do not make those values interchangeable.
        budget.spend_work(targets.loop_occurrences.len().max(1))?;
        let mut left_loops = targets
            .loop_occurrences
            .iter()
            .filter(|item| item.parent_call == Some(left.call));
        let mut right_loops = targets
            .loop_occurrences
            .iter()
            .filter(|item| item.parent_call == Some(right.call));
        loop {
            match (left_loops.next(), right_loops.next()) {
                (None, None) => break,
                (Some(a), Some(b)) => {
                    budget.spend_work(
                        a.input.len() + b.input.len() + a.context.len() + b.context.len() + 1,
                    )?;
                    if a.header != b.header
                        || a.id != b.id
                        || a.context != b.context
                        || a.input != b.input
                    {
                        return Ok(false);
                    }
                }
                _ => return Ok(false),
            }
        }
        let mut written_plans: Vec<_> = targets
            .sites
            .iter()
            .filter_map(|((owner, span), plan)| (owner == &left.path).then_some((*span, plan)))
            .collect();
        written_plans.sort_by_key(|(span, _)| (span.start, span.end));
        for (_, plan) in written_plans {
            budget.spend_work(plan.hits.len().max(1))?;
            let mut left_hits = hits_for_call(plan, Some(left.call));
            let mut right_hits = hits_for_call(plan, Some(right.call));
            loop {
                match (left_hits.next(), right_hits.next()) {
                    (None, None) => break,
                    (Some(a), Some(b))
                        if Self::same_call_shape(a, b, targets, depth + 1, budget)? => {}
                    _ => return Ok(false),
                }
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_loop_body(
        &self,
        key: &str,
        source: &str,
        from: u32,
        to: u32,
        header: Span,
        frame: usize,
        parent_context: &[(Span, usize)],
        sites: &HashSet<(String, Span)>,
        targets: &IncludeTargets,
        stack: &mut Vec<String>,
        call: Option<usize>,
        text: &mut String,
        segments: &mut Vec<SpliceSegment>,
        gaps: &mut Vec<crate::engine::language::macro_expand::SourceLayoutGap>,
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError> {
        budget.spend_work(parent_context.len() + sites.len() + 1)?;
        let mut context = parent_context.to_vec();
        context.push((header, frame));
        let mut cuts: Vec<(u32, u32, BodyCut)> = Vec::new();
        for span in written_include_sites(key, sites) {
            if span.start < from || span.end > to {
                continue;
            }
            let loops =
                crate::engine::language::macro_expand::loops_containing(source, span, budget)?;
            let nested = loops
                .iter()
                .position(|item| item.header == header)
                .and_then(|index| loops.get(index + 1));
            if let Some(nested) = nested {
                budget.spend_work(
                    cuts.len() + nested.variables.iter().map(String::len).sum::<usize>() + 1,
                )?;
                if !cuts
                    .iter()
                    .any(|(start, _, _)| *start == nested.header.start)
                {
                    cuts.push((
                        nested.header.start,
                        nested.closer.end,
                        BodyCut::Loop(nested.clone()),
                    ));
                }
                continue;
            }
            let Some(plan) = targets.sites.get(&(key.to_string(), span)) else {
                continue;
            };
            budget.spend_work(plan.hits.len().saturating_mul(context.len() + 1).max(1))?;
            let Some(hit) = hits_for_call(plan, call).find(|hit| in_iteration(hit, &context))
            else {
                continue;
            };
            if !hit.resolved {
                continue;
            }
            budget.spend_work(hit.path.len().max(1))?;
            cuts.push((
                span.start,
                span.end,
                BodyCut::Child(hit.path.clone(), hit.call),
            ));
        }
        cuts.sort_by_key(|(start, _, _)| *start);
        let mut cursor = from;
        for (start, end, cut) in cuts {
            if start < cursor || end > to {
                continue;
            }
            push_root_piece(
                text,
                segments,
                source,
                cursor as usize,
                start as usize,
                Some(key),
                budget,
            )?;
            let (body, nested, nested_gaps) = match cut {
                BodyCut::Loop(nested) => self.unroll_loop_includes(
                    key,
                    source,
                    &[nested],
                    sites,
                    targets,
                    stack,
                    call,
                    &context,
                    budget,
                )?,
                BodyCut::Child(path, child_call) => {
                    let (body, mut nested, gaps) = self.splice_with_map(
                        &path,
                        sites,
                        targets,
                        stack,
                        Some(child_call),
                        budget,
                    )?;
                    prepend_evaluation(&mut nested, key, source, Span { start, end }, budget)?;
                    (body, nested, gaps)
                }
            };
            budget.spend_work(body.len() + nested.len() + nested_gaps.len() + 1)?;
            let offset = text.len() as u32;
            for mut segment in nested {
                segment.spliced.start += offset;
                segment.spliced.end += offset;
                if segment.spliced.start < segment.spliced.end || segment.evaluation.is_some() {
                    segments.push(segment);
                }
            }
            for gap in nested_gaps {
                gaps.push(gap.shift(offset));
            }
            text.push_str(&body);
            if source.as_bytes().get(end as usize) == Some(&b'\n') {
                gaps.push(
                    crate::engine::language::macro_expand::SourceLayoutGap::Omit(Span::new(
                        text.len(),
                        text.len() + 1,
                    )),
                );
            } else if end > start
                && source.as_bytes().get(end as usize - 1) == Some(&b'\n')
                && !body.ends_with('\n')
            {
                let at = text.len();
                text.push('\n');
                gaps.push(
                    crate::engine::language::macro_expand::SourceLayoutGap::SyntheticNewline(
                        Span::new(at, at + 1),
                    ),
                );
            }
            cursor = end;
        }
        push_root_piece(
            text,
            segments,
            source,
            cursor as usize,
            to as usize,
            Some(key),
            budget,
        )?;
        Ok(())
    }
}

enum BodyCut {
    Loop(crate::engine::language::macro_expand::ContainingLoop),
    Child(String, usize),
}

/// A hash set proves membership; budgeted splice traversal follows written order.
/// Repeated executions stay in SitePlan.hits, in their recorded call order.
fn written_include_sites(key: &str, sites: &HashSet<(String, Span)>) -> Vec<Span> {
    let mut written: Vec<_> = sites
        .iter()
        .filter_map(|(file, span)| (file == key).then_some(*span))
        .collect();
    written.sort_by_key(|span| (span.start, span.end));
    written
}

/// Include calls in one execution of their written file.
fn hits_for_call(plan: &SitePlan, call: Option<usize>) -> impl Iterator<Item = &IncludeHit> {
    plan.hits
        .iter()
        .filter(move |hit| hit.parent_calls.last().copied() == call)
}

fn in_iteration(hit: &IncludeHit, context: &[(Span, usize)]) -> bool {
    context.iter().all(|entry| hit.iterations.contains(entry))
}

fn iteration_keys(
    file: &str,
    header: Span,
    targets: &IncludeTargets,
    call: Option<usize>,
    context: &[(Span, usize)],
    budget: &mut MacroBudget,
) -> Result<Vec<IncludeIteration>, MacroEvalError> {
    budget.spend_work(
        targets
            .loop_occurrences
            .len()
            .saturating_mul(context.len() + file.len() + 1)
            .max(1),
    )?;
    let mut keys = Vec::new();
    for occurrence in &targets.loop_occurrences {
        if occurrence.file != file || occurrence.header != header || occurrence.parent_call != call
        {
            continue;
        }
        budget.spend_work(context.len().saturating_mul(occurrence.context.len() + 1))?;
        if !context
            .iter()
            .all(|entry| occurrence.context.contains(entry))
        {
            continue;
        }
        budget.spend_work(occurrence.input.len() + 1)?;
        keys.push(IncludeIteration {
            frame: occurrence.id,
            input: occurrence.input.clone(),
        });
    }
    Ok(keys)
}

fn one_shot_header(variables: &[String]) -> String {
    if variables.len() == 1 {
        format!("@#for {} in [0]\n", variables[0])
    } else {
        let names = variables.join(", ");
        format!("@#for ({names}) in [0]\n")
    }
}

fn one_shot_header_budget(
    variables: &[String],
    budget: &mut MacroBudget,
) -> Result<String, MacroEvalError> {
    let bytes =
        variables.iter().map(String::len).sum::<usize>() + variables.len().saturating_mul(8) + 32;
    budget.spend_work(bytes)?;
    Ok(one_shot_header(variables))
}

fn push_loop_input(
    segments: &mut Vec<SpliceSegment>,
    at: usize,
    file: &str,
    source: &str,
    origin: Span,
    input: &str,
    budget: &mut MacroBudget,
) -> Result<(), MacroEvalError> {
    budget.spend_work(
        input.len() + crate::engine::language::macro_expand::FOR_INPUT_PREFIX.len() + 1,
    )?;
    let mut marker = String::with_capacity(
        crate::engine::language::macro_expand::FOR_INPUT_PREFIX.len() + input.len(),
    );
    marker.push_str(crate::engine::language::macro_expand::FOR_INPUT_PREFIX);
    marker.push_str(input);
    push_evaluation_text(segments, at, file, source, origin, &marker, budget)
}

fn push_evaluation(
    segments: &mut Vec<SpliceSegment>,
    at: usize,
    file: &str,
    source: &str,
    origin: Span,
    budget: &mut MacroBudget,
) -> Result<(), MacroEvalError> {
    let Some(directive) = source.get(origin.start as usize..origin.end as usize) else {
        return Ok(());
    };
    push_evaluation_text(segments, at, file, source, origin, directive, budget)
}

fn push_evaluation_text(
    segments: &mut Vec<SpliceSegment>,
    at: usize,
    file: &str,
    source: &str,
    origin: Span,
    directive: &str,
    budget: &mut MacroBudget,
) -> Result<(), MacroEvalError> {
    if source.get(..origin.start as usize).is_none() {
        return Err(MacroEvalError::Limit("source mapping"));
    }
    budget.spend_work(directive.len() + file.len() + origin.start as usize + 1)?;
    let line = 1 + source[..origin.start as usize]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count() as u32;
    segments.push(SpliceSegment {
        spliced: Span::new(at, at),
        file: Some(file.to_string()),
        origin,
        line,
        evaluation: Some(directive.to_string()),
    });
    Ok(())
}

fn prepend_evaluation(
    segments: &mut Vec<SpliceSegment>,
    file: &str,
    source: &str,
    origin: Span,
    budget: &mut MacroBudget,
) -> Result<(), MacroEvalError> {
    if source
        .get(origin.start as usize..origin.end as usize)
        .is_none()
    {
        return Ok(());
    }
    push_evaluation(segments, 0, file, source, origin, budget)?;
    budget.spend_work(segments.len().max(1))?;
    // A parent include evaluates before any nested header or include at this point.
    let marker = segments.pop().expect("evaluation marker");
    segments.insert(0, marker);
    Ok(())
}

fn push_generated(
    out: &mut String,
    segments: &mut Vec<SpliceSegment>,
    piece: &str,
    file: &str,
    origin: Span,
    source: &str,
    budget: &mut MacroBudget,
) -> Result<(), MacroEvalError> {
    if piece.is_empty() {
        return Ok(());
    }
    budget.spend_work(piece.len() + (origin.start as usize).min(source.len()) + 1)?;
    let line = if (origin.start as usize) <= source.len() {
        1 + source[..origin.start as usize]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count() as u32
    } else {
        1
    };
    let start = out.len() as u32;
    out.push_str(piece);
    segments.push(SpliceSegment {
        spliced: Span {
            start,
            end: out.len() as u32,
        },
        file: Some(file.to_string()),
        origin,
        line,
        evaluation: None,
    });
    Ok(())
}

fn apply_replacements_mapped(
    source: &str,
    replacements: Vec<(
        Span,
        String,
        Vec<SpliceSegment>,
        Vec<crate::engine::language::macro_expand::SourceLayoutGap>,
    )>,
    file: Option<String>,
    budget: &mut MacroBudget,
) -> Result<SplicedPieces, MacroEvalError> {
    budget.spend_work(source.len().max(1) + replacements.len())?;
    let mut out = String::with_capacity(source.len());
    let mut last = 0usize;
    let mut ordered = replacements;
    ordered.sort_by_key(|(span, _, _, _)| span.start);
    let mut segments = Vec::new();
    let mut gaps = Vec::new();
    // Directive trailing newlines land at these spliced offsets once copied.
    let mut newline_marks: Vec<(u32, usize, bool)> = Vec::new();
    for (span, body, nested, nested_gaps) in ordered {
        let start = span.start as usize;
        let end = span.end as usize;
        if start < last || end > source.len() || start > source.len() {
            continue;
        }
        let line = crate::engine::language::macro_expand::directive_line_extent(source, span);
        push_root_piece(
            &mut out,
            &mut segments,
            source,
            last,
            start,
            file.as_deref(),
            budget,
        )?;
        let indent_from = (line.start as usize).max(last);
        if indent_from < start {
            let indent_len = (start - indent_from) as u32;
            let indent_end = out.len() as u32;
            gaps.push(
                crate::engine::language::macro_expand::SourceLayoutGap::Omit(Span {
                    start: indent_end - indent_len,
                    end: indent_end,
                }),
            );
        }
        let offset = out.len() as u32;
        budget.spend_work(body.len() + nested.len() + nested_gaps.len() + 1)?;
        for mut seg in nested {
            seg.spliced.start += offset;
            seg.spliced.end += offset;
            if seg.spliced.start < seg.spliced.end || seg.evaluation.is_some() {
                segments.push(seg);
            }
        }
        for gap in nested_gaps {
            gaps.push(gap.shift(offset));
        }
        out.push_str(&body);
        let consumed_newline = end > start && source.as_bytes()[end - 1] == b'\n';
        let following_newline = if source[end..].starts_with("\r\n") {
            2
        } else if source.as_bytes().get(end) == Some(&b'\n') {
            1
        } else {
            0
        };
        if following_newline > 0 {
            let synthetic = !body.is_empty() && !body.ends_with('\n') && !body.ends_with('\r');
            newline_marks.push((out.len() as u32, following_newline, synthetic));
        } else if consumed_newline && !body.ends_with('\n') && !body.ends_with('\r') {
            // The directive span owns the line break. Put it back so the next
            // written line stays on its own line, including an empty include.
            let at = out.len() as u32;
            out.push('\n');
            newline_marks.push((at, 1, !body.is_empty()));
        }
        last = end;
    }
    push_root_piece(
        &mut out,
        &mut segments,
        source,
        last,
        source.len(),
        file.as_deref(),
        budget,
    )?;
    for (at, bytes, synthetic) in newline_marks {
        if (at as usize) < out.len() && matches!(out.as_bytes()[at as usize], b'\n' | b'\r') {
            let span = Span {
                start: at,
                end: at + bytes as u32,
            };
            gaps.push(if synthetic {
                crate::engine::language::macro_expand::SourceLayoutGap::SyntheticNewline(span)
            } else {
                crate::engine::language::macro_expand::SourceLayoutGap::Omit(span)
            });
        }
    }
    gaps.sort_by_key(|gap| gap.span().start);
    Ok((out, segments, gaps))
}

fn push_root_piece(
    out: &mut String,
    segments: &mut Vec<SpliceSegment>,
    source: &str,
    from: usize,
    to: usize,
    file: Option<&str>,
    budget: &mut MacroBudget,
) -> Result<(), MacroEvalError> {
    if from >= to {
        return Ok(());
    }
    budget.spend_work(to + 1)?;
    let offset = out.len() as u32;
    let len = (to - from) as u32;
    let line = 1 + source[..from].bytes().filter(|byte| *byte == b'\n').count() as u32;
    segments.push(SpliceSegment {
        spliced: Span {
            start: offset,
            end: offset + len,
        },
        file: file.map(str::to_string),
        origin: Span::new(from, to),
        line,
        evaluation: None,
    });
    out.push_str(&source[from..to]);
    Ok(())
}

/// Lexical lookup identity; the stored supplied key remains unchanged.
fn overlay_key(key: &str) -> String {
    include_resolver::supplied_path_key(key)
}

fn overlay_path_key(path: &Path) -> String {
    overlay_key(&path.to_string_lossy())
}

fn overlay_absolute(key: &str) -> bool {
    key.starts_with('/')
        || (key.len() >= 3
            && key.as_bytes()[0].is_ascii_alphabetic()
            && key.as_bytes()[1] == b':'
            && key.as_bytes()[2] == b'/')
}

fn overlay_parent(key: &str) -> Option<String> {
    let normalized = overlay_key(key);
    normalized
        .rfind('/')
        .map(|idx| normalized[..idx.max(1)].to_string())
}

fn overlay_join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        let separator = if parent.ends_with('/') { "" } else { "/" };
        overlay_key(&format!("{parent}{separator}{name}"))
    }
}

fn overlay_includepath_key(key: &str, raw: &str) -> String {
    let path = overlay_key(raw);
    let joined = if overlay_absolute(&path) {
        path
    } else if let Some(parent) = overlay_parent(key) {
        overlay_join(&parent, &path)
    } else {
        path
    };
    overlay_key(&joined)
}

fn written_includepath(key: &str, raw: &str) -> PathBuf {
    let path = PathBuf::from(normalize_separators(raw));
    if path.is_absolute() {
        path
    } else if let Some(dir) = Path::new(key).parent() {
        dir.join(path)
    } else {
        path
    }
}

pub fn resolve_includepath(key: &str, raw: &str) -> PathBuf {
    let path = written_includepath(key, raw);
    std::fs::canonicalize(&path)
        .map(strip_verbatim)
        .unwrap_or(path)
}

/// The single path named by a literal `@#includepath` argument.
pub fn includepath_literal(argument: &str) -> Option<String> {
    let mut raw = argument.trim();
    if (raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2)
        || (raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2)
    {
        raw = &raw[1..raw.len() - 1];
    }
    if raw.is_empty() {
        return None;
    }
    Some(raw.to_string())
}

fn append_unique(base: &[PathBuf], extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = base.to_vec();
    for p in extra {
        if !out.iter().any(|e| e == p) {
            out.push(p.clone());
        }
    }
    out
}

/// Bound include IO and decoding before the shared parser sees any bytes.
fn read_include_text(
    path: &Path,
    budget: &mut MacroBudget,
) -> Result<Option<String>, MacroEvalError> {
    read_include_text_inner(path, budget, false).map(|value| value.map(|(text, _)| text))
}

fn read_include_text_inner(
    path: &Path,
    budget: &mut MacroBudget,
    guarded: bool,
) -> Result<Option<(String, Option<InputGuard>)>, MacroEvalError> {
    let Ok(file) = std::fs::File::open(path) else {
        return Ok(None);
    };
    let Ok(metadata) = file.metadata() else {
        return Ok(None);
    };
    let bytes = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    let allowed = budget.remaining_work() / 2;
    if bytes > allowed {
        return Err(MacroEvalError::Limit("iteration work"));
    }
    // Count IO and UTF-8 validation first, including one byte to detect growth.
    budget.spend_work(bytes.saturating_mul(2).saturating_add(1))?;
    let mut input = Vec::with_capacity(bytes);
    if file.take(bytes as u64 + 1).read_to_end(&mut input).is_err() {
        return Ok(None);
    }
    if input.len() > bytes {
        return Err(MacroEvalError::Limit("iteration work"));
    }
    let guard = if guarded {
        use sha2::{Digest, Sha256};
        budget.spend_work(input.len().max(1))?;
        Some(InputGuard {
            file: path_key(path),
            exists: true,
            directory: metadata.is_dir(),
            identity: std::fs::canonicalize(path).ok().map(|path| path_key(&path)),
            text_sha256: None,
            byte_sha256: Some(format!("{:x}", Sha256::digest(&input))),
            length: Some(metadata.len()),
        })
    } else {
        None
    };
    match String::from_utf8(input) {
        Ok(source) => Ok(Some((source, guard))),
        Err(error) => {
            let bytes = error.into_bytes();
            let length = bytes.len() + bytes.iter().filter(|byte| **byte >= 128).count();
            budget.spend_work(length.max(1))?;
            Ok(Some((bytes.into_iter().map(char::from).collect(), guard)))
        }
    }
}

fn read_input_bytes(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(INPUT_FILE_BYTE_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= INPUT_FILE_BYTE_CAP).then_some(bytes)
}

fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    match String::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(err) => Some(err.into_bytes().into_iter().map(char::from).collect()),
    }
}

#[cfg(test)]
mod report_parse_reuse_tests {
    use super::*;
    use crate::engine::analysis::named_callbacks::CALLBACK_BUILDS;
    use crate::engine::language::expand::expand_report_from_spliced_controlled;
    use crate::engine::language::macro_expand::CONFIGURED_REPORT_RUNS;
    use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;

    #[test]
    fn checking_include_owners_never_parses_their_targets_or_splices_plain_tabs() {
        // Membership in the executed graph is enough for W061. Asking for
        // full included models parsed unrelated overlays on every keystroke.
        for count in [1, 4, 24] {
            let mut ws = Workspace::new();
            let main = "root.mod";
            ws.update_document(main, "var y; model; y=1; end;");
            for n in 0..count {
                let key = format!("tab{n}.mod");
                ws.update_document(&key, "var x; model; x=1; end;");
                ws.get_model(&key).unwrap();
            }
            for key in ["alpha.mod", "beta.mod"] {
                ws.update_document(key, "@#include \"root.mod\"\n");
            }
            PARSE_EXPANDED_BUILDS.set(0);
            include_resolver::PATH_LOOKUPS.set(0);
            let rows = crate::check_w061(&mut ws, main);
            assert_eq!(rows.len(), 1);
            assert!(rows[0].message.contains("alpha.mod, beta.mod"));
            assert_eq!(PARSE_EXPANDED_BUILDS.get(), 0, "{count} other tabs");
            assert!(
                include_resolver::PATH_LOOKUPS.get() <= 10,
                "walked the unrelated tabs"
            );
            ws.update_document("beta.mod", "@#include \"alpha.mod\"\n");
            assert!(crate::check_w061(&mut ws, main).is_empty());
        }
    }

    // An interrupted duplicate check must not turn the next read into a
    // successful parse. Mutating a caller-owned copy cannot change the owner.
    #[test]
    fn cancelled_or_cloned_models_do_not_publish_stale_parse_actions() {
        use crate::engine::control;
        use crate::engine::language::model::SymbolKind;
        let root = "main.mod";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::new());
        for count in [8, 32, 64] {
            let names = (0..count).map(|i| format!("v{i} ")).collect::<String>();
            workspace.update_document(root, format!("var {names}; parameters v0;"));
            let model = workspace.get_effective_model(root).unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            control::cancel_after(&flag, count / 2);
            assert!(control::run(Some(flag), || model_map::parser_complete(model)).is_err());
            assert!(!model_map::parser_complete(model));
            let mut owned = model.clone();
            owned.symbol_type_events.last_mut().unwrap().kind = SymbolKind::Var;
            assert!(model_map::parser_complete(&owned));
            assert!(!model_map::parser_complete(model));
        }
    }

    // Repeated coverage queries must not replay all Parse checks. An edit
    // must still replace both successful and refused callback results.
    #[test]
    fn coverage_reuses_only_the_current_models_parse_actions() {
        let root = "main.mod";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::new());
        for count in [1, 3, 17] {
            let names = (0..count).map(|i| format!("y{i} ")).collect::<String>();
            for extra in ["", "parameters y0;", "var y0;"] {
                let source = format!("var {names}; {extra} model; y0 = 1; end;");
                workspace.update_document(root, &source);
                let complete = !extra.starts_with("parameters");
                assert_eq!(
                    workspace.analysis_metadata(root).unwrap().model_complete,
                    complete,
                    "{source}"
                );
                CALLBACK_BUILDS.with(|count| count.set(0));
                let model = workspace.get_effective_model(root).unwrap();
                assert_eq!(model_map::parser_complete(model), complete, "{source}");
                assert_eq!(
                    workspace.analysis_metadata(root).unwrap().model_complete,
                    complete,
                    "{source}"
                );
                assert_eq!(CALLBACK_BUILDS.with(std::cell::Cell::get), 0, "{source}");
            }
        }
    }

    #[test]
    fn diagnostics_share_the_written_index_and_follow_moved_lines() {
        use crate::engine::language::span::INDEXED_BYTES;
        let root = "main.mod";
        let mut ws = Workspace::overlay_documents(&BTreeMap::new());
        for first in ["\n", "\r", "\r\n"] {
            for second in ["\r\n", "\r", "\n"] {
                let prefix = format!("// λ😀{first}var y;{second}model;{first}");
                let source = format!("{prefix}y=1;{second}y=1;{first}end;");
                ws.update_document(root, &source);
                let model = ws.get_model(root).unwrap();
                // Once an editor has indexed this exact revision, diagnostics
                // should never scan its lines again or borrow a past index.
                let written = ws.docs[root].source_index();
                INDEXED_BYTES.set(0);
                let rows = crate::analyze(model);
                let d = rows.iter().find(|d| d.code == "W054").unwrap();
                assert_eq!(written.position(&source, d.span.start).line, 4);
                assert!(d.message.contains("line 4)"));
                assert_eq!(INDEXED_BYTES.get(), 0, "reindexed {source:?}");
                let mut changed = model.clone();
                changed
                    .source
                    .replace_range(0..prefix.len(), &" ".repeat(prefix.len()));
                let rows = crate::analyze(&changed);
                let moved = rows.iter().find(|d| d.code == "W054").unwrap();
                assert!(moved.message.contains("line 1)"), "{moved:?}");
            }
        }
    }

    #[test]
    fn diagnostics_and_coverage_share_parse_checks_until_the_document_changes() {
        use crate::engine::diagnostics::check_parse::{PARSE_CHECKS, check_parse};
        let root = "main.mod";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::new());
        for rhs in ["1", "1+", "", "exp(2)", "1+"] {
            let source = format!("var y; model; y={rhs}; end;");
            let expected = check_parse(&crate::parse(&source));
            workspace.update_document(root, &source);
            PARSE_CHECKS.with(|count| count.set(0));
            let model = workspace.get_effective_model(root).unwrap();
            let reasons =
                crate::engine::analysis::model_info::incomplete_reason_records(model, None);
            assert_eq!(check_parse(model), expected);
            assert_eq!(reasons.is_empty(), expected.is_empty(), "{source}");
            let checked =
                crate::engine::diagnostics::check_in_workspace_with_origins(&mut workspace, root);
            for refusal in &expected {
                assert!(
                    checked
                        .diagnostics
                        .iter()
                        .any(|row| row.code == refusal.code && row.span == refusal.span),
                    "{source} {checked:?}"
                );
            }
            assert_eq!(PARSE_CHECKS.with(std::cell::Cell::get), 1, "{source}");
        }
    }

    #[test]
    fn report_reuses_effective_parse_with_macro_includes_and_equation_surgery() {
        // Guards a second core parse and wrong surviving-row origins after
        // removal/replacement, repeated includes and heterogeneous blocks.
        let root = "/reuse/main.mod";
        let files = BTreeMap::from([
            (
                root.to_string(),
                concat!(
                    "// 😀 source positions\r\n",
                    "@#for i in 1:2\r\nvar y@{i};\r\n@#endfor\r\n",
                    "heterogeneity_dimension d; var(heterogeneity=d) h;\r\n",
                    "model;\r\n@#for i in 1:2\r\n@#include \"body.inc\"\r\n@#endfor\r\nend;\r\n",
                    "model_remove(name='keep1');\r\n",
                    "model_replace(name='keep2'); [name='replacement'] y2=1; end;\r\n",
                    "model(heterogeneity=d); #local_h=h(-1); [name='hetero'] h=local_h; end;\r\n",
                    "model(heterogeneity=d); [static] h=0; [dynamic] h=h(-1); end;\r\n",
                )
                .to_string(),
            ),
            (
                "/reuse/body.inc".to_string(),
                "#m@{i}=y@{i}(-1); [name='keep@{i}'] y@{i}=m@{i};\n".to_string(),
            ),
        ]);
        let mut workspace = Workspace::overlay_documents(&files);
        let model = workspace.get_effective_model(root).unwrap();
        assert!(!model.macro_incomplete());
        assert!(model.macro_type_errors.is_empty());
        assert!(
            model_map::parser_complete(model),
            "{:?}",
            model.parse_issues
        );
        let spliced = workspace.spliced_source(root);
        let NavigationSource::Mapped { text, segments } = spliced.navigation() else {
            panic!("missing complete navigation")
        };
        assert_eq!(
            text.as_ptr(),
            spliced.text.as_ptr(),
            "duplicate joined source"
        );
        assert_eq!(
            segments.as_ptr(),
            spliced.segments.as_ptr(),
            "duplicate include map"
        );
        let expected = expand_report_from_spliced_controlled(
            &spliced.text,
            &spliced.segments,
            Some(&spliced.navigation()),
            None,
            MacroWorkLimit::default(),
        )
        .unwrap();
        assert!(expected.complete && expected.model_map.complete);
        assert!(workspace.macro_trace.is_some());
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        CONFIGURED_REPORT_RUNS.with(|runs| runs.set(0));
        let actual = workspace.expand_report(root).unwrap();
        assert_eq!(actual, &expected);
        assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
        assert_eq!(CONFIGURED_REPORT_RUNS.with(std::cell::Cell::get), 0);
        assert!(workspace.macro_trace.is_none());
    }

    // An include can change under an open root. A worker that checks
    // completeness without a preview must retire the old map on adoption.
    #[test]
    fn deferred_preview_replaces_the_map_after_a_disk_include_changes() {
        let stem = format!(
            "dygnosis-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(format!("{stem}.inc"));
        let parent = path.with_extension("mod");
        let root = parent.to_str().unwrap();
        let text = format!("var y;\nmodel;\n@#include \"{stem}.inc\"\nend;\n");
        let mut editor = Workspace::new();
        editor.update_document(root, &text);
        for value in ["2", "7", "2"] {
            std::fs::write(&path, format!("y={value};\n")).unwrap();
            let mut worker = editor.snapshot_with_root_settings(root);
            worker.input_revision(root).unwrap();
            worker.get_effective_model(root).unwrap();
            assert_eq!(worker.expansion_complete(root, true), Some(true));
            assert!(worker.expand.is_empty());
            editor.adopt_root_analysis(root, worker);
            let mut fresh = Workspace::new();
            fresh.update_document(root, &text);
            assert_eq!(
                editor.expand_report(root).unwrap(),
                fresh.expand_report(root).unwrap(),
                "{value}"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    // A request can cancel on the worker's flag during the last status
    // check, even when its caller didn't install a thread-local guard.
    #[test]
    fn interrupted_expansion_status_leaves_the_preview_available_for_retry() {
        use crate::engine::control;
        let root = "/lazy/cancel.mod";
        for (map, checkpoint) in [(false, 1), (true, 1), (true, 3)] {
            let text = format!("var y; model; y=1{}; end;", "+1".repeat(320));
            let files = BTreeMap::from([(root.to_owned(), text)]);
            let mut worker = Workspace::overlay_documents(&files);
            worker.get_effective_model(root).unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            worker.set_cancellation(Arc::clone(&flag));
            control::cancel_after(&flag, checkpoint);
            let status = worker.expansion_complete(root, map);
            assert!(flag.load(Ordering::Relaxed));
            assert_eq!(status, None, "{map} {checkpoint}");
            assert!(worker.expand.is_empty());
            flag.store(false, Ordering::Relaxed);
            CONFIGURED_REPORT_RUNS.set(0);
            let report = worker.expand_report(root).unwrap();
            assert_eq!(CONFIGURED_REPORT_RUNS.get(), 0);
            let mut fresh = Workspace::overlay_documents(&files);
            assert_eq!(report, fresh.expand_report(root).unwrap());
        }
    }

    // A completed macro walk need not have produced a complete model.
    #[test]
    fn status_matches_preview_for_incomplete_or_refused_inputs() {
        let root = "/lazy/refusal.mod";
        for text in [
            "var x; model; x=; end;",
            "var x; model; x=UNKNOWN; end;",
            "var x;\n@#include \"absent.inc\"\nmodel;x=1;end;",
            "var x;\n@#if UNDEFINED\nmodel; x=1; end;\n@#endif\n",
            "var x; var x; model; x=1; end;",
        ] {
            let files = BTreeMap::from([(root.to_owned(), text.to_owned())]);
            for limit in [MacroWorkLimit::default(), MacroWorkLimit::new(1).unwrap()] {
                let mut fresh = Workspace::overlay_documents(&files);
                fresh.set_root_macro_work_limit(root, limit);
                fresh.get_effective_model(root).unwrap();
                let expected = fresh.expand_report(root).unwrap();
                for map in [false, true] {
                    let mut worker = Workspace::overlay_documents(&files);
                    worker.set_root_macro_work_limit(root, limit);
                    worker.get_effective_model(root).unwrap();
                    assert_eq!(
                        worker.expansion_complete(root, map),
                        Some(expected.complete && (!map || expected.model_map.complete)),
                        "{text} {map}"
                    );
                    assert_eq!(worker.expand_report(root).unwrap(), expected);
                }
            }
        }
    }

    #[test]
    fn inspection_preserves_a_checked_expansion_for_the_first_preview() {
        // A diagnostic status or symbol lookup doesn't need preview rows.
        // The first actual preview must still match a fresh expansion,
        // including after the worker hands its result back to the editor.
        use crate::engine::analysis::symbols::SemanticModel;
        let root = "/lazy/main.mod";
        for body in [
            "y=rho*y(-1);",
            "@#if 1\ny=rho*y(-1);\n@#endif",
            "@#include \"row.inc\"",
        ] {
            for nl in ["\n", "\r", "\r\n"] {
                let text = format!("parameters rho; rho=.5; var y;\nmodel;\n{body}\nend;\n")
                    .replace('\n', nl);
                let files = BTreeMap::from([
                    (root.to_owned(), text),
                    ("/lazy/row.inc".to_owned(), format!("y=rho*y(-1);{nl}")),
                ]);
                let mut reference = Workspace::overlay_documents(&files);
                let expected = reference.expand_report(root).unwrap();
                assert!(
                    expected.complete && expected.model_map.complete,
                    "{body:?} {nl:?}"
                );
                let mut editor = Workspace::overlay_documents(&files);
                let mut worker = editor.snapshot_with_root_settings(root);
                let revision = worker.input_revision(root).unwrap();
                worker.get_effective_model(root).unwrap();
                assert!(worker.expansion_complete(root, false).unwrap());
                assert!(
                    worker.expand.is_empty(),
                    "early preview for {body:?} {nl:?}"
                );
                editor.adopt_root_analysis(root, worker);
                CONFIGURED_REPORT_RUNS.set(0);
                let view = SemanticModel::capture(&mut editor, root, revision).unwrap();
                assert!(view.complete, "{body:?} {nl:?}");
                assert!(
                    editor.expand.is_empty(),
                    "early symbol preview for {body:?} {nl:?}"
                );
                assert_eq!(editor.expand_report(root).unwrap(), expected);
                assert_eq!(
                    CONFIGURED_REPORT_RUNS.get(),
                    0,
                    "lost trace for {body:?} {nl:?}"
                );
            }
        }
    }

    #[test]
    fn unspliced_macro_root_shares_execution_with_companion_lookup_and_report() {
        use crate::engine::language::macro_expand::MODEL_EXPANSIONS;
        // The edit, companion and report paths used to execute the same
        // loops three times. Verify both query orders and each loop origin.
        let root = "/trace/main.mod";
        for count in [1, 17, 1000] {
            let source = format!(
                "parameters rho; rho=helper(.8); varexo eps;\n@#for i in 1:{count}\nvar x@{{i}};\n@#endfor\nmodel;\n@#for i in 1:{count}\n[name='eq@{{i}}'] x@{{i}}=rho*x@{{i}}(-1)+eps;\n@#endfor\nend;\n"
            );
            let files = BTreeMap::from([
                (root.to_owned(), source),
                (
                    "/trace/helper.m".into(),
                    "function y=helper(x)\ny=x;\nend;".into(),
                ),
            ]);
            let mut reference = Workspace::overlay_documents(&files);
            let expected = reference.expand_report(root).unwrap();
            assert!(expected.complete);
            assert_eq!(expected.n_equations, count);
            for model_first in [false, true] {
                let mut workspace = Workspace::overlay_documents(&files);
                MODEL_EXPANSIONS.set(0);
                if model_first {
                    workspace.get_effective_model(root).unwrap();
                }
                let related = workspace.companion_records(root).unwrap();
                assert!(related.iter().any(|item| item.name == "helper"));
                assert_eq!(
                    workspace.get_effective_model(root).unwrap().equations.len(),
                    count
                );
                assert_eq!(workspace.expand_report(root).unwrap(), expected);
                assert_eq!(
                    MODEL_EXPANSIONS.get(),
                    1,
                    "copies={count} model_first={model_first}"
                );
            }
        }
    }

    #[test]
    fn disk_capture_reuses_only_the_current_root_and_keeps_its_written_lines() {
        use crate::engine::language::macro_expand::MODEL_EXPANSIONS;
        // A disk load precedes the include walk. Never replay across a reload,
        // a new overlay or a changed line map, even for identical token counts.
        let path = std::env::temp_dir().join(format!(
            "dygnosis macro #{}-{}.mod",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = path.to_str().unwrap();
        let mut workspace = Workspace::new();
        let mut results = Vec::new();
        for (n, newline) in [(2, "\n"), (7, "\r\n"), (3, "\n")] {
            let source = format!("@#define foo = 1\n@#echomacrovars foo\nvar y;\nmodel;\n@#for k in 1:{n}\ny=@{{k}};\n@#endfor\nend;\n").replace('\n', newline);
            std::fs::write(&path, &source).unwrap();
            let mut fresh = Workspace::new();
            fresh.update_document(root, &source);
            let expected = fresh.expand_report(root).unwrap().clone();
            MODEL_EXPANSIONS.set(0);
            workspace.load_from_disk(&path).unwrap();
            workspace.input_revision(root).unwrap();
            workspace.get_effective_model(root).unwrap();
            let actual = workspace.expand_report(root).unwrap().clone();
            results.push((n, expected, actual, MODEL_EXPANSIONS.get()));
        }
        let prior = std::fs::read(&path).unwrap();
        for replacement in [b"var y; model; y=4; end;".as_slice(), b"%\xE9\nvar z;"] {
            std::fs::write(&path, replacement).unwrap();
            workspace.load_from_disk(&path).unwrap();
            std::fs::write(&path, &prior).unwrap();
            workspace.input_revision(root).unwrap();
            // Reverting before the guard must either reload or reject.
            if workspace.input_snapshot_is_current(root) {
                assert_eq!(
                    workspace.expand_report(root).unwrap(),
                    &results.last().unwrap().1
                );
            }
        }
        workspace.load_from_disk(&path).unwrap();
        workspace.update_document(root, "var y; model; y=87; end;");
        let overlay = workspace.expand_report(root).unwrap().clone();
        std::fs::remove_file(&path).unwrap();
        for (count, expected, actual, runs) in results {
            assert_eq!(actual, expected);
            assert_eq!(actual.n_equations, count);
            assert_eq!(runs, 1, "{count} copies");
        }
        assert!(overlay.effective_text.contains("87"));
    }

    #[test]
    fn standalone_trace_does_not_survive_edits_or_a_change_of_execution_inputs() {
        use crate::engine::analysis_configuration::InitialDefinition;
        // A cached default expansion must not hide a newly selected branch,
        // a shortened budget, a cancelled request, or a same-length edit.
        let root = "/trace/main.mod";
        for action in ["edit", "define", "budget", "cancel"] {
            let original =
                "@#ifdef flag\nvar y; model; y=3; end;\n@#else\nvar y; model; y=1; end;\n@#endif\n";
            let mut workspace =
                Workspace::overlay_documents(&BTreeMap::from([(root.to_owned(), original.into())]));
            workspace.companion_records(root).unwrap();
            assert!(workspace.macro_trace.is_some(), "{action}");
            let mut fresh =
                Workspace::overlay_documents(&BTreeMap::from([(root.to_owned(), original.into())]));
            match action {
                "edit" => {
                    for current in [&mut workspace, &mut fresh] {
                        current.update_document(root, original.replace("y=1", "y=2"));
                    }
                }
                "define" => {
                    for current in [&mut workspace, &mut fresh] {
                        current
                            .set_root_analysis_configuration(
                                root,
                                AnalysisConfiguration {
                                    defines: vec![InitialDefinition {
                                        name: "flag".into(),
                                        expression: "1".into(),
                                    }],
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                    }
                }
                "budget" => {
                    for current in [&mut workspace, &mut fresh] {
                        current.set_root_macro_work_limit(root, MacroWorkLimit::new(1).unwrap());
                    }
                }
                "cancel" => {
                    let cancelled = Arc::new(AtomicBool::new(true));
                    workspace.set_cancellation(Arc::clone(&cancelled));
                    assert!(workspace.expand_report(root).is_none());
                    assert!(!workspace.expand.contains_key(root));
                    cancelled.store(false, Ordering::Relaxed);
                }
                _ => unreachable!(),
            }
            let expected = fresh.expand_report(root).unwrap();
            let actual = workspace.expand_report(root).unwrap();
            assert_eq!(actual, expected, "{action}");
            if action == "budget" {
                assert!(!actual.complete);
            } else {
                let number = match action {
                    "edit" => "2",
                    "define" => "3",
                    _ => "1",
                };
                assert!(
                    actual.complete && actual.effective_text.contains(number),
                    "{action}: {actual:?}"
                );
            }
        }
    }

    #[test]
    fn written_lookup_reuses_the_current_execution_and_layout() {
        use crate::engine::language::macro_expand::{CONFIGURED_REPORT_RUNS, MODEL_EXPANSIONS};
        use crate::engine::preview::{
            preview_source::source_with_evaluations,
            source_navigation::{MATCH_LIMIT, WrittenMatches},
        };
        // A selector must not repeat macro execution, lookup or acquisition.
        for count in [1, 100, MATCH_LIMIT, MATCH_LIMIT + 1] {
            let root = "main.mod";
            let mut ws = Workspace::overlay_documents(&BTreeMap::from([
                (
                    root.to_owned(),
                    format!(
                        "var y; model;\n@#for i in 1:{count}\n@#include \"a.inc\"\n@#endfor\nend;"
                    ),
                ),
                ("a.inc".into(), "y=1;\n".into()),
            ]));
            let report = ws.expand_report_snapshot(root).unwrap();
            let model = ws.effective_model_snapshot(root).unwrap();
            let preview = source_with_evaluations(
                &report,
                &model,
                &ws.source_layout_gaps(root),
                &ws.source_line_segments(root),
                &ws.source_evaluations(root),
                ws.root_macro_work_limit(root),
                false,
            )
            .unwrap()
            .unwrap();
            let origins = ws.effective_origins(root).unwrap();
            let cuts = ws.source_file_cuts(root);
            let mut query = WrittenMatches::new(
                "a.inc".into(),
                0,
                ws.source_document(root, "a.inc").unwrap(),
            );
            let work = || {
                (
                    MODEL_EXPANSIONS.get(),
                    CONFIGURED_REPORT_RUNS.get(),
                    include_resolver::CANDIDATE_LOOKUPS.get(),
                    INPUT_FILE_READS.get(),
                    SOURCE_LOOKUP_BUILDS.get(),
                )
            };
            let before = work();
            query.collect(&preview, &cuts, &origins).unwrap();
            assert_eq!(query.rows().count(), count.min(MATCH_LIMIT));
            assert_eq!(query.complete, count <= MATCH_LIMIT);
            let at = ws.get_source(root).unwrap().find("@#include").unwrap() as u32;
            let trace = ws
                .include_resolution(
                    root,
                    root,
                    at,
                    at,
                    |n, _| 0..n.min(1),
                    |_, _| Some(serde_json::json!({})),
                )
                .unwrap();
            assert_eq!(trace["executions"][0]["filename"], "a.inc");
            assert_eq!(work(), before);
        }
    }

    #[test]
    fn pending_macro_trace_expires_with_include_bytes_and_work_limit() {
        // A pending trace cannot publish an old include or hide a budget stop.
        let root = "/trace/main.mod";
        let child = "/trace/body.inc";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::from([
            (
                root.to_owned(),
                "var y; model;\n@#include \"body.inc\"\nend;".into(),
            ),
            (child.to_owned(), "y=1;".into()),
        ]));
        workspace.get_effective_model(root).unwrap();
        assert!(workspace.macro_trace.is_some());
        workspace.update_document(child, "y=2;");
        assert!(workspace.macro_trace.is_none());
        workspace.get_effective_model(root).unwrap();
        assert!(workspace.macro_trace.is_some());
        let updated = workspace.expand_report(root).unwrap();
        assert!(updated.complete);
        assert!(updated.effective_text.contains("y=2") || updated.effective_text.contains("y = 2"));
        workspace.update_document(child, "y=3;");
        workspace.get_effective_model(root).unwrap();
        assert!(workspace.macro_trace.is_some());
        workspace.set_root_macro_work_limit(root, MacroWorkLimit::new(1).unwrap());
        assert!(workspace.macro_trace.is_none());
        assert!(!workspace.expand_report(root).unwrap().complete);
    }

    #[test]
    fn pending_macro_trace_respects_configuration_cancellation_and_eviction() {
        use crate::engine::analysis_configuration::InitialDefinition;

        // A cancelled report cannot publish the pending trace. A fresh report
        // must use the selected definition, and eviction must drop its trace.
        let root = "/trace/main.mod";
        let files = BTreeMap::from([
            (
                root.into(),
                "var y; model;\n@#include \"body.inc\"\nend;".into(),
            ),
            ("/trace/body.inc".into(), "y=@{value};".into()),
        ]);
        let configure = |workspace: &mut Workspace, expression: &str| {
            workspace
                .set_root_analysis_configuration(
                    root,
                    AnalysisConfiguration {
                        defines: vec![InitialDefinition {
                            name: "value".into(),
                            expression: expression.into(),
                        }],
                        ..Default::default()
                    },
                )
                .unwrap();
        };
        let mut workspace = Workspace::overlay_documents(&files);
        configure(&mut workspace, "1");
        workspace.get_effective_model(root).unwrap();
        assert!(workspace.macro_trace.is_some());
        configure(&mut workspace, "2");
        assert!(workspace.macro_trace.is_none());
        workspace.get_effective_model(root).unwrap();
        assert!(workspace.macro_trace.is_some());
        let cancellation = Arc::new(AtomicBool::new(true));
        workspace.set_cancellation(Arc::clone(&cancellation));
        assert!(workspace.expansion_complete(root, false).is_none());
        assert!(workspace.expansion_complete(root, true).is_none());
        assert!(workspace.expand_report(root).is_none());
        assert!(!workspace.expand.contains_key(root));
        cancellation.store(false, Ordering::Relaxed);
        let mut fresh = Workspace::overlay_documents(&files);
        configure(&mut fresh, "2");
        let retried = workspace.expand_report(root).unwrap();
        assert!(retried.complete);
        assert_eq!(retried, fresh.expand_report(root).unwrap());

        configure(&mut workspace, "3");
        workspace.get_effective_model(root).unwrap();
        assert!(workspace.macro_trace.is_some());
        let owner = workspace.spliced_source(root);
        workspace.retain_analysis_roots(&HashSet::new());
        assert!(workspace.macro_trace.is_none());
        assert!(!owner.text.is_empty());
    }
}

#[cfg(test)]
mod effective_origin_tests {
    use super::*;

    #[test]
    fn origin_batch_keeps_one_source_snapshot_when_workspace_changes() {
        // Guards mixing old token locations with the origins of a later edit.
        // The captured map must also project without reacquiring any file.
        let mut workspace = Workspace::overlay_documents(&BTreeMap::from([
            ("root.mod".into(), "@#include \"child.inc\"\nvar y;".into()),
            ("child.inc".into(), "parameters a;".into()),
        ]));
        let model = workspace.get_effective_model("root.mod").unwrap();
        let span = model.parameters[0].span;
        let origins = workspace.effective_origins("root.mod").unwrap();
        let expected = origins.map(span).unwrap();
        assert_eq!(expected.0, "child.inc");
        workspace.update_document("child.inc", "// longer leading text\nparameters a;");
        let next_span = workspace
            .get_effective_model("root.mod")
            .unwrap()
            .parameters[0]
            .span;
        let next = workspace.effective_origins("root.mod").unwrap();
        assert_ne!(next.map(next_span).unwrap(), expected);
        drop(workspace);
        assert_eq!(origins.map(span), Some(expected));
    }
}

#[cfg(test)]
mod include_load_budget_tests {
    use super::*;

    #[test]
    fn splice_work_stop_visits_siblings_in_written_order() {
        // Guards hash iteration changing the actual child whose source-copy
        // charge fails after an otherwise complete macro execution walk.
        let table = (0..4097)
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(",");
        let root = "/root.mod";
        let files = BTreeMap::from([
            (
                root.to_string(),
                "@#include \"table0.inc\"\n@#include \"table1.inc\"\nvar y; model; y=0; end;\n"
                    .to_string(),
            ),
            (
                "/table0.inc".to_string(),
                format!("@#define a0=[{table}]\n// @{{a0[1]}}\n"),
            ),
            (
                "/table1.inc".to_string(),
                format!("@#define a1=[{table}]\n// @{{a1[1]}}\n"),
            ),
        ]);
        for _ in 0..32 {
            // The walk pays for cold source preparation before the copy test.
            let mut workspace = Workspace::overlay_documents_with_work_limit(
                &files,
                None,
                MacroWorkLimit::new(1_000_000).unwrap(),
            );
            let IncludeWalk {
                mut proof, targets, ..
            } = workspace.walk_graph(root);
            assert!(
                proof.complete && proof.limit.is_none(),
                "execution must complete before the splice stop"
            );
            // Isolate the copy failure from variable validation/acquisition
            // costs. The residual fits root scaffolding but not one child.
            let copy_allowance = table.len() / 2;
            proof
                .budget
                .spend_work(proof.budget.remaining_work() - copy_allowance)
                .unwrap();
            let remaining = proof.budget.remaining_work();
            assert!(matches!(
                workspace.splice_with_map(
                    root,
                    &proof.sites,
                    &targets,
                    &mut Vec::new(),
                    None,
                    &mut proof.budget
                ),
                Err(MacroEvalError::Limit("iteration work"))
            ));
            let failure = targets.splice_failure.borrow();
            let (site, call) = failure.as_ref().expect("actual splice stop");
            assert_eq!(
                site.file, "/table0.inc",
                "remaining={remaining} call={call:?}"
            );
            let chain = Workspace::splice_call_chain(&targets, *call);
            assert_eq!(chain.len(), 1);
            assert_eq!(chain[0].span.start, 0);
        }
    }

    #[test]
    fn root_work_changes_replace_cached_facts_without_changing_another_root() {
        // Guards standalone parse and joined-cache reuse after a setting change,
        // worker snapshots using old allowances, and cross-root configuration leaks.
        let source = "@#for i in 1:100\nvar y@{i};\n@#endfor\nmodel;\n@#for i in 1:100\ny@{i}=0;\n@#endfor\nend;\n";
        let mut workspace = Workspace::new();
        let a = "/budget/a.mod";
        let b = "/budget/b.mod";
        let small = MacroWorkLimit::new(1000).unwrap();
        let large = MacroWorkLimit::new(100000).unwrap();
        for root in [a, b] {
            workspace.set_root_macro_work_limit(root, large);
            workspace.update_document(root, source);
            assert_eq!(
                workspace.get_effective_model(root).unwrap().equations.len(),
                100
            );
            assert!(workspace.expand_report(root).unwrap().complete);
        }
        let a_before = workspace.input_revision(a).unwrap();
        let b_before = workspace.input_revision(b).unwrap();
        let stamps = workspace.input_stamps(a);
        let mut stopped = workspace.snapshot_for_root_with_limit(a, Vec::new(), small);
        assert!(!stopped.inputs_match(&stamps));
        let model = stopped.get_effective_model(a).unwrap();
        assert!(model.macro_incomplete());
        assert!(
            crate::engine::analysis::model_info::macro_work_limits(model, Some(a))
                .iter()
                .any(|limit| limit["limit"] == "iteration work" && limit["ceiling"] == 1000)
        );
        assert!(!stopped.expand_report(a).unwrap().complete);
        assert_eq!(workspace.input_revision(a).unwrap(), a_before);
        workspace.set_root_macro_work_limit(a, small);
        assert_ne!(workspace.input_revision(a).unwrap(), a_before);
        assert!(workspace.get_model(a).unwrap().macro_incomplete());
        assert!(workspace.get_effective_model(a).unwrap().macro_incomplete());
        assert_eq!(workspace.input_revision(b).unwrap(), b_before);
        assert_eq!(
            workspace.get_effective_model(b).unwrap().equations.len(),
            100
        );
        workspace.set_root_macro_work_limit(a, large);
        assert_eq!(
            workspace.get_effective_model(a).unwrap().equations.len(),
            100
        );
        assert!(workspace.expand_report(a).unwrap().complete);
        assert_eq!(workspace.input_revision(a).unwrap(), a_before);
    }

    #[test]
    fn cached_child_reuses_source_without_a_byte_copy() {
        // Guards a cached include copying all its bytes before execution. The
        // caller receives the same immutable source with a small work balance.
        let mut workspace = Workspace::new();
        let child = "@#if 0\n".to_string() + &" ".repeat(1_024) + "\n@#endif\n";
        workspace.update_document("/budget/child.inc", child);
        let key = normalize_uri("/budget/child.inc");
        let mut budget = MacroBudget::new();
        budget.spend_work(budget.remaining_work() - 8).unwrap();
        let source = workspace
            .source_for_key(&key, &mut budget)
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&source, &workspace.docs[&key].source));
        assert_eq!(budget.remaining_work(), 7);
    }

    #[test]
    fn disk_child_is_bounded_before_read() {
        let folder = std::env::temp_dir().join(format!(
            "dyg-include-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("child.inc");
        std::fs::write(&file, " ".repeat(1_024)).unwrap();
        let mut workspace = Workspace::new();
        let mut budget = MacroBudget::new();
        budget.spend_work(budget.remaining_work() - 8).unwrap();
        let key = path_key(&file);
        assert!(matches!(
            workspace.source_for_key(&key, &mut budget),
            Err(MacroEvalError::Limit("iteration work"))
        ));
        assert!(!workspace.docs.contains_key(&key));
        assert_eq!(budget.remaining_work(), 8);
        let resolved = folder.canonicalize().unwrap();
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        assert!(resolved.starts_with(&temporary) && resolved != temporary);
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn acquired_tables_use_parent_work_without_unused_standalone_parses() {
        // Guards acquisition spending the root allowance on unused standalone
        // child parses and full source copies before real parent execution.
        let folder = std::env::temp_dir().join(format!(
            "dyg-acquired-tables-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let table = (0..=4096)
            .map(|number| format!("\"{number}\""))
            .collect::<Vec<_>>()
            .join(",");
        let mut source = String::new();
        for number in 0..3 {
            let name = format!("table{number}.inc");
            std::fs::write(
                folder.join(&name),
                format!("@#define table{number} = [{table}]\n"),
            )
            .unwrap();
            source.push_str(&format!("@#include \"{name}\"\n"));
        }
        source.push_str("var y; model; y=@{(real)table0[2]+(real)table2[3]}; end;\n");
        let root = folder.join("root.mod");
        std::fs::write(&root, source).unwrap();
        let root = path_key(&root);
        let mut workspace = Workspace::new();
        workspace.set_root_macro_work_limit(&root, MacroWorkLimit::new(1_000_000).unwrap());
        let model = workspace.effective_model_snapshot(&root).unwrap();
        assert!(!model.macro_incomplete(), "{:?}", model.incomplete_reasons);
        assert!(model.macro_type_errors.is_empty());
        assert_eq!(model.equations.len(), 1);
        for number in 0..3 {
            let child = path_key(&folder.join(format!("table{number}.inc")));
            assert!(
                workspace.docs[&child].model.get().is_none(),
                "parent analysis must not parse an unused standalone child"
            );
        }
        let prepared = &workspace.spliced[&root];
        println!(
            "tables4097x3: original_walk_and_splice_work={} joined_preparation_work={}",
            prepared.work_used, prepared.macro_source_preparation_work
        );
        let expanded = workspace.expand_report(&root).unwrap();
        assert!(expanded.complete);
        assert!(
            expanded.effective_text.contains("y = 3"),
            "{}",
            expanded.effective_text
        );
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        let resolved = folder.canonicalize().unwrap();
        assert!(resolved.starts_with(&temporary) && resolved != temporary);
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn acquired_child_standalone_facts_do_not_replace_parent_context() {
        // Guards lazy standalone queries and shared snapshots contaminating a
        // child's real parent context or hiding an actual parent-context error.
        let folder = std::env::temp_dir().join(format!(
            "dyg-acquired-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let child = folder.join("child.inc");
        std::fs::write(&child, "@#if flag[1]\nvar y;\n@#endif\n").unwrap();
        let root = folder.join("root.mod");
        let body = "@#include \"child.inc\"\nmodel; y=0; end;\n";
        std::fs::write(&root, format!("@#define flag=[1]\n{body}")).unwrap();
        let root = path_key(&root);
        let child = path_key(&child);
        let mut workspace = Workspace::new();
        let model = workspace.get_effective_model(&root).unwrap();
        assert!(!model.macro_incomplete());
        assert!(model.macro_type_errors.is_empty());
        assert_eq!(model.endogenous.len(), 1);
        let standalone = workspace.get_model(&child).unwrap();
        assert!(
            standalone
                .macro_type_errors
                .iter()
                .any(|(_, code, message)| *code == "E063" && message.contains("flag"))
        );
        for _ in 0..2 {
            let mut snapshot = workspace.snapshot_with_root_settings(&root);
            let model = snapshot.get_effective_model(&root).unwrap();
            assert!(!model.macro_incomplete());
            assert!(model.macro_type_errors.is_empty());
            assert_eq!(model.endogenous.len(), 1);
        }
        workspace.update_document(&root, format!("@#define flag=true\n{body}"));
        let model = workspace.get_effective_model(&root).unwrap();
        assert!(
            model.macro_type_errors.iter().any(
                |(_, code, message)| *code == "E285" && message == "You cannot index a boolean"
            )
        );
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        let resolved = folder.canonicalize().unwrap();
        assert!(resolved.starts_with(&temporary) && resolved != temporary);
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn canceled_lazy_snapshot_does_not_publish_a_shared_standalone_model() {
        // Guards an interrupted lazy parse poisoning the immutable Doc shared
        // by the original workspace and later uncanceled worker snapshots.
        let folder = std::env::temp_dir().join(format!(
            "dyg-lazy-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let child = folder.join("child.mod");
        std::fs::write(&child, "var y; model; y=0; end;\n").unwrap();
        let key = path_key(&child);
        for mode in ["explicit before", "inherited before", "during parse"] {
            let mut workspace = Workspace::new();
            workspace
                .source_for_key(&key, &mut MacroBudget::new())
                .unwrap()
                .unwrap();
            let mut interrupted = workspace.snapshot_with_root_settings(&key);
            let flag = Arc::new(AtomicBool::new(false));
            if mode == "inherited before" {
                assert!(
                    crate::engine::control::run(Some(Arc::clone(&flag)), || {
                        flag.store(true, Ordering::Relaxed);
                        assert!(interrupted.get_model(&key).is_none());
                    })
                    .is_err()
                );
            } else {
                interrupted.cancellation = Some(Arc::clone(&flag));
                if mode == "during parse" {
                    // The first checkpoint enters Doc::model; the next is the
                    // expanded parser, after macro expansion has completed.
                    crate::engine::control::cancel_after(&flag, 1);
                } else {
                    flag.store(true, Ordering::Relaxed);
                }
                assert!(interrupted.get_model(&key).is_none(), "{mode}");
            }
            assert!(flag.load(Ordering::Relaxed), "{mode}");
            assert!(workspace.docs[&key].model.get().is_none(), "{mode}");
            let fresh = workspace.snapshot_with_root_settings(&key);
            let model = fresh.get_model(&key).unwrap();
            assert!(!model.macro_incomplete(), "{mode}");
            assert_eq!(model.endogenous.len(), 1, "{mode}");
            assert_eq!(model.equations.len(), 1, "{mode}");
            let original = workspace.get_model(&key).unwrap();
            assert_eq!(original.equations.len(), 1, "{mode}");
        }
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        let resolved = folder.canonicalize().unwrap();
        assert!(resolved.starts_with(&temporary) && resolved != temporary);
        std::fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn oversized_overlay_edits_change_revision_without_copying_contents() {
        let mut workspace = Workspace::new();
        workspace
            .set_default_macro_work_limit(MacroWorkLimit::new(MacroWorkLimit::MAX as u64).unwrap());
        let source = " ".repeat(INPUT_FILE_BYTE_CAP + 1);
        workspace.update_document("/budget/root.mod", source.clone());
        let first = workspace.input_revision("/budget/root.mod").unwrap();
        workspace.update_document("/budget/root.mod", source.clone());
        assert_eq!(first, workspace.input_revision("/budget/root.mod").unwrap());
        let mut changed = source;
        changed.replace_range(0..1, "x");
        workspace.update_document("/budget/root.mod", changed);
        assert_ne!(first, workspace.input_revision("/budget/root.mod").unwrap());
        let key = normalize_uri("/budget/root.mod");
        assert!(workspace.input_file(&key).bytes.is_none());
    }
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

fn file_basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod compare_snapshot_tests {
    use super::Workspace;

    #[test]
    fn snapshot_rejects_disk_changes_before_hash_and_after_hash() {
        let path = std::env::temp_dir().join(format!(
            "dygnosis-compare-snapshot-{}-{}.mod",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "var old_name;").unwrap();
        let uri = path.to_str().unwrap();
        let mut workspace = Workspace::new();
        workspace.load_from_disk(&path).unwrap();
        std::fs::write(&path, "var new_name;").unwrap();
        workspace.input_revision(uri).unwrap();
        assert!(
            !workspace.input_snapshot_is_current(uri),
            "parsed source predates hashed bytes"
        );
        workspace.load_from_disk(&path).unwrap();
        workspace.input_revision(uri).unwrap();
        assert!(workspace.input_snapshot_is_current(uri));
        std::fs::write(&path, "var newest_name;").unwrap();
        assert!(
            !workspace.input_snapshot_is_current(uri),
            "disk write after captured revision"
        );
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod workspace_snapshot_tests {
    use super::*;

    #[test]
    fn parameter_edits_and_undo_keep_sites_and_timing_but_recheck_which_helpers_exist() {
        // A digit change keeps name sites and equation timing. Restoring
        // a previous value must not restore the previous file set.
        use crate::engine::analysis::timing::TimingAnalysis;
        use crate::engine::workspace::companion::SITE_SCANS;
        let dir = std::env::temp_dir().join(format!("dygnosis undo calls {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = path_key(&dir.join("model.mod"));
        let helper = dir.join("helper.m");
        let mut live = Workspace::new();
        let mut prior = None;
        let mut timing = None;
        for (value, present) in [(1, false), (2, true), (1, true), (2, false), (7, false)] {
            if present {
                std::fs::write(&helper, "function y=helper(x)\ny=x;\nend;\n").unwrap();
            } else if helper.is_file() {
                std::fs::remove_file(&helper).unwrap();
            }
            let text = format!("parameters h p; h=helper(1); p={value}; var y; model; y=p*h; end;");
            live.update_document_at(root.clone(), text.clone(), true);
            SITE_SCANS.set(0);
            let revision = live.input_revision(&root).unwrap();
            let records = live.companion_records(&root).unwrap();
            assert_eq!(
                records
                    .iter()
                    .any(|r| r.name == "helper" && r.path.is_some()),
                present
            );
            assert_eq!(SITE_SCANS.get(), usize::from(prior.is_none()), "{text}");
            let facts = TimingAnalysis::for_model(live.get_effective_model(&root).unwrap());
            if let Some(previous) = timing.replace(Arc::clone(&facts)) {
                assert!(Arc::ptr_eq(&facts, &previous), "rebuilt timing for {text}");
            }
            if let Some(previous) = prior.replace(revision.clone()) {
                assert_ne!(previous, revision);
            }
            let mut clean = Workspace::new();
            clean.update_document(&root, text);
            assert_eq!(clean.input_revision(&root).unwrap(), revision);
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn retained_companions_follow_disk_creation_and_removal_without_repeating_the_lookup() {
        // A repeated request can keep completed companion resolution. Every
        // missing candidate must still be watched for creation and removal.
        use include_resolver::{CANDIDATE_LOOKUPS, PATH_LOOKUPS};
        let dir =
            std::env::temp_dir().join(format!("dygnosis retained calls {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = path_key(&dir.join("root.mod"));
        let helper = dir.join("helper.m");
        std::fs::write(&root, "parameters p; p=helper(1); var x; model; x=p; end;").unwrap();
        let mut ws = Workspace::new();
        ws.set_root_search_paths(&root, vec![]);
        let mut revision = ws.input_revision(&root).unwrap();
        let mut present = false;
        for expected in [false, true, true, false, false] {
            if present != expected {
                if expected {
                    std::fs::write(&helper, "function y=helper(x)\ny=x;\nend;\n").unwrap();
                } else {
                    std::fs::remove_file(&helper).unwrap();
                }
            }
            let mut snapshot = ws.snapshot_with_root_settings(&root);
            CANDIDATE_LOOKUPS.set(0);
            PATH_LOOKUPS.set(0);
            let current = snapshot.input_revision(&root).unwrap();
            let records = snapshot.companion_records(&root).unwrap();
            assert_eq!(
                records
                    .iter()
                    .any(|r| r.name == "helper" && r.path.is_some()),
                expected
            );
            assert_eq!(current == revision, present == expected);
            if present == expected {
                let selected = records.iter().filter(|r| r.path.is_some()).count();
                assert!(
                    CANDIDATE_LOOKUPS.get() <= PATH_LOOKUPS.get() + selected,
                    "searched unchanged candidate paths again"
                );
            }
            ws = snapshot;
            revision = current;
            present = expected;
        }
        std::fs::remove_file(&root).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn scoped_resolution_observes_each_guard_once_and_preserves_shadowing() {
        // Recording a missing candidate and resolving it used to normalize
        // the same name twice, even on a miss in every search folder.
        use include_resolver::CANDIDATE_LOOKUPS;
        let dir = std::env::temp_dir().join(format!("dygnosis candidates {}", std::process::id()));
        let search = dir.join("lib");
        std::fs::create_dir_all(&search).unwrap();
        let root = path_key(&dir.join("base.mod"));
        for mask in 0..16 {
            let name = format!("f{mask}");
            let candidates = [
                dir.join(&name),
                search.join(&name),
                dir.join(format!("{name}.m")),
                search.join(format!("{name}.m")),
            ];
            let mut ws = Workspace::new();
            ws.update_document(&root, "var y;");
            ws.set_root_search_paths(&root, vec![search.clone()]);
            for (i, path) in candidates.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    if i % 2 == 0 {
                        ws.update_document(path.to_str().unwrap(), "y=1;");
                    } else {
                        std::fs::write(path, "y=2;").unwrap();
                    }
                }
            }
            ws.spliced_source(&root);
            for (include, n) in [(true, 2), (false, 4)] {
                let expected = (0..n)
                    .find(|i| mask & (1 << i) != 0)
                    .map(|i| path_key(&candidates[i]));
                let guards: HashSet<_> = candidates[..n].iter().map(|p| path_key(p)).collect();
                CANDIDATE_LOOKUPS.set(0);
                let result = if include {
                    ws.resolve_filename(&root, &name, &[], &mut Default::default())
                } else {
                    ws.resolve_companion_from_root(&root, &name, &[".m"])
                };
                let probes = CANDIDATE_LOOKUPS.get();
                assert_eq!(result.as_deref().map(path_key), expected, "{mask}");
                assert_eq!(ws.dependency_candidates[&root].keys, guards, "{mask}");
                assert!(
                    probes <= n,
                    "{mask}, include {include}, {probes} probes for {n} paths"
                );
            }
            for path in candidates {
                if path.is_file() {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
        std::fs::remove_dir(search).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn a_loaded_root_keeps_one_key_for_an_input_revision_and_its_model() {
        // Re-resolving the same alias for the includes, companions and
        // retained model can put different roots into one answer.
        use include_resolver::PATH_LOOKUPS;
        for name in ["root.mod", "β #2 %.mod", "sub folder/model.mod"] {
            let path = std::env::temp_dir()
                .join("dygnosis root alias test")
                .join(name);
            let path = path.to_str().unwrap();
            let uri = tower_lsp::lsp_types::Url::from_file_path(path)
                .unwrap()
                .to_string();
            let mut ws = Workspace::new();
            let mut prior = None;
            for value in [1, 2, 5] {
                let text = format!("parameters p; p={value}; var x; model; x=p; end;");
                ws.update_document(path, &text);
                PATH_LOOKUPS.set(0);
                let revision = ws.input_revision(&uri).unwrap();
                assert_ne!(prior.replace(revision.clone()), Some(revision.clone()));
                assert_eq!(PATH_LOOKUPS.get(), 1, "input {uri}");
                assert_eq!(ws.input_revision(path).unwrap(), revision);
                PATH_LOOKUPS.set(0);
                let model = ws.effective_model_snapshot(&uri).unwrap();
                assert_eq!(model.source, text);
                assert_eq!(PATH_LOOKUPS.get(), 1, "model {uri}");
                PATH_LOOKUPS.set(0);
                let report = ws.expand_report_snapshot(&uri).unwrap();
                assert!(report.complete && report.effective_text.contains(&value.to_string()));
                assert_eq!(PATH_LOOKUPS.get(), 1, "expansion {uri}");
                assert!(ws.input_snapshot_is_current(path));
            }
        }
    }

    #[test]
    fn isolated_snapshots_bind_settings_and_inputs_to_one_root_lookup() {
        // Do not resolve an alias independently for its document, paths and
        // budget. Different search folders and limits require new results.
        use include_resolver::PATH_LOOKUPS;
        let base = std::env::temp_dir().join(format!("dygnosis #α-{}", std::process::id()));
        let path = base.join("main.mod");
        let uri = path.to_str().unwrap();
        let mut workspace = Workspace::new();
        workspace.update_document(uri, "var y; model;\n@#include \"eq.inc\"\nend;");
        let paths: Vec<_> = ["left", "right"].map(|sub| base.join(sub)).into();
        for (i, path) in paths.iter().enumerate() {
            workspace.update_document(path.join("eq.inc").to_str().unwrap(), format!("y={i};"));
        }
        workspace.set_root_search_paths(uri, vec![paths[0].clone()]);
        let original = workspace.expand_report_snapshot(uri).unwrap();
        assert!(
            original.complete
                && original
                    .effective_text
                    .split_whitespace()
                    .collect::<String>()
                    .contains("y=0"),
            "{original:?}"
        );
        let mut report_only = workspace.snapshot_with_root_settings(uri);
        assert_eq!(report_only.expand_report_snapshot(uri).unwrap(), original);
        workspace.input_revision(uri).unwrap();
        workspace.get_effective_model(uri).unwrap();
        for mode in 0..3 {
            PATH_LOOKUPS.set(0);
            let mut copy = match mode {
                0 => workspace.snapshot_with_root_settings(uri),
                1 => workspace.snapshot_for_root(uri, vec![paths[1].clone()]),
                _ => workspace.snapshot_for_root_with_limit(
                    uri,
                    vec![paths[0].clone()],
                    MacroWorkLimit::new(1).unwrap(),
                ),
            };
            assert_eq!(PATH_LOOKUPS.get(), 1, "mode {mode}");
            let report = copy.expand_report_snapshot(uri).unwrap();
            match mode {
                0 => assert!(Arc::ptr_eq(&original, &report)),
                1 => assert!(
                    report.complete
                        && report
                            .effective_text
                            .split_whitespace()
                            .collect::<String>()
                            .contains("y=1"),
                    "{report:?}"
                ),
                _ => assert!(!report.complete),
            }
        }
    }

    // Written inspection over a plain, completed document used to run
    // the parser twice. An inactive branch still needs an independent
    // source view, even if both parses would have the same active names.
    #[test]
    fn written_views_use_only_compatible_completed_document_parses() {
        let root = "case.mod";
        for (body, plain) in [
            ("var y; model;\n#tmp=1;\n[name='e'] y=tmp;\nend;\n", true),
            (
                "parameters a; a=1;\nvar y $Y$ (long_name='title');\nmodel; y=a; end;",
                true,
            ),
            ("w=foo(1); data(nobs=1);\nvar y;\nmodel; y=1; end;", true),
            ("var y;\nverbatim;\nx=4;\nend;\nmodel; y=1; end;", true),
            ("model;\ny=0;\nshocks;\nvar e; stderr 1;\nend;", true),
            ("@#if 0\nvar dormant;\n@#endif\nvar live;\n", false),
            ("@#define n=2\nvar y@{n};\n", false),
            ("@#include \"unknown.inc\"\nvar live;", false),
        ] {
            for end in ["\n", "\r\n", "\r"] {
                let source = format!("% λ\n{body}").replace('\n', end);
                let files = BTreeMap::from([(root.to_owned(), source.clone())]);
                let cold = Workspace::overlay_documents(&files);
                let expected = cold.source_inventory(root).unwrap();
                let warm = Workspace::overlay_documents(&files);
                let model = warm.model_snapshot(root).unwrap();
                assert!(model.parse_completed, "{source:?}");
                let actual = warm.source_inventory(root).unwrap();
                assert_eq!(actual.items, expected.items, "{source:?}");
                assert_eq!(actual.named_sites, expected.named_sites, "{source:?}");
                assert_eq!(actual.folds, expected.folds, "{source:?}");
                assert_eq!(actual.work_used, expected.work_used, "{source:?}");
                assert_eq!(actual.coverage_cause, expected.coverage_cause, "{source:?}");
                assert_eq!(
                    actual.parse_passes + usize::from(plain),
                    expected.parse_passes,
                    "{source:?}"
                );
            }
        }
    }

    #[test]
    fn trailing_comments_can_reuse_an_exclusive_parse_without_reusing_old_positions() {
        // A note after a complete model should not reconstruct its syntax.
        // Effective preview, source guards, diagnostics and their fixes still
        // describe the new file, including the new EOF.
        use crate::engine::diagnostics::POSITION_ANALYSES;
        use crate::engine::diagnostics::check_in_workspace_with_origins;
        use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;
        let root = "model.mod";
        for sep in ["\n", "\r\n", "\r"] {
            for tail in ["end;", "end;\nstoch_simul(order=1);"] {
                let body =
                    format!("var y;\nparameters p;\np=.5;\nmodel;\n# a=p*y(-1);\ny=a;\n{tail}")
                        .replace('\n', sep);
                let mut ws = Workspace::overlay_documents(&BTreeMap::new());
                let mut previous = None;
                let mut offsets = None;
                for note in [
                    "",
                    "// extra",
                    "% 💡 note",
                    " // y=0;\n% end;",
                    "  ",
                    "// one\n// two",
                    "",
                ] {
                    let text = format!("{body}{sep}{}", note.replace('\n', sep));
                    let mut fresh = Workspace::overlay_documents(&BTreeMap::from([(
                        root.to_owned(),
                        text.clone(),
                    )]));
                    ws.update_document(root, &text);
                    PARSE_EXPANDED_BUILDS.set(0);
                    let revision = ws.input_revision(root).unwrap();
                    let model = ws.get_effective_model(root).unwrap();
                    let current = model.expanded_tokens.as_ptr();
                    if let Some(original) = offsets.replace(current) {
                        assert_eq!(
                            current, original,
                            "rebuilt all offsets for a new EOF: {text:?}"
                        );
                    }
                    assert_eq!(
                        model.source,
                        crate::engine::language::parser::normalize_newlines(&text)
                    );
                    assert_eq!(
                        model.expanded_tokens.last().unwrap().span.start as usize,
                        text.len()
                    );
                    assert_eq!(
                        PARSE_EXPANDED_BUILDS.get(),
                        usize::from(previous.is_none()),
                        "{text:?}"
                    );
                    assert_ne!(previous.as_deref(), Some(revision.as_str()));
                    assert_eq!(revision, fresh.input_revision(root).unwrap());
                    let first = previous.replace(revision).is_none();
                    assert_eq!(
                        ws.expand_report_snapshot(root),
                        fresh.expand_report_snapshot(root),
                        "{text:?}"
                    );
                    POSITION_ANALYSES.set(0);
                    let live = check_in_workspace_with_origins(&mut ws, root);
                    assert_eq!(POSITION_ANALYSES.get(), usize::from(first), "{text:?}");
                    let clean = check_in_workspace_with_origins(&mut fresh, root);
                    assert_eq!(live.diagnostics, clean.diagnostics, "{text:?}");
                    assert_eq!(
                        ws.source_inventory(root).unwrap().folds,
                        fresh.source_inventory(root).unwrap().folds
                    );
                }
            }
        }
    }

    #[test]
    fn bare_cr_does_not_make_normalized_and_original_token_readers_rescan_or_mix() {
        // A raw line comment can extend farther than the normalized one.
        // Reuse the two byte strings independently, regardless of read order.
        use crate::engine::language::lexer::{TOKENIZED_BYTES, tokenize};
        for nl in ["\r", "\n", "\r\n"] {
            let original = format!("var x; // λ😀{nl}model;{nl}x=0;{nl}end;{nl}");
            let normalized = crate::engine::language::parser::normalize_newlines(&original);
            for first in [false, true] {
                let source =
                    MacroSource::build(Arc::new(original.clone()), &mut MacroBudget::new())
                        .unwrap();
                let mut inputs = [original.as_str(), normalized.as_str()];
                if first {
                    inputs.reverse();
                }
                for text in inputs {
                    source.raw_tokens(text);
                }
                for text in inputs {
                    let fresh = tokenize(text);
                    TOKENIZED_BYTES.set(0);
                    let actual = source.raw_tokens(text);
                    assert_eq!(TOKENIZED_BYTES.get(), 0, "{nl:?} {text:?}");
                    assert!(
                        actual
                            .iter()
                            .map(|t| (t.kind, t.span, t.text(text)))
                            .eq(fresh.iter().map(|t| (t.kind, t.span, t.text(text))))
                    );
                }
            }
        }
    }

    #[test]
    fn plain_assignment_digits_preserve_only_independent_written_rows() {
        // A hover after adjusting a coefficient used to rebuild Outline
        // and folding. Never mutate a reader of the preceding revision
        // or transfer stale number tokens, macro text or positions.
        use crate::engine::analysis::source_inventory::INVENTORY_BUILDS;
        let root = "untitled:main.mod";
        for newline in ["\n", "\r\n", "\r"] {
            for (before, after, suffix, reusable) in [
                ("0.81", "0.93", "", true),
                ("0.81", "0.00", "shocks; var e; stderr p; end;", true),
                ("0.81; q=1", "0.92; q=2", "", true),
                ("0.81; q=1", "0.92; q=2", "q=p+1;", false),
                ("0.81", "0.9", "", false),
                ("1+2", "1+3", "", false),
                ("1", "2", "@#define k = 1", false),
                ("1", "2", "q=p+1;", false),
            ] {
                let source = |value: &str| {
                    format!("// λ\nvar y; varexo e; parameters p q;\np={value};\nmodel;\n[name='price'] y=p*y(-1)+e;\nend;\n{suffix}\n").replace('\n',newline)
                };
                for busy in [false, true] {
                    let mut ws = Workspace::new();
                    ws.update_document_at(root.into(), source(before), true);
                    ws.get_model(root).unwrap();
                    // Hover stores a weak reference to the written
                    // inventory in the old availability projection.
                    let availability = Arc::clone(
                        &ws.source_structure(root, &Default::default())
                            .unwrap()
                            .files[0]
                            .availability,
                    );
                    let old = ws.source_inventory(root).unwrap();
                    let revision = old.source_revision.clone();
                    let held = busy.then_some(old);
                    let next = source(after);
                    let mut fresh = Workspace::new();
                    fresh.update_document_at(root.into(), next.clone(), true);
                    fresh.get_model(root).unwrap();
                    let expected = fresh.source_inventory(root).unwrap();
                    INVENTORY_BUILDS.set(0);
                    ws.update_document_at(root.into(), next.clone(), true);
                    ws.get_model(root).unwrap();
                    let actual = ws.source_inventory(root).unwrap();
                    let projected = ws.source_structure(root, &Default::default()).unwrap();
                    assert_eq!(projected.files[0].source_revision, actual.source_revision);
                    assert!(!Arc::ptr_eq(
                        &projected.files[0].availability,
                        &availability
                    ));
                    assert_ne!(actual.source_revision, revision);
                    assert_eq!(actual.source_revision, expected.source_revision);
                    assert_eq!(actual.items, expected.items);
                    assert_eq!(actual.folds, expected.folds);
                    assert_eq!(actual.named_sites, expected.named_sites);
                    assert_eq!(actual.work_used, expected.work_used);
                    assert_eq!(actual.coverage_cause, expected.coverage_cause);
                    assert_eq!(
                        actual.original_tokens().is_some(),
                        expected.original_tokens().is_some()
                    );
                    let lexemes = |inventory: &SourceInventory| {
                        inventory
                            .lexical_tokens
                            .iter()
                            .map(|token| (token.span, token.kind, token.text(&next).to_owned()))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(lexemes(&actual), lexemes(&expected));
                    if let Some(reader) = held {
                        assert_eq!(reader.source_revision, revision);
                    } else {
                        assert_eq!(INVENTORY_BUILDS.get(), usize::from(!reusable), "{next:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_reader_of_raw_spelling_does_not_force_a_full_lex_after_a_digit_edit() {
        // A written hover can still own the old source. Its plain token
        // offsets remain useful and it must keep reading the old text.
        use crate::engine::language::lexer::TOKENIZED_BYTES;
        let root = "main.mod";
        for nl in ["\n", "\r\n", "\r"] {
            let source =
                |value| format!("parameters p;{nl}p=0.{value};{nl}var y; model; y=p; end;");
            let mut ws = Workspace::overlay_documents(&BTreeMap::new());
            ws.update_document(root, source(81));
            let old = ws.get_model(root).unwrap().macro_source.clone().unwrap();
            let tokens = old.raw_tokens(&old.normalized);
            ws.update_document(root, source(92));
            TOKENIZED_BYTES.set(0);
            let model = ws.get_model(root).unwrap();
            let current = model.macro_source.as_ref().unwrap();
            let new = current.raw_tokens(&current.normalized);
            assert_eq!(model.param_assignments[0].expression, "0.92");
            let literal = tokens
                .iter()
                .position(|t| t.text(&old.normalized) == "0.81")
                .unwrap();
            assert_eq!(new[literal].text(&current.normalized), "0.92");
            assert!(TOKENIZED_BYTES.get() < current.original.len(), "{nl:?}");
        }
    }

    #[test]
    fn parameter_undo_keeps_only_the_exact_preceding_local_check() {
        // The duplicate warning must change with each digit. Immediate undo
        // should reuse the checked result, but a different assignment cannot.
        use crate::engine::diagnostics::{POSITION_ANALYSES, check_in_workspace_with_origins};
        let root = "main.mod";
        for nl in ["\n", "\r\n", "\r"] {
            let mut ws = Workspace::overlay_documents(&BTreeMap::new());
            for (p, q, fresh) in [
                (1, 1, true),
                (2, 1, true),
                (1, 1, false),
                (2, 1, false),
                (2, 2, true),
                (1, 2, true),
                (2, 2, false),
                (2, 1, true),
            ] {
                let source =
                    format!("parameters p q; p=1; q=2;\np={p};\nq={q};\nvar y; model; y=p+q; end;")
                        .replace('\n', nl);
                ws.update_document_at(root.into(), source.clone(), true);
                use crate::engine::analysis::named_callbacks::{CALLBACK_BUILDS, collect};
                use crate::engine::workspace::companion::SITE_SCANS;
                POSITION_ANALYSES.set(0);
                CALLBACK_BUILDS.set(0);
                SITE_SCANS.set(0);
                ws.companion_records(root).unwrap();
                collect(ws.get_effective_model(root).unwrap());
                let result = check_in_workspace_with_origins(&mut ws, root);
                let passes = POSITION_ANALYSES.get();
                let callbacks = CALLBACK_BUILDS.get();
                let sites = SITE_SCANS.get();
                let mut clean = Workspace::overlay_documents(&BTreeMap::from([(
                    root.to_owned(),
                    source.clone(),
                )]));
                assert_eq!(
                    result.diagnostics,
                    check_in_workspace_with_origins(&mut clean, root).diagnostics,
                    "{source:?}"
                );
                assert_eq!(
                    result
                        .diagnostics
                        .iter()
                        .filter(|d| d.code == "W056")
                        .count(),
                    usize::from(p == 1) + usize::from(q == 2),
                    "{source:?}"
                );
                assert_eq!(passes, usize::from(fresh), "{source:?}");
                if !fresh {
                    assert_eq!((callbacks, sites), (0, 0), "{source:?}");
                }
            }
        }
    }

    // A replacement decimal in a complete parameter assignment has no
    // syntax effect. Never reuse it as a folded later value or edit a
    // model still being read by an older request.
    #[test]
    fn clean_equation_checks_survive_only_independent_calibrations() {
        use crate::engine::diagnostics::{
            analyze, check_w130::LINEAR_WALKS, diag_shape::DUPLICATE_WALKS,
        };
        // The changed number can create or remove W056. It cannot affect
        // duplicate equations or linear operators, but an equation edit can.
        for nl in ["\n", "\r\n", "\r"] {
            let mut ws = Workspace::new();
            for (digit, second, duplicate, nonlinear, walks) in [
                (1, "z=p*z(-1)", false, false, (1, 1)),
                (2, "z=p*z(-1)", false, false, (0, 0)),
                (2, "y=p*y(-1)", true, false, (1, 1)),
                (3, "y=p*y(-1)", true, false, (1, 0)),
                (3, "z=log(z(-1))", false, true, (1, 1)),
                (1, "z=log(z(-1))", false, true, (0, 1)),
            ] {
                let text = format!(
                    "var y z; parameters p; p=1; p={digit};{nl}model(linear);{nl}y=p*y(-1);{nl}{second};{nl}end;"
                );
                let expected = analyze(&crate::parse(&text));
                ws.update_document("root.mod", text.clone());
                DUPLICATE_WALKS.set(0);
                LINEAR_WALKS.set(0);
                let rows = analyze(ws.get_effective_model("root.mod").unwrap());
                assert_eq!(rows, expected, "{text:?}");
                for (code, present) in [
                    ("W054", duplicate),
                    ("W140", nonlinear),
                    ("W056", digit == 1),
                ] {
                    assert_eq!(
                        rows.iter().any(|r| r.code == code),
                        present,
                        "{text:?} {code}"
                    );
                }
                assert_eq!(
                    (DUPLICATE_WALKS.get(), LINEAR_WALKS.get()),
                    walks,
                    "{text:?}"
                );
            }
        }
    }

    #[test]
    fn clean_syntax_survives_a_digit_edit_but_not_a_lost_separator() {
        // A numeric edit need not run all structural checks again. Removing
        // a semicolon must still recompute the exact diagnostic and repair.
        use crate::engine::diagnostics::check_parse::{PARSE_CHECKS, check_parse};
        for end in ["\n", "\r\n", "\r"] {
            let mut ws = Workspace::new();
            for (p, separator, inspect) in [
                ("0.8", ";", true),
                ("0.9", ";", false),
                ("1.0", ";", false),
                ("1.0", "", true),
                ("1.0", ";", true),
                ("2.7", ";", false),
            ] {
                let source = format!(
                    "parameters p q;{end}p={p}{separator} q=2;{end}var y; model; y=p+q; end;"
                );
                let fresh = check_parse(&crate::parse(&source));
                ws.update_document("root.mod", source.clone());
                PARSE_CHECKS.set(0);
                let current = check_parse(ws.get_effective_model("root.mod").unwrap());
                assert_eq!(current, fresh, "{source:?}");
                assert_eq!(
                    current.iter().any(|row| row.code == "E001"),
                    separator.is_empty(),
                    "{source:?}"
                );
                assert_eq!(PARSE_CHECKS.get(), usize::from(inspect), "{source:?}");
            }
        }
    }

    #[test]
    fn edits_to_many_calibrations_refresh_every_value_and_undo_together() {
        // Crossing a chunk or a statement boundary must not stop validation
        // early, or leave later numeric values from the preceding revision.
        use crate::engine::analysis::assignment_values::assignment_values;
        use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;
        let root = "untitled:many-parameters.mod";
        for n in [2, 19, 401] {
            let names = (0..n).map(|i| format!("p{i}")).collect::<Vec<_>>();
            let source = |d| {
                let mut text = format!("var y; parameters {};\n", names.join(" "));
                for (i, name) in names.iter().enumerate() {
                    text.push_str(&format!("{name}=0.{d}{i:03};\n"));
                }
                text.push_str("model; y=p0*y(-1); end;");
                text
            };
            let mut ws = Workspace::new();
            ws.update_document_at(root.into(), source(1), true);
            ws.get_model(root).unwrap();
            for (text, reusable) in [
                (source(2), true),
                (source(1), true),
                (source(3).replace("y=p0", "y=p1"), false),
            ] {
                let fresh = crate::parse(&text);
                PARSE_EXPANDED_BUILDS.set(0);
                ws.update_document_at(root.into(), text, true);
                let current = ws.effective_model_snapshot(root).unwrap();
                assert_eq!(PARSE_EXPANDED_BUILDS.get() == 0, reusable);
                assert_eq!(assignment_values(&current), assignment_values(&fresh));
                assert_eq!(current.numeric_literal_texts, fresh.numeric_literal_texts);
                assert_eq!(current.equations[0].rhs, fresh.equations[0].rhs);
                assert_eq!(crate::analyze(&current), crate::analyze(&fresh));
            }
        }
    }

    #[test]
    fn parameter_digits_reuse_only_independent_syntax() {
        use crate::engine::analysis::{
            assignment_values::assignment_values, model_info::model_info_json,
        };
        use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;

        let root = "untitled:edit-coefficients.mod";
        for nl in ["\n", "\r\n", "\r"] {
            for (before, after, suffix, independent) in [
                ("0.95", "0.81", "", true),
                ("0.95", "0.81", "var z (long_name='new output');", true),
                ("1", "0", "shocks; var e; stderr p; end;", true),
                ("1", "2", "shocks; var e=p; end;", false),
                ("1", "2", "estimated_params; q,p,0,2; end;", false),
                ("1", "2", "ramsey_model(planner_discount=p);", false),
                ("0.95", "0.81", "q=p+0.81;", false),
                ("1", "2", "q=1/0;", false),
                ("1", "10", "", false),
                ("3+4", "3+5", "", false),
                ("1", "2", "@#define k = 1", false),
                ("1; q=1", "2; q=2", "", true),
                ("1; q=1e2", "2; q=3e4", "", true),
                ("1; q=1; p=3", "2; q=2; p=4", "", true),
                ("1; q=1e002", "2; q=1e999", "", false),
                ("1; q=1", "2; p=2", "", false),
                ("1; q=1", "2; q=2", "q=p+1;", false),
                ("1; q=1", "2; q=2", "shocks; var e=q; end;", false),
            ] {
                let source = |value: &str| {
                    format!(
                    "// λ😀\nvar y; varexo e; parameters p q;\np = {value};\nmodel; y=p*y(-1)+e; end;\n{suffix}\n"
                ).replace('\n', nl)
                };
                for busy in [false, true] {
                    let mut ws = Workspace::new();
                    ws.update_document_at(root.into(), source(before), true);
                    let old = ws.effective_model_snapshot(root).unwrap();
                    let offsets = old.expanded_tokens.as_ptr();
                    let previous = model_info_json(&old);
                    let _ = crate::analyze(&old);
                    let held = busy.then_some(old);
                    let text = source(after);
                    let mut fresh = Workspace::new();
                    fresh.update_document_at(root.into(), text.clone(), true);
                    let expected = fresh.effective_model_snapshot(root).unwrap();
                    PARSE_EXPANDED_BUILDS.set(0);
                    ws.update_document_at(root.into(), text.clone(), true);
                    let updated = ws.effective_model_snapshot(root).unwrap();
                    let parses = PARSE_EXPANDED_BUILDS.get();
                    if independent && !busy {
                        // A checked plain body already has a private copy
                        // of the offsets. Read the new spelling through it.
                        assert_eq!(updated.expanded_tokens.as_ptr(), offsets, "{text:?}");
                        let words = |m: &Model| {
                            m.expanded_tokens
                                .iter()
                                .map(|t| (t.kind, t.span, t.text(&m.source).to_owned()))
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(words(&updated), words(&expected), "{text:?}");
                        // A quoted label keeps a mapped source. It must
                        // contain the current digits even for earlier rows.
                        for (token, fresh) in updated
                            .expanded_tokens
                            .iter()
                            .zip(&expected.expanded_tokens)
                        {
                            assert_eq!(
                                token.emitted.as_ref().map(|e| (&e.source.text, e.span)),
                                fresh.emitted.as_ref().map(|e| (&e.source.text, e.span)),
                                "{text:?}"
                            );
                        }
                    }
                    assert_eq!(
                        model_info_json(&updated),
                        model_info_json(&expected),
                        "{text:?}"
                    );
                    assert_eq!(
                        assignment_values(&updated),
                        assignment_values(&expected),
                        "{text:?}"
                    );
                    assert_eq!(
                        crate::analyze(&updated),
                        crate::analyze(&expected),
                        "{text:?}"
                    );
                    assert_eq!(
                        updated.numeric_literals, expected.numeric_literals,
                        "{text:?}"
                    );
                    assert_eq!(
                        updated.numeric_literal_texts, expected.numeric_literal_texts,
                        "{text:?}"
                    );
                    assert_eq!(
                        updated.planner_discount, expected.planner_discount,
                        "{text:?}"
                    );
                    assert!(
                        updated
                            .estimated_params
                            .iter()
                            .map(|p| p.init)
                            .eq(expected.estimated_params.iter().map(|p| p.init)),
                        "{text:?}"
                    );
                    assert!(
                        updated
                            .shock_stmts
                            .iter()
                            .map(|s| s.rhs)
                            .eq(expected.shock_stmts.iter().map(|s| s.rhs)),
                        "{text:?}"
                    );
                    assert_eq!(
                        ws.input_revision(root),
                        fresh.input_revision(root),
                        "{text:?}"
                    );
                    if let Some(model) = held {
                        assert_eq!(model_info_json(&model), previous, "{text:?}");
                    }
                    assert_eq!(parses == 0, independent && !busy, "busy={busy} {text:?}");
                }
            }
        }
    }

    #[test]
    fn edited_spellings_reuse_only_matching_raw_boundaries_and_reparse_the_new_values() {
        // Guards rescanning identical boundaries, retaining old spellings or
        // sharing tokens across a newly formed exponent or macro directive.
        use crate::engine::language::lexer::{TOKENIZED_BYTES, tokenize};
        let root = "untitled:coefficients.mod";
        for nl in ["\n", "\r\n", "\r"] {
            for (old, new, compatible) in [
                ("rho=0.9;", "rho=0.8;", true),
                ("rho=4E-4;", "rho=5d-3;", true),
                ("rho=x1+wx;", "rho=x2+zy;", true),
                ("rho=x1; % 2", "rho=x2; % 5", true),
                ("rho='12';", "rho='34';", true),
                ("rho=1x2;", "rho=1e2;", false),
                ("rho=1e2;", "rho=1x2;", false),
                ("rho=1+2;", "rho=102;", false),
                ("rho=1-2;", "rho=1+2;", false),
                ("rho=1;", "rho=12;", false),
                ("rho=1; /*X*/", "rho=1; /*X**", false),
                ("rho=1;", "@#if 1", false),
            ] {
                let body = |assignment: &str| {
                    format!(
                        "var x; parameters rho; % 🚀{nl}{assignment}{nl}model; x=rho*x(-1); end;{nl}"
                    )
                };
                let map =
                    |text| Workspace::overlay_documents(&BTreeMap::from([(root.to_owned(), text)]));
                let mut before = map(body(old));
                before.input_revision(root).unwrap();
                let prior = before.effective_model_snapshot(root).unwrap();
                let initial = prior.macro_source.as_ref().unwrap();
                initial.raw_tokens(&initial.original);
                let text = body(new);
                let mut live = map(text.clone());
                live.reuse_comparison_sources(&before, root);
                TOKENIZED_BYTES.set(0);
                let current = live.effective_model_snapshot(root).unwrap();
                assert!(!Arc::ptr_eq(&prior, &current));
                let source = current.macro_source.as_ref().unwrap();
                let raw = source.raw_tokens(&text);
                if compatible {
                    assert_eq!(TOKENIZED_BYTES.get(), 0, "{nl:?} {old} -> {new}");
                }
                assert!(
                    raw.iter()
                        .map(|t| (t.kind, t.span, t.text(&text)))
                        .eq(tokenize(&text)
                            .iter()
                            .map(|t| (t.kind, t.span, t.text(&text)))),
                    "{nl:?} {old} -> {new}"
                );
                let mut fresh = map(text);
                let reference = fresh.effective_model_snapshot(root).unwrap();
                assert!(
                    current
                        .expanded_tokens
                        .iter()
                        .map(|t| (t.kind, t.span, t.text(&current.source)))
                        .eq(reference.expanded_tokens.iter().map(|t| (
                            t.kind,
                            t.span,
                            t.text(&reference.source)
                        ))),
                    "{nl:?} {old} -> {new}"
                );
                assert_eq!(live.input_revision(root), fresh.input_revision(root));
            }
        }
    }

    #[test]
    fn a_trailing_note_moves_only_the_last_raw_token() {
        // Replaying the whole lexer on the edited model wastes an editor
        // pass. The written token view must still use the new EOF.
        use crate::engine::language::lexer::{TOKENIZED_BYTES, tokenize};
        let root = "edit.mod";
        for sep in ["\n", "\r\n"] {
            let mut ws = Workspace::overlay_documents(&BTreeMap::new());
            let body = format!("var x; model;{sep}x = .5*x(-1);{sep}end;");
            for (n, note) in ["", "// 🧭", "% ';", "// end; /*", "  ", "% */", ""]
                .iter()
                .enumerate()
            {
                let text = format!("{body}{sep}{note}");
                let fresh = tokenize(&text);
                ws.update_document(root, &text);
                TOKENIZED_BYTES.set(0);
                // A queued hover can reach the written lexer before the
                // diagnostic worker even starts parsing the active model.
                let prior_read = (n % 2 == 1).then(|| {
                    ws.docs[root]
                        .macro_source(&mut MacroBudget::new())
                        .unwrap()
                        .raw_tokens(&text)
                });
                let model = ws.get_model(root).unwrap();
                let actual = model.written_tokens();
                if let Some(tokens) = prior_read {
                    assert!(Arc::ptr_eq(&tokens, &actual));
                }
                assert!(
                    actual
                        .iter()
                        .map(|t| (t.kind, t.span, t.text(&text)))
                        .eq(fresh.iter().map(|t| (t.kind, t.span, t.text(&text)))),
                    "{text:?}"
                );
                if n != 0 {
                    assert!(TOKENIZED_BYTES.get() < body.len(), "{text:?}");
                }
            }
        }
    }

    #[test]
    fn written_hover_can_recover_the_unchanged_body_before_diagnostics_start() {
        // The lexer may already be ready when the diagnostics worker is
        // scheduled. An earlier written request must not parse that body.
        use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;
        let root = "edit.mod";
        for end in ["\n", "\r\n", "\r"] {
            let mut ws = Workspace::overlay_documents(&BTreeMap::new());
            let before = format!("var y;{end}model;{end}y=1;{end}end;");
            ws.update_document(root, &before);
            assert!(ws.get_model(root).unwrap().parse_completed);
            for note in ["// 🧭", "% note", "// model;\n// end;", ""] {
                let text = format!("{before}{end}{}", note.replace('\n', end));
                let fresh = Workspace::overlay_documents(&BTreeMap::from([(
                    root.to_string(),
                    text.clone(),
                )]));
                let clean = fresh.source_inventory(root).unwrap();
                ws.update_document(root, &text);
                PARSE_EXPANDED_BUILDS.set(0);
                let inventory = ws.source_inventory(root).unwrap();
                assert_eq!(inventory.folds, clean.folds, "{text:?}");
                assert_eq!(inventory.items, clean.items, "{text:?}");
                assert_eq!(inventory.source_revision, clean.source_revision, "{text:?}");
                assert_eq!(inventory.work_used, clean.work_used, "{text:?}");
                assert!(ws.get_model(root).unwrap().parse_completed);
                assert_eq!(PARSE_EXPANDED_BUILDS.get(), 0, "{text:?}");
            }
        }
    }

    #[test]
    fn trailing_notes_reuse_the_same_calls_but_resolve_companions_again() {
        // Adding a helper between edits must change input ownership. Only
        // the local call sites, timing and parse callbacks are still valid.
        use crate::engine::analysis::{named_callbacks, timing::TimingAnalysis};
        use crate::engine::workspace::companion::SITE_SCANS;
        let root = "root.mod";
        for end in ["\n", "\r\n", "\r"] {
            let mut ws = Workspace::overlay_documents(&BTreeMap::new());
            let mut prior = None;
            for (note, found) in [
                ("", false),
                ("// helper", false),
                ("% new", true),
                ("// λ", true),
            ] {
                if found {
                    ws.update_document("helper.m", "function y=helper(x)\ny=x;\nend;");
                }
                let text =
                    format!("var y; parameters p; p=helper(1); model; y=p*y(-1); end;{end}{note}");
                ws.update_document(root, &text);
                SITE_SCANS.set(0);
                let records = ws.companion_records(root).unwrap();
                assert_eq!(
                    records
                        .iter()
                        .any(|record| record.name == "helper" && record.path.is_some()),
                    found,
                    "{text:?}"
                );
                assert_eq!(SITE_SCANS.get(), usize::from(prior.is_none()), "{text:?}");
                let model = ws.get_effective_model(root).unwrap();
                let facts = (
                    named_callbacks::collect(model),
                    TimingAnalysis::for_model(model),
                );
                if let Some((callbacks, timing)) = prior.replace(facts.clone()) {
                    assert!(Arc::ptr_eq(&facts.0, &callbacks));
                    assert!(Arc::ptr_eq(&facts.1, &timing));
                }
            }
        }
    }

    #[test]
    fn trailing_macro_markers_and_body_edits_still_refresh_shock_warnings() {
        // W060 also looks at raw marker text. Identical parser tokens or
        // identically sized sources alone cannot prove unchanged checks.
        use crate::engine::diagnostics::check_in_workspace_with_origins;
        let root = "model.mod";
        for sep in ["\n", "\r\n", "\r"] {
            let mut ws = Workspace::overlay_documents(&BTreeMap::new());
            for (irf, note) in [
                (5, "// ok"),
                (5, "// @#"),
                (5, "// @{"),
                (5, "% 💡"),
                (0, "% 💡"),
                (6, "% 💡"),
                (6, "// ok"),
            ] {
                let text = format!(
                    "var y; varexo e; model; y=e; end;{sep}stoch_simul(irf={irf});{sep}{note}"
                );
                ws.update_document(root, &text);
                let mut fresh = Workspace::overlay_documents(&BTreeMap::from([(
                    root.to_owned(),
                    text.clone(),
                )]));
                let live = check_in_workspace_with_origins(&mut ws, root);
                let clean = check_in_workspace_with_origins(&mut fresh, root);
                assert_eq!(live.diagnostics, clean.diagnostics, "{text:?}");
                assert_eq!(
                    live.diagnostics.iter().any(|d| d.code == "W060"),
                    irf > 0 && !note.contains('@'),
                    "{text:?}"
                );
            }
        }
    }

    #[test]
    fn trivia_reuse_never_changes_a_retained_document_or_hides_a_new_token() {
        use crate::engine::diagnostics::check_in_workspace_with_origins;
        let root = "model.mod";
        for initial in [
            "var y; model; y=0; end;",
            "var y; model; y=0; end",
            "var y;\ndisp('x');",
            "@#define N=1\nvar y; model; y=@{N}; end;",
        ] {
            for suffix in [
                "\n// 😀",
                "\n/*",
                "\n@#if 0\n",
                "\nparameters p;",
                "\n// note\nsteady;",
                "\n@{1}",
            ] {
                let mut ws = Workspace::overlay_documents(&BTreeMap::new());
                ws.update_document(root, initial);
                let retained = ws.effective_model_snapshot(root).unwrap();
                let text = format!("{initial}{suffix}");
                ws.update_document(root, &text);
                let flag = Arc::new(AtomicBool::new(true));
                assert!(ws.docs[root].model(Some(flag)).is_none());
                let mut fresh = Workspace::overlay_documents(&BTreeMap::from([(
                    root.to_owned(),
                    text.clone(),
                )]));
                assert_eq!(
                    ws.expand_report_snapshot(root),
                    fresh.expand_report_snapshot(root),
                    "{text:?}"
                );
                assert_eq!(
                    check_in_workspace_with_origins(&mut ws, root).diagnostics,
                    check_in_workspace_with_origins(&mut fresh, root).diagnostics,
                    "{text:?}"
                );
                assert_eq!(retained.source, initial);
                assert_eq!(ws.get_effective_model(root).unwrap().source, text);
            }
        }
    }

    #[test]
    fn concurrent_document_reads_share_one_completed_parse() {
        // Racing syntax and symbol requests could all miss the same model
        // cell and parse identical bytes. Cancellation must not fill the cell.
        use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;
        use std::sync::Barrier;
        for prefix in ["", "@#define flag=1\n"] {
            let root = "model.mod";
            let source = format!("{prefix}var y; model; y=1{}; end;", "+y(-1)".repeat(500));
            let files = BTreeMap::from([(root.to_owned(), source)]);
            let workspace = Workspace::overlay_documents(&files);
            let doc = &workspace.docs[root];
            assert!(doc.model(Some(Arc::new(AtomicBool::new(true)))).is_none());
            let start = Barrier::new(4);
            let readers = std::thread::scope(|scope| {
                let requests: Vec<_> = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            PARSE_EXPANDED_BUILDS.with(|count| count.set(0));
                            start.wait();
                            let model = doc.model(None).unwrap();
                            (
                                Arc::clone(model),
                                PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get),
                            )
                        })
                    })
                    .collect();
                requests
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert!(
                readers
                    .iter()
                    .all(|(model, _)| model.parse_completed && Arc::ptr_eq(model, &readers[0].0))
            );
            assert_eq!(readers.iter().map(|(_, count)| count).sum::<usize>(), 1);
        }
    }

    #[test]
    fn written_reader_joins_a_plain_parse_and_retries_an_interrupted_one() {
        // Start the written request after the model parser reserved the same
        // document. The written lexer completes before the parse is released.
        for interrupt in [false, true] {
            let text = "var y;\nmodel;\ny=0;\nend;\n";
            let doc = Doc::new(Arc::new(text.into()), Default::default(), Some(1));
            let flag = Arc::new(AtomicBool::new(false));
            let budget = MacroBudget::with_limit(doc.work_limit, Some(Arc::clone(&flag)));
            let (waiter, joined) = std::sync::mpsc::channel();
            doc.parsing.waiter.set(waiter).unwrap();
            let inventory = std::thread::scope(|scope| {
                let producer = doc.parsing.begin(None).unwrap();
                let reader = scope.spawn(|| doc.source_inventory(None).unwrap());
                joined
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                flag.store(interrupt, Ordering::Relaxed);
                assert_eq!(doc.build_model(producer, budget, None).is_none(), interrupt);
                reader.join().unwrap()
            });
            assert_eq!(inventory.parse_passes, usize::from(interrupt));
            assert!(inventory.structure_complete());
            assert!(doc.model(None).unwrap().parse_completed);
        }
    }

    #[test]
    fn source_readers_never_wait_for_other_inputs_or_after_cancellation() {
        // A branch or a different work allowance requires its own source
        // pass. A cancelled reader must also leave the producer untouched.
        let limit = MacroWorkLimit::new(100_000).unwrap();
        let plain = "var y; model; y=0; end;";
        for (text, work_limit, cancel) in [
            (
                "@#if 0\nvar hidden;\n@#endif\nvar y;",
                Default::default(),
                false,
            ),
            (plain, limit, false),
            (plain, Default::default(), true),
        ] {
            let doc = Doc::new(Arc::new(text.into()), Default::default(), Some(1));
            let flag = Arc::new(AtomicBool::new(false));
            let (waiter, joined) = std::sync::mpsc::channel();
            doc.parsing.waiter.set(waiter).unwrap();
            let (done, finished) = std::sync::mpsc::channel();
            let timeout = std::time::Duration::from_secs(5);
            std::thread::scope(|scope| {
                let _producer = doc.parsing.begin(None).unwrap();
                scope.spawn(|| {
                    let read = doc.source_inventory_with_limit(work_limit, Some(Arc::clone(&flag)));
                    done.send(read.is_some_and(|inventory| inventory.structure_complete()))
                        .unwrap();
                });
                if cancel {
                    joined.recv_timeout(timeout).unwrap();
                    flag.store(true, Ordering::Relaxed);
                }
                assert_eq!(finished.recv_timeout(timeout).unwrap(), !cancel);
            });
            assert!(doc.model(None).unwrap().parse_completed);
        }
    }

    #[test]
    fn native_line_boundaries_are_identical_in_cold_and_warm_written_views() {
        // A standalone token carries emitted-source metadata. A pure copied
        // span must still leave the same helpers, native text and Dynare
        // commands visible as a fresh written-only request in either order.
        let root = "native.mod";
        for native in [
            "fprintf('end; var hidden;');",
            "x=1; var hidden;",
            "x=[1,2,...\n 3]; var hidden;",
            "x = mat(2:end)' + y;",
            "foo = 1 ... % pause\n+ 2; model; hidden=0;",
            "if foo, disp('x'); end",
            "{foo}; model;",
            "% foo='bar'; x=0;",
            "verbatim;\nx=1; var hidden;\nend;",
            "a=foo/* one\n two */(3);",
            "a=foo('*/'); // bar",
        ] {
            for ending in ["\n", "\r\n", "\r"] {
                for suffix in [
                    "var y; model; y=0; end;",
                    "parameters p; p=1;\nmodel;\ny=p;",
                ] {
                    let text = format!("% λ\n{native}\n{suffix}\n").replace('\n', ending);
                    let files = BTreeMap::from([(root.to_owned(), text.clone())]);
                    let fresh = Workspace::overlay_documents(&files)
                        .source_inventory(root)
                        .unwrap();
                    let warm = Workspace::overlay_documents(&files);
                    warm.model_snapshot(root).unwrap();
                    let checked = warm.source_inventory(root).unwrap();
                    assert_eq!(fresh.items, checked.items, "{text:?}");
                    assert_eq!(fresh.folds, checked.folds, "{text:?}");
                    assert_eq!(fresh.named_sites, checked.named_sites, "{text:?}");
                    assert_eq!(fresh.work_used, checked.work_used, "{text:?}");
                    assert_eq!(
                        fresh.structure_complete(),
                        checked.structure_complete(),
                        "{text:?}"
                    );
                    for token in fresh.lexical_tokens.iter() {
                        assert_eq!(
                            fresh.is_proven_native(token.span),
                            checked.is_proven_native(token.span),
                            "{text:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn written_inventory_reuses_snapshot_work_and_invalidates_changed_inputs() {
        // Guards repeated source parsing on snapshot requests and stale source
        // ranges after edits or a changed work allowance.
        let uri = "map/model.mod";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::from([(
            uri.into(),
            "@#if 0\nvar dormant;\n@#endif\nvar live;".into(),
        )]));
        let first = workspace.source_inventory(uri).unwrap();
        let snapshot = workspace.snapshot_for_root(uri, Vec::new());
        let parallel = std::thread::scope(|scope| {
            let left = scope.spawn(|| workspace.source_inventory(uri).unwrap());
            let right = scope.spawn(|| snapshot.source_inventory(uri).unwrap());
            (left.join().unwrap(), right.join().unwrap())
        });
        assert!(Arc::ptr_eq(&first, &parallel.0));
        assert!(Arc::ptr_eq(&first, &parallel.1));

        workspace.update_document(uri, "var replacement;");
        let edited = workspace.source_inventory(uri).unwrap();
        assert!(!Arc::ptr_eq(&first, &edited));
        assert_ne!(first.source_revision, edited.source_revision);
        assert!(Arc::ptr_eq(
            &first,
            &snapshot.source_inventory(uri).unwrap()
        ));

        workspace.set_root_macro_work_limit(uri, MacroWorkLimit::new(1).unwrap());
        let limited = workspace.source_inventory(uri).unwrap();
        assert!(!Arc::ptr_eq(&edited, &limited));
        assert!(limited.coverage_cause.is_some());
    }

    #[test]
    fn cancelled_written_inventory_is_not_shared_with_later_requests() {
        // Guards publishing cancellation as an empty but reusable inventory.
        let uri = "map/cancel.mod";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::from([(
            uri.into(),
            "@#if 0\nvar dormant;\n@#endif".into(),
        )]));
        let flag = Arc::new(AtomicBool::new(true));
        workspace.cancellation = Some(Arc::clone(&flag));
        assert!(workspace.source_inventory(uri).is_none());
        flag.store(false, Ordering::Relaxed);
        let inventory = workspace.source_inventory(uri).unwrap();
        assert!(inventory.coverage_cause.is_none());
        assert!(!inventory.items.is_empty());
    }

    #[test]
    fn overlay_input_proofs_share_bytes_and_survive_replacement_without_changing_revisions() {
        // Rechecking a large unsaved file must not copy its contents. An
        // already captured proof must stay immutable across a same-size edit.
        for prefix in ["", "% λ\r\n", "% 模型\n"] {
            let text = format!("{prefix}var y; model; y=1; end;");
            let mut workspace =
                Workspace::overlay_documents(&BTreeMap::from([("root.mod".into(), text.clone())]));
            let before = workspace.input_revision("root.mod").unwrap();
            let captured = workspace.input_file("root.mod");
            let bytes = captured.bytes.as_deref().unwrap();
            assert_eq!(bytes.as_ptr(), workspace.docs["root.mod"].source.as_ptr());
            fn hash(value: &impl Hash) -> u64 {
                let mut state = std::collections::hash_map::DefaultHasher::new();
                value.hash(&mut state);
                state.finish()
            }
            assert_eq!(hash(&captured.bytes), hash(&Some(text.as_bytes().to_vec())));
            workspace.update_document("root.mod", text.replace("=1", "=2"));
            assert_ne!(workspace.input_revision("root.mod").unwrap(), before);
            assert_eq!(bytes, text.as_bytes());
            workspace.update_document("root.mod", text);
            assert_eq!(workspace.input_revision("root.mod").unwrap(), before);
        }
    }

    #[test]
    fn supplied_snapshots_share_keys_until_an_overlay_changes() {
        // Full map snapshots must not copy caller paths for every checked
        // root, or expose edits and removals through the shared index.
        for folder in ["models", "モデル", &"x".repeat(4096)] {
            let file = format!("{folder}/shared.inc");
            let mut parent = Workspace::overlay_documents(&BTreeMap::from([
                ("a.mod".into(), "var a;".into()),
                (file.clone(), "var before;".into()),
            ]));
            let mut child = parent.snapshot_with_root_settings("a.mod");
            let key = |ws: &Workspace| ws.docs.get_key_value(&file).unwrap().0.as_ptr();
            assert_eq!(key(&parent), key(&child));
            parent.update_document(&file, "var after;");
            assert_eq!(child.get_source(&file), Some("var before;"));
            child.remove_document(&file);
            assert_eq!(child.get_source(&file), None);
            assert_eq!(parent.get_source(&file), Some("var after;"));
        }
    }

    #[test]
    fn snapshots_share_immutable_overlay_documents() {
        let root = std::env::temp_dir().join("dygnosis-overlay-snapshot.mod");
        let uri = root.to_str().unwrap();
        let mut workspace = Workspace::new();
        workspace.update_document(uri, "var before;");
        let snapshot = workspace.snapshot_for_root(uri, Vec::new());
        let key = normalize_uri(uri);
        assert!(Arc::ptr_eq(&workspace.docs[&key], &snapshot.docs[&key]));
        workspace.update_document(uri, "var after;");
        assert_eq!(snapshot.get_source(uri), Some("var before;"));
        assert_eq!(workspace.get_source(uri), Some("var after;"));
    }

    #[test]
    fn heavyweight_cache_eviction_keeps_owner_and_dependency_provenance() {
        let folder =
            std::env::temp_dir().join(format!("dygnosis-workspace-cache-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let included = folder.join("body.data");
        std::fs::write(&included, "y=0;\n").unwrap();
        let mut workspace = Workspace::new();
        let mut roots = Vec::new();
        for number in 0..12 {
            let root = folder.join(format!("root-{number}.mod"));
            std::fs::write(&root, "var y; model;\n@#include \"body.data\"\nend;\n").unwrap();
            workspace.input_revision(root.to_str().unwrap()).unwrap();
            roots.push(path_key(&root));
        }
        let retained = roots.iter().rev().take(8).cloned().collect();
        workspace.retain_analysis_roots(&retained);
        assert!(workspace.effective.len() <= 8);
        assert!(workspace.spliced.len() <= 8);
        assert!(workspace.input_snapshots.len() <= 8);
        assert!(
            workspace.docs.len() <= 9,
            "eight roots and their shared include"
        );
        assert_eq!(workspace.owner_roots(included.to_str().unwrap()).len(), 12);
        assert_eq!(workspace.dependency_candidates.len(), 12);
        let absolute = folder.canonicalize().unwrap();
        assert!(absolute.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        std::fs::remove_dir_all(absolute).unwrap();
    }
}

#[cfg(test)]
mod supplied_compare_revision_tests {
    use super::*;

    #[test]
    fn supplied_revisions_preserve_exact_keys_and_detect_changed_include_text() {
        let root = "map/./root.mod";
        let child = "map/./body";
        let mut workspace = Workspace::overlay_documents(&BTreeMap::from([
            (root.into(), "@#include \"body\"\n".into()),
            (child.into(), "var y; model; y=1; end;".into()),
        ]));
        let before = workspace.input_revision(root).unwrap();
        assert!(workspace.input_snapshot_is_current(root));
        assert!(workspace.input_snapshots.contains_key(root));
        assert!(workspace.snapshot_sources(root).contains_key(child));
        workspace.insert_overlay(child, "var y; model; y=2; end;".into());
        assert!(!workspace.input_snapshot_is_current(root));
        assert_ne!(workspace.input_revision(root).unwrap(), before);
        assert!(workspace.input_snapshot_is_current(root));
    }

    #[test]
    fn missing_supplied_input_has_no_host_disk_state() {
        let path =
            std::env::temp_dir().join(format!("dygnosis-map-state-{}.inc", std::process::id()));
        std::fs::write(&path, "host source").unwrap();
        let workspace = Workspace::overlay_documents(&BTreeMap::new());
        let state = workspace.input_file(path.to_str().unwrap());
        std::fs::remove_file(path).unwrap();
        assert!(!state.exists && !state.directory);
        assert!(state.bytes.is_none() && state.identity.is_none() && state.length.is_none());
    }
}

#[cfg(test)]
mod editor_input_reuse_tests {
    use super::*;
    use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;

    #[test]
    fn undo_cannot_pin_closed_sources_or_bypass_a_new_work_limit() {
        // Keep at most one plain parse for the editor. Closing the URI,
        // changing the budget or exceeding the text cap must release it.
        let root = "untitled:undo-limit.mod";
        let plain = "var x; model; x=0; end;";
        for (text, retained) in [
            (plain.to_owned(), true),
            (format!("{}{}", " ".repeat(256 * 1024), plain), false),
            (format!("@#define A = 0\n{plain}"), false),
        ] {
            for close in [true, false] {
                let mut workspace = Workspace::new();
                workspace.update_document_at(root.into(), text.clone(), true);
                let model = workspace.effective_model_snapshot(root).unwrap();
                let prior = Arc::downgrade(&model);
                drop(model);
                workspace.update_document_at(root.into(), plain.replace('0', "1"), true);
                assert_eq!(prior.upgrade().is_some(), retained);
                if close {
                    workspace.remove_document(root);
                } else {
                    let limit = MacroWorkLimit::new(1).unwrap();
                    workspace.set_root_macro_work_limit(root, limit);
                    workspace.update_document_at(root.into(), text.clone(), true);
                    let mut fresh = Workspace::new();
                    fresh.set_root_macro_work_limit(root, limit);
                    fresh.update_document(root, text.clone());
                    let live = workspace.get_model(root).map(Model::macro_incomplete);
                    assert_ne!(live, Some(false));
                    assert_eq!(live, fresh.get_model(root).map(Model::macro_incomplete));
                }
                assert!(prior.upgrade().is_none());
            }
        }
    }

    #[test]
    fn edited_overlays_defer_parse_and_preserve_independent_root_analysis() {
        // Guards blocking input commits with a parse and discarding another
        // root's valid model when the edited file is not one of its inputs.
        let mut workspace = Workspace::new();
        let a = "untitled:input-a.mod";
        let b = "untitled:input-b.mod";
        workspace.update_document(a, "var a; model; a=0; end;");
        workspace.update_document(b, "var b; model; b=0; end;");
        workspace.input_revision(a).unwrap();
        workspace.input_revision(b).unwrap();
        let before = Arc::clone(workspace.effective.get(b).unwrap());
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        workspace.update_document(a, "var changed; model; changed=1; end;");
        assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
        assert!(Arc::ptr_eq(&before, workspace.effective.get(b).unwrap()));
        assert_eq!(workspace.get_model(a).unwrap().equations.len(), 1);
        let model = workspace.get_model(a).unwrap();
        assert_eq!(model.name(model.endogenous[0].name), "changed");
    }

    #[test]
    fn removed_disk_input_preserves_independent_checked_root() {
        // Guards a saved-file event/deletion discarding an unrelated model's
        // parse, while the deleted source itself must no longer be available.
        let folder =
            std::env::temp_dir().join(format!("dygnosis-input-removal-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let a = folder.join("a.mod");
        let b = folder.join("b.mod");
        std::fs::write(&a, "var a; model; a=0; end;").unwrap();
        std::fs::write(&b, "var b; model; b=0; end;").unwrap();
        let mut workspace = Workspace::new();
        workspace.input_revision(a.to_str().unwrap()).unwrap();
        workspace.input_revision(b.to_str().unwrap()).unwrap();
        let before = Arc::clone(workspace.effective.get(&path_key(&b)).unwrap());
        std::fs::remove_file(&a).unwrap();
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        workspace.remove_document(a.to_str().unwrap());
        assert!(workspace.effective.contains_key(&path_key(&b)));
        assert!(workspace.input_revision(a.to_str().unwrap()).is_none());
        workspace.input_revision(b.to_str().unwrap()).unwrap();
        assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
        assert!(Arc::ptr_eq(
            &before,
            workspace.effective.get(&path_key(&b)).unwrap()
        ));
        // Re-acquisition after a disk event must preserve the same proof too.
        std::fs::write(&a, "var changed; model; changed=1; end;").unwrap();
        workspace.input_revision(a.to_str().unwrap()).unwrap();
        assert!(Arc::ptr_eq(
            &before,
            workspace.effective.get(&path_key(&b)).unwrap()
        ));
        let absolute = folder.canonicalize().unwrap();
        assert!(absolute.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        std::fs::remove_dir_all(absolute).unwrap();
    }
}
