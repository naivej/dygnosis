//! Pinned Dynare macro scanning, syntax checks, and bounded text expansion.

use crate::engine::analysis_configuration::{
    AnalysisOverride, MacroAvailabilityRegion, MacroExecutionContext, MacroExecutionInputs,
    ResolvedAnalysis, SourceLoopOccurrence,
};
use crate::engine::language::macro_source::MacroSource;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::engine::language::lexer::{Token, TokenKind};
use crate::engine::language::macro_expr::MacroBudget;
use crate::engine::language::span::Span;

const RANGE_CAP: usize = 10_000;
pub(crate) const FOR_INPUT_PREFIX: &str = "\0for-input:";
pub(crate) const FOR_ORIGIN_PREFIX: &str = "\0for-origin:";
pub(crate) const FOR_INPUT_ORIGIN_PREFIX: &str = "\0for-origin-input:";
pub(crate) const FOR_END_ORIGIN_PREFIX: &str = "\0for-origin-end:";

type MacroTypeError = (Span, &'static str, String);
type SubstitutionOrigins = Vec<(Span, Arc<[usize]>)>;
type ConfiguredStatus = (
    Arc<Vec<Token>>,
    Vec<MacroTypeError>,
    Option<Span>,
    Vec<IncompleteReason>,
    Vec<Span>,
);
// The preview, companion scan and source lexer can observe the same
// immutable offsets. Only the parser needs a mutable Vec for recovery.
// A frame-free expansion may omit the parallel array of empty traces.
type ConfiguredTrace = (
    Arc<Vec<Token>>,
    Vec<TokenTrace>,
    Vec<FrameRec>,
    bool,
    bool,
    Vec<MacroMessage>,
    Vec<Span>,
);

pub(crate) struct CompletedMacroTrace {
    trace: ConfiguredTrace,
    work: usize,
    output: usize,
}

impl CompletedMacroTrace {
    /// Only for an unconfigured standalone parse with no include replay.
    /// Adding the original syntax check (including site collection) bounds
    /// the work of a fresh default companion expansion from above.
    pub(crate) fn companion_tokens(&self, source: &MacroSource) -> Option<&[Token]> {
        let default = MacroBudget::new();
        (self.work.saturating_add(source.work_used) <= default.remaining_work()
            && self.output <= default.remaining_output())
        .then_some(self.trace.0.as_slice())
    }

    /// A status reader needs the same work and output proof as a preview,
    /// but leaves the completed trace available to the next reader.
    pub(crate) fn checked_tokens(&self, budget: &mut MacroBudget) -> Option<&[Token]> {
        if self.work > budget.remaining_work() || self.output > budget.remaining_output() {
            return None;
        }
        budget.spend_work(self.work).ok()?;
        budget.spend_output(self.output).ok()?;
        Some(&self.trace.0)
    }

    pub(crate) fn replay(self, budget: &mut MacroBudget) -> Option<ConfiguredTrace> {
        self.checked_tokens(budget)?;
        Some(self.trace)
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static MODEL_EXPANSIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static CONFIGURED_REPORT_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
type ExpandTracedFull = (
    Arc<Vec<Token>>,
    Vec<TokenTrace>,
    Vec<FrameRec>,
    Vec<MacroTypeError>,
    Vec<Span>,
    Option<Span>,
    Vec<IncompleteReason>,
    bool,
    Vec<MacroMessage>,
);

/// One `@#echo` or `@#echomacrovars` result, in execution order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroMessage {
    pub kind: &'static str,
    pub message: String,
    pub span: Span,
    /// Written file that owns `span` after include splicing. `None` is the
    /// buffer that was expanded.
    pub file: Option<String>,
}

/// One verified incomplete-expansion failure for diagnostics and status hover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncompleteReason {
    pub span: Span,
    pub code: &'static str,
    pub message: String,
    /// Receipt from an actual evaluator limit, independent of the I211 wording.
    pub(crate) limit_name: Option<&'static str>,
    pub(crate) limit_ceiling: Option<(usize, &'static str)>,
}

#[derive(Clone, Debug)]
pub(crate) enum MacroVal {
    Real(f64),
    Bool(bool),
    Text(String),
    /// A string slice that is not valid UTF-8. Indexing and `length` use bytes.
    /// Rendering it into model text is the `non-UTF-8 byte slice` limit.
    Bytes(Vec<u8>),
    Tuple(Vec<MacroVal>),
    Array(Vec<MacroVal>),
    Function {
        params: Vec<String>,
        body: String,
    },
    Unresolved,
}

impl MacroVal {
    fn condition(&self) -> Option<bool> {
        match self {
            MacroVal::Bool(b) => Some(*b),
            MacroVal::Real(n) => Some(*n != 0.0),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum MacroEvalError {
    UnknownVariable(String),
    UnknownFunction(String),
    /// Pinned refusal for a proven non-array/tuple right operand of `in`.
    InOperandType,
    SyntaxEol,
    SyntaxUnexpected(&'static str),
    /// Pinned macro-processor sentence with its diagnostic family.
    Official {
        code: &'static str,
        message: String,
    },
    Unsupported,
    /// Local evaluator resource limit (depth or collection size).
    Limit(&'static str),
    /// An earlier failed definition already owns the reason; withhold quietly.
    PriorFailure,
}

impl MacroEvalError {
    fn at_end(self, token: &'static str) -> Self {
        match self {
            Self::SyntaxEol | Self::SyntaxUnexpected("EOL") => Self::SyntaxUnexpected(token),
            other => other,
        }
    }

    fn fatal(&self) -> bool {
        self.diagnostic().is_some() || matches!(self, Self::Limit(_))
    }

    pub(crate) fn diagnostic(&self) -> Option<(&'static str, String)> {
        match self {
            Self::UnknownVariable(name) => Some(("E063", format!("Unknown variable {name}"))),
            Self::UnknownFunction(name) => Some(("E063", format!("Unknown function {name}"))),
            Self::InOperandType => Some((
                "E285",
                "Second argument of `in` operator must be an array".to_string(),
            )),
            Self::SyntaxEol => Some(("E062", "syntax error, unexpected EOL".to_string())),
            Self::SyntaxUnexpected(token) => {
                Some(("E062", format!("syntax error, unexpected {token}")))
            }
            Self::Official { code, message } => Some((*code, message.clone())),
            Self::Unsupported | Self::Limit(_) | Self::PriorFailure => None,
        }
    }
}

fn i211_expression_message(expression: &str) -> String {
    let expression = expression.trim();
    if expression.is_empty() {
        "Macro expansion is incomplete; some model checks were withheld.".to_string()
    } else {
        format!(
            "Macro expression '{expression}' could not be evaluated; some model checks were withheld."
        )
    }
}

pub(crate) fn i211_limit_message(
    limit: &str,
    work_limit: crate::engine::macro_work::MacroWorkLimit,
) -> String {
    if limit == "iteration work"
        && work_limit.get() == crate::engine::macro_work::MacroWorkLimit::MAX
    {
        return "Macro expansion reached the maximum work allowance; some model checks were withheld. This allowance cannot be increased.".to_string();
    }
    let mut message =
        format!("Macro expansion stopped at the {limit} limit; some model checks were withheld.");
    if limit == "iteration work" {
        message.push_str(
            " Increase dynare.macroWorkLimit in VS Code Workspace Settings, or macro_work_limit in the MCP request.",
        );
    }
    message
}

fn push_type_error(
    state: &mut ExpandState<'_, '_>,
    span: Span,
    code: &'static str,
    message: String,
) {
    if !state
        .type_errors
        .iter()
        .any(|(existing, existing_code, existing_message)| {
            *existing == span && *existing_code == code && existing_message == &message
        })
    {
        state.type_errors.push((span, code, message));
    }
    state.incomplete.get_or_insert(span);
    state.stopped = true;
}

fn push_i211(
    state: &mut ExpandState<'_, '_>,
    span: Span,
    message: String,
    limit_name: Option<&'static str>,
) {
    if !state
        .incomplete_reasons
        .iter()
        .any(|reason| reason.span == span && reason.code == "I211" && reason.message == message)
    {
        state.incomplete_reasons.push(IncompleteReason {
            span,
            code: "I211",
            message,
            limit_name,
            limit_ceiling: limit_name.and_then(|name| state.budget.limit_ceiling(name)),
        });
    }
    state.incomplete.get_or_insert(span);
    state.stopped = true;
}

fn note_eval_failure(
    state: &mut ExpandState<'_, '_>,
    span: Span,
    error: MacroEvalError,
    expression: &str,
) {
    if error.fatal() {
        state.stopped = true;
    }
    if let Some((code, message)) = error.diagnostic() {
        push_type_error(state, span, code, message);
        return;
    }
    match error {
        MacroEvalError::Limit(limit) => {
            state.limit.get_or_insert((span, limit));
            let message = i211_limit_message(limit, state.budget.work_limit());
            push_i211(state, span, message, Some(limit));
        }
        MacroEvalError::PriorFailure => {
            state.incomplete.get_or_insert(span);
        }
        MacroEvalError::Unsupported => {
            push_i211(state, span, i211_expression_message(expression), None);
        }
        _ => {
            state.incomplete.get_or_insert(span);
        }
    }
}

fn oversized_collection(value: &MacroVal) -> bool {
    match value {
        MacroVal::Array(values) | MacroVal::Tuple(values) => values.len() > RANGE_CAP,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Define,
    Ifdef,
    Ifndef,
    If,
    Elseif,
    Else,
    Endif,
    For,
    Endfor,
    Unknown,
}

struct IfFrame {
    parent_active: bool,
    /// This branch of the chain is the one being emitted.
    active: bool,
    /// An earlier branch in this chain was selected, so later clauses stay inactive.
    taken: bool,
    frame_id: usize,
    body_start: u32,
    /// First byte of this branch, just after the directive that opened it.
    branch_start: u32,
    forced: Option<Option<usize>>,
    arm: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct TokenTrace {
    pub frames: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct FrameRec {
    pub kind: &'static str,
    pub directive_span: Span,
    pub body_span: Span,
    /// Loop index name. Set on a `@#for` iteration frame.
    pub variable: Option<String>,
    /// Loop index value for this iteration, as written after substitution.
    pub value: Option<String>,
}

/// Display fragment for the source-layout preview. The preview publishes
/// `source_navigation` from these records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceFragment {
    pub display: Span,
    /// Span in the expander source (include-spliced text).
    pub written: Option<Span>,
    pub kind: SourceFragmentKind,
    /// Emitted while a macro frame was on the origin stack.
    pub macro_active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceFragmentKind {
    Copy,
    Substitution,
}

/// Leftover bytes from an include directive line in the spliced expander source.
///
/// The splice keeps the written indent and the directive's trailing newline so
/// the token stream stays unchanged. Source layout omits the indent, and either
/// omits the newline (body already ended a line) or emits it with no written
/// target (body has no final newline).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceLayoutGap {
    Omit(Span),
    SyntheticNewline(Span),
}

impl SourceLayoutGap {
    pub(crate) fn span(self) -> Span {
        match self {
            Self::Omit(span) | Self::SyntheticNewline(span) => span,
        }
    }

    pub(crate) fn shift(self, offset: u32) -> Self {
        let span = self.span();
        let shifted = Span {
            start: span.start + offset,
            end: span.end + offset,
        };
        match self {
            Self::Omit(_) => Self::Omit(shifted),
            Self::SyntheticNewline(_) => Self::SyntheticNewline(shifted),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SourceLayoutBuild {
    pub text: String,
    pub fragments: Vec<SourceFragment>,
}

struct SourceRecorder<'a> {
    src: &'a str,
    text: String,
    fragments: Vec<SourceFragment>,
    cursor: u32,
    suppress: bool,
    gaps: &'a [SourceLayoutGap],
}

impl<'a> SourceRecorder<'a> {
    fn new(src: &'a str, gaps: &'a [SourceLayoutGap]) -> Self {
        Self {
            src,
            text: String::new(),
            fragments: Vec::new(),
            cursor: 0,
            suppress: false,
            gaps,
        }
    }

    fn finish(self) -> SourceLayoutBuild {
        SourceLayoutBuild {
            text: self.text,
            fragments: self.fragments,
        }
    }

    fn skip_directive(&mut self, dir: Span, copy_leading_gap: bool, macro_active: bool) {
        let line = directive_line_extent(self.src, dir);
        if copy_leading_gap && self.cursor < line.start {
            self.copy_range(self.cursor, line.start, macro_active);
        }
        self.cursor = line.end;
    }

    fn copy_through_token(&mut self, span: Span, macro_active: bool) {
        let end = span.end;
        if self.cursor <= span.start && (end as usize) <= self.src.len() {
            self.copy_range(self.cursor, end, macro_active);
        } else if (span.start as usize) < self.src.len() && (end as usize) <= self.src.len() {
            self.copy_range(span.start, end, macro_active);
            self.cursor = end;
        }
    }

    fn substitute(&mut self, written: Span, text: &str, macro_active: bool) {
        if self.cursor < written.start {
            self.copy_range(self.cursor, written.start, macro_active);
        }
        let start = self.text.len() as u32;
        self.text.push_str(text);
        self.fragments.push(SourceFragment {
            display: Span {
                start,
                end: self.text.len() as u32,
            },
            written: Some(written),
            kind: SourceFragmentKind::Substitution,
            macro_active,
        });
        self.cursor = written.end;
    }

    fn copy_range(&mut self, start: u32, end: u32, macro_active: bool) {
        if end <= start || (end as usize) > self.src.len() {
            return;
        }
        let mut pos = start;
        while pos < end {
            if let Some(gap) = self.gaps.iter().find(|gap| gap.span().start == pos) {
                match gap {
                    SourceLayoutGap::Omit(span) => {
                        pos = span.end.min(end);
                    }
                    SourceLayoutGap::SyntheticNewline(span) => {
                        let display_start = self.text.len() as u32;
                        self.text.push('\n');
                        self.fragments.push(SourceFragment {
                            display: Span {
                                start: display_start,
                                end: self.text.len() as u32,
                            },
                            written: None,
                            kind: SourceFragmentKind::Copy,
                            macro_active,
                        });
                        pos = span.end.min(end);
                    }
                }
                continue;
            }
            let next_gap = self
                .gaps
                .iter()
                .map(|gap| gap.span().start)
                .filter(|&gap_start| gap_start > pos && gap_start < end)
                .min()
                .unwrap_or(end);
            self.copy_range_plain(pos, next_gap, macro_active);
            pos = next_gap;
        }
        self.cursor = end;
    }

    fn copy_range_plain(&mut self, start: u32, end: u32, macro_active: bool) {
        if end <= start || (end as usize) > self.src.len() {
            return;
        }
        let piece = &self.src[start as usize..end as usize];
        if piece.is_empty() {
            return;
        }
        // Keep each collapsed CRLF separate. Length alone cannot locate CRLF
        // among mixed line endings or split a copy at an included-file boundary.
        let mut cursor = start;
        for (offset, _) in piece.match_indices("\r\n") {
            let newline = start + offset as u32;
            self.push_copy(cursor, newline, macro_active);
            self.push_copy(newline, newline + 2, macro_active);
            cursor = newline + 2;
        }
        self.push_copy(cursor, end, macro_active);
    }

    fn push_copy(&mut self, start: u32, end: u32, macro_active: bool) {
        let piece = &self.src[start as usize..end as usize];
        let normalized = piece.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        let display_start = self.text.len() as u32;
        self.text.push_str(&normalized);
        self.fragments.push(SourceFragment {
            display: Span {
                start: display_start,
                end: self.text.len() as u32,
            },
            written: Some(Span { start, end }),
            kind: SourceFragmentKind::Copy,
            macro_active,
        });
    }

    fn begin_loop_body(&mut self, body_start: u32) {
        self.cursor = body_start;
    }

    fn finish_loop_body(&mut self, body_end: u32, macro_active: bool) {
        if self.cursor < body_end {
            self.copy_range(self.cursor, body_end, macro_active);
        }
    }
}

/// Line occupied by a macro directive: indent, directive text, and trailing `\n`.
pub(crate) fn directive_line_extent(src: &str, dir: Span) -> Span {
    let mut start = dir.start as usize;
    while start > 0 && matches!(src.as_bytes()[start - 1], b' ' | b'\t') {
        start -= 1;
    }
    let mut end = dir.end as usize;
    if src.as_bytes().get(end..end.saturating_add(2)) == Some(b"\r\n".as_slice()) {
        end += 2;
    } else if end < src.len() && src.as_bytes()[end] == b'\n' {
        end += 1;
    }
    Span::new(start, end)
}

struct ExpandState<'src, 'w> {
    src: &'src str,
    inputs: Option<Arc<MacroExecutionInputs>>,
    defines: &'w mut HashMap<String, MacroVal>,
    origin_stack: Vec<usize>,
    arena: &'w mut Vec<FrameRec>,
    type_errors: &'w mut Vec<MacroTypeError>,
    discarded: &'w mut Vec<Span>,
    incomplete: &'w mut Option<Span>,
    incomplete_reasons: &'w mut Vec<IncompleteReason>,
    include_seen: bool,
    /// An official macro error already owns this root. Later directives do not run.
    stopped: bool,
    /// First resource refusal, retained without parsing its display message.
    limit: Option<(Span, &'static str)>,
    /// A missing include with no file visitor. Later messages are dropped.
    /// The model text still emits so a later parse can see the written model.
    quiet_after: Option<u32>,
    file_visitor: Option<&'w mut dyn MacroFileVisitor>,
    source: Option<&'w mut SourceRecorder<'src>>,
    messages: &'w mut Vec<MacroMessage>,
    message_bytes: usize,
    next_for_input: Option<(MacroVal, Option<Arc<[usize]>>)>,
    replay_for_origins: HashMap<usize, Arc<[usize]>>,
    /// Spliced-buffer span and the 1-based written line where that span starts.
    line_segments: &'w [(Span, u32)],
    /// One counter for this root, shared with included files and expressions.
    budget: &'w mut MacroBudget,
}

struct MacroIncludeExecution<'a> {
    reads: crate::engine::language::macro_expr::FilenameReads,
    failure: Option<String>,
    span: Span,
    filename: &'a str,
    certain: bool,
    iterations: &'a [(Span, usize)],
    frames: &'a [usize],
    arena: &'a [FrameRec],
}

/// Evaluate a replaced macro header once at a zero-width spliced position.
/// It retains expression effects without adding text or a synthetic binding.
#[derive(Clone, Debug)]
pub(crate) struct MacroReplay {
    pub span: Span,
    pub directive: String,
}

trait MacroFileVisitor {
    fn assigned(&mut self, name: &str, span: Span, kind: &'static str);
    fn applied(&mut self, index: usize);
    fn failed_application(&mut self, index: usize, cause: String);
    fn region(
        &mut self,
        span: Span,
        active: bool,
        control_active: Option<bool>,
        frames: &[usize],
        arena: &[FrameRec],
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError>;
    fn visit(
        &mut self,
        execution: MacroIncludeExecution<'_>,
        defines: &mut HashMap<String, MacroVal>,
        budget: &mut MacroBudget,
    ) -> MacroFileVisit;
    fn path(
        &mut self,
        span: Span,
        path: &str,
        certain: bool,
        budget: &mut MacroBudget,
    ) -> Result<bool, MacroEvalError>;
    fn emit_text(&mut self, text: &str, budget: &mut MacroBudget) -> Result<(), MacroEvalError>;
    fn message(
        &mut self,
        kind: &'static str,
        message: &str,
        span: Span,
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError>;
    fn iteration(
        &mut self,
        header: Span,
        id: usize,
        context: &[(Span, usize)],
        input: &str,
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError>;
}

enum MacroFileVisit {
    Loaded,
    Aborted,
    Missing,
}

pub(crate) enum MacroFileDirective<'a> {
    Include(&'a str),
    IncludePath(&'a str),
}

pub(crate) enum MacroFileLoad {
    Source {
        file: String,
        source: Arc<MacroSource>,
    },
    Path,
    Limit(&'static str),
}

pub(crate) struct FilenameValue {
    pub name: String,
    pub value: String,
    pub origin: &'static str,
    pub site: Option<(String, Span)>,
}

fn filename_value(value: &MacroVal) -> Option<String> {
    match value {
        MacroVal::Text(v) if v.len() <= 512 => Some(format!("\"{v}\"")),
        MacroVal::Real(v) => Some(crate::engine::language::macro_expr::format_real(*v)),
        MacroVal::Bool(v) => Some(v.to_string()),
        _ => None,
    }
}

/// Executed directive with the caller chain needed for written error locations.
pub(crate) struct MacroFileEvent<'a> {
    pub values: Vec<FilenameValue>,
    pub values_limited: bool,
    pub failure: Option<String>,
    pub context: String,
    pub budget: &'a mut MacroBudget,
    pub file: &'a str,
    pub span: Span,
    pub parents: &'a [(String, Span)],
    pub directive: MacroFileDirective<'a>,
    /// Earlier unsupported execution may have changed definitions/search paths.
    pub certain: bool,
    /// Local loop occurrences distinguish repeated equal index values.
    pub iterations: &'a [(Span, usize)],
    /// Executed include call and its caller chain, independent of written spans.
    pub call: usize,
    pub parent_calls: &'a [usize],
}

type MacroFileLoader<'a> = dyn FnMut(MacroFileEvent<'_>) -> Option<MacroFileLoad> + 'a;

struct MacroFiles<'a> {
    definitions: HashMap<String, (String, Span, &'static str)>,
    load: &'a mut MacroFileLoader<'a>,
    files: Vec<String>,
    parents: Vec<(String, Span)>,
    sites: HashSet<(String, Span)>,
    limit: Option<(String, Span, &'static str)>,
    refusal: Option<MacroFileRefusal>,
    stop_chain: Vec<(String, Span)>,
    next_call: usize,
    calls: Vec<usize>,
    output: String,
    messages: Vec<MacroMessage>,
    message_bytes: usize,
    loop_occurrences: Vec<MacroLoopOccurrence>,
    analysis: Option<Arc<ResolvedAnalysis>>,
    applications: Vec<u64>,
    application_failures: HashMap<usize, String>,
    availability: Vec<MacroAvailabilityRegion>,
    caller_loops: Vec<SourceLoopOccurrence>,
}

pub(crate) struct MacroFileProof {
    pub complete: bool,
    pub sites: HashSet<(String, Span)>,
    pub budget: MacroBudget,
    pub limit: Option<(String, Span, &'static str)>,
    pub refusal: Option<MacroFileRefusal>,
    pub stop_chain: Vec<(String, Span)>,
    pub output: String,
    pub messages: Vec<MacroMessage>,
    pub loop_occurrences: Vec<MacroLoopOccurrence>,
    pub applications: Vec<u64>,
    pub application_failures: HashMap<usize, String>,
    pub availability: Vec<MacroAvailabilityRegion>,
}

/// One body actually entered, including bodies that execute no include.
pub(crate) struct MacroLoopOccurrence {
    pub file: String,
    pub header: Span,
    pub id: usize,
    pub parent_call: Option<usize>,
    pub context: Vec<(Span, usize)>,
    pub input: String,
}

pub(crate) type MacroFileRefusal = (String, Span, &'static str, String);

struct MacroFileRun {
    complete: bool,
    stopped: bool,
    limit: Option<(Span, &'static str)>,
    refusal: Option<(Span, &'static str, String)>,
}

impl MacroFiles<'_> {
    fn note_limit(&mut self, file: String, span: Span, name: &'static str) {
        if self.limit.is_none() && self.refusal.is_none() {
            self.stop_chain = self.parents.clone();
            self.limit = Some((file, span, name));
        }
    }

    fn note_refusal(&mut self, file: String, span: Span, code: &'static str, message: String) {
        if self.limit.is_none() && self.refusal.is_none() {
            self.stop_chain = self.parents.clone();
            self.refusal = Some((file, span, code, message));
        }
    }
}

impl MacroFileVisitor for MacroFiles<'_> {
    fn assigned(&mut self, name: &str, span: Span, kind: &'static str) {
        let file = self.files.last().expect("macro root");
        if name.len() <= 256
            && file.len() <= 1024
            && (self.definitions.len() < 512 || self.definitions.contains_key(name))
        {
            let kind = if self
                .analysis
                .as_ref()
                .and_then(|a| a.by_file.get(file))
                .is_some_and(|s| s.contains_key(&span))
            {
                "Configuration override"
            } else {
                kind
            };
            self.definitions
                .insert(name.to_owned(), (file.clone(), span, kind));
        } else {
            self.definitions.remove(name);
        }
    }
    fn applied(&mut self, index: usize) {
        self.applications[index] = self.applications[index].saturating_add(1);
    }
    fn failed_application(&mut self, index: usize, cause: String) {
        self.application_failures.entry(index).or_insert(cause);
    }
    fn region(
        &mut self,
        span: Span,
        active: bool,
        control_active: Option<bool>,
        frames: &[usize],
        arena: &[FrameRec],
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError> {
        let file = self.files.last().expect("macro root");
        let bytes = frames
            .iter()
            .filter_map(|id| arena.get(*id))
            .filter(|frame| frame.kind == "for")
            .fold(
                self.caller_loops.iter().fold(
                    file.len().saturating_add(frames.len()).saturating_add(1),
                    |bytes, frame| {
                        bytes
                            .saturating_add(frame.variable.as_ref().map_or(0, String::len))
                            .saturating_add(frame.value.as_ref().map_or(0, String::len))
                            .saturating_add(1)
                    },
                ),
                |bytes, frame| {
                    bytes
                        .saturating_add(frame.variable.as_ref().map_or(0, String::len))
                        .saturating_add(frame.value.as_ref().map_or(0, String::len))
                },
            );
        budget.spend_work(bytes)?;
        // Call numbers identify an invocation, including its inherited
        // loops. Frame IDs are unique within that invocation even when two
        // iterations bind equal values. Leave all work charges above intact.
        let include_call = self.calls.last().copied().unwrap_or(0) as u64;
        let prior = self
            .availability
            .last()
            .map(|r| &r.context)
            .filter(|p| p.include_call == include_call);
        let local = frames.iter().filter_map(|&id| {
            arena
                .get(id)
                .filter(|frame| frame.kind == "for")
                .map(|frame| (id as u64, frame))
        });
        let context = match prior {
            Some(previous)
                if local.clone().map(|(id, _)| id).eq(previous
                    .loops
                    .iter()
                    .skip(self.caller_loops.len())
                    .map(|frame| frame.frame_id)) =>
            {
                Arc::clone(previous)
            }
            _ => Arc::new(MacroExecutionContext {
                file: prior.map_or_else(|| Arc::from(file.as_str()), |p| Arc::clone(&p.file)),
                include_call,
                parent_include_call: self
                    .calls
                    .last()
                    .map(|_| self.calls.iter().rev().nth(1).copied().unwrap_or(0) as u64),
                loops: self
                    .caller_loops
                    .iter()
                    .cloned()
                    .chain(local.map(|(frame_id, frame)| SourceLoopOccurrence {
                        frame_id,
                        directive_span: frame.directive_span,
                        variable: frame.variable.clone(),
                        value: frame.value.clone(),
                    }))
                    .collect(),
            }),
        };
        self.availability.push(MacroAvailabilityRegion {
            span,
            active,
            control_active,
            context,
        });
        Ok(())
    }
    fn visit(
        &mut self,
        execution: MacroIncludeExecution<'_>,
        defines: &mut HashMap<String, MacroVal>,
        budget: &mut MacroBudget,
    ) -> MacroFileVisit {
        let MacroIncludeExecution {
            reads,
            failure,
            span,
            filename,
            certain,
            iterations,
            frames,
            arena,
        } = execution;
        let file = self.files.last().expect("macro root").clone();
        if failure.is_none()
            && let Err(MacroEvalError::Limit(name)) = budget.spend_work(
                iterations
                    .len()
                    .saturating_add(self.parents.len())
                    .saturating_add(self.calls.len())
                    .saturating_add(1),
            )
        {
            self.note_limit(file, span, name);
            return MacroFileVisit::Aborted;
        }
        let call = self.next_call;
        self.next_call += 1;
        if failure.is_none() {
            self.sites.insert((file.clone(), span));
        }
        let mut values_limited = reads.truncated;
        let mut values = vec![];
        for name in reads.names {
            let Some(value) = defines.get(&name).and_then(filename_value) else {
                values_limited = true;
                continue;
            };
            let (site, origin) = if let Some((path, span, kind)) = self.definitions.get(&name) {
                (Some((path.clone(), *span)), *kind)
            } else if self
                .analysis
                .as_ref()
                .is_some_and(|a| a.initial.contains_key(&name))
                && self.definitions.len() < 512
            {
                (None, "Analysis configuration")
            } else {
                values_limited = true;
                (None, "Macro environment")
            };
            values.push(FilenameValue {
                name,
                value,
                origin,
                site,
            });
        }
        let mut context = String::new();
        for (name, value) in self
            .caller_loops
            .iter()
            .map(|f| (&f.variable, &f.value))
            .chain(
                frames
                    .iter()
                    .filter_map(|i| arena.get(*i))
                    .filter(|f| f.kind == "for")
                    .map(|f| (&f.variable, &f.value)),
            )
        {
            if let (Some(name), Some(value)) = (name, value) {
                if context.len() + name.len() + value.len() + 5 > 512 {
                    values_limited = true;
                    break;
                }
                if !context.is_empty() {
                    context.push_str(", ")
                }
                context.push_str(name);
                context.push_str(" = ");
                context.push_str(value);
            }
        }
        let loaded = (self.load)(MacroFileEvent {
            values,
            values_limited,
            context,
            failure,
            budget,
            file: &file,
            span,
            parents: &self.parents,
            directive: MacroFileDirective::Include(filename),
            certain,
            iterations,
            call,
            parent_calls: &self.calls,
        });
        let (target, source) = match loaded {
            Some(MacroFileLoad::Source { file, source }) => (file, source),
            Some(MacroFileLoad::Limit(limit)) => {
                self.note_limit(file, span, limit);
                return MacroFileVisit::Aborted;
            }
            _ => return MacroFileVisit::Missing,
        };
        self.parents.push((file, span));
        self.files.push(target.clone());
        self.calls.push(call);
        let caller_count = self.caller_loops.len();
        let inherited: Vec<_> = frames
            .iter()
            .filter_map(|id| {
                arena
                    .get(*id)
                    .filter(|frame| frame.kind == "for")
                    .map(|frame| (*id, frame))
            })
            .collect();
        if let Err(MacroEvalError::Limit(name)) =
            budget.spend_work(inherited.iter().fold(1usize, |bytes, (_, frame)| {
                bytes
                    .saturating_add(frame.variable.as_ref().map_or(0, String::len))
                    .saturating_add(frame.value.as_ref().map_or(0, String::len))
                    .saturating_add(1)
            }))
        {
            self.note_limit(target, span, name);
            self.files.pop();
            self.parents.pop();
            self.calls.pop();
            return MacroFileVisit::Aborted;
        }
        self.caller_loops.extend(
            inherited
                .into_iter()
                .map(|(id, frame)| SourceLoopOccurrence {
                    frame_id: id as u64,
                    directive_span: frame.directive_span,
                    variable: frame.variable.clone(),
                    value: frame.value.clone(),
                }),
        );
        // Nested sites are recorded while the child runs. A loaded file is not
        // a missing include when its own blocks or later directives fail.
        let inputs = self
            .analysis
            .as_ref()
            .map(|analysis| analysis.for_file(&target));
        let child = macro_file_complete(&source, defines, self, budget, inputs);
        if let Some((span, name)) = child.limit {
            self.note_limit(target.clone(), span, name);
        }
        if let Some((span, code, message)) = child.refusal {
            self.note_refusal(target, span, code, message);
        }
        self.files.pop();
        self.parents.pop();
        self.calls.pop();
        self.caller_loops.truncate(caller_count);
        if child.stopped {
            MacroFileVisit::Aborted
        } else {
            MacroFileVisit::Loaded
        }
    }

    fn path(
        &mut self,
        span: Span,
        path: &str,
        certain: bool,
        budget: &mut MacroBudget,
    ) -> Result<bool, MacroEvalError> {
        let file = self.files.last().expect("macro root");
        budget.spend_work(path.len().saturating_add(file.len()).saturating_add(48))?;
        let loaded = (self.load)(MacroFileEvent {
            budget,
            file: self.files.last().expect("macro root"),
            span,
            parents: &self.parents,
            directive: MacroFileDirective::IncludePath(path),
            values: vec![],
            values_limited: false,
            failure: None,
            context: String::new(),
            certain,
            iterations: &[],
            call: 0,
            parent_calls: &self.calls,
        });
        if let Some(MacroFileLoad::Limit(limit)) = loaded {
            self.note_limit(file.clone(), span, limit);
            return Err(MacroEvalError::Limit(limit));
        }
        let valid = matches!(loaded, Some(MacroFileLoad::Path));
        if !valid {
            self.note_refusal(
                file.clone(),
                span,
                "E304",
                format!("{path} does not evaluate to a valid directory"),
            );
        }
        Ok(valid)
    }

    fn emit_text(&mut self, text: &str, budget: &mut MacroBudget) -> Result<(), MacroEvalError> {
        if self.output.len().saturating_add(text.len())
            > crate::engine::language::macro_expr::MACRO_OUTPUT_CAP
        {
            return Err(MacroEvalError::Limit("output size"));
        }
        budget.spend_work(text.len())?;
        self.output.push_str(text);
        Ok(())
    }

    fn message(
        &mut self,
        kind: &'static str,
        message: &str,
        span: Span,
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError> {
        if self.message_bytes.saturating_add(message.len()) > MESSAGE_CAP {
            return Err(MacroEvalError::Limit("message size"));
        }
        let file = self.files.last().expect("macro root");
        budget.spend_work(message.len().saturating_add(file.len()).saturating_add(1))?;
        self.messages.push(MacroMessage {
            kind,
            message: message.to_string(),
            span,
            file: Some(file.clone()),
        });
        self.message_bytes += message.len();
        Ok(())
    }

    fn iteration(
        &mut self,
        header: Span,
        id: usize,
        context: &[(Span, usize)],
        input: &str,
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError> {
        let file = self.files.last().expect("macro root");
        let work = file
            .len()
            .saturating_add(context.len())
            .saturating_add(input.len())
            .saturating_add(1);
        budget.spend_work(work)?;
        self.loop_occurrences.push(MacroLoopOccurrence {
            file: file.clone(),
            header,
            id,
            parent_call: self.calls.last().copied(),
            context: context.to_vec(),
            input: input.to_string(),
        });
        Ok(())
    }
}

/// Visit original files in macro execution order, sharing definitions and the
/// existing branch/loop evaluator. Dormant directives never call the loader.
pub(crate) fn walk_macro_files_with_budget(
    root: &str,
    source: &str,
    mut budget: MacroBudget,
    load: impl FnMut(MacroFileEvent<'_>) -> Option<MacroFileLoad>,
) -> MacroFileProof {
    let source = match MacroSource::build(Arc::new(source.to_owned()), &mut budget) {
        Ok(source) => source,
        Err(error) => return failed_macro_file_proof(root, error, budget),
    };
    walk_macro_source_with_budget(root, &source, budget, None, load)
}

pub(crate) fn failed_macro_file_proof(
    root: &str,
    error: MacroEvalError,
    budget: MacroBudget,
) -> MacroFileProof {
    let limit = match error {
        MacroEvalError::Limit(name) => Some((root.to_owned(), Span::default(), name)),
        _ => None,
    };
    let refusal = error
        .diagnostic()
        .map(|(code, message)| (root.to_owned(), Span::default(), code, message));
    MacroFileProof {
        complete: false,
        sites: HashSet::new(),
        budget,
        limit,
        refusal,
        stop_chain: Vec::new(),
        output: String::new(),
        messages: Vec::new(),
        loop_occurrences: Vec::new(),
        applications: Vec::new(),
        application_failures: HashMap::new(),
        availability: Vec::new(),
    }
}

pub(crate) fn walk_macro_source_with_budget(
    root: &str,
    source: &MacroSource,
    mut budget: MacroBudget,
    analysis: Option<Arc<ResolvedAnalysis>>,
    mut load: impl FnMut(MacroFileEvent<'_>) -> Option<MacroFileLoad>,
) -> MacroFileProof {
    let inputs = analysis.as_ref().map(|analysis| analysis.for_file(root));
    let mut defines = match inputs
        .as_ref()
        .map(|inputs| inputs.initial_environment(&mut budget))
        .transpose()
    {
        Ok(Some(defines)) => defines,
        Ok(None) => HashMap::new(),
        Err(error) => return failed_macro_file_proof(root, error, budget),
    };
    let mut includes = MacroFiles {
        definitions: HashMap::new(),
        load: &mut load,
        files: vec![root.to_string()],
        parents: Vec::new(),
        sites: HashSet::new(),
        limit: None,
        refusal: None,
        stop_chain: Vec::new(),
        next_call: 1,
        calls: Vec::new(),
        output: String::new(),
        messages: Vec::new(),
        message_bytes: 0,
        loop_occurrences: Vec::new(),
        applications: vec![
            0;
            analysis
                .as_ref()
                .map_or(0, |analysis| analysis.overrides.len())
        ],
        analysis,
        application_failures: HashMap::new(),
        availability: Vec::new(),
        caller_loops: Vec::new(),
    };
    let run = macro_file_complete(source, &mut defines, &mut includes, &mut budget, inputs);
    if let Some((span, name)) = run.limit {
        includes.limit.get_or_insert((root.to_string(), span, name));
    }
    if let Some((span, code, message)) = run.refusal {
        includes
            .refusal
            .get_or_insert((root.to_string(), span, code, message));
    }
    MacroFileProof {
        complete: run.complete,
        sites: includes.sites,
        budget,
        limit: includes.limit,
        refusal: includes.refusal,
        stop_chain: includes.stop_chain,
        output: includes.output,
        messages: includes.messages,
        loop_occurrences: includes.loop_occurrences,
        applications: includes.applications,
        application_failures: includes.application_failures,
        availability: includes.availability,
    }
}

fn macro_file_complete(
    source: &MacroSource,
    defines: &mut HashMap<String, MacroVal>,
    includes: &mut dyn MacroFileVisitor,
    budget: &mut MacroBudget,
    inputs: Option<Arc<MacroExecutionInputs>>,
) -> MacroFileRun {
    let tokens = &source.tokens;
    let source_text = &source.normalized;
    let mut arena = Vec::new();
    let mut errors = Vec::new();
    let mut discarded = Vec::new();
    let mut incomplete = None;
    let mut incomplete_reasons = Vec::new();
    let mut messages = Vec::new();
    let mut state = ExpandState {
        src: source_text,
        inputs,
        defines,
        origin_stack: Vec::new(),
        arena: &mut arena,
        type_errors: &mut errors,
        discarded: &mut discarded,
        incomplete: &mut incomplete,
        incomplete_reasons: &mut incomplete_reasons,
        include_seen: false,
        stopped: false,
        limit: None,
        quiet_after: None,
        file_visitor: Some(includes),
        source: None,
        messages: &mut messages,
        message_bytes: 0,
        next_for_input: None,
        replay_for_origins: HashMap::new(),
        line_segments: &[],
        budget,
    };
    if let Some(refusal) = &source.syntax_refusal {
        push_type_error(
            &mut state,
            refusal.span,
            refusal.code,
            refusal.message.clone(),
        );
    }
    let (tokens, traces) = expand_seq(&mut state, tokens);
    debug_assert!(tokens.is_empty() && traces.is_empty());
    let stopped = state.stopped;
    let limit = state.limit;
    let complete = incomplete.is_none() && errors.is_empty();
    MacroFileRun {
        complete,
        stopped,
        limit,
        refusal: errors.into_iter().next(),
    }
}

/// Companion discovery evaluates its own default macro environment. Only
/// the ordinary lexer may reuse the model's immutable written bytes.
pub(crate) fn companion_tokens(src: &str, written: Option<&MacroSource>) -> Arc<Vec<Token>> {
    expand_macros_traced_full_configured(
        src,
        written,
        &[],
        &[],
        &mut MacroBudget::new(),
        None,
        None,
    )
    .0
}

pub fn expand_macros(src: &str, tokens: Vec<Token>) -> Vec<Token> {
    expand_macros_full(src, tokens).0
}

pub fn expand_macros_full(
    src: &str,
    tokens: Vec<Token>,
) -> (Vec<Token>, Vec<(Span, &'static str, String)>) {
    let (out, _, _, errors, _, _, _, _, _) = expand_macros_traced_full(src, tokens, &[]);
    (Arc::unwrap_or_clone(out), errors)
}

#[cfg(test)]
pub(crate) fn expand_macros_with_status_lines_and_evaluations_budget(
    src: &str,
    tokens: Vec<Token>,
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
) -> (
    Vec<Token>,
    Vec<MacroTypeError>,
    Option<Span>,
    Vec<IncompleteReason>,
) {
    let (out, _, _, errors, _, incomplete, reasons, _, _) =
        expand_macros_traced_full_and_evaluations_budget(
            src,
            tokens,
            line_segments,
            evaluations,
            budget,
        );
    (Arc::unwrap_or_clone(out), errors, incomplete, reasons)
}

pub(crate) fn expand_macros_with_status_configured(
    src: &str,
    lines: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
    inputs: Option<Arc<MacroExecutionInputs>>,
    cached: Option<&MacroSource>,
    capture: Option<&mut Option<CompletedMacroTrace>>,
) -> ConfiguredStatus {
    let starting_work = budget.remaining_work();
    let starting_output = budget.remaining_output();
    let (out, traces, arena, errors, discarded, incomplete, reasons, _, messages) =
        expand_macros_traced_full_configured(src, None, lines, evaluations, budget, inputs, cached);
    if let Some(capture) = capture
        && incomplete.is_none()
        && errors.is_empty()
        && reasons.is_empty()
        && bounded_trace(&out, &traces, &arena, &messages, &discarded, cached)
    {
        *capture = Some(CompletedMacroTrace {
            trace: (
                out.clone(),
                traces,
                arena,
                false,
                true,
                messages,
                discarded.clone(),
            ),
            work: starting_work - budget.remaining_work(),
            output: starting_output - budget.remaining_output(),
        });
    }
    (out, errors, incomplete, reasons, discarded)
}

/// Limit the single pending workspace trace, including the emitted source it
/// can keep alive. A trace with multiple emitted buffers uses the normal path.
fn bounded_trace(
    tokens: &Arc<Vec<Token>>,
    traces: &Vec<TokenTrace>,
    arena: &Vec<FrameRec>,
    messages: &Vec<MacroMessage>,
    discarded: &[Span],
    cached: Option<&MacroSource>,
) -> bool {
    const LIMIT: usize = 4 * 1024 * 1024;
    let mut bytes = tokens
        .capacity()
        .saturating_mul(size_of::<Token>())
        .saturating_add(traces.capacity().saturating_mul(size_of::<TokenTrace>()))
        .saturating_add(arena.capacity().saturating_mul(size_of::<FrameRec>()))
        .saturating_add(
            messages
                .capacity()
                .saturating_mul(size_of::<MacroMessage>()),
        )
        .saturating_add(std::mem::size_of_val(discarded));
    let mut emitted_source = None;
    if traces.len() != tokens.len() && !(traces.is_empty() && arena.is_empty()) {
        return false;
    }
    // The raw lexer never owns a spelling or emitted source. The exact
    // same buffer with no frame stacks costs only the capacity above.
    let raw = traces.is_empty() && cached.is_some_and(|s| s.shares_normalized_tokens(tokens));
    let inspect = if raw { &[][..] } else { tokens.as_slice() };
    for (index, token) in inspect.iter().enumerate() {
        #[cfg(test)]
        TRACE_TOKENS_SIZED.update(|n| n + 1);
        if bytes > LIMIT || index % 256 == 0 && crate::engine::control::cancelled() {
            return false;
        }
        bytes = bytes
            .saturating_add(token.lexeme.as_ref().map_or(0, String::capacity))
            .saturating_add(traces.get(index).map_or(0, |trace| {
                trace.frames.capacity().saturating_mul(size_of::<usize>())
            }));
        if let Some(emitted) = &token.emitted {
            match emitted_source {
                Some(source) if !Arc::ptr_eq(source, &emitted.source) => return false,
                None => emitted_source = Some(&emitted.source),
                _ => {}
            }
        }
    }
    if let Some(source) = emitted_source {
        bytes =
            bytes
                .saturating_add(source.text.capacity())
                .saturating_add(source.comment_index_bound())
                .saturating_add(source.origins.capacity().saturating_mul(size_of::<
                    crate::engine::language::native_line::EmittedOrigin,
                >()));
        for origin in &source.origins {
            if bytes > LIMIT {
                return false;
            }
            bytes =
                bytes.saturating_add(origin.frames.capacity().saturating_mul(size_of::<usize>()));
        }
    }
    for frame in arena {
        bytes = bytes
            .saturating_add(frame.variable.as_ref().map_or(0, String::capacity))
            .saturating_add(frame.value.as_ref().map_or(0, String::capacity));
    }
    for message in messages {
        bytes = bytes
            .saturating_add(message.message.capacity())
            .saturating_add(message.file.as_ref().map_or(0, String::capacity));
    }
    bytes <= LIMIT && !crate::engine::control::cancelled()
}

pub(crate) fn expand_macros_traced_configured(
    src: &str,
    lines: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
    inputs: Option<Arc<MacroExecutionInputs>>,
    cached: Option<&MacroSource>,
) -> ConfiguredTrace {
    #[cfg(test)]
    CONFIGURED_REPORT_RUNS.with(|runs| runs.set(runs.get() + 1));
    let (out, traces, arena, errors, discarded, incomplete, _, _, messages) =
        expand_macros_traced_full_configured(src, None, lines, evaluations, budget, inputs, cached);
    (
        out,
        traces,
        arena,
        incomplete.is_some(),
        incomplete.is_none() && errors.is_empty(),
        messages,
        discarded,
    )
}

fn initialize_macro_inputs(state: &mut ExpandState<'_, '_>) {
    let enabled = state.inputs.as_ref().is_some_and(|inputs| {
        inputs
            .analysis
            .overrides
            .iter()
            .any(|choice| matches!(choice.operation, AnalysisOverride::Definition { .. }))
    });
    if let Err(error) = state.budget.reset_provenance(enabled) {
        note_eval_failure(state, Span::default(), error, "override provenance");
        return;
    }
    let Some(inputs) = state.inputs.clone() else {
        return;
    };
    match inputs.initial_environment(state.budget) {
        Ok(initial) => *state.defines = initial,
        Err(error) => note_eval_failure(state, Span::default(), error, "initial macro definitions"),
    }
}

fn execute_definition(
    state: &mut ExpandState<'_, '_>,
    tok: &Token,
) -> Result<Option<(String, MacroVal)>, MacroEvalError> {
    state.budget.begin_expression();
    let inputs = state.inputs.clone();
    let selected = inputs.as_ref().and_then(|inputs| {
        inputs
            .sites
            .get(&tok.span)
            .map(|index| (*index, &inputs.analysis.overrides[*index]))
    });
    let Some((index, selected)) = selected else {
        let result = parse_define_eval(tok.text(state.src), state.defines, state.budget)?;
        if let Some((name, _)) = &result {
            state.budget.bind_expression(name, None)?;
        }
        return Ok(result);
    };
    state.budget.spend_work(1)?;
    let result = match &selected.operation {
        AnalysisOverride::SkipDefinition { .. } => Ok(None),
        AnalysisOverride::Definition { expression, .. } => {
            let name = selected.name.as_deref().expect("validated variable target");
            if matches!(state.defines.get(name), Some(MacroVal::Function { .. })) {
                Err(MacroEvalError::Official {
                    code: "E285",
                    message: format!("Variable {name} was previously defined as a function"),
                })
            } else {
                state.budget.spend_work(name.len().max(1))?;
                eval_macro_expr(expression, state.defines, state.budget)
                    .map(|value| Some((name.to_owned(), value)))
            }
        }
        _ => return parse_define_eval(tok.text(state.src), state.defines, state.budget),
    };
    if let Ok(Some((name, _))) = &result {
        let added = if matches!(&selected.operation, AnalysisOverride::Definition { .. })
            && state.budget.has_provenance()
        {
            state.budget.spend_work(std::mem::size_of::<FrameRec>())?;
            let id = state.arena.len();
            state.arena.push(FrameRec {
                kind: "override_definition",
                directive_span: tok.span,
                body_span: tok.span,
                variable: None,
                value: None,
            });
            Some(id)
        } else {
            None
        };
        state.budget.bind_expression(name, added)?;
    }
    if let Some(visitor) = state.file_visitor.as_deref_mut() {
        match &result {
            Ok(_)=>visitor.applied(index),
            Err(error)=>visitor.failed_application(index,error.diagnostic().map(|(_,message)|message).unwrap_or_else(||"The replacement expression could not be evaluated; no assignment was applied.".into())),
        }
    }
    result
}

fn selected_condition(state: &mut ExpandState<'_, '_>, tok: &Token, kind: &str) -> Option<bool> {
    let inputs = state.inputs.clone();
    if let Some((index, selected)) = inputs.as_ref().and_then(|inputs| {
        inputs
            .sites
            .get(&tok.span)
            .map(|index| (*index, &inputs.analysis.overrides[*index]))
    }) && matches!(selected.operation, AnalysisOverride::Branch { .. })
    {
        if let Err(error) = state.budget.spend_work(1) {
            note_eval_failure(state, tok.span, error, "");
            return None;
        }
        if let Some(visitor) = state.file_visitor.as_deref_mut() {
            visitor.applied(index)
        }
        return Some(selected.branch_index == Some(0));
    }
    match kind {
        "ifdef" | "ifndef" => eval_defined_condition(state, tok, kind),
        _ => eval_condition(state, tok, kind),
    }
}

#[cfg(test)]
pub(crate) fn expand_macros_traced_with_lines_and_evaluations_budget(
    src: &str,
    tokens: Vec<Token>,
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
) -> (
    Vec<Token>,
    Vec<TokenTrace>,
    Vec<FrameRec>,
    bool,
    bool,
    Vec<MacroMessage>,
) {
    let (out, traces, arena, errors, _, incomplete, _, _, messages) =
        expand_macros_traced_full_and_evaluations_budget(
            src,
            tokens,
            line_segments,
            evaluations,
            budget,
        );
    // Some existing macro checks record an error while still unrolling. Keep
    // legacy incomplete unchanged, but consume that same error proof for jumps.
    (
        Arc::unwrap_or_clone(out),
        traces,
        arena,
        incomplete.is_some(),
        incomplete.is_none() && errors.is_empty(),
        messages,
    )
}

/// Expand while recording a source-layout display copy. The token stream matches
/// ordinary expansion; fragments are a side structure for the editor preview.
///
/// `gaps` marks leftover include-directive indent and line endings in an
/// already spliced `src`. Pass an empty slice when there are no active includes.
// Keep the source-layout entry point aligned with traced expansion inputs.
pub(crate) fn expand_macros_with_source_layout_configured(
    src: &str,
    gaps: &[SourceLayoutGap],
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
    inputs: Option<Arc<MacroExecutionInputs>>,
    cached_tokens: Option<&MacroSource>,
) -> (
    Vec<Token>,
    Vec<MacroTypeError>,
    Option<Span>,
    SourceLayoutBuild,
    Vec<IncompleteReason>,
) {
    let mut recorder = SourceRecorder::new(src, gaps);
    let (out, type_errors, incomplete, stopped, incomplete_reasons) = {
        let mut defines = HashMap::new();
        let mut arena = Vec::new();
        let mut type_errors = Vec::new();
        let mut discarded = Vec::new();
        let mut incomplete = None;
        let mut incomplete_reasons = Vec::new();
        let mut messages = Vec::new();
        let mut state = ExpandState {
            src,
            inputs: inputs.clone(),
            defines: &mut defines,
            origin_stack: Vec::new(),
            arena: &mut arena,
            type_errors: &mut type_errors,
            discarded: &mut discarded,
            incomplete: &mut incomplete,
            incomplete_reasons: &mut incomplete_reasons,
            include_seen: false,
            stopped: false,
            limit: None,
            quiet_after: None,
            file_visitor: None,
            source: Some(&mut recorder),
            messages: &mut messages,
            message_bytes: 0,
            next_for_input: None,
            replay_for_origins: HashMap::new(),
            line_segments,
            budget,
        };
        let scanned = match state.budget.spend_work(src.len().max(1)) {
            Ok(()) => match scan_macro_tokens_and_evaluations_cached(
                src,
                evaluations,
                state.budget,
                cached_tokens.map(|source| source.tokens.as_ref()),
            ) {
                Ok(tokens) => tokens,
                Err(error) => {
                    note_eval_failure(&mut state, Span::new(0, src.len()), error, "");
                    Vec::new()
                }
            },
            Err(error) => {
                note_eval_failure(&mut state, Span::new(0, src.len()), error, "");
                Vec::new()
            }
        };
        initialize_macro_inputs(&mut state);
        if !state.stopped {
            if let Some(source) = cached_tokens {
                if let Some(refusal) = &source.syntax_refusal {
                    push_type_error(
                        &mut state,
                        refusal.span,
                        refusal.code,
                        refusal.message.clone(),
                    );
                }
            } else {
                prepare_macro_execution(&mut state, &scanned);
            }
        }
        let (provisional, traces) = expand_seq(&mut state, &scanned);
        let out = match realize_model_tokens(
            src,
            &provisional,
            &traces,
            state.budget,
            cached_tokens,
            false,
        ) {
            Ok((out, _)) => Arc::unwrap_or_clone(out),
            Err(error) => {
                let span = provisional
                    .first()
                    .map(|token| token.span)
                    .unwrap_or(Span::new(0, 0));
                note_eval_failure(&mut state, span, error, "");
                provisional
            }
        };
        let stopped = state.stopped;
        (out, type_errors, incomplete, stopped, incomplete_reasons)
    };
    if !stopped && (recorder.cursor as usize) < src.len() {
        let end = src.len() as u32;
        let start = recorder.cursor;
        recorder.copy_range(start, end, false);
    }
    (
        out,
        type_errors,
        incomplete,
        recorder.finish(),
        incomplete_reasons,
    )
}

/// The macro parser needs a statement between `for` and `endfor`. A blank
/// line or comment is a text statement, even when .mod tokenization skips it.
pub(crate) fn for_body_is_empty(source: &str, opener: Span, closer: Span) -> bool {
    if source
        .get(closer.start as usize..closer.end as usize)
        .is_some_and(|text| !directive_prefix(text).is_empty())
    {
        return false;
    }
    let Some(gap) = source.get(opener.end as usize..closer.start as usize) else {
        return false;
    };
    // The directive token already owns its terminating newline. A following
    // blank line is a text statement and must not be stripped again.
    let opener_owns_newline = opener.end > opener.start
        && source.as_bytes().get((opener.end - 1) as usize) == Some(&b'\n');
    let body = if opener_owns_newline {
        gap
    } else {
        gap.strip_prefix("\r\n")
            .or_else(|| gap.strip_prefix('\n'))
            .unwrap_or(gap)
    };
    body.chars().all(|ch| matches!(ch, ' ' | '\t' | '\r'))
}

/// Executed path directives in an already joined source. This uses the same
/// branch/loop walker as file loading; empty loops never visit their body.
pub(crate) fn executed_includepaths(
    src: &str,
    work_limit: crate::engine::macro_work::MacroWorkLimit,
) -> Vec<(Span, String)> {
    let mut paths = Vec::new();
    walk_macro_files_with_budget(
        "<joined>",
        src,
        MacroBudget::with_limit(work_limit, None),
        |event| {
            if let MacroFileDirective::IncludePath(path) = event.directive {
                if event.certain {
                    paths.push((event.span, path.to_string()));
                }
                return Some(MacroFileLoad::Path);
            }
            None
        },
    );
    paths
}

pub(crate) fn has_include_directives(src: &str) -> bool {
    let source = crate::engine::language::parser::normalize_newlines(src);
    crate::engine::language::lexer::tokenize(&source)
        .iter()
        .any(|token| {
            token.kind == TokenKind::MacroDir
                && directive_name(token.text(&source)).eq_ignore_ascii_case("include")
        })
}

/// Proof for a metadata splice whose unresolved/cyclic directives remain in
/// place. The visitor already observes executed includes; normal output is unchanged.
pub(crate) fn required_includes_complete(src: &str) -> bool {
    let source = crate::engine::language::parser::normalize_newlines(src);
    if !has_include_directives(&source) {
        return true;
    }
    let (_, _, _, _, _, incomplete, _, include_seen, _) =
        expand_macros_traced_full(&source, Vec::new(), &[]);
    !include_seen && incomplete.is_none()
}

fn expand_macros_traced_full(
    src: &str,
    tokens: Vec<Token>,
    line_segments: &[(Span, u32)],
) -> ExpandTracedFull {
    expand_macros_traced_full_and_evaluations(src, tokens, line_segments, &[])
}

fn expand_macros_traced_full_and_evaluations(
    src: &str,
    tokens: Vec<Token>,
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
) -> ExpandTracedFull {
    expand_macros_traced_full_and_evaluations_budget(
        src,
        tokens,
        line_segments,
        evaluations,
        &mut MacroBudget::new(),
    )
}

fn expand_macros_traced_full_and_evaluations_budget(
    src: &str,
    _tokens: Vec<Token>,
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
) -> ExpandTracedFull {
    expand_macros_traced_full_configured(src, None, line_segments, evaluations, budget, None, None)
}

fn expand_macros_traced_full_configured(
    src: &str,
    written: Option<&MacroSource>,
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
    inputs: Option<Arc<MacroExecutionInputs>>,
    cached_tokens: Option<&MacroSource>,
) -> ExpandTracedFull {
    #[cfg(test)]
    MODEL_EXPANSIONS.update(|n| n + 1);
    let mut defines = HashMap::new();
    let mut arena = Vec::new();
    let mut type_errors = Vec::new();
    let mut discarded = Vec::new();
    let mut incomplete = None;
    let mut incomplete_reasons = Vec::new();
    let mut messages = Vec::new();
    let (out, traces, include_seen) = {
        let mut state = ExpandState {
            src,
            inputs: inputs.clone(),
            defines: &mut defines,
            origin_stack: Vec::new(),
            arena: &mut arena,
            type_errors: &mut type_errors,
            discarded: &mut discarded,
            incomplete: &mut incomplete,
            incomplete_reasons: &mut incomplete_reasons,
            include_seen: false,
            stopped: false,
            limit: None,
            quiet_after: None,
            file_visitor: None,
            source: None,
            messages: &mut messages,
            message_bytes: 0,
            next_for_input: None,
            replay_for_origins: HashMap::new(),
            line_segments,
            budget,
        };
        let scanned = match state.budget.spend_work(src.len().max(1)) {
            Ok(()) => match scan_macro_tokens_and_evaluations_cached(
                src,
                evaluations,
                state.budget,
                cached_tokens.map(|source| source.tokens.as_ref()),
            ) {
                Ok(tokens) => tokens,
                Err(error) => {
                    note_eval_failure(&mut state, Span::new(0, src.len()), error, "");
                    Vec::new()
                }
            },
            Err(error) => {
                note_eval_failure(&mut state, Span::new(0, src.len()), error, "");
                Vec::new()
            }
        };
        initialize_macro_inputs(&mut state);
        if !state.stopped {
            if let Some(source) = cached_tokens {
                if let Some(refusal) = &source.syntax_refusal {
                    push_type_error(
                        &mut state,
                        refusal.span,
                        refusal.code,
                        refusal.message.clone(),
                    );
                }
            } else {
                prepare_macro_execution(&mut state, &scanned);
            }
        }
        let (provisional, provisional_traces) = expand_seq(&mut state, &scanned);
        let realized = realize_model_tokens(
            src,
            &provisional,
            &provisional_traces,
            state.budget,
            cached_tokens.or(written),
            !state.arena.is_empty(),
        );
        match realized {
            Ok((out, traces)) => (out, traces, state.include_seen),
            Err(error) => {
                let span = provisional
                    .first()
                    .map(|token| token.span)
                    .unwrap_or(Span::new(0, 0));
                note_eval_failure(&mut state, span, error, "");
                (
                    Arc::new(provisional),
                    provisional_traces,
                    state.include_seen,
                )
            }
        }
    };
    (
        out,
        traces,
        arena,
        type_errors,
        discarded,
        incomplete,
        incomplete_reasons,
        include_seen,
        messages,
    )
}

/// Macro-phase scan. Block comments and line comments are text. `@#` is a
/// directive only at the start of a line. `@{` is an interpolation anywhere
/// outside a directive, including inside comments and quotes. A directive's
/// trailing newline belongs to the directive so it is not copied twice.
pub(crate) fn scan_macro_tokens(src: &str) -> Vec<Token> {
    scan_macro_source(src).0
}

pub(crate) fn scan_macro_source(src: &str) -> (Vec<Token>, bool) {
    let mut has_include = false;
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut copied = 0;
    let mut search = 0;
    while let Some(offset) = src[search..].find('@') {
        let at = search + offset;
        search = at + 1;
        match bytes.get(search) {
            Some(b'#') => {
                // Only spaces and tabs between the preceding LF and this
                // marker are part of the directive line. A mid-line @#
                // stays in the copied run, including after interpolation.
                let mut start = at;
                while start > copied && matches!(bytes[start - 1], b' ' | b'\t') {
                    start -= 1;
                }
                if start != 0 && bytes[start - 1] != b'\n' {
                    continue;
                }
                if copied < start {
                    tokens.push(Token::new(TokenKind::Ident, Span::new(copied, start)));
                }
                search = push_directive(&mut tokens, src, at);
                has_include |= directive_name(&src[at..search]).eq_ignore_ascii_case("include");
            }
            Some(b'{') => {
                if copied < at {
                    tokens.push(Token::new(TokenKind::Ident, Span::new(copied, at)));
                }
                search = scan_interp_end(src, at);
                tokens.push(Token::new(TokenKind::MacroInterp, Span::new(at, search)));
            }
            _ => continue,
        }
        copied = search;
    }
    if copied < src.len() {
        tokens.push(Token::new(TokenKind::Ident, Span::new(copied, src.len())));
    }
    tokens.push(Token::new(TokenKind::Eof, Span::new(src.len(), src.len())));
    (tokens, has_include)
}

fn scan_macro_tokens_and_evaluations_cached(
    src: &str,
    evaluations: &[MacroReplay],
    budget: &mut MacroBudget,
    cached: Option<&[Token]>,
) -> Result<Vec<Token>, MacroEvalError> {
    let tokens = if let Some(tokens) = cached {
        budget.spend_work(
            tokens
                .iter()
                .map(|token| {
                    token
                        .lexeme
                        .as_ref()
                        .map_or(0, String::len)
                        .saturating_add(1)
                })
                .sum(),
        )?;
        tokens.to_vec()
    } else {
        scan_macro_tokens(src)
    };
    if evaluations.is_empty() {
        return Ok(tokens);
    }
    let bytes = evaluations.iter().fold(0usize, |bytes, evaluation| {
        bytes.saturating_add(evaluation.directive.len())
    });
    let sort_work = evaluations
        .len()
        .saturating_mul(evaluations.len().ilog2() as usize + 1);
    budget.spend_work(
        bytes
            .saturating_add(sort_work)
            .saturating_add(tokens.len())
            .saturating_add(evaluations.len().saturating_mul(3)),
    )?;
    let mut ordered: Vec<_> = evaluations.iter().collect();
    ordered.sort_by_key(|evaluation| evaluation.span.start);
    let mut pending = ordered.into_iter().peekable();
    let mut out = Vec::new();
    for token in tokens {
        let mut start = token.span.start;
        while let Some(evaluation) = pending.peek().copied() {
            let at = evaluation.span.start;
            if at > token.span.end || (at == token.span.end && token.kind != TokenKind::Eof) {
                break;
            }
            if at < start || !src.is_char_boundary(at as usize) || !evaluation.span.is_empty() {
                return Err(MacroEvalError::Limit("source mapping"));
            }
            if start < at {
                if token.kind != TokenKind::Ident || token.lexeme.is_some() {
                    return Err(MacroEvalError::Limit("source mapping"));
                }
                out.push(Token::new(TokenKind::Ident, Span { start, end: at }));
            }
            out.push(Token::with_lexeme(
                TokenKind::MacroReplay,
                evaluation.span,
                evaluation.directive.clone(),
            ));
            pending.next();
            start = at;
        }
        if token.kind == TokenKind::Eof || start < token.span.end {
            let mut token = token;
            token.span.start = start;
            out.push(token);
        }
    }
    if pending.peek().is_some() {
        return Err(MacroEvalError::Limit("source mapping"));
    }
    Ok(out)
}

/// The directive token stops before its terminating newline. That newline is
/// skipped so it is not copied as model text and is not part of the span.
fn push_directive(tokens: &mut Vec<Token>, src: &str, at: usize) -> usize {
    let (end, keyword) = directive_extent(src, at);
    let raw = &src[at..end];
    let token = if let Some(offset) = keyword
        && let prefix = directive_prefix_at(raw, offset)
        && !prefix.is_empty()
    {
        let mut token =
            Token::with_lexeme(TokenKind::MacroPrefix, Span::new(at, at + offset), prefix);
        token.glue_left = true;
        tokens.push(token);
        Token::with_lexeme(
            TokenKind::MacroDir,
            Span::new(at, end),
            format!("@#{}", &raw[offset..]),
        )
    } else {
        Token::new(TokenKind::MacroDir, Span::new(at, end))
    };
    tokens.push(token);
    let mut next = end;
    if src.as_bytes().get(next..next.saturating_add(2)) == Some(b"\r\n".as_slice()) {
        next += 2;
    } else if src.as_bytes().get(next) == Some(&b'\n') {
        next += 1;
    }
    next
}

#[cfg(test)]
thread_local! {
    static DIRECTIVE_SCANS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
}

pub(crate) fn scan_directive_end(src: &str, at_mark: usize) -> usize {
    directive_extent(src, at_mark).0
}

fn directive_extent(src: &str, at_mark: usize) -> (usize, Option<usize>) {
    #[cfg(test)]
    DIRECTIVE_SCANS.update(|n| n + 1);
    let bytes = src.as_bytes();
    let mut i = at_mark;
    let mut line_start = at_mark;
    let mut in_string = false;
    let mut comment_start = None;
    let keyword = directive_keyword_offset(&src[at_mark..]);
    let expression_start = keyword
        .map(|offset| {
            let keyword =
                directive_keyword_at(&src[at_mark + offset..]).expect("matched macro keyword");
            at_mark + offset + keyword.len()
        })
        .unwrap_or(src.len());
    while i < src.len() {
        if in_string {
            if bytes[i] == b'"' {
                in_string = false;
            }
            if bytes[i] == b'\n' {
                line_start = i + 1;
            }
            i += 1;
            continue;
        }
        if i >= expression_start && bytes[i] == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if i >= expression_start && bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/'
        {
            comment_start = Some(i);
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'\n' {
            let end = comment_start.unwrap_or(i);
            let continued = src[line_start..end]
                .trim_end_matches([' ', '\t', '\r'])
                .ends_with("\\\\");
            if !continued {
                let end = if bytes.get(i.wrapping_sub(1)) == Some(&b'\r') {
                    i - 1
                } else {
                    i
                };
                return (end, keyword);
            }
            i += 1;
            line_start = i;
            comment_start = None;
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or('\0');
        i += ch.len_utf8().max(1);
    }
    (i, keyword)
}

pub(crate) fn scan_interp_end(src: &str, at: usize) -> usize {
    let mut i = at + 2;
    let mut quoted = false;
    while i < src.len() {
        let ch = src[i..].chars().next().unwrap();
        if quoted {
            if ch == '"' {
                quoted = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '"' {
            quoted = true;
            i += ch.len_utf8();
            continue;
        }
        if ch == '}' {
            return i + 1;
        }
        i += ch.len_utf8();
    }
    src.len()
}

struct EmitContrib {
    emit_start: usize,
    emit_end: usize,
    span: Span,
    frames: Vec<usize>,
    exact: bool,
    copied: bool,
}
#[cfg(test)]
thread_local! {
    static TRACE_TOKENS_SIZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ORIGIN_BYTES_CHECKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn same_written_piece(src: &str, span: Span, text: &str) -> bool {
    #[cfg(test)]
    ORIGIN_BYTES_CHECKED.update(|n| n + text.len());
    src.get(span.start as usize..span.end as usize) == Some(text)
}

/// Lex the concatenated macro output in .mod context. Comment and quote state
/// come from that text, including substitutions. Token spans point at the
/// written source; a joined name keeps the substituted lexeme.
fn realize_model_tokens(
    src: &str,
    tokens: &[Token],
    traces: &[TokenTrace],
    budget: &mut MacroBudget,
    written: Option<&MacroSource>,
    retain_frames: bool,
) -> Result<(Arc<Vec<Token>>, Vec<TokenTrace>), MacroEvalError> {
    if tokens.iter().all(|token| token.kind == TokenKind::Eof) {
        return Ok((
            Arc::new(vec![Token::new(
                TokenKind::Eof,
                Span::new(src.len(), src.len()),
            )]),
            vec![TokenTrace { frames: Vec::new() }],
        ));
    }
    let mut emitted = String::new();
    let mut contribs = Vec::new();
    for (tok, trace) in tokens.iter().zip(traces) {
        if tok.kind == TokenKind::Eof {
            continue;
        }
        let text = tok.text(src);
        if text.is_empty() {
            continue;
        }
        // Reserve a frame copy per emitted byte before ordinary comments or
        // strings can hide tokens that the parser later recovers.
        budget.spend_work(
            text.len()
                .saturating_add(trace.frames.len())
                .saturating_add(text.len().saturating_mul(trace.frames.len()))
                .max(1),
        )?;
        let start = emitted.len();
        emitted.push_str(text);
        contribs.push(EmitContrib {
            emit_start: start,
            emit_end: emitted.len(),
            span: tok.span,
            frames: trace.frames.clone(),
            exact: tok.glue_left,
            // A same-length replacement (e.g. @{a} -> beta) is not a copy.
            // The whole piece is immutable for every overlapping token.
            copied: !tok.glue_left && same_written_piece(src, tok.span, text),
        });
    }
    // One byte is an upper bound on one lexer token. Charge the scan before
    // tokenization allocates, including inputs made of punctuation only.
    budget.spend_work(
        contribs
            .len()
            .saturating_add(emitted.len().saturating_mul(2))
            .saturating_add(1),
    )?;
    if let [only] = contribs.as_slice()
        && only.copied
        && only.frames.is_empty()
        && only.span == Span::new(0, src.len())
    {
        // One unmodified piece covers every byte, including trivia. No
        // generated spelling, joins or adjacency overrides are possible.
        let mut out = match written {
            Some(source) => source.raw_tokens(src),
            None => Arc::new(crate::engine::language::lexer::tokenize(src)),
        };
        let mut may_rewrite = false;
        for token in out.iter() {
            if token.kind != TokenKind::Eof {
                budget.spend_work(1)?;
            }
            // Multiline strings and VERBATIM can splice new spellings into
            // the parser stream. These need the copied origin to distinguish
            // their replacement lexemes from generated macro output.
            may_rewrite |= token.comment_context
                || token.kind == TokenKind::String
                || (token.kind == TokenKind::Ident
                    && token.text(src).eq_ignore_ascii_case("verbatim"));
        }
        if may_rewrite {
            let source = emitted_source(emitted, contribs);
            for token in Arc::make_mut(&mut out) {
                token.comment_context = false;
                token.emitted = Some(crate::engine::language::native_line::EmittedToken {
                    source: Arc::clone(&source),
                    span: token.span,
                });
            }
        }
        let traces = if retain_frames {
            vec![TokenTrace { frames: Vec::new() }; out.len()]
        } else {
            Vec::new()
        };
        return Ok((out, traces));
    }
    let lexed = crate::engine::language::lexer::tokenize(&emitted);
    let mut out: Vec<Token> = Vec::with_capacity(lexed.len());
    let mut out_traces = Vec::with_capacity(lexed.len());
    let mut prev_end: Option<usize> = None;
    let mut cursor = 0usize;
    for tok in &lexed {
        if tok.kind == TokenKind::Eof {
            break;
        }
        let a = tok.span.start as usize;
        let b = tok.span.end as usize;
        while cursor < contribs.len() && contribs[cursor].emit_end <= a {
            cursor += 1;
        }
        let mut end = cursor;
        while end < contribs.len() && contribs[end].emit_start < b {
            end += 1;
        }
        let overlapping = &contribs[cursor..end];
        if overlapping.is_empty() {
            continue;
        }
        let first = &overlapping[0];
        let last = &overlapping[overlapping.len() - 1];
        let mut token = if overlapping.len() == 1 && first.copied {
            // The token is contained in this exact copy. Both offsets use
            // byte positions, including inside comments and UTF-8 strings.
            Token::new(
                tok.kind,
                Span {
                    start: source_offset(first, a),
                    end: source_offset(first, b),
                },
            )
        } else {
            let span = if overlapping.len() == 1 {
                first.span
            } else {
                let start = if a <= first.emit_start {
                    first.span.start
                } else {
                    source_offset(first, a)
                };
                let end = if b >= last.emit_end {
                    last.span.end
                } else {
                    source_offset(last, b)
                };
                Span {
                    start,
                    end: end.max(start),
                }
            };
            Token::with_lexeme(tok.kind, span, tok.text(&emitted))
        };
        if let Some(prev) = prev_end {
            let gap_empty = emitted.get(prev..a).is_some_and(str::is_empty);
            let inside_generated = overlapping
                .iter()
                .any(|contrib| contrib.exact && prev > contrib.emit_start && a < contrib.emit_end);
            if let Some(previous) = out.last_mut() {
                let next_generated = token.lexeme.is_some();
                if inside_generated {
                    previous.expanded_adjacent_next = Some(gap_empty);
                } else if !gap_empty && (previous.lexeme.is_some() || next_generated) {
                    // A space in the replacement must not inherit adjacency
                    // from the shared `@{…}` span.
                    previous.expanded_adjacent_next = Some(false);
                }
            }
            // Keep `.` and `;` tight inside one generated line. `=` stays spaced.
            if gap_empty && inside_generated {
                let prev_byte = emitted
                    .as_bytes()
                    .get(..a)
                    .and_then(|bytes| bytes.last().copied());
                if matches!(token.kind, TokenKind::Dot | TokenKind::Semi) || prev_byte == Some(b'.')
                {
                    token.glue_left = true;
                }
            }
        }
        let frame_count = overlapping.iter().fold(0usize, |sum, contrib| {
            sum.saturating_add(contrib.frames.len())
        });
        budget.spend_work(frame_count.max(1))?;
        // Most tokens see a single loop frame, often repeated across
        // the pieces of an interpolated name. Preserve encounter order
        // without building a hash table for those short sequences.
        let mut frames = Vec::with_capacity(first.frames.len());
        if frame_count != 0 {
            let mut seen_frames = HashSet::new();
            for contrib in overlapping {
                for &id in &contrib.frames {
                    let new = if frame_count <= 8 {
                        !frames.contains(&id)
                    } else {
                        seen_frames.insert(id)
                    };
                    if new {
                        frames.push(id);
                    }
                }
            }
        }
        out_traces.push(TokenTrace { frames });
        out.push(token);
        prev_end = Some(b);
    }
    out.push(Token::new(TokenKind::Eof, Span::new(src.len(), src.len())));
    out_traces.push(TokenTrace { frames: Vec::new() });
    let emitted = emitted_source(emitted, contribs);
    for (token, lexed) in out.iter_mut().zip(&lexed) {
        token.emitted = Some(crate::engine::language::native_line::EmittedToken {
            source: emitted.clone(),
            span: lexed.span,
        });
    }
    Ok((Arc::new(out), out_traces))
}

fn emitted_source(
    emitted: String,
    contribs: Vec<EmitContrib>,
) -> Arc<crate::engine::language::native_line::EmittedSource> {
    let origins = contribs
        .into_iter()
        .map(
            |contrib| crate::engine::language::native_line::EmittedOrigin {
                emitted: Span::new(contrib.emit_start, contrib.emit_end),
                written: contrib.span,
                copied: contrib.copied,
                frames: contrib.frames,
            },
        )
        .collect();
    Arc::new(crate::engine::language::native_line::EmittedSource {
        text: emitted,
        origins,
        comment_checkpoints: Default::default(),
    })
}

/// The official macro parser reads a complete file before it executes any
/// directive. Syntax errors in discarded branches and later statements still
/// refuse the file, while unknown names remain execution-time checks.
fn prepare_macro_execution(state: &mut ExpandState<'_, '_>, tokens: &[Token]) {
    if let Err((span, error)) = validate_macro_syntax(state.src, tokens, state.budget) {
        note_eval_failure(state, span, error, "");
    }
}

fn validate_macro_syntax(
    source: &str,
    tokens: &[Token],
    budget: &mut MacroBudget,
) -> Result<(), (Span, MacroEvalError)> {
    validate_macro_syntax_and_sites(source, tokens, budget, None)
}

/// Discover guarded written targets from an existing macro scan. The shared
/// syntax walk records sites without evaluating conditions or definitions.
#[cfg(test)]
pub(crate) fn discover_directive_sites(
    file: Option<&str>,
    source: &str,
    tokens: &[Token],
    budget: &mut MacroBudget,
) -> Result<
    Vec<crate::engine::analysis_configuration::DirectiveSite>,
    crate::engine::analysis_configuration::ConfigurationError,
> {
    use crate::engine::analysis_configuration::{charge, source_revision};
    charge(budget, source.len().max(1))?;
    discover_directive_sites_with_revision(file, source, &source_revision(source), tokens, budget)
}

/// The file inventory has already computed this exact original-text digest.
/// Share it with target discovery instead of hashing the source a second time.
#[cfg(test)]
pub(crate) fn discover_directive_sites_with_revision(
    file: Option<&str>,
    source: &str,
    revision: &str,
    tokens: &[Token],
    budget: &mut MacroBudget,
) -> Result<
    Vec<crate::engine::analysis_configuration::DirectiveSite>,
    crate::engine::analysis_configuration::ConfigurationError,
> {
    use crate::engine::analysis_configuration::{charge, expression_error};
    charge(budget, revision.len().saturating_add(tokens.len()))?;
    let mut sites = DirectiveSites {
        file,
        revision: revision.to_owned(),
        sites: Vec::new(),
        chains: Vec::new(),
    };
    validate_macro_syntax_and_sites(source, tokens, budget, Some(&mut sites))
        .map_err(|(_, error)| expression_error(error))?;
    Ok(sites.sites)
}

pub(crate) fn source_syntax_sites(
    source: &str,
    revision: &str,
    tokens: &[Token],
    budget: &mut MacroBudget,
) -> Result<
    (
        Vec<crate::engine::analysis_configuration::DirectiveSite>,
        Option<crate::engine::language::macro_source::MacroSyntaxRefusal>,
    ),
    MacroEvalError,
> {
    budget.spend_work(revision.len().saturating_add(tokens.len()).max(1))?;
    let mut sites = DirectiveSites {
        file: None,
        revision: revision.to_owned(),
        sites: Vec::new(),
        chains: Vec::new(),
    };
    match validate_macro_syntax_and_sites(source, tokens, budget, Some(&mut sites)) {
        Ok(()) => Ok((sites.sites, None)),
        Err((_, error @ MacroEvalError::Limit(_))) => Err(error),
        Err((span, error)) => {
            let (code, message) = error
                .diagnostic()
                .unwrap_or(("I211", "Macro syntax could not be established.".into()));
            Ok((
                Vec::new(),
                Some(crate::engine::language::macro_source::MacroSyntaxRefusal {
                    span,
                    code,
                    message,
                }),
            ))
        }
    }
}

struct DirectiveSites<'a> {
    file: Option<&'a str>,
    revision: String,
    sites: Vec<crate::engine::analysis_configuration::DirectiveSite>,
    chains: Vec<usize>,
}

impl DirectiveSites<'_> {
    fn record(
        &mut self,
        source: &str,
        token: &Token,
        kind: Dir,
        budget: &mut MacroBudget,
    ) -> Result<(), MacroEvalError> {
        use crate::engine::analysis_configuration::{
            BranchSite, DirectiveKind, DirectiveSite, GuardedTarget, written_id,
        };
        if !matches!(
            kind,
            Dir::Define | Dir::If | Dir::Ifdef | Dir::Ifndef | Dir::Elseif | Dir::Else | Dir::Endif
        ) {
            return Ok(());
        }
        let text = &source[token.span.start as usize..token.span.end as usize];
        // Header copies, IDs and target guards are bounded by the existing root
        // allowance. Bodies stay source spans, including for nested chains.
        budget.spend_work(
            text.len()
                .saturating_mul(2)
                .saturating_add(self.file.map_or(0, str::len))
                .saturating_add(256),
        )?;
        // The scanner already located the directive end. Only its newline is
        // skipped here; finding the line's indentation would repeat source work.
        let end = token.span.end as usize;
        let body_start = end
            + if source.as_bytes().get(end..end.saturating_add(2)) == Some(b"\r\n".as_slice()) {
                2
            } else {
                usize::from(source.as_bytes().get(end) == Some(&b'\n'))
            };
        match kind {
            Dir::Define | Dir::If | Dir::Ifdef | Dir::Ifndef => {
                let conditional = kind != Dir::Define;
                let rest = strip_kw(text, "define").map(trim_macro_start).unwrap_or("");
                let name = ident_len(rest).map(|length| rest[..length].to_owned());
                let function = name
                    .as_ref()
                    .is_some_and(|name| trim_macro_start(&rest[name.len()..]).starts_with('('));
                let site_kind = if conditional {
                    DirectiveKind::Conditional
                } else if function {
                    DirectiveKind::FunctionDefinition
                } else {
                    DirectiveKind::Definition
                };
                if conditional {
                    self.chains.push(self.sites.len());
                }
                self.sites.push(DirectiveSite {
                    target: GuardedTarget {
                        file: self.file.map(str::to_owned),
                        site_id: written_id(
                            &self.revision,
                            if conditional { "conditional" } else { "define" },
                            token.span,
                        ),
                        source_revision: self.revision.clone(),
                    },
                    kind: site_kind,
                    span: token.span,
                    directive_span: token.span,
                    expected_text: text.to_owned(),
                    name,
                    branches: if conditional {
                        vec![BranchSite {
                            branch_id: written_id(&self.revision, "branch", token.span),
                            directive_span: token.span,
                            body_span: Span {
                                start: body_start as u32,
                                end: token.span.end,
                            },
                            expected_text: text.to_owned(),
                        }]
                    } else {
                        Vec::new()
                    },
                });
            }
            Dir::Elseif | Dir::Else | Dir::Endif => {
                let Some(&index) = self.chains.last() else {
                    return Ok(());
                };
                let site = &mut self.sites[index];
                if let Some(branch) = site.branches.last_mut() {
                    branch.body_span.end = token.span.start;
                }
                if kind == Dir::Endif {
                    site.span.end = token.span.end;
                    self.chains.pop();
                } else {
                    site.branches.push(BranchSite {
                        branch_id: written_id(&self.revision, "branch", token.span),
                        directive_span: token.span,
                        body_span: Span {
                            start: body_start as u32,
                            end: token.span.end,
                        },
                        expected_text: text.to_owned(),
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod directive_site_tests {
    use super::*;
    use crate::engine::analysis_configuration::{DirectiveKind, source_revision};

    #[test]
    fn file_walk_keeps_each_loop_and_call_without_a_second_token_stream() {
        // Repeated calls with equal loop values still need distinct written
        // origins. The visitor must receive each output fragment exactly once.
        for outer in [1usize, 2, 5] {
            for inner in [1usize, 3, 9] {
                let root = format!("@#for i in 1:{outer}\n@#include \"eq.inc\"\n@#endfor\n");
                let child = Arc::new(format!(
                    "@#for j in 1:{inner}\ny=@{{i}}+@{{j}};\n@#endfor\n"
                ));
                let proof =
                    walk_macro_files_with_budget("model.mod", &root, MacroBudget::new(), |event| {
                        Some(MacroFileLoad::Source {
                            file: "eq.inc".to_string(),
                            source: MacroSource::build(Arc::clone(&child), event.budget).unwrap(),
                        })
                    });
                assert!(proof.complete, "{:?}", proof.refusal);
                let mut expected = String::new();
                for i in 1..=outer {
                    for j in 1..=inner {
                        expected.push_str(&format!("y={i}+{j};"));
                    }
                }
                assert_eq!(
                    proof.output.split_whitespace().collect::<String>(),
                    expected
                );
                let mut seen = HashSet::new();
                for region in &proof.availability {
                    if region.context.loops.len() == 2
                        && region.span.start as usize == child.find("y=").unwrap()
                    {
                        assert!(region.active);
                        assert_eq!(region.context.loops[0].variable.as_deref(), Some("i"));
                        assert_eq!(region.context.loops[1].variable.as_deref(), Some("j"));
                        assert!(seen.insert((
                            region.context.include_call,
                            region.context.loops[1].frame_id
                        )));
                    }
                }
                assert_eq!(seen.len(), outer * inner);
                // A generated equation should keep one copy of its call
                // path and loop labels, regardless of the token count.
                for pair in proof.availability.windows(2) {
                    let [a, b] = pair else { unreachable!() };
                    if a.context.include_call == b.context.include_call
                        && a.context.loops.len() == 2
                        && b.context.loops.len() == 2
                        && a.context.loops[1].frame_id == b.context.loops[1].frame_id
                    {
                        assert!(Arc::ptr_eq(&a.context, &b.context));
                    }
                }
            }
        }
    }

    // The scanner must not re-read a directive to emit it. A marker at
    // mid-line is text, whereas an interpolation still executes in a
    // comment. Leading indentation and directive terminators emit no text.
    #[test]
    fn written_macro_markers_keep_their_extent_in_one_scan() {
        for nl in ["\n", "\r\n"] {
            for indent in ["", " \t  "] {
                for prefix in ["", "?"] {
                    for repeat in [1, 17] {
                        let copied = format!("{}% mail@host @#if ignored ", "λ😀 ".repeat(repeat));
                        let directive = format!("@#{prefix}define X = 1 \\\\{nl} + 2 // @{{skip}}");
                        let tail = format!(" + @#else{nl}");
                        let unit = format!("{copied}@{{i}}{tail}{indent}{directive}{nl}");
                        let source = unit.repeat(repeat);
                        DIRECTIVE_SCANS.set(0);
                        let tokens = scan_macro_tokens(&source);
                        let mut actual = tokens.iter();
                        for start in (0..source.len()).step_by(unit.len()) {
                            let mut check = |kind, at, raw: &str, value: &str| {
                                let token = actual.next().unwrap();
                                assert_eq!(token.kind, kind, "{unit:?}");
                                assert_eq!(token.span, Span::new(at, at + raw.len()));
                                assert_eq!(token.text(&source), value);
                            };
                            check(TokenKind::Ident, start, &copied, &copied);
                            let interp = start + copied.len();
                            check(TokenKind::MacroInterp, interp, "@{i}", "@{i}");
                            check(TokenKind::Ident, interp + 4, &tail, &tail);
                            let at = interp + 4 + tail.len() + indent.len();
                            if !prefix.is_empty() {
                                check(TokenKind::MacroPrefix, at, "@#?", prefix);
                            }
                            check(
                                TokenKind::MacroDir,
                                at,
                                &directive,
                                &directive.replace("@#?", "@#"),
                            );
                        }
                        assert_eq!(actual.next().unwrap().kind, TokenKind::Eof);
                        assert!(actual.next().is_none());
                        assert_eq!(DIRECTIVE_SCANS.get(), repeat, "{unit:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn discovery_keeps_original_bytes_and_inert_nested_branch_targets() {
        // Guards source discovery evaluating missing inputs, dropping inactive
        // targets, normalizing guarded bytes, or borrowing a sibling chain's arm.
        let source = "// 中文\r\n@#define FLAG = false\r\n@#if UNKNOWN\r\n@#for i in []\r\n@#define N = i\r\n@#if N\r\nvar y;\r\n@#else\r\nvar z;\r\n@#endif\r\n@#endfor\r\n@#elseif defined(FLAG)\r\nvar a;\r\n@#else\r\nvar b;\r\n@#endif\r\n";
        let tokens = scan_macro_tokens(source);
        let sites =
            discover_directive_sites(Some("main.mod"), source, &tokens, &mut MacroBudget::new())
                .unwrap();
        let definition = sites
            .iter()
            .find(|site| site.name.as_deref() == Some("FLAG"))
            .unwrap();
        assert_eq!(definition.kind, DirectiveKind::Definition);
        assert_eq!(definition.expected_text, "@#define FLAG = false");
        assert_eq!(definition.target.source_revision, source_revision(source));
        assert_eq!(definition.target.file.as_deref(), Some("main.mod"));
        let outer = sites
            .iter()
            .find(|site| site.expected_text == "@#if UNKNOWN")
            .unwrap();
        assert_eq!(outer.kind, DirectiveKind::Conditional);
        assert!(outer.name.is_none());
        assert_eq!(
            outer
                .branches
                .iter()
                .map(|branch| branch.expected_text.as_str())
                .collect::<Vec<_>>(),
            ["@#if UNKNOWN", "@#elseif defined(FLAG)", "@#else"]
        );
        let nested = sites
            .iter()
            .find(|site| site.expected_text == "@#if N")
            .unwrap();
        assert!(nested.span.start > outer.span.start && nested.span.end < outer.span.end);
        assert_ne!(nested.branches[1].branch_id, outer.branches[2].branch_id);
        let arm = &nested.branches[1];
        assert_eq!(
            &source[arm.body_span.start as usize..arm.body_span.end as usize],
            "var z;\r\n"
        );
        assert_eq!(
            &source[nested.span.start as usize..nested.span.end as usize],
            "@#if N\r\nvar y;\r\n@#else\r\nvar z;\r\n@#endif"
        );
        let unnamed =
            discover_directive_sites(None, source, &tokens, &mut MacroBudget::new()).unwrap();
        assert_eq!(definition.target.site_id, unnamed[0].target.site_id);
    }

    #[test]
    fn discovery_uses_pinned_comment_and_definition_boundaries() {
        // Guards interpreting commented-out directives, losing the pinned block
        // comment behavior, or offering function definitions as variable sites.
        let source = "// @#define HIDDEN = 1\n/*\n@#define VISIBLE = 1 + \\\\\n 2\n*/\n@#define f(x) = x + 1\n";
        let sites = discover_directive_sites(
            None,
            source,
            &scan_macro_tokens(source),
            &mut MacroBudget::new(),
        )
        .unwrap();
        assert!(
            sites
                .iter()
                .all(|site| site.name.as_deref() != Some("HIDDEN"))
        );
        let visible = sites
            .iter()
            .find(|site| site.name.as_deref() == Some("VISIBLE"))
            .unwrap();
        assert!(visible.expected_text.contains("\\\\\n"));
        assert_eq!(
            sites
                .iter()
                .find(|site| site.name.as_deref() == Some("f"))
                .unwrap()
                .kind,
            DirectiveKind::FunctionDefinition
        );
    }

    #[test]
    fn malformed_targets_and_cancelled_or_bounded_discovery_refuse() {
        // Guards an override repairing malformed original syntax and a source
        // inventory hashing or allocating records after cancellation/work stop.
        for source in [
            "@#define N =\n",
            "@#if 1\nvar x;\n",
            "@#if 1\n@#else\n@#elseif 0\n@#endif\n",
        ] {
            assert!(
                discover_directive_sites(
                    None,
                    source,
                    &scan_macro_tokens(source),
                    &mut MacroBudget::new()
                )
                .is_err()
            );
        }
        let source = "@#define N = 1\n";
        let tokens = scan_macro_tokens(source);
        let mut budget = MacroBudget::with_limit(
            crate::engine::macro_work::MacroWorkLimit::new(1).unwrap(),
            None,
        );
        assert_eq!(
            discover_directive_sites(None, source, &tokens, &mut budget)
                .unwrap_err()
                .code,
            "ANALYSIS_CONFIGURATION_LIMIT"
        );
        let cancellation = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut budget = MacroBudget::with_limit(Default::default(), Some(cancellation));
        assert!(
            discover_directive_sites(None, source, &tokens, &mut budget)
                .unwrap_err()
                .message
                .contains("request cancelled")
        );
    }
}

fn validate_macro_syntax_and_sites(
    source: &str,
    tokens: &[Token],
    budget: &mut MacroBudget,
    mut sites: Option<&mut DirectiveSites<'_>>,
) -> Result<(), (Span, MacroEvalError)> {
    let mut stack: Vec<(Dir, bool, Span)> = Vec::new();
    let mut binder_errors = HashMap::new();
    for token in tokens {
        if token.kind == TokenKind::MacroInterp {
            let text = token.text(source);
            let Some(inner) = text
                .strip_prefix("@{")
                .and_then(|text| text.strip_suffix('}'))
            else {
                return Err((token.span, macro_syntax("unexpected end of file")));
            };
            crate::engine::language::macro_expr::check_macro_syntax_interpolation_budget(
                inner, budget,
            )
            .map_err(|error| (token.span, error.at_end("END_EVAL")))?;
            continue;
        }
        if token.kind != TokenKind::MacroDir {
            continue;
        }
        let raw = token.text(source);
        let name = directive_name(raw).to_ascii_lowercase();
        if name.is_empty() {
            return Err((token.span, macro_syntax("character unrecognized by lexer")));
        }
        let argument = strip_kw(raw, &name).unwrap_or("");
        let kind = dir_kind(source, token);
        let error = match kind {
            Dir::Define => {
                crate::engine::language::macro_expr::check_macro_definition_budget(argument, budget)
                    .err()
            }
            Dir::If | Dir::Ifdef | Dir::Ifndef => {
                crate::engine::language::macro_expr::check_macro_syntax_budget(argument, budget)
                    .map(|()| stack.push((Dir::If, false, token.span)))
                    .err()
            }
            Dir::For => match crate::engine::language::macro_expr::check_macro_for_header_budget(
                argument, budget,
            ) {
                Ok(_) => {
                    stack.push((Dir::For, false, token.span));
                    None
                }
                Err(error @ MacroEvalError::Official { code: "E062", .. }) => {
                    binder_errors.insert(token.span, error);
                    stack.push((Dir::For, false, token.span));
                    None
                }
                Err(error) => Some(error),
            },
            Dir::Else | Dir::Elseif => {
                let found = if kind == Dir::Else { "ELSE" } else { "ELSEIF" };
                match stack.last_mut() {
                    Some((Dir::If, seen_else, _)) if !*seen_else => {
                        *seen_else = kind == Dir::Else;
                        if kind == Dir::Else {
                            closing_argument(argument, budget).err()
                        } else {
                            crate::engine::language::macro_expr::check_macro_syntax_budget(
                                argument, budget,
                            )
                            .err()
                        }
                    }
                    Some((Dir::If, _, _)) => Some(macro_syntax(format!(
                        "syntax error, unexpected {found}, expecting ENDIF"
                    ))),
                    _ => Some(macro_syntax(format!(
                        "syntax error, unexpected {found}, expecting end of file"
                    ))),
                }
            }
            Dir::Endif | Dir::Endfor => {
                let expected = if kind == Dir::Endif {
                    Dir::If
                } else {
                    Dir::For
                };
                let found = if kind == Dir::Endif {
                    "ENDIF"
                } else {
                    "ENDFOR"
                };
                match stack.pop() {
                    Some((opener, _, span)) if opener == expected => {
                        if kind == Dir::Endfor && for_body_is_empty(source, span, token.span) {
                            let end = raw
                                .len()
                                .saturating_sub(strip_kw(raw, "endfor").unwrap_or("").len());
                            return Err((
                                Span {
                                    start: token.span.start,
                                    end: token.span.start + end as u32,
                                },
                                macro_syntax("syntax error, unexpected ENDFOR"),
                            ));
                        } else if let Some(error) = binder_errors.remove(&span) {
                            return Err((span, error));
                        } else {
                            closing_argument(argument, budget).err()
                        }
                    }
                    Some((Dir::If, _, _)) => Some(macro_syntax(format!(
                        "syntax error, unexpected {found}, expecting ENDIF"
                    ))),
                    _ => Some(macro_syntax(format!(
                        "syntax error, unexpected {found}, expecting end of file"
                    ))),
                }
            }
            Dir::Unknown => match name.as_str() {
                "include" | "includepath" | "echo" | "error" => {
                    crate::engine::language::macro_expr::check_macro_syntax_budget(argument, budget)
                        .err()
                }
                "line" | "echomacrovars" => {
                    budget
                        .spend_work(argument.len().max(1))
                        .map_err(|error| (token.span, error))?;
                    let folded =
                        crate::engine::language::macro_expr::unfold_continuations(argument);
                    let result = if name == "line" {
                        line_directive(&folded)
                    } else {
                        parse_macrovars_argument(&folded).map(|_| ())
                    };
                    result.err().map(macro_syntax)
                }
                _ => Some(macro_syntax("character unrecognized by lexer")),
            },
        };
        if let Some(error) = error {
            return Err((token.span, error));
        }
        if let Some(sites) = sites.as_deref_mut() {
            sites
                .record(source, token, kind, budget)
                .map_err(|error| (token.span, error))?;
        }
    }
    if let Some((kind, _, span)) = stack.last() {
        let message = if *kind == Dir::If {
            "syntax error, unexpected end of file, expecting ENDIF"
        } else {
            "syntax error, unexpected end of file"
        };
        return Err((*span, macro_syntax(message)));
    }
    Ok(())
}

fn macro_syntax(message: impl Into<String>) -> MacroEvalError {
    MacroEvalError::Official {
        code: "E062",
        message: message.into(),
    }
}

fn closing_argument(argument: &str, budget: &mut MacroBudget) -> Result<(), MacroEvalError> {
    budget.spend_work(argument.len().max(1))?;
    let folded = crate::engine::language::macro_expr::unfold_continuations(argument);
    let tail = trim_macro_start(&folded);
    if tail.is_empty() || tail.starts_with("//") {
        Ok(())
    } else {
        Err(macro_syntax("syntax error, unexpected TEXT, expecting EOL"))
    }
}

fn source_offset(contrib: &EmitContrib, emit_at: usize) -> u32 {
    let delta = emit_at.saturating_sub(contrib.emit_start);
    contrib.span.start.saturating_add(delta as u32)
}

fn expand_seq(state: &mut ExpandState<'_, '_>, tokens: &[Token]) -> (Vec<Token>, Vec<TokenTrace>) {
    let mut out = Vec::new();
    let mut traces = Vec::new();
    let mut i = 0;
    let mut stack: Vec<IfFrame> = Vec::new();

    while i < tokens.len() {
        if state.stopped {
            let tok = &tokens[i];
            if tok.kind == TokenKind::Eof {
                emit(state, &mut out, &mut traces, tok.clone());
                break;
            }
            // A fatal macro failure ends this root. Later directives, echoes,
            // includes, and model text are not executed or emitted.
            i += 1;
            continue;
        }
        let tok = &tokens[i];
        if tok.kind == TokenKind::Eof {
            emit(state, &mut out, &mut traces, tok.clone());
            break;
        }
        if tok.kind == TokenKind::MacroReplay {
            if emitting(&stack) {
                execute_replay(state, tok);
            }
            i += 1;
            continue;
        }
        if tok.kind == TokenKind::MacroPrefix {
            if emitting(&stack) {
                note_eval_failure(state, tok.span, MacroEvalError::Limit("source context"), "");
            }
            i += 1;
            continue;
        }
        if tok.kind == TokenKind::MacroDir {
            let mut owned = tok.clone();
            if owned.text(state.src).contains("\\\\") {
                let raw = owned.text(state.src).to_string();
                if let Err(error) = state.budget.spend_work(raw.len().max(1)) {
                    note_eval_failure(state, tok.span, error, "");
                    continue;
                }
                owned.lexeme = Some(crate::engine::language::macro_expr::unfold_continuations(
                    &raw,
                ));
            }
            let tok = &owned;
            match dir_kind(state.src, tok) {
                Dir::Define => {
                    let em = emitting(&stack);
                    let mut kept = false;
                    if em {
                        match execute_definition(state, tok) {
                            Ok(Some((name, val))) => {
                                if let Some(visitor) = state.file_visitor.as_deref_mut() {
                                    visitor.assigned(&name, tok.span, "Written definition");
                                }
                                state.defines.insert(name, val);
                            }
                            Ok(None) => {}
                            Err(error) => {
                                if let Some(name) = defined_name(tok.text(state.src)) {
                                    state.defines.insert(name, MacroVal::Unresolved);
                                }
                                let expression = define_rhs_expression(tok.text(state.src));
                                note_eval_failure(state, tok.span, error, expression);
                                emit(state, &mut out, &mut traces, tok.clone());
                                kept = true;
                            }
                        }
                    }
                    if !kept {
                        record_source_directive(state, tok.span, em);
                    }
                    i += 1;
                }
                Dir::Ifdef => {
                    let em = emitting(&stack);
                    let cond = if em {
                        selected_condition(state, tok, "ifdef")
                    } else {
                        Some(false)
                    };
                    let Some(cond) = cond else {
                        i += 1;
                        continue;
                    };
                    i += 1;
                    push_if_frame(state, &mut stack, tokens, i, tok.span, "ifdef", cond);
                    record_control_directive(state, tok.span, em, emitting(&stack));
                }
                Dir::Ifndef => {
                    let em = emitting(&stack);
                    let cond = if em {
                        selected_condition(state, tok, "ifndef")
                    } else {
                        Some(false)
                    };
                    let Some(cond) = cond else {
                        i += 1;
                        continue;
                    };
                    i += 1;
                    push_if_frame(state, &mut stack, tokens, i, tok.span, "ifndef", cond);
                    record_control_directive(state, tok.span, em, emitting(&stack));
                }
                Dir::If => {
                    let em = emitting(&stack);
                    let cond = if em {
                        selected_condition(state, tok, "if")
                    } else {
                        Some(false)
                    };
                    if let Some(cond) = cond {
                        i += 1;
                        push_if_frame(state, &mut stack, tokens, i, tok.span, "if", cond);
                        record_control_directive(state, tok.span, em, emitting(&stack));
                    } else {
                        let next = take_if_end(state.src, tokens, i);
                        retain_raw_macro(state, &tokens[i..next], &mut out, &mut traces);
                        i = next;
                    }
                }
                Dir::Elseif => {
                    let boundary = tok.span;
                    let em = emitting(&stack);
                    let outer_emitting = stack
                        .get(..stack.len().saturating_sub(1))
                        .is_some_and(|outer| outer.iter().all(|frame| frame.active));
                    let active = match stack.last_mut() {
                        Some(frame) if frame.forced.is_some() => {
                            frame.arm += 1;
                            Some(outer_emitting && frame.forced == Some(Some(frame.arm)))
                        }
                        Some(frame) if !frame.taken && outer_emitting => {
                            eval_condition(state, tok, "elseif")
                        }
                        _ => Some(false),
                    };
                    let Some(active) = active else {
                        let next = take_if_end(state.src, tokens, i);
                        retain_raw_macro(state, &tokens[i..next], &mut out, &mut traces);
                        if let Some(frame) = stack.pop() {
                            backpatch(
                                state.arena,
                                frame.frame_id,
                                frame.body_start,
                                boundary.start,
                            );
                            state.origin_stack.pop();
                        }
                        i = next;
                        continue;
                    };
                    i += 1;
                    if let Some(frame) = stack.last_mut() {
                        frame.taken = frame.taken || active;
                        open_next_branch(state, frame, tokens, i, boundary, "elseif", active);
                    }
                    record_control_directive(state, boundary, em, emitting(&stack));
                }
                Dir::Else => {
                    if stack.is_empty() {
                        // `Tokenizer.ll` accepts `@#` only at line start. A
                        // mid-line `@#if` is text, so this `@#else` has no if.
                        push_type_error(
                            state,
                            tok.span,
                            "E062",
                            "syntax error, unexpected ELSE, expecting end of file".to_string(),
                        );
                        i += 1;
                        continue;
                    }
                    let boundary = tok.span;
                    let em = emitting(&stack);
                    i += 1;
                    if let Some(frame) = stack.last_mut() {
                        frame.arm += 1;
                        let active = if let Some(forced) = frame.forced {
                            forced == Some(frame.arm)
                        } else {
                            !frame.taken
                        };
                        frame.taken = true;
                        open_next_branch(state, frame, tokens, i, boundary, "else", active);
                    }
                    record_control_directive(state, boundary, em, emitting(&stack));
                }
                Dir::Endif => {
                    let end_span = tok.span;
                    let em = emitting(&stack);
                    i += 1;
                    if let Some(frame) = stack.pop() {
                        if !frame.active && frame.parent_active {
                            push_discarded(state, frame.branch_start, end_span.start);
                        }
                        backpatch(
                            state.arena,
                            frame.frame_id,
                            frame.body_start,
                            end_span.start,
                        );
                        state.origin_stack.pop();
                    }
                    record_source_directive(state, end_span, em);
                }
                Dir::For => {
                    let em = emitting(&stack);
                    let (body, next) = take_for_body(state.src, tokens, i);
                    if em {
                        if !unroll_for(state, tok, body, &tokens[i..next], &mut out, &mut traces) {
                            state.incomplete.get_or_insert(tok.span);
                            // A fatal failure already stopped this root. Do not
                            // copy the loop body back in after that abort.
                            if !state.stopped {
                                for original in &tokens[i..next] {
                                    emit(state, &mut out, &mut traces, original.clone());
                                }
                            }
                        }
                    } else {
                        record_control_directive(state, tok.span, false, false);
                        if next > i + 1 {
                            let endfor = tokens[next - 1].span;
                            record_source_directive(state, endfor, false);
                        }
                    }
                    i = next;
                }
                Dir::Endfor | Dir::Unknown => {
                    let em = emitting(&stack);
                    let mut kept = false;
                    let name = directive_name(tok.text(state.src)).to_ascii_lowercase();
                    if em && matches!(name.as_str(), "error" | "echo" | "echomacrovars" | "line") {
                        match exec_debug_directive(state, tok, &name) {
                            DebugOutcome::Done => {}
                            DebugOutcome::Failed => {
                                if !tok.comment_context {
                                    emit(state, &mut out, &mut traces, tok.clone());
                                    kept = true;
                                }
                            }
                            DebugOutcome::Generated { text, prepaid } => {
                                if !tok.comment_context {
                                    emit_generated(
                                        state,
                                        &mut out,
                                        &mut traces,
                                        tok.span,
                                        text,
                                        prepaid,
                                    );
                                }
                            }
                        }
                    } else if name == "include" && em {
                        state.budget.filename_reads =
                            state.file_visitor.is_some().then(Default::default);
                        let evaluated = eval_include_argument(state, tok);
                        let reads = state.budget.filename_reads.take().unwrap_or_default();
                        match evaluated {
                            Ok(path) => {
                                let certain = state.incomplete.is_none();
                                let has_visitor = state.file_visitor.is_some();
                                let loaded = if let Err(error) = state.budget.spend_work(1) {
                                    note_eval_failure(state, tok.span, error, "");
                                    MacroFileVisit::Aborted
                                } else if state.budget.exec_depth
                                    >= crate::engine::language::macro_expr::EXEC_DEPTH_CAP
                                {
                                    note_eval_failure(
                                        state,
                                        tok.span,
                                        MacroEvalError::Limit("execution depth"),
                                        "",
                                    );
                                    MacroFileVisit::Aborted
                                } else if let Some(visitor) = state.file_visitor.as_deref_mut() {
                                    if let Err(error) =
                                        state.budget.spend_work(state.origin_stack.len().max(1))
                                    {
                                        note_eval_failure(state, tok.span, error, "");
                                        i += 1;
                                        continue;
                                    }
                                    let iterations: Vec<_> = state
                                        .origin_stack
                                        .iter()
                                        .filter_map(|id| {
                                            let frame = &state.arena[*id];
                                            (frame.kind == "for")
                                                .then_some((frame.directive_span, *id))
                                        })
                                        .collect();
                                    state.budget.exec_depth += 1;
                                    let loaded = visitor.visit(
                                        MacroIncludeExecution {
                                            reads,
                                            failure: None,
                                            span: tok.span,
                                            filename: &path,
                                            certain,
                                            iterations: &iterations,
                                            frames: &state.origin_stack,
                                            arena: state.arena,
                                        },
                                        state.defines,
                                        state.budget,
                                    );
                                    state.budget.exec_depth -= 1;
                                    loaded
                                } else {
                                    MacroFileVisit::Missing
                                };
                                if matches!(loaded, MacroFileVisit::Aborted) {
                                    state.incomplete.get_or_insert(tok.span);
                                    state.stopped = true;
                                } else if matches!(loaded, MacroFileVisit::Missing) {
                                    // A missing include is fatal at the macro stage.
                                    // The workspace reports it as E061. Only a visitor
                                    // that refused the file marks this expansion
                                    // incomplete; a later parse with no visitor must
                                    // stay a model-incomplete file.
                                    state.include_seen = true;
                                    state.incomplete.get_or_insert(tok.span);
                                    state.stopped = true;
                                    if !has_visitor {
                                        state.quiet_after.get_or_insert(tok.span.end);
                                    }
                                }
                            }
                            Err(error) => {
                                if let Some(visitor) = state.file_visitor.as_deref_mut() {
                                    let cause = error
                                        .diagnostic()
                                        .map(|(_, message)| message)
                                        .unwrap_or_else(|| {
                                            "The include filename could not be evaluated."
                                                .to_owned()
                                        });
                                    visitor.visit(
                                        MacroIncludeExecution {
                                            reads,
                                            failure: Some(cause),
                                            span: tok.span,
                                            filename: "",
                                            certain: false,
                                            iterations: &[],
                                            frames: &state.origin_stack,
                                            arena: state.arena,
                                        },
                                        state.defines,
                                        state.budget,
                                    );
                                }
                                let suppress = state.include_seen
                                    && matches!(
                                        error,
                                        MacroEvalError::UnknownVariable(_)
                                            | MacroEvalError::UnknownFunction(_)
                                    );
                                if suppress {
                                    state.incomplete.get_or_insert(tok.span);
                                } else {
                                    let expression = define_rhs_expression(tok.text(state.src));
                                    let fatal = error.fatal();
                                    note_eval_failure(state, tok.span, error, expression);
                                    if fatal {
                                        state.stopped = true;
                                    }
                                }
                                if !tok.comment_context {
                                    emit(state, &mut out, &mut traces, tok.clone());
                                    kept = true;
                                }
                            }
                        }
                    } else if directive_name(tok.text(state.src))
                        .eq_ignore_ascii_case("includepath")
                        && em
                    {
                        if let Some(path) = eval_includepath(state, tok) {
                            if let Some(visitor) = state.file_visitor.as_deref_mut() {
                                let outcome = visitor.path(
                                    tok.span,
                                    &path,
                                    state.incomplete.is_none(),
                                    state.budget,
                                );
                                if let Err(error) = outcome {
                                    note_eval_failure(state, tok.span, error, "");
                                } else if matches!(outcome, Ok(false)) {
                                    // IncludePath::interpret throws before any later
                                    // lookup. The missing directory is E304; the
                                    // expansion is not a finished navigation source.
                                    state.incomplete.get_or_insert(tok.span);
                                    state.stopped = true;
                                }
                            }
                        } else {
                            state.incomplete.get_or_insert(tok.span);
                            if !tok.comment_context {
                                emit(state, &mut out, &mut traces, tok.clone());
                                kept = true;
                            }
                        }
                    }
                    if !kept {
                        record_source_directive(state, tok.span, em);
                    }
                    i += 1;
                }
            }
            continue;
        }
        if tok.kind == TokenKind::MacroInterp
            || (tok.kind == TokenKind::String && tok.text(state.src).contains("@{"))
        {
            if emitting(&stack) {
                let record = state.source.is_some();
                let replacements = if tok.kind == TokenKind::String {
                    subst_quoted(state.src, tok, state.defines, state.budget, record)
                } else {
                    subst_interp(state.src, tok, state.defines, state.budget, record)
                        .map_err(|error| (tok.span, error))
                };
                match replacements {
                    Ok(Substitution {
                        tokens,
                        substitutions,
                        origins,
                        mut prepaid,
                    }) => {
                        let macro_active = !state.origin_stack.is_empty() || !origins.is_empty();
                        if let Some(recorder) = state.source.as_deref_mut() {
                            for (span, display) in substitutions {
                                recorder.substitute(span, &display, macro_active);
                            }
                            recorder.copy_range(recorder.cursor, tok.span.end, macro_active);
                        }
                        if let Some(recorder) = state.source.as_deref_mut() {
                            recorder.suppress = true;
                        }
                        let depth = state.origin_stack.len();
                        if let Err(error) = push_substitution_origins(state, &origins) {
                            note_eval_failure(state, tok.span, error, "");
                        }
                        // An empty value still proves that this written
                        // substitution executed. No emitted token can retain
                        // that fact for the shared availability trace.
                        if tokens.is_empty()
                            && !state.stopped
                            && let Some(visitor) = state.file_visitor.as_deref_mut()
                            && let Err(error) = visitor.region(
                                tok.span,
                                true,
                                None,
                                &state.origin_stack,
                                state.arena,
                                state.budget,
                            )
                        {
                            note_eval_failure(state, tok.span, error, "");
                        }
                        for token in tokens {
                            let paid = prepaid.min(token.text(state.src).len());
                            prepaid -= paid;
                            emit_prepaid(state, &mut out, &mut traces, token, paid);
                        }
                        state.origin_stack.truncate(depth);
                        if let Some(recorder) = state.source.as_deref_mut() {
                            recorder.suppress = false;
                        }
                    }
                    Err((span, error)) => {
                        if state.include_seen
                            && matches!(
                                error,
                                MacroEvalError::UnknownVariable(_)
                                    | MacroEvalError::UnknownFunction(_)
                            )
                        {
                            state.incomplete.get_or_insert(span);
                        } else {
                            let expression = interp_expression(state.src, span);
                            let error = error.at_end("END_EVAL");
                            note_eval_failure(state, span, error, &expression);
                        }
                        if !tok.comment_context {
                            emit(state, &mut out, &mut traces, tok.clone());
                        }
                    }
                }
            }
            i += 1;
            continue;
        }
        if emitting(&stack) && !tok.comment_context {
            emit(state, &mut out, &mut traces, tok.clone());
        }
        i += 1;
    }
    while let Some(frame) = stack.pop() {
        if !frame.active && frame.parent_active {
            let end = tokens
                .last()
                .map(|tok| tok.span.end)
                .unwrap_or(frame.branch_start);
            push_discarded(state, frame.branch_start, end);
        }
        state.origin_stack.pop();
    }
    debug_assert_eq!(out.len(), traces.len());
    (out, traces)
}

fn push_discarded(state: &mut ExpandState<'_, '_>, start: u32, end: u32) {
    if !state.stopped
        && end > start
        && let Some(visitor) = state.file_visitor.as_deref_mut()
        && let Err(error) = visitor.region(
            Span { start, end },
            false,
            None,
            &state.origin_stack,
            state.arena,
            state.budget,
        )
    {
        note_eval_failure(state, Span { start, end }, error, "");
        return;
    }
    if end > start {
        state.discarded.push(Span { start, end });
    }
}

fn emit_generated(
    state: &mut ExpandState<'_, '_>,
    out: &mut Vec<Token>,
    traces: &mut Vec<TokenTrace>,
    span: Span,
    text: String,
    prepaid: usize,
) {
    if text.is_empty() {
        return;
    }
    // One exact lexeme. `glue_left` marks it so the model lexer keeps this
    // spacing instead of inventing spaces around `.` and `;`.
    let mut token = Token::with_lexeme(TokenKind::Ident, span, text);
    token.glue_left = true;
    emit_prepaid(state, out, traces, token, prepaid);
}

fn push_substitution_origins(
    state: &mut ExpandState<'_, '_>,
    origins: &SubstitutionOrigins,
) -> Result<(), MacroEvalError> {
    let count = origins
        .iter()
        .map(|(_, origins)| origins.len())
        .sum::<usize>();
    if count == 0 {
        return Ok(());
    }
    state.budget.spend_work(
        count
            .saturating_mul(std::mem::size_of::<FrameRec>())
            .saturating_add(1),
    )?;
    for (span, definitions) in origins {
        for &definition in definitions.iter() {
            let directive_span = state.arena[definition].directive_span;
            let id = state.arena.len();
            state.arena.push(FrameRec {
                kind: "override_definition",
                directive_span,
                body_span: *span,
                variable: None,
                value: None,
            });
            state.origin_stack.push(id);
        }
    }
    Ok(())
}

/// `@{...}` and `@#echo` use pinned `to_string`. Strings are copied raw.
/// `@#echomacrovars` uses [`crate::engine::language::macro_expr::render_macro_val_budget`], which quotes.
fn interpolation_text(
    value: &MacroVal,
    budget: &mut MacroBudget,
) -> Result<String, MacroEvalError> {
    crate::engine::language::macro_expr::render_interpolation_budget(value, budget)
}

fn emit(
    state: &mut ExpandState<'_, '_>,
    out: &mut Vec<Token>,
    traces: &mut Vec<TokenTrace>,
    tok: Token,
) {
    emit_prepaid(state, out, traces, tok, 0);
}

// The output charge belongs to this emission. No parser or replay needs
// a per-token copy of it after the execution budget has been debited.
fn emit_prepaid(
    state: &mut ExpandState<'_, '_>,
    out: &mut Vec<Token>,
    traces: &mut Vec<TokenTrace>,
    tok: Token,
    prepaid: usize,
) {
    if state.stopped && tok.kind != TokenKind::Eof {
        return;
    }
    if tok.kind != TokenKind::Eof {
        let work = state
            .origin_stack
            .len()
            .saturating_add(tok.text(state.src).len())
            .saturating_add(1);
        if let Err(error) = state.budget.spend_work(work) {
            note_eval_failure(state, tok.span, error, "");
            return;
        }
        let bytes = tok.text(state.src).len().saturating_sub(prepaid);
        if let Err(error) = state.budget.spend_output(bytes) {
            note_eval_failure(state, tok.span, error, "");
            return;
        }
    }
    if let Err(error) = record_source_emit(state, &tok) {
        note_eval_failure(state, tok.span, error, "");
        return;
    }
    // Include discovery consumes the text and availability above. Only
    // parsing and expansion reports need a second, traced token stream.
    if state.file_visitor.is_some() {
        return;
    }
    traces.push(TokenTrace {
        frames: if tok.kind == TokenKind::Eof {
            Vec::new()
        } else {
            state.origin_stack.clone()
        },
    });
    out.push(tok);
}

fn record_source_emit(state: &mut ExpandState<'_, '_>, tok: &Token) -> Result<(), MacroEvalError> {
    if !state.stopped
        && tok.kind != TokenKind::Eof
        && let Some(visitor) = state.file_visitor.as_deref_mut()
    {
        visitor.region(
            tok.span,
            true,
            None,
            &state.origin_stack,
            state.arena,
            state.budget,
        )?;
        visitor.emit_text(tok.text(state.src), state.budget)?;
    }
    if state.source.is_none() {
        return Ok(());
    }
    let suppress = state
        .source
        .as_ref()
        .is_some_and(|recorder| recorder.suppress);
    if suppress || tok.kind == TokenKind::Eof {
        return Ok(());
    }
    let written = state
        .src
        .get(tok.span.start as usize..tok.span.end as usize)
        .unwrap_or("");
    let fragments = written
        .matches("\r\n")
        .count()
        .saturating_mul(2)
        .saturating_add(1);
    state
        .budget
        .spend_work(tok.text(state.src).len().saturating_add(fragments))?;
    let macro_active = !state.origin_stack.is_empty();
    let text = tok.text(state.src).to_string();
    let span = tok.span;
    let has_lexeme = tok.lexeme.is_some();
    let recorder = state.source.as_deref_mut().expect("checked above");
    if has_lexeme {
        recorder.substitute(span, &text, macro_active);
    } else {
        recorder.copy_through_token(span, macro_active);
    }
    Ok(())
}

fn record_source_directive(state: &mut ExpandState<'_, '_>, dir: Span, copy_leading_gap: bool) {
    record_directive(state, dir, copy_leading_gap, None);
}

fn record_control_directive(
    state: &mut ExpandState<'_, '_>,
    dir: Span,
    copy_leading_gap: bool,
    active: bool,
) {
    record_directive(state, dir, copy_leading_gap, Some(active));
}

fn record_directive(
    state: &mut ExpandState<'_, '_>,
    dir: Span,
    copy_leading_gap: bool,
    control_active: Option<bool>,
) {
    if !state.stopped
        && let Some(visitor) = state.file_visitor.as_deref_mut()
        && let Err(error) = visitor.region(
            dir,
            copy_leading_gap,
            control_active,
            &state.origin_stack,
            state.arena,
            state.budget,
        )
    {
        note_eval_failure(state, dir, error, "");
        return;
    }
    let macro_active = !state.origin_stack.is_empty();
    if let Some(recorder) = state.source.as_deref_mut() {
        recorder.skip_directive(dir, copy_leading_gap, macro_active);
    }
}

fn emitting(stack: &[IfFrame]) -> bool {
    stack.iter().all(|f| f.active)
}

fn next_body_start(tokens: &[Token], i: usize, fallback: u32) -> u32 {
    tokens.get(i).map(|t| t.span.start).unwrap_or(fallback)
}

fn alloc_frame(
    arena: &mut Vec<FrameRec>,
    kind: &'static str,
    body_start: u32,
    directive_span: Span,
) -> usize {
    let id = arena.len();
    arena.push(FrameRec {
        kind,
        directive_span,
        body_span: Span {
            start: body_start,
            end: body_start,
        },
        variable: None,
        value: None,
    });
    id
}

fn push_if_frame(
    state: &mut ExpandState<'_, '_>,
    stack: &mut Vec<IfFrame>,
    tokens: &[Token],
    next_i: usize,
    dir_span: Span,
    kind: &'static str,
    active: bool,
) {
    let body_start = next_body_start(tokens, next_i, dir_span.end);
    let forced = state.inputs.as_ref().and_then(|inputs| {
        inputs
            .sites
            .get(&dir_span)
            .map(|index| inputs.analysis.overrides[*index].branch_index)
    });
    let frame_id = alloc_frame(
        state.arena,
        if forced.is_some() {
            "override_branch"
        } else {
            kind
        },
        body_start,
        dir_span,
    );
    stack.push(IfFrame {
        parent_active: emitting(stack),
        active,
        taken: active,
        frame_id,
        body_start,
        branch_start: dir_span.end,
        forced,
        arm: 0,
    });
    state.origin_stack.push(frame_id);
}

fn backpatch(arena: &mut [FrameRec], frame_id: usize, body_start: u32, body_end: u32) {
    if let Some(rec) = arena.get_mut(frame_id) {
        rec.body_span = Span {
            start: body_start,
            end: body_end.max(body_start),
        };
    }
}

/// The macro text token owns the line break before the closer. Origins name
/// the written body, so that break is not part of the frame.
fn trimmed_body_span(src: &str, mut span: Span) -> Span {
    while span.end > span.start {
        match src.as_bytes().get((span.end - 1) as usize) {
            Some(b'\n' | b'\r') => span.end -= 1,
            _ => break,
        }
    }
    span
}

fn tokens_body_span(body: &[Token]) -> Span {
    let mut first = None;
    let mut last_end = 0u32;
    for t in body {
        if t.kind == TokenKind::Eof {
            continue;
        }
        if first.is_none() {
            first = Some(t.span.start);
        }
        last_end = t.span.end;
    }
    match first {
        Some(start) => Span {
            start,
            end: last_end,
        },
        None => Span::default(),
    }
}

fn unroll_for(
    state: &mut ExpandState<'_, '_>,
    for_tok: &Token,
    body: &[Token],
    for_range: &[Token],
    out: &mut Vec<Token>,
    traces: &mut Vec<TokenTrace>,
) -> bool {
    let (vars, collection, condition) = match parse_for(for_tok.text(state.src), state.budget) {
        Ok(header) => header,
        Err(error) => {
            note_eval_failure(state, for_tok.span, error, for_tok.text(state.src));
            return false;
        }
    };
    let collection_expr = match for_collection_expression(
        for_tok.text(state.src),
        &collection,
        condition.as_deref(),
        state.budget,
    ) {
        Ok(expression) => expression,
        Err(error) => {
            note_eval_failure(state, for_tok.span, error, for_tok.text(state.src));
            return false;
        }
    };
    let (values, value_origins) = if let Some((input, origins)) = state.next_for_input.take() {
        if let Err(error) = state.budget.spend_work(1) {
            note_eval_failure(state, for_tok.span, error, &collection_expr);
            return false;
        }
        (MacroVal::Array(vec![input]), origins)
    } else {
        match eval_macro_expr(&collection_expr, state.defines, state.budget) {
            Ok(values) => match state.budget.expression_origins() {
                Ok(origins) => (values, origins),
                Err(error) => {
                    note_eval_failure(state, for_tok.span, error, "");
                    return false;
                }
            },
            Err(error) => {
                note_eval_failure(state, for_tok.span, error, &collection_expr);
                return false;
            }
        }
    };
    let items = match values {
        MacroVal::Array(items) if items.len() <= RANGE_CAP => items,
        other => {
            if oversized_collection(&other) {
                note_eval_failure(
                    state,
                    for_tok.span,
                    MacroEvalError::Limit("range size"),
                    &collection_expr,
                );
            } else {
                push_type_error(
                    state,
                    for_tok.span,
                    "E285",
                    "The index must loop through an array".to_string(),
                );
            }
            return false;
        }
    };
    let endfor_span = for_range.last().map(|token| token.span);
    let body_text = match endfor_span {
        Some(closer) => {
            let start = directive_line_extent(state.src, for_tok.span).end;
            let end = directive_line_extent(state.src, closer).start;
            Span {
                start,
                end: end.max(start),
            }
        }
        None => tokens_body_span(body),
    };
    record_control_directive(state, for_tok.span, true, !items.is_empty());
    let body_span = trimmed_body_span(state.src, tokens_body_span(body));
    // A collection or `when` filter that yields no iteration leaves the written
    // body inactive; mark it discarded like an untaken `@#if` branch.
    if items.is_empty() && body_span.end > body_span.start {
        push_discarded(state, body_span.start, body_span.end);
    }
    for value in items {
        if let Err(error) = state.budget.spend_work(1) {
            note_eval_failure(state, for_tok.span, error, "");
            break;
        }
        let member_values: Vec<&MacroVal> = match (&vars[..], &value) {
            ([_], _) => vec![&value],
            (_, MacroVal::Tuple(tuple_items)) if tuple_items.len() == vars.len() => {
                tuple_items.iter().collect()
            }
            (_, MacroVal::Tuple(tuple_items)) => {
                push_type_error(
                    state,
                    for_tok.span,
                    "E284",
                    format!(
                        "Encountered tuple of size {} but only have {} index variables",
                        tuple_items.len(),
                        vars.len()
                    ),
                );
                break;
            }
            _ => Vec::new(),
        };
        let mut members = Vec::with_capacity(member_values.len());
        for (name, member) in vars.iter().zip(member_values) {
            if matches!(state.defines.get(name), Some(MacroVal::Function { .. })) {
                push_type_error(
                    state,
                    for_tok.span,
                    "E285",
                    format!("Variable {name} was previously defined as a function"),
                );
                break;
            }
            match crate::engine::language::macro_expr::clone_macro_val(member, state.budget) {
                Ok(member) => members.push(member),
                Err(error) => {
                    note_eval_failure(state, for_tok.span, error, &collection_expr);
                    break;
                }
            }
        }
        if state.stopped {
            break;
        }
        let shown = match crate::engine::language::macro_expr::render_macro_val_budget(
            &value,
            false,
            state.budget,
        ) {
            Ok(shown) => shown,
            Err(error) => {
                note_eval_failure(state, for_tok.span, error, &collection_expr);
                break;
            }
        };
        let work = vars.iter().fold(vars.len(), |work, name| {
            work.saturating_add(name.len().saturating_mul(3))
        });
        if let Err(error) = state.budget.spend_work(work.max(1)) {
            note_eval_failure(state, for_tok.span, error, "");
            break;
        }
        for (name, member) in vars.iter().zip(members) {
            if let Err(error) = state.budget.bind_origins(name, value_origins.clone()) {
                note_eval_failure(state, for_tok.span, error, "");
                break;
            }
            if let Some(visitor) = state.file_visitor.as_deref_mut() {
                visitor.assigned(name, for_tok.span, "Loop variable");
            }
            state.defines.insert(name.clone(), member);
        }
        if state.stopped {
            break;
        }
        let frame_id = state.arena.len();
        state.arena.push(FrameRec {
            kind: "for",
            directive_span: for_tok.span,
            body_span,
            variable: Some(if vars.len() == 1 {
                vars[0].clone()
            } else {
                format!("({})", vars.join(","))
            }),
            value: Some(shown),
        });
        state.origin_stack.push(frame_id);
        if state.budget.exec_depth >= crate::engine::language::macro_expr::EXEC_DEPTH_CAP {
            state.origin_stack.pop();
            note_eval_failure(
                state,
                for_tok.span,
                MacroEvalError::Limit("execution depth"),
                &collection_expr,
            );
            break;
        }
        if let Some(visitor) = state.file_visitor.as_deref_mut() {
            let outcome = state
                .budget
                .spend_work(state.origin_stack.len().max(1))
                .and_then(|()| {
                    let context: Vec<_> = state
                        .origin_stack
                        .iter()
                        .filter_map(|id| {
                            let frame = &state.arena[*id];
                            (*id != frame_id && frame.kind == "for")
                                .then_some((frame.directive_span, *id))
                        })
                        .collect();
                    let input = crate::engine::language::macro_expr::encode_replay_value(
                        &value,
                        state.budget,
                    )?;
                    visitor.iteration(for_tok.span, frame_id, &context, &input, state.budget)
                });
            if let Err(error) = outcome {
                state.origin_stack.pop();
                note_eval_failure(state, for_tok.span, error, "");
                break;
            }
        }
        if let Some(recorder) = state.source.as_deref_mut() {
            recorder.begin_loop_body(body_text.start);
        }
        state.budget.exec_depth += 1;
        let (expanded, expanded_traces) = expand_seq(state, body);
        state.budget.exec_depth -= 1;
        if !state.stopped
            && let Some(recorder) = state.source.as_deref_mut()
        {
            recorder.finish_loop_body(body_text.end, true);
        }
        // Only token origins or a capture owner can retain this frame suffix.
        // Evaluation, final bindings and work charges are unchanged.
        let discard_frames = expanded.is_empty()
            && expanded_traces.is_empty()
            && state.file_visitor.is_none()
            && state.source.is_none()
            && !state.budget.has_provenance()
            && state.replay_for_origins.is_empty()
            && state.next_for_input.is_none();
        for (tok, trace) in expanded.into_iter().zip(expanded_traces) {
            if tok.kind != TokenKind::Eof {
                out.push(tok);
                traces.push(trace);
            }
        }
        state.origin_stack.pop();
        if discard_frames {
            state.arena.truncate(frame_id);
        }
        if state.stopped {
            break;
        }
    }
    if let Some(closer) = endfor_span {
        record_source_directive(state, closer, false);
    }
    // Dynare defines each index in the shared environment and leaves its
    // final value (including body/nested-loop redefinitions) after the loop.
    // An empty collection never binds the index.
    true
}

fn take_for_body<'a>(src: &str, tokens: &'a [Token], for_idx: usize) -> (&'a [Token], usize) {
    let mut depth = 1usize;
    let mut j = for_idx + 1;
    while j < tokens.len() {
        let t = &tokens[j];
        if t.kind == TokenKind::Eof {
            return (&tokens[for_idx + 1..j], j);
        }
        if t.kind == TokenKind::MacroDir {
            match dir_kind(src, t) {
                Dir::For => depth += 1,
                Dir::Endfor => {
                    depth -= 1;
                    if depth == 0 {
                        return (&tokens[for_idx + 1..j], j + 1);
                    }
                }
                _ => {}
            }
        }
        j += 1;
    }
    (&tokens[for_idx + 1..], tokens.len())
}

fn subst_interp(
    src: &str,
    tok: &Token,
    defines: &mut HashMap<String, MacroVal>,
    budget: &mut MacroBudget,
    record: bool,
) -> Result<Substitution, MacroEvalError> {
    let text = tok.text(src);
    let inner = text
        .strip_prefix("@{")
        .and_then(|s| s.strip_suffix('}'))
        .ok_or(MacroEvalError::Unsupported)?;
    let val = crate::engine::language::macro_expr::eval_macro_expr_interpolation_budget(
        inner, defines, budget,
    )?;
    let repl = interpolation_text(&val, budget)?;
    let origins = budget.expression_origins()?;
    if origins.is_some() {
        budget.spend_work(std::mem::size_of::<(Span, Arc<[usize]>)>())?;
    }
    // The replacement is text. The model lexer reads the whole emitted stream
    // later, so a value may open a comment, close a quote, or join a name.
    // Generated `@#` and `@{` stay characters; that later lexer does not run
    // the macro processor again. Rendering already charged these bytes.
    let prepaid = repl.len();
    let substitutions = if record {
        vec![(tok.span, repl.clone())]
    } else {
        Vec::new()
    };
    let tokens = if repl.is_empty() {
        Vec::new()
    } else {
        let mut token = Token::with_lexeme(TokenKind::Ident, tok.span, repl);
        token.glue_left = true;
        vec![token]
    };
    Ok(Substitution {
        tokens,
        substitutions,
        origins: origins
            .into_iter()
            .map(|origins| (tok.span, origins))
            .collect(),
        prepaid,
    })
}

struct Substitution {
    tokens: Vec<Token>,
    prepaid: usize,
    substitutions: Vec<(Span, String)>,
    origins: SubstitutionOrigins,
}

/// Substitute inside a quoted .mod value. A replacement can close the
/// quote and may contribute more than one emitted token.
fn subst_quoted(
    src: &str,
    tok: &Token,
    defines: &mut HashMap<String, MacroVal>,
    budget: &mut MacroBudget,
    record: bool,
) -> Result<Substitution, (Span, MacroEvalError)> {
    let text = tok.text(src);
    let delimiter = text
        .chars()
        .next()
        .ok_or((tok.span, MacroEvalError::Unsupported))?;
    if text.len() < 2 || !text.ends_with(delimiter) {
        return Err((tok.span, MacroEvalError::Unsupported));
    }
    let mut output = String::new();
    let mut substitutions = Vec::new();
    let mut origins = Vec::new();
    let mut prepaid = 0usize;
    let mut cursor = 0;
    while let Some(relative) = text[cursor..].find("@{") {
        let start = cursor + relative;
        let body = start + 2;
        let mut quoted = false;
        let end = text[body..]
            .char_indices()
            .find_map(|(offset, character)| {
                if character == '"' {
                    quoted = !quoted;
                }
                (character == '}' && !quoted).then_some(body + offset)
            })
            .ok_or((tok.span, MacroEvalError::Unsupported))?;
        let span = Span::new(
            tok.span.start as usize + start,
            tok.span.start as usize + end + 1,
        );
        output.push_str(&text[cursor..start]);
        match crate::engine::language::macro_expr::eval_macro_expr_interpolation_budget(
            &text[body..end],
            defines,
            budget,
        ) {
            Ok(value) => {
                let replacement =
                    interpolation_text(&value, budget).map_err(|error| (span, error))?;
                prepaid = prepaid.saturating_add(replacement.len());
                output.push_str(&replacement);
                if record {
                    substitutions.push((span, replacement));
                }
                if let Some(definitions) =
                    budget.expression_origins().map_err(|error| (span, error))?
                {
                    budget
                        .spend_work(std::mem::size_of::<(Span, Arc<[usize]>)>())
                        .map_err(|error| (span, error))?;
                    origins.push((span, definitions));
                }
            }
            Err(error) => return Err((span, error)),
        }
        cursor = end + 1;
    }
    output.push_str(&text[cursor..]);
    let generated = crate::engine::language::lexer::tokenize(&output);
    let pieces: Vec<_> = generated
        .iter()
        .filter(|piece| piece.kind != TokenKind::Eof)
        .collect();
    let tokens = if pieces.len() == 1 && pieces[0].kind == TokenKind::String {
        vec![Token::with_lexeme(TokenKind::String, tok.span, output)]
    } else {
        pieces
            .iter()
            .map(|piece| Token::with_lexeme(piece.kind, tok.span, piece.text(&output)))
            .collect()
    };
    Ok(Substitution {
        tokens,
        prepaid,
        substitutions,
        origins,
    })
}

/// One `@#for` whose body contains `site`, outermost first.
#[derive(Clone, Debug)]
pub(crate) struct ContainingLoop {
    pub header: Span,
    pub variables: Vec<String>,
    pub body_start: u32,
    pub body_end: u32,
    pub closer: Span,
}

pub(crate) fn loops_containing(
    source: &str,
    site: Span,
    budget: &mut MacroBudget,
) -> Result<Vec<ContainingLoop>, MacroEvalError> {
    budget.spend_work(source.len().max(1))?;
    let tokens = scan_macro_tokens(source);
    let mut open = Vec::new();
    let mut pairs = Vec::new();
    for token in &tokens {
        if token.kind != TokenKind::MacroDir {
            continue;
        }
        match dir_kind(source, token) {
            Dir::For => {
                let (variables, _, _) = parse_for(token.text(source), budget)?;
                open.push((token.span, variables));
            }
            Dir::Endfor => {
                if let Some((header, variables)) = open.pop() {
                    pairs.push(ContainingLoop {
                        header,
                        variables,
                        body_start: directive_line_extent(source, header).end,
                        body_end: directive_line_extent(source, token.span).start,
                        closer: token.span,
                    });
                }
            }
            _ => {}
        }
    }
    let mut found: Vec<_> = pairs
        .into_iter()
        .filter(|pair| pair.header.start <= site.start && pair.closer.end >= site.end)
        .collect();
    found.sort_by_key(|pair| pair.header.start);
    Ok(found)
}

fn execute_replay(state: &mut ExpandState<'_, '_>, token: &Token) {
    let mut directive = token.text(state.src);
    if let Some(id) = directive.strip_prefix(FOR_END_ORIGIN_PREFIX) {
        if let Ok(id) = id.parse::<usize>() {
            state.replay_for_origins.remove(&id);
        }
        return;
    }
    if let Some(packet) = directive.strip_prefix(FOR_INPUT_ORIGIN_PREFIX) {
        let Some((id, encoded)) = packet
            .split_once(':')
            .and_then(|(id, value)| id.parse::<usize>().ok().map(|id| (id, value)))
        else {
            note_eval_failure(
                state,
                token.span,
                MacroEvalError::Limit("source mapping"),
                "",
            );
            return;
        };
        match crate::engine::language::macro_expr::decode_replay_value(encoded, state.budget) {
            Ok(value) => {
                state.next_for_input = Some((value, state.replay_for_origins.get(&id).cloned()))
            }
            Err(error) => note_eval_failure(state, token.span, error, directive),
        }
        return;
    }
    let origin_key = if let Some(packet) = directive.strip_prefix(FOR_ORIGIN_PREFIX) {
        let Some((id, original)) = packet
            .split_once(':')
            .and_then(|(id, original)| id.parse::<usize>().ok().map(|id| (id, original)))
        else {
            note_eval_failure(
                state,
                token.span,
                MacroEvalError::Limit("source mapping"),
                "",
            );
            return;
        };
        directive = original;
        Some(id)
    } else {
        None
    };
    if let Some(encoded) = directive.strip_prefix(FOR_INPUT_PREFIX) {
        match crate::engine::language::macro_expr::decode_replay_value(encoded, state.budget) {
            Ok(value) => state.next_for_input = Some((value, None)),
            Err(error) => note_eval_failure(state, token.span, error, directive),
        }
        return;
    }
    if !directive_prefix(directive).is_empty() {
        note_eval_failure(
            state,
            token.span,
            MacroEvalError::Limit("source context"),
            "",
        );
        return;
    }
    let mut result = match directive_name(directive).to_ascii_lowercase().as_str() {
        "include" => eval_include_argument(state, token).map(|_| ()),
        "for" => parse_for(directive, state.budget).and_then(|(_, collection, condition)| {
            let expression = for_collection_expression(
                directive,
                &collection,
                condition.as_deref(),
                state.budget,
            )?;
            match eval_macro_expr(&expression, state.defines, state.budget)? {
                MacroVal::Array(_) => Ok(()),
                _ => Err(MacroEvalError::Official {
                    code: "E285",
                    message: "The index must loop through an array".to_string(),
                }),
            }
        }),
        _ => Err(MacroEvalError::Limit("source mapping")),
    };
    if result.is_ok()
        && let Some(id) = origin_key
    {
        match state.budget.expression_origins() {
            Ok(Some(origins)) => {
                if let Err(error) = state.budget.spend_work(1) {
                    result = Err(error);
                } else {
                    state.replay_for_origins.insert(id, origins);
                }
            }
            Ok(None) => {}
            Err(error) => result = Err(error),
        }
    }
    if let Err(error) = result {
        note_eval_failure(state, token.span, error, directive);
    }
}

fn for_collection_expression(
    directive: &str,
    collection: &str,
    condition: Option<&str>,
    budget: &mut MacroBudget,
) -> Result<String, MacroEvalError> {
    let Some(condition) = condition else {
        budget.spend_work(collection.len().max(1))?;
        return Ok(collection.to_string());
    };
    let header = strip_kw(directive, "for").ok_or(MacroEvalError::SyntaxUnexpected("FOR"))?;
    let (index, _) =
        split_top_level_keyword(header, "in").ok_or(MacroEvalError::SyntaxUnexpected("IN"))?;
    let index = trim_macro(index);
    let size = index
        .len()
        .saturating_add(collection.len())
        .saturating_add(condition.len())
        .saturating_add(16);
    if size > crate::engine::language::macro_expr::STRING_CAP {
        return Err(MacroEvalError::Limit("string size"));
    }
    budget.spend_work(size)?;
    Ok(format!("[{index} in ({collection}) when ({condition})]"))
}

fn dir_kind(src: &str, tok: &Token) -> Dir {
    match directive_name(tok.text(src)).to_ascii_lowercase().as_str() {
        "define" => Dir::Define,
        "ifdef" => Dir::Ifdef,
        "ifndef" => Dir::Ifndef,
        "if" => Dir::If,
        "elseif" => Dir::Elseif,
        "else" => Dir::Else,
        "endif" => Dir::Endif,
        "for" => Dir::For,
        "endfor" => Dir::Endfor,
        _ => Dir::Unknown,
    }
}

fn eval_defined_condition(state: &mut ExpandState<'_, '_>, tok: &Token, kw: &str) -> Option<bool> {
    let argument = strip_kw(tok.text(state.src), kw)?;
    match crate::engine::language::macro_expr::macro_condition_variable_budget(
        argument,
        state.budget,
    ) {
        Ok(Some(name)) => {
            let defined = variable_defined(state.defines, &name);
            Some(if kw == "ifndef" { !defined } else { defined })
        }
        Ok(None) => {
            push_type_error(
                state,
                tok.span,
                "E283",
                "The condition must be a variable name".to_string(),
            );
            None
        }
        Err(error) => {
            note_eval_failure(state, tok.span, error, argument);
            None
        }
    }
}

fn variable_defined(defines: &HashMap<String, MacroVal>, name: &str) -> bool {
    defines
        .get(name)
        .is_some_and(|value| !matches!(value, MacroVal::Function { .. } | MacroVal::Unresolved))
}

fn open_next_branch(
    state: &mut ExpandState<'_, '_>,
    frame: &mut IfFrame,
    tokens: &[Token],
    next_i: usize,
    boundary: Span,
    kind: &'static str,
    active: bool,
) {
    if !frame.active && frame.parent_active {
        push_discarded(state, frame.branch_start, boundary.start);
    }
    backpatch(
        state.arena,
        frame.frame_id,
        frame.body_start,
        boundary.start,
    );
    frame.active = active;
    let body_start = next_body_start(tokens, next_i, boundary.end);
    let directive = if frame.forced.is_some() {
        state.arena[frame.frame_id].directive_span
    } else {
        boundary
    };
    let frame_id = alloc_frame(
        state.arena,
        if frame.forced.is_some() {
            "override_branch"
        } else {
            kind
        },
        body_start,
        directive,
    );
    frame.frame_id = frame_id;
    frame.body_start = body_start;
    frame.branch_start = boundary.end;
    if let Some(last) = state.origin_stack.last_mut() {
        *last = frame_id;
    } else {
        state.origin_stack.push(frame_id);
    }
}

fn directive_keyword_at(rest: &str) -> Option<&str> {
    [
        "echomacrovars",
        "includepath",
        "include",
        "ifndef",
        "ifdef",
        "elseif",
        "endfor",
        "endif",
        "define",
        "error",
        "echo",
        "else",
        "line",
        "for",
        "if",
    ]
    .into_iter()
    .find_map(|word| {
        rest.get(..word.len())
            .filter(|head| head.eq_ignore_ascii_case(word))
    })
}

fn directive_keyword_offset(text: &str) -> Option<usize> {
    let trimmed = trim_macro_start(text);
    let rest = trimmed.strip_prefix("@#")?;
    let rest = trim_macro_start(rest);
    let base = text.len().saturating_sub(rest.len());
    for (offset, character) in rest.char_indices() {
        if matches!(character, '\r' | '\n') {
            break;
        }
        if directive_keyword_at(&rest[offset..]).is_some() {
            return Some(base + offset);
        }
    }
    None
}

pub(crate) fn directive_name(text: &str) -> &str {
    directive_keyword_offset(text)
        .and_then(|offset| directive_keyword_at(&text[offset..]))
        .unwrap_or("")
}

/// Pinned `<directive>` TEXT before the first recognized command keyword.
pub(crate) fn directive_prefix(text: &str) -> &str {
    directive_keyword_offset(text).map_or("", |offset| directive_prefix_at(text, offset))
}

fn directive_prefix_at(text: &str, offset: usize) -> &str {
    let trimmed = trim_macro_start(text);
    let rest = trim_macro_start(trimmed.strip_prefix("@#").unwrap_or(""));
    let begin = text.len().saturating_sub(rest.len());
    &text[begin..offset]
}

fn eval_include_argument(
    state: &mut ExpandState<'_, '_>,
    tok: &Token,
) -> Result<String, MacroEvalError> {
    let Some(argument) = strip_kw(tok.text(state.src), "include") else {
        return Err(MacroEvalError::SyntaxUnexpected("INCLUDE"));
    };
    let argument = trim_macro(strip_line_comment(argument));
    if argument.is_empty() {
        return Err(MacroEvalError::SyntaxEol);
    }
    match eval_macro_expr(argument, state.defines, state.budget)? {
        MacroVal::Text(path) => Ok(path),
        MacroVal::Bytes(_) => Err(MacroEvalError::Limit("non-UTF-8 byte slice")),
        _ => Err(MacroEvalError::Official {
            code: "E305",
            message: "File name does not evaluate to a string".to_string(),
        }),
    }
}

enum DebugOutcome {
    Done,
    Failed,
    Generated { text: String, prepaid: usize },
}

fn exec_debug_directive(state: &mut ExpandState<'_, '_>, tok: &Token, name: &str) -> DebugOutcome {
    let text = tok.text(state.src);
    let argument = strip_kw(text, name).unwrap_or("");
    let argument = trim_macro(strip_line_comment(argument));
    match name {
        "line" => match line_directive(argument) {
            Ok(()) => {
                // The pin emits one newline per source line the directive occupies.
                let count = 1 + state.src[tok.span.start as usize..tok.span.end as usize]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count();
                DebugOutcome::Generated {
                    text: "\n".repeat(count),
                    prepaid: 0,
                }
            }
            Err(message) => {
                push_type_error(state, tok.span, "E062", message);
                DebugOutcome::Failed
            }
        },
        "error" => {
            if argument.is_empty() {
                push_type_error(
                    state,
                    tok.span,
                    "E064",
                    "Macro-processing error".to_string(),
                );
                return DebugOutcome::Done;
            }
            match eval_macro_expr(argument, state.defines, state.budget) {
                Ok(value) => {
                    let body = match interpolation_text(&value, state.budget) {
                        Ok(body) => body,
                        Err(error) => {
                            note_eval_failure(state, tok.span, error, argument);
                            return DebugOutcome::Failed;
                        }
                    };
                    let message = if body.is_empty() {
                        "Macro-processing error".to_string()
                    } else {
                        format!("Macro-processing error: {body}")
                    };
                    push_type_error(state, tok.span, "E064", message);
                    DebugOutcome::Done
                }
                Err(error) => {
                    note_eval_failure(state, tok.span, error, argument);
                    DebugOutcome::Failed
                }
            }
        }
        "echo" => match eval_macro_expr(argument, state.defines, state.budget) {
            Ok(value) => match interpolation_text(&value, state.budget) {
                Ok(text) => {
                    push_macro_message(state, "echo", text, tok.span);
                    DebugOutcome::Done
                }
                Err(error) => {
                    note_eval_failure(state, tok.span, error, argument);
                    DebugOutcome::Failed
                }
            },
            Err(error) => {
                note_eval_failure(state, tok.span, error, argument);
                DebugOutcome::Failed
            }
        },
        "echomacrovars" => match parse_macrovars_argument(argument) {
            Ok((save, names)) => {
                let line = written_line_number(state.src, tok.span, state.line_segments);
                match format_macrovars(state.defines, &names, line, save, state.budget) {
                    Ok((text, prepaid)) => {
                        if save {
                            DebugOutcome::Generated { text, prepaid }
                        } else {
                            push_macro_message(state, "macrovars", text, tok.span);
                            DebugOutcome::Done
                        }
                    }
                    Err(error) => {
                        note_eval_failure(state, tok.span, error, argument);
                        DebugOutcome::Failed
                    }
                }
            }
            Err(message) => {
                push_type_error(state, tok.span, "E062", message);
                DebugOutcome::Failed
            }
        },
        _ => DebugOutcome::Done,
    }
}

fn line_directive(argument: &str) -> Result<(), String> {
    let mut lexer = ArgLexer::new(argument);
    match lexer.next_token() {
        ArgTok::Quoted => {}
        other => {
            return Err(syntax_expecting(other.name(), "QUOTED_STRING"));
        }
    }
    match lexer.next_token() {
        ArgTok::Number => {}
        other => return Err(syntax_expecting(other.name(), "NUMBER")),
    }
    match lexer.next_token() {
        ArgTok::End => Ok(()),
        other => Err(syntax_expecting(other.name(), "EOL")),
    }
}

fn source_line_number(source: &str, span: Span) -> usize {
    let end = (span.start as usize).min(source.len());
    source[..end].bytes().filter(|byte| *byte == b'\n').count() + 1
}

fn written_line_number(source: &str, span: Span, segments: &[(Span, u32)]) -> usize {
    for (segment, base_line) in segments {
        if span.start >= segment.start && span.start < segment.end {
            let from = segment.start as usize;
            let to = (span.start as usize).min(source.len());
            let extra = source[from..to]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            return *base_line as usize + extra;
        }
    }
    source_line_number(source, span)
}

fn syntax_expecting(found: &str, expected: &str) -> String {
    format!("syntax error, unexpected {found}, expecting {expected}")
}

fn parse_macrovars_argument(argument: &str) -> Result<(bool, Vec<String>), String> {
    let mut lexer = ArgLexer::new(argument);
    let mut save = false;
    let mut names = Vec::new();
    match lexer.next_token() {
        ArgTok::End => return Ok((false, names)),
        ArgTok::LParen => {
            match lexer.next_token() {
                ArgTok::Other("SAVE") => {}
                other => return Err(syntax_expecting(other.name(), "SAVE")),
            }
            match lexer.next_token() {
                ArgTok::RParen => {}
                other => return Err(syntax_expecting(other.name(), "RPAREN")),
            }
            save = true;
        }
        ArgTok::Ident(name) => names.push(name),
        other => return Err(syntax_expecting(other.name(), "EOL")),
    }
    loop {
        match lexer.next_token() {
            ArgTok::End => return Ok((save, names)),
            ArgTok::Ident(name) => names.push(name),
            other => return Err(syntax_expecting(other.name(), "EOL")),
        }
    }
}

enum ArgTok {
    Ident(String),
    Number,
    Quoted,
    LParen,
    RParen,
    End,
    Other(&'static str),
}

impl ArgTok {
    fn name(&self) -> &str {
        match self {
            Self::Ident(_) => "IDENTIFIER",
            Self::Number => "NUMBER",
            Self::Quoted => "QUOTED_STRING",
            Self::LParen => "LPAREN",
            Self::RParen => "RPAREN",
            Self::End => "EOL",
            Self::Other(name) => name,
        }
    }
}

struct ArgLexer<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> ArgLexer<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn next_token(&mut self) -> ArgTok {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() && matches!(bytes[self.pos], b' ' | b'\t') {
            self.pos += 1;
        }
        if self.pos >= bytes.len() {
            return ArgTok::End;
        }
        let rest = &self.src[self.pos..];
        if rest.starts_with("//") {
            return ArgTok::End;
        }
        let ch = rest.chars().next().unwrap();
        for (text, name) in [
            (">=", "GREATER_EQUAL"),
            ("<=", "LESS_EQUAL"),
            ("==", "EQUAL_EQUAL"),
            ("!=", "NOT_EQUAL"),
            ("&&", "AND"),
            ("||", "OR"),
        ] {
            if rest.starts_with(text) {
                self.pos += text.len();
                return ArgTok::Other(name);
            }
        }
        if ch == '(' {
            self.pos += 1;
            return ArgTok::LParen;
        }
        if ch == ')' {
            self.pos += 1;
            return ArgTok::RParen;
        }
        if ch == '"' {
            if let Some(end) = rest[1..].find('"') {
                self.pos += end + 2;
                return ArgTok::Quoted;
            }
            self.pos = self.src.len();
            return ArgTok::Other("TEXT");
        }
        if ch.is_ascii_digit()
            || (ch == '.' && bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit))
        {
            while bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
            if bytes.get(self.pos) == Some(&b'.') {
                self.pos += 1;
                while bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
            }
            if bytes
                .get(self.pos)
                .is_some_and(|byte| matches!(byte, b'e' | b'E' | b'd' | b'D'))
            {
                let mut end = self.pos + 1;
                if bytes
                    .get(end)
                    .is_some_and(|byte| matches!(byte, b'+' | b'-'))
                {
                    end += 1;
                }
                let digits = end;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
                if end > digits {
                    self.pos = end;
                }
            }
            return ArgTok::Number;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = self.pos;
            self.pos += ch.len_utf8();
            while self.pos < bytes.len() {
                let c = self.src[self.pos..].chars().next().unwrap();
                if c.is_ascii_alphanumeric() || c == '_' {
                    self.pos += c.len_utf8();
                } else {
                    break;
                }
            }
            let word = &self.src[start..self.pos];
            if word.eq_ignore_ascii_case("nan") || word.eq_ignore_ascii_case("inf") {
                return ArgTok::Number;
            }
            if let Some(token) = macro_reserved_token(word) {
                return ArgTok::Other(token);
            }
            return ArgTok::Ident(word.to_string());
        }
        self.pos += ch.len_utf8();
        ArgTok::Other(match ch {
            '+' => "PLUS",
            '-' => "MINUS",
            '*' => "TIMES",
            '/' => "DIVIDE",
            '=' => "EQUAL",
            '[' => "LBRACKET",
            ']' => "RBRACKET",
            ',' => "COMMA",
            ':' => "COLON",
            '^' => "POWER",
            '>' => "GREATER",
            '<' => "LESS",
            '!' => "NOT",
            '|' => "UNION",
            '&' => "INTERSECTION",
            _ => "TEXT",
        })
    }
}

fn macro_reserved_token(word: &str) -> Option<&'static str> {
    [
        ("in", "IN"),
        ("for", "FOR"),
        ("when", "WHEN"),
        ("save", "SAVE"),
        ("true", "TRUE"),
        ("false", "FALSE"),
        ("exp", "EXP"),
        ("log", "LOG"),
        ("ln", "LN"),
        ("log10", "LOG10"),
        ("sin", "SIN"),
        ("cos", "COS"),
        ("tan", "TAN"),
        ("asin", "ATAN"),
        ("acos", "ACOS"),
        ("atan", "ATAN"),
        ("sqrt", "SQRT"),
        ("cbrt", "CBRT"),
        ("sign", "SIGN"),
        ("max", "MAX"),
        ("min", "MIN"),
        ("floor", "FLOOR"),
        ("ceil", "CEIL"),
        ("trunc", "TRUNC"),
        ("mod", "MOD"),
        ("sum", "SUM"),
        ("erf", "ERF"),
        ("erfc", "ERFC"),
        ("gamma", "GAMMA"),
        ("lgamma", "LGAMMA"),
        ("round", "ROUND"),
        ("length", "LENGTH"),
        ("normpdf", "NORMPDF"),
        ("normcdf", "NORMCDF"),
        ("isempty", "ISEMPTY"),
        ("isboolean", "ISBOOLEAN"),
        ("isreal", "ISREAL"),
        ("isstring", "ISSTRING"),
        ("istuple", "ISTUPLE"),
        ("isarray", "ISARRAY"),
        ("bool", "BOOL"),
        ("real", "REAL"),
        ("string", "STRING"),
        ("tuple", "TUPLE"),
        ("array", "ARRAY"),
        ("defined", "DEFINED"),
    ]
    .into_iter()
    .find_map(|(name, token)| word.eq_ignore_ascii_case(name).then_some(token))
}

fn format_macrovars(
    defines: &HashMap<String, MacroVal>,
    selected: &[String],
    line: usize,
    save: bool,
    budget: &mut MacroBudget,
) -> Result<(String, usize), MacroEvalError> {
    let mut variables = Vec::new();
    let mut functions = Vec::new();
    for (name, value) in defines {
        match value {
            MacroVal::Function { .. } => functions.push(name.clone()),
            MacroVal::Unresolved => {}
            _ => variables.push(name.clone()),
        }
    }
    let order =
        |left: &String, right: &String| left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase());
    variables.sort_by(order);
    functions.sort_by(order);
    let digits = if line == 0 {
        1
    } else {
        (line.ilog10() as usize) + 1
    };
    let mut lines: Vec<MacrovarLine> = Vec::new();
    let mut prepaid = 0usize;
    let mut total = 0usize;
    if !save && !variables.is_empty() {
        total = total.saturating_add("Macro Variables (at line ".len() + digits + "):\n".len());
    }
    let variable_names: Vec<_> = if selected.is_empty() {
        variables.clone()
    } else {
        selected
            .iter()
            .filter(|name| variables.iter().any(|have| have == *name))
            .cloned()
            .collect()
    };
    for name in variable_names {
        let Some(value) = defines.get(&name) else {
            continue;
        };
        let printed =
            crate::engine::language::macro_expr::render_macro_val_budget(value, save, budget)?;
        prepaid = prepaid.saturating_add(printed.len());
        let wrapper = if save {
            "options_.macrovars_line_".len() + digits + 1 + name.len() + " = ".len() + ";\n".len()
        } else {
            "  ".len() + name.len() + " = ".len() + "\n".len()
        };
        total = total.saturating_add(wrapper).saturating_add(printed.len());
        lines.push(MacrovarLine::Variable { name, printed });
    }
    if !save && !functions.is_empty() {
        total = total.saturating_add("Macro Functions (at line ".len() + digits + "):\n".len());
    }
    let function_names: Vec<_> = if selected.is_empty() {
        functions.clone()
    } else {
        selected
            .iter()
            .filter(|name| functions.iter().any(|have| have == *name))
            .cloned()
            .collect()
    };
    for name in function_names {
        let Some(MacroVal::Function { params, body }) = defines.get(&name) else {
            continue;
        };
        let printed = crate::engine::language::macro_expr::print_expression_budget(body, budget)?;
        let joined = params.len().saturating_sub(1).saturating_mul(2);
        let signature_len =
            name.len() + 1 + params.iter().map(String::len).sum::<usize>() + joined + 1;
        let wrapper = if save {
            "options_.macrovars_line_".len()
                + digits
                + ".function.".len()
                + name.len()
                + " = '".len()
                + signature_len
                + " = ".len()
                + "';\n".len()
        } else {
            "  ".len() + signature_len + " = ".len() + "\n".len()
        };
        total = total.saturating_add(wrapper).saturating_add(printed.len());
        lines.push(MacrovarLine::Function {
            name,
            params: params.clone(),
            printed,
        });
    }
    if total > crate::engine::language::macro_expr::STRING_CAP {
        return Err(MacroEvalError::Limit("string size"));
    }
    let wrappers = total.saturating_sub(prepaid);
    budget.spend_work(total.max(1))?;
    budget.spend_output(wrappers)?;
    let mut text = String::with_capacity(total);
    if !save && !variables.is_empty() {
        text.push_str("Macro Variables (at line ");
        text.push_str(&line.to_string());
        text.push_str("):\n");
    }
    for line_item in &lines {
        match line_item {
            MacrovarLine::Variable { name, printed } => {
                if save {
                    text.push_str("options_.macrovars_line_");
                    text.push_str(&line.to_string());
                    text.push('.');
                    text.push_str(name);
                    text.push_str(" = ");
                    text.push_str(printed);
                    text.push_str(";\n");
                } else {
                    text.push_str("  ");
                    text.push_str(name);
                    text.push_str(" = ");
                    text.push_str(printed);
                    text.push('\n');
                }
            }
            MacrovarLine::Function { .. } => {}
        }
    }
    if !save && !functions.is_empty() {
        text.push_str("Macro Functions (at line ");
        text.push_str(&line.to_string());
        text.push_str("):\n");
    }
    for line_item in &lines {
        let MacrovarLine::Function {
            name,
            params,
            printed,
        } = line_item
        else {
            continue;
        };
        let signature = format!("{name}({})", params.join(", "));
        if save {
            text.push_str("options_.macrovars_line_");
            text.push_str(&line.to_string());
            text.push_str(".function.");
            text.push_str(name);
            text.push_str(" = '");
            text.push_str(&signature);
            text.push_str(" = ");
            text.push_str(printed);
            text.push_str("';\n");
        } else {
            text.push_str("  ");
            text.push_str(&signature);
            text.push_str(" = ");
            text.push_str(printed);
            text.push('\n');
        }
    }
    // Rendering paid for the values and spend_output paid for the rest.
    // A saved assignment passes through emit_generated as well.
    Ok((text, total))
}

enum MacrovarLine {
    Variable {
        name: String,
        printed: String,
    },
    Function {
        name: String,
        params: Vec<String>,
        printed: String,
    },
}

pub(crate) const MESSAGE_CAP: usize = 1_000_000;

fn push_macro_message(
    state: &mut ExpandState<'_, '_>,
    kind: &'static str,
    message: String,
    span: Span,
) {
    if state.quiet_after.is_some_and(|at| span.start >= at) {
        return;
    }
    if state.message_bytes.saturating_add(message.len()) > MESSAGE_CAP {
        note_eval_failure(state, span, MacroEvalError::Limit("message size"), "");
        return;
    }
    if let Some(visitor) = state.file_visitor.as_deref_mut()
        && let Err(error) = visitor.message(kind, &message, span, state.budget)
    {
        note_eval_failure(state, span, error, "");
        return;
    }
    state.message_bytes += message.len();
    state.messages.push(MacroMessage {
        kind,
        message,
        span,
        file: None,
    });
}

fn eval_condition(state: &mut ExpandState<'_, '_>, tok: &Token, kw: &str) -> Option<bool> {
    let arg = strip_kw(tok.text(state.src), kw)?;
    let arg = trim_macro(arg);
    if arg.is_empty() {
        return None;
    }
    match eval_macro_expr(arg, state.defines, state.budget) {
        Ok(value) => match value.condition() {
            Some(condition) => Some(condition),
            None => {
                push_type_error(
                    state,
                    tok.span,
                    "E283",
                    "The condition must evaluate to a boolean or a double".to_string(),
                );
                None
            }
        },
        Err(error) => {
            note_eval_failure(state, tok.span, error, arg);
            None
        }
    }
}

fn eval_includepath(state: &mut ExpandState<'_, '_>, tok: &Token) -> Option<String> {
    let argument = strip_kw(tok.text(state.src), "includepath")?;
    let argument = trim_macro(strip_line_comment(argument));
    match eval_macro_expr(argument, state.defines, state.budget) {
        Ok(MacroVal::Text(path)) => Some(path),
        Ok(MacroVal::Bytes(_)) => {
            note_eval_failure(
                state,
                tok.span,
                MacroEvalError::Limit("non-UTF-8 byte slice"),
                argument,
            );
            None
        }
        Ok(_) => {
            push_type_error(
                state,
                tok.span,
                "E305",
                "File name does not evaluate to a string".to_string(),
            );
            None
        }
        Err(error) => {
            if state.include_seen
                && matches!(
                    error,
                    MacroEvalError::UnknownVariable(_) | MacroEvalError::UnknownFunction(_)
                )
            {
                state.incomplete.get_or_insert(tok.span);
            } else {
                note_eval_failure(state, tok.span, error, argument);
            }
            None
        }
    }
}

fn take_if_end(src: &str, tokens: &[Token], start: usize) -> usize {
    let mut depth = 1usize;
    for (index, token) in tokens.iter().enumerate().skip(start + 1) {
        if token.kind != TokenKind::MacroDir {
            continue;
        }
        match dir_kind(src, token) {
            Dir::If | Dir::Ifdef | Dir::Ifndef => depth += 1,
            Dir::Endif => {
                depth -= 1;
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

fn retain_raw_macro(
    state: &mut ExpandState<'_, '_>,
    tokens: &[Token],
    out: &mut Vec<Token>,
    traces: &mut Vec<TokenTrace>,
) {
    // Condition/definition failures already recorded their reasons. Keep the
    // incomplete flag when a raw block is retained without a new named reason.
    if let Some(first) = tokens.first() {
        state.incomplete.get_or_insert(first.span);
    }
    for token in tokens {
        emit(state, out, traces, token.clone());
    }
}

fn define_rhs_expression(text: &str) -> &str {
    let Some(rest) = strip_kw(text, "define") else {
        return text.trim();
    };
    let rest = rest.trim_start();
    let Some(n) = ident_len(rest) else {
        return rest.trim();
    };
    let rest = rest[n..].trim_start();
    if let Some(after_open) = rest.strip_prefix('(')
        && let Some(close) = after_open.find(')')
    {
        let after = after_open[close + 1..].trim_start();
        return after.strip_prefix('=').map(str::trim).unwrap_or(after);
    }
    rest.strip_prefix('=').map(str::trim).unwrap_or(rest.trim())
}

fn interp_expression(src: &str, span: Span) -> String {
    let text = &src[span.start as usize..span.end as usize];
    text.strip_prefix("@{")
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(text)
        .trim()
        .to_string()
}

fn parse_define_eval(
    text: &str,
    defines: &mut HashMap<String, MacroVal>,
    budget: &mut MacroBudget,
) -> Result<Option<(String, MacroVal)>, MacroEvalError> {
    let Some(rest) = strip_kw(text, "define") else {
        return Ok(None);
    };
    let rest = trim_macro_start(rest);
    let Some(n) = ident_len(rest) else {
        return Ok(None);
    };
    let name = rest[..n].to_string();
    let rest = trim_macro_start(&rest[n..]);
    if let Some(after_open) = rest.strip_prefix('(') {
        if defines
            .get(&name)
            .is_some_and(|value| !matches!(value, MacroVal::Function { .. } | MacroVal::Unresolved))
        {
            return Err(MacroEvalError::Official {
                code: "E285",
                message: format!("Variable {name} was previously defined as a variable"),
            });
        }
        let Some(close) = after_open.find(')') else {
            return Err(MacroEvalError::Unsupported);
        };
        let params = if after_open[..close].trim().is_empty() {
            Vec::new()
        } else {
            let params: Vec<_> = after_open[..close]
                .split(',')
                .map(str::trim)
                .map(str::to_owned)
                .collect();
            if params.iter().any(|param| !is_simple_ident(param)) {
                return Err(MacroEvalError::SyntaxUnexpected("TEXT"));
            }
            params
        };
        let Some(body) = trim_macro_start(&after_open[close + 1..]).strip_prefix('=') else {
            return Err(MacroEvalError::SyntaxUnexpected("EOL"));
        };
        let body = trim_macro(strip_line_comment(body));
        crate::engine::language::macro_expr::check_macro_syntax_budget(body, budget)?;
        budget.spend_work(body.len().max(1))?;
        return Ok(Some((
            name,
            MacroVal::Function {
                params,
                body: body.to_string(),
            },
        )));
    }
    if matches!(defines.get(&name), Some(MacroVal::Function { .. })) {
        return Err(MacroEvalError::Official {
            code: "E285",
            message: format!("Variable {name} was previously defined as a function"),
        });
    }
    let Some(body) = rest.strip_prefix('=') else {
        return Ok(Some((name, MacroVal::Bool(true))));
    };
    let body = trim_macro(strip_line_comment(body));
    Ok(Some((name, eval_macro_expr(body, defines, budget)?)))
}

fn eval_macro_expr(
    source: &str,
    defines: &mut HashMap<String, MacroVal>,
    budget: &mut MacroBudget,
) -> Result<MacroVal, MacroEvalError> {
    crate::engine::language::macro_expr::eval_macro_expr_budget(source, defines, budget)
}

fn split_top_level_keyword<'a>(source: &'a str, word: &str) -> Option<(&'a str, &'a str)> {
    let mut found = None;
    walk_top_level(source, |i, tail| {
        if is_top_level_keyword_at(source, i, tail, word) {
            found = Some((&source[..i], &source[i + word.len()..]));
        }
    });
    found
}

fn is_top_level_keyword_at(source: &str, i: usize, tail: &str, word: &str) -> bool {
    if !tail.starts_with(word) {
        return false;
    }
    let identifier_char = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    // The pin lexes a number followed immediately by `in` as two tokens.
    // A preceding identifier absorbs it (for example `begin` or `x1in`).
    let prefix = &source[..i];
    let numeric = prefix
        .rsplit(|ch: char| !identifier_char(ch) && ch != '.')
        .next()
        .unwrap_or("");
    let after_number = numeric.starts_with(|ch: char| ch.is_ascii_digit() || ch == '.')
        && numeric.replace(['d', 'D'], "e").parse::<f64>().is_ok();
    (!prefix.chars().last().is_some_and(identifier_char) || after_number)
        && tail[word.len()..]
            .chars()
            .next()
            .is_none_or(|ch| !identifier_char(ch))
}

fn walk_top_level(source: &str, mut visit: impl FnMut(usize, &str)) {
    let mut depth = 0usize;
    let mut quote = None;
    for (i, ch) in source.char_indices() {
        if let Some(delim) = quote {
            if ch == delim {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' => quote = Some(ch),
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => visit(i, &source[i..]),
            _ => {}
        }
    }
}

fn strip_line_comment(source: &str) -> &str {
    let mut end = source.len();
    walk_top_level(source, |i, tail| {
        if tail.starts_with("//") && end == source.len() {
            end = i;
        }
    });
    &source[..end]
}

fn parse_for(
    text: &str,
    budget: &mut MacroBudget,
) -> Result<(Vec<String>, String, Option<String>), MacroEvalError> {
    let rest = strip_kw(text, "for").ok_or(MacroEvalError::SyntaxUnexpected("TEXT"))?;
    let vars = crate::engine::language::macro_expr::check_macro_for_header_budget(rest, budget)?;
    let (_, rest) =
        split_top_level_keyword(rest, "in").ok_or(MacroEvalError::SyntaxUnexpected("IN"))?;
    let rest = strip_line_comment(rest);
    let (collection, condition) = match split_top_level_keyword(rest, "when") {
        Some((collection, condition)) => (
            trim_macro(collection),
            Some(trim_macro(condition).to_string()),
        ),
        None => (trim_macro(rest), None),
    };
    if collection.is_empty() || condition.as_ref().is_some_and(String::is_empty) {
        return Err(MacroEvalError::SyntaxEol);
    }
    Ok((vars, collection.to_string(), condition))
}

fn defined_name(text: &str) -> Option<String> {
    let rest = strip_kw(text, "define")?.trim_start();
    let len = ident_len(rest)?;
    Some(rest[..len].to_string())
}

fn strip_kw<'a>(text: &'a str, kw: &str) -> Option<&'a str> {
    let rest = &text[directive_keyword_offset(text)?..];
    rest.get(..kw.len())
        .filter(|head| head.eq_ignore_ascii_case(kw))?;
    rest.get(kw.len()..)
}

fn trim_macro_start(text: &str) -> &str {
    text.trim_start_matches([' ', '\t'])
}

fn trim_macro(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

fn ident_len(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() && first != '_' {
        return None;
    }
    let mut end = first.len_utf8();
    for (i, c) in chars {
        if c.is_ascii_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    Some(end)
}

fn is_simple_ident(s: &str) -> bool {
    ident_len(s).is_some_and(|n| n == s.len())
}

#[cfg(test)]
mod budget_regressions {
    use super::*;

    #[test]
    fn saved_macro_variables_pay_once_for_the_entire_assignment() {
        // The formatter and the token emitter used to charge the MATLAB
        // wrapper twice. Replaying a trace must respect the same boundary.
        for count in [1, 9, 12] {
            let mut source = String::new();
            let mut bytes = 0;
            for i in 0..count {
                source.push_str(&format!("@#define name{i} = {i}\n"));
                bytes += format!("options_.macrovars_line_{}.name{i} = {i};\n", count + 1).len();
            }
            source.push_str("@#echomacrovars(save)\n");
            assert_output_boundary(&source, bytes);
        }
    }

    #[test]
    fn interpolation_pays_for_values_and_written_bytes_exactly_once() {
        // A substitution may emit nothing, share a quoted token with
        // another value or split one written token into several pieces.
        for value in ["", "x", "abc123", "λ", "a'+z+'b"] {
            let prefix = format!("@#define s = \"{value}\"\n");
            for (body, expected) in [
                ("@{s};", format!("{value};")),
                ("'x@{s}_@{s}'", format!("'x{value}_{value}'")),
            ] {
                assert_output_boundary(&format!("{prefix}{body}"), expected.len());
            }
        }
    }

    fn assert_output_boundary(source: &str, bytes: usize) {
        let allowance = |size| {
            let mut budget = MacroBudget::new();
            budget
                .spend_output(budget.remaining_output() - size)
                .unwrap();
            budget
        };
        for limit in [bytes, bytes - 1] {
            let mut budget = allowance(limit);
            let mut capture = None;
            let (_, errors, incomplete, reasons, _) = expand_macros_with_status_configured(
                source,
                &[],
                &[],
                &mut budget,
                None,
                None,
                Some(&mut capture),
            );
            if limit == bytes {
                assert!(errors.is_empty() && incomplete.is_none(), "{reasons:?}");
                assert_eq!(budget.remaining_output(), 0);
                let trace = capture.unwrap();
                assert!(trace.checked_tokens(&mut allowance(bytes - 1)).is_none());
                let mut replay = allowance(bytes);
                assert!(trace.replay(&mut replay).is_some());
                assert_eq!(replay.remaining_output(), 0);
            } else {
                assert!(incomplete.is_some() && capture.is_none());
                assert!(reasons.iter().any(|r| r.limit_name == Some("output size")));
            }
        }
    }

    #[test]
    fn exhausted_work_allowance_only_suggests_an_increase_below_the_maximum() {
        // Guards parser work stops recommending an impossible increase at MAX.
        use crate::engine::macro_work::MacroWorkLimit;
        for ceiling in [MacroWorkLimit::DEFAULT, MacroWorkLimit::MAX] {
            let mut budget =
                MacroBudget::with_limit(MacroWorkLimit::new(ceiling as u64).unwrap(), None);
            budget.spend_work(ceiling).unwrap();
            let model = crate::engine::language::parser::parse_with_budget("var y;", &mut budget);
            let reason = &model.incomplete_reasons[0];
            assert_eq!(reason.limit_ceiling, Some((ceiling, "work units")));
            assert_eq!(
                reason.message.contains("Increase dynare.macroWorkLimit"),
                ceiling < MacroWorkLimit::MAX
            );
            assert_eq!(
                reason.message.contains("cannot be increased"),
                ceiling == MacroWorkLimit::MAX
            );
        }
    }

    #[test]
    fn repeated_scalar_table_reads_complete_with_the_root_budget() {
        // Guards copying all 4,097 stored strings for every scalar read. The
        // table and both loops must fit the existing 1,000,000-unit allowance.
        let numbers = (0..=4096)
            .map(|number| format!("\"{number}\""))
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(
            "@#define numbers = [{numbers}]\n\
             @#for i in 1:128\n\
             var x@{{numbers[i+1]}};\n\
             @#endfor\n\
             model;\n\
             @#for i in 1:128\n\
             x@{{numbers[i+1]}}=0;\n\
             @#endfor\n\
             end;\n"
        );
        let (tokens, errors, incomplete, reasons) =
            expand_macros_with_status_lines_and_evaluations_budget(
                &source,
                crate::engine::language::lexer::tokenize(&source),
                &[],
                &[],
                &mut MacroBudget::with_limit(
                    crate::engine::macro_work::MacroWorkLimit::new(1_000_000).unwrap(),
                    None,
                ),
            );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(incomplete.is_none(), "{reasons:?}");
        let mut expected = String::new();
        for number in 1..=128 {
            expected.push_str(&format!("var x{number};\n"));
        }
        expected.push_str("model;\n");
        for number in 1..=128 {
            expected.push_str(&format!("x{number}=0;\n"));
        }
        expected.push_str("end;\n");
        let actual = tokens
            .iter()
            .map(|token| token.text(&source))
            .collect::<Vec<_>>();
        let expected_tokens = crate::engine::language::lexer::tokenize(&expected);
        let expected = expected_tokens
            .iter()
            .map(|token| token.text(&expected))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    #[test]
    fn plain_preview_respects_capacity_without_sizing_each_raw_token_again() {
        // A buffer near the trace limit may have substantial spare capacity.
        // Plain tokens contain offsets only. Never lose the size bound or
        // inspect every offset again to establish that fact.
        let limit = 4 * 1024 * 1024;
        let slots = limit / size_of::<Token>();
        for count in [slots / 2 + 1, slots, slots + 1] {
            let source = Arc::new(";".repeat(count - 1)); // plus EOF
            let scan = MacroSource::build(source.clone(), &mut MacroBudget::new()).unwrap();
            let raw = scan.raw_tokens(&source);
            let mut capture = None;
            TRACE_TOKENS_SIZED.set(0);
            let (tokens, errors, incomplete, ..) = expand_macros_with_status_configured(
                &source,
                &[],
                &[],
                &mut MacroBudget::new(),
                None,
                Some(&scan),
                Some(&mut capture),
            );
            assert!(errors.is_empty() && incomplete.is_none());
            assert_eq!(tokens.len(), count);
            let fits = raw.capacity() * size_of::<Token>() <= limit;
            assert_eq!(
                capture.is_some(),
                fits,
                "tokens={count} capacity={}",
                raw.capacity()
            );
            if fits {
                assert_eq!(TRACE_TOKENS_SIZED.get(), 0, "{count} offsets");
            }
        }
    }

    #[test]
    fn completed_preview_shares_plain_offsets_and_charges_the_original_work() {
        // A pending expansion used to copy the full written token buffer.
        // A changed parser stream and a macro substitution need independent
        // storage. Replay must still charge the same expansion limits.
        for end in ["\n", "\r\n", "\r"] {
            for (head, shared) in [
                ("", true),
                ("@#define k = 1\nparameters p; p=@{k};\n", false),
                ("verbatim;\n% end; var z;\n", false),
            ] {
                let text = format!("{head}var y;\nmodel; y=y(-1); end;\n").replace('\n', end);
                let scan = MacroSource::build(Arc::new(text), &mut MacroBudget::new()).unwrap();
                let source = scan.normalized.as_str();
                let raw = scan.raw_tokens(source);
                let mut budget = MacroBudget::new();
                let mut capture = None;
                let (parsed, errors, incomplete, _, _) = expand_macros_with_status_configured(
                    source,
                    &[],
                    &[],
                    &mut budget,
                    None,
                    Some(&scan),
                    Some(&mut capture),
                );
                assert!(errors.is_empty() && incomplete.is_none());
                let mut parsed = Arc::unwrap_or_clone(parsed);
                let first = parsed[0].kind;
                parsed[0].kind = TokenKind::Eof;
                let mut replay = MacroBudget::new();
                let (tokens, traces, arena, ..) = capture.unwrap().replay(&mut replay).unwrap();
                assert_eq!(tokens.as_ptr() == raw.as_ptr(), shared, "{source}");
                assert_eq!(tokens[0].kind, first);
                assert_ne!(first, TokenKind::Eof);
                if shared {
                    // A plain preview has no macro stack to store per token.
                    assert!(arena.is_empty());
                    assert_eq!(traces.capacity(), 0, "{source}");
                } else if !arena.is_empty() {
                    assert_eq!(traces.len(), tokens.len());
                }
                assert_eq!(budget.remaining_work(), replay.remaining_work());
                assert_eq!(budget.remaining_output(), replay.remaining_output());
            }
        }
    }

    #[test]
    fn origin_proof_checks_each_piece_once_even_when_it_supplies_many_tokens() {
        // Comparing a whole copied segment once per token made a plain model
        // quadratic. Same-size substitutions still need the generated lexeme.
        for rows in [1, 16, 128] {
            for end in ["\n", "\r\n"] {
                let text = format!("/* 界 */{end}{}", format!("x=x(-1)+1;{end}").repeat(rows));
                ORIGIN_BYTES_CHECKED.set(0);
                let tokens = expand_macros(&text, Vec::new());
                let bytes = ORIGIN_BYTES_CHECKED.get();
                // Tokens that are already complete written slices should
                // not each retain a handle to another copy of the file.
                assert_eq!(
                    tokens.iter().filter(|t| t.emitted.is_some()).count(),
                    0,
                    "duplicate source handles for {rows} plain rows"
                );
                assert!(
                    bytes <= text.len(),
                    "{bytes} compared for {} source bytes",
                    text.len()
                );
                let expected = crate::engine::language::lexer::tokenize(&text);
                assert_eq!(tokens.len(), expected.len());
                for (token, raw) in tokens.iter().zip(&expected) {
                    assert_eq!(
                        (token.kind, token.span, token.text(&text)),
                        (raw.kind, raw.span, raw.text(&text))
                    );
                    assert!(token.lexeme.is_none());
                }
            }
        }
        for replacement in ["beta", "abcd", "z000"] {
            let text = format!("@#define a=\"{replacement}\"\nvar @{{a}};\n");
            let tokens = expand_macros(&text, Vec::new());
            let token = tokens
                .iter()
                .find(|t| t.text(&text) == replacement)
                .unwrap();
            let at = text.find("@{a}").unwrap();
            assert_eq!(token.span, Span::new(at, at + 4));
            assert_eq!(token.lexeme.as_deref(), Some(replacement));
            assert!(token.emitted.as_ref().is_some_and(|e| {
                e.source
                    .origins
                    .iter()
                    .any(|o| o.written == token.span && !o.copied)
            }));
        }
        // Multiline quotes and restored native tokens can acquire a
        // lexeme during parsing. Keep their exact emitted input.
        for raw in [
            "var y (long_name='one\ntwo');",
            "VeRbAtIm;\n% end; var x;\n",
        ] {
            let tokens = expand_macros(raw, Vec::new());
            assert!(
                tokens
                    .iter()
                    .all(|t| t.emitted.as_ref().is_some_and(|e| e.source.text == raw))
            );
        }
    }

    #[test]
    fn loops_without_emitted_text_still_stop_at_the_work_limit() {
        // Guards an empty output prefix allowing substantial nested macro work
        // to run without consuming the root's total-work allowance.
        let source = "@#for i in 1:1000\n\
                      @#for j in 1:1000\n\
                      @#define ignored = i+j\n\
                      @#endfor\n\
                      @#endfor\n\
                      var after;\n";
        let (tokens, errors, incomplete, reasons) =
            expand_macros_with_status_lines_and_evaluations_budget(
                source,
                crate::engine::language::lexer::tokenize(source),
                &[],
                &[],
                &mut MacroBudget::with_limit(
                    crate::engine::macro_work::MacroWorkLimit::new(100_000).unwrap(),
                    None,
                ),
            );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(incomplete.is_some());
        assert!(
            reasons
                .iter()
                .any(|reason| reason.limit_name == Some("iteration work"))
        );
        // Guards an actual work stop omitting the controls needed to retry.
        let reason = reasons
            .iter()
            .find(|reason| reason.limit_name == Some("iteration work"))
            .unwrap();
        assert!(reason.message.contains("dynare.macroWorkLimit"));
        assert!(reason.message.contains("macro_work_limit"));
        assert!(tokens.iter().all(|token| token.kind == TokenKind::Eof));
    }

    #[test]
    fn no_output_iterations_do_not_retain_unused_origin_frames() {
        // Guards temporary frame memory growing with iterations that produce
        // no token origins, while retaining every macro assignment.
        let expand = |count: usize| {
            let source = format!(
                "@#for i in 1:{count}\n@#define i=i+1\n@#define last=i\n@#endfor\nvar x@{{i}} y@{{last}};\n"
            );
            let (tokens, _, arena, errors, _, incomplete, reasons, _, _) =
                expand_macros_traced_full(
                    &source,
                    crate::engine::language::lexer::tokenize(&source),
                    &[],
                );
            assert!(errors.is_empty(), "{errors:?}");
            assert!(incomplete.is_none(), "{reasons:?}");
            let text: Vec<_> = tokens
                .iter()
                .map(|token| token.text(&source).to_string())
                .collect();
            (arena.capacity(), text)
        };
        let (small, small_text) = expand(2);
        let (large, large_text) = expand(10_000);
        assert_eq!(small_text, ["var", "x3", "y3", ";", ""]);
        assert_eq!(large_text, ["var", "x10001", "y10001", ";", ""]);
        assert_eq!(large, small, "unused loop origins must not accumulate");
    }

    #[test]
    fn empty_iterations_keep_earlier_and_later_token_origins() {
        // Guards reused frame IDs removing a live ancestor or an earlier
        // emitted token's origin after an empty nested/conditional body.
        let source = "@#for i in 1:3\n@#for j in 1:2\n@#define ignored=j\n@#endfor\n@#if i != 2\nvar y@{i};\n@#endif\n@#endfor\n";
        let (tokens, traces, arena, errors, _, incomplete, reasons, _, _) =
            expand_macros_traced_full(
                source,
                crate::engine::language::lexer::tokenize(source),
                &[],
            );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(incomplete.is_none(), "{reasons:?}");
        for (name, value) in [("y1", "1"), ("y3", "3")] {
            let (token, trace) = tokens
                .iter()
                .zip(&traces)
                .find(|(token, _)| token.text(source) == name)
                .unwrap();
            assert_eq!(
                token.span,
                Span::new(
                    source.find("y@{i}").unwrap(),
                    source.find("y@{i}").unwrap() + 5
                )
            );
            let frame = trace
                .frames
                .iter()
                .map(|id| &arena[*id])
                .find(|frame| frame.variable.as_deref() == Some("i"))
                .unwrap();
            assert_eq!(frame.value.as_deref(), Some(value));
            assert_eq!(
                &source[frame.directive_span.start as usize..frame.directive_span.end as usize],
                "@#for i in 1:3"
            );
        }
        assert!(!tokens.iter().any(|token| token.text(source) == "y2"));
    }

    #[test]
    fn adjacent_interpolations_stop_on_the_supplied_root_budget() {
        let source = "var @{\"x\"}@{\"x\"}@{\"x\"};\nmodel; xxx=0; end;\n";
        let mut budget = MacroBudget::new();
        budget
            .spend_work(crate::engine::language::macro_expr::MACRO_WORK_CAP - source.len() - 20)
            .unwrap();
        let (_, errors, incomplete, reasons) =
            expand_macros_with_status_lines_and_evaluations_budget(
                source,
                crate::engine::language::lexer::tokenize(source),
                &[],
                &[],
                &mut budget,
            );
        assert!(errors.is_empty());
        assert!(incomplete.is_some());
        assert!(
            reasons
                .iter()
                .any(|reason| reason.code == "I211" && reason.message.contains("iteration work"))
        );
    }
}
