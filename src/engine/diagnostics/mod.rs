//! Thin diagnostics. The pinned official Dynare preprocessor is the ground
//! truth for language refusals and warnings before MATLAB or Octave.

mod calibration;
pub mod check_clash;
pub mod check_context;
pub mod check_d_block;
pub mod check_d_hank;
pub mod check_d_ms;
pub mod check_d_open;
pub mod check_d_pac;
pub mod check_d_shocks;
pub mod check_d_surgery;
pub mod check_e020;
pub mod check_e030;
pub mod check_e060;
pub mod check_estimated_params;
pub mod check_estimation;
pub mod check_mom;
pub mod check_occbin;
pub mod check_parse;
pub mod check_symbol_list;
pub mod check_w010;
pub mod check_w090;
pub mod check_w100;
pub mod check_w110;
pub mod check_w120;
pub mod check_w130;
pub mod check_w160;
pub(crate) mod check_w211;
pub(crate) mod check_writing;
pub(crate) mod check_written_transform;
pub(crate) mod diag_shape;
pub(crate) mod diagnostic_anchors;
pub(crate) mod diagnostic_links;
pub mod e010;
pub mod explain;
pub(crate) mod parse_preflight;
pub(crate) mod usage;

use crate::engine::language::model::Model;
#[cfg(test)]
use crate::engine::language::parser::parse;
use crate::engine::language::span::{LineIndex, Span};
use crate::engine::workspace::Workspace;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use crate::engine::diagnostics::check_writing::{WritingContext, WritingRows};
pub use crate::engine::diagnostics::diagnostic_links::{
    RelatedDiagnostic, RelatedFrame, RelatedOccurrence,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

/// Suggested edit in scalar line and column coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub new_text: String,
}

impl TextEdit {
    /// Diagnostic producers see normalized LF. Keep inserted lines in the
    /// local style, using the preceding break on an unterminated final line.
    /// Explicit edits supplied to apply_fix are always taken literally.
    pub(crate) fn adapt_stored_breaks(&mut self, index: &LineIndex, text: &str) {
        if !self.new_text.contains('\n') || self.new_text.contains('\r') {
            return;
        }
        let Some(end) = index
            .line_start(self.start_line.saturating_add(1))
            .or_else(|| index.line_start(self.start_line))
        else {
            return;
        };
        let before = &text[..end];
        let newline = if before.ends_with("\r\n") {
            "\r\n"
        } else if before.ends_with('\r') {
            "\r"
        } else {
            return;
        };
        self.new_text = self.new_text.replace('\n', newline);
    }

    pub(crate) fn span_in(&self, index: &LineIndex, text: &str) -> Option<Span> {
        if !index.has_line(self.start_line) {
            return None;
        }
        let at = |line, character| {
            index.offset(
                text,
                crate::engine::language::span::Position { line, character },
            )
        };
        let start = at(self.start_line, self.start_char);
        let end = at(self.end_line, self.end_char);
        (start <= end).then_some(Span { start, end })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub span: Span,
    pub severity: Severity,
    pub code: String,
    pub message: String,
    pub fix: Option<TextEdit>,
    /// Independently mapped earlier occurrences; primary wording is unchanged.
    pub related: Vec<RelatedDiagnostic>,
    /// LSP DiagnosticTag values (1 = Unnecessary, 2 = Deprecated).
    pub tags: Vec<i32>,
    /// Heterogeneous count scope supplied by its producer. Macro executions
    /// can share a written span while belonging to different dimensions.
    pub model_dimension: Option<String>,
    /// Producer-selected keyword used only after analysis and safe mapping.
    pub display_keyword: Option<(Span, &'static str)>,
    /// Exact rows and statement executions behind an I208 or I209 note.
    pub writing: Option<WritingContext>,
}

impl Diagnostic {
    pub fn new(
        span: Span,
        severity: Severity,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let code = code.into();
        let tags = if severity == Severity::Warning && matches!(code.as_str(), "W020" | "W022") {
            vec![1]
        } else {
            Vec::new()
        };
        Self {
            span,
            severity,
            code,
            message: message.into(),
            fix: None,
            related: Vec::new(),
            tags,
            model_dimension: None,
            display_keyword: None,
            writing: None,
        }
    }

    pub fn with_related(mut self, related: RelatedDiagnostic) -> Self {
        self.related.push(related);
        self
    }

    pub fn with_model_dimension(mut self, dimension: impl Into<String>) -> Self {
        self.model_dimension = Some(dimension.into());
        self
    }

    pub(crate) fn with_display_keyword(mut self, span: Span, keyword: &'static str) -> Self {
        self.display_keyword = Some((span, keyword));
        self
    }
}

/// Written location of one diagnostic from an include-spliced model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticOrigin {
    pub file: String,
    /// One shared text snapshot per owning file in this analysis.
    pub text: Arc<str>,
    pub span: Span,
}

/// Diagnostics for one root, with written-source locations for presentation.
#[derive(Clone, Debug)]
pub struct DiagnosticSet {
    pub root: String,
    pub diagnostics: Vec<Diagnostic>,
    /// Parallel to `diagnostics`. `None` means the span is already in root text.
    pub origins: Vec<Option<DiagnosticOrigin>>,
}

/// Compose diagnostic families. Families share `Model` and run as peers.
///
/// When `check_parse` is nonempty, later families are skipped (cascade).
/// Thin families for one parsed model. If `check_parse` is nonempty, return
/// those E001 rows only (cascade). Otherwise concatenate equation-count (W013), E020, E030,
/// OccBin, written clash, estimation, shape, W010, E062–E065, W090, W100, W110 (includes W060), W120, W130, symbol lists, D-block.
/// E061 / W061 / W160 and I050 quiet are workspace-only (`check_file`), not here.
pub fn analyze(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = analyze_positions(model);
    crate::engine::diagnostics::diagnostic_anchors::apply(model, &mut diagnostics, |_, _| true);
    crate::engine::diagnostics::check_writing::group_summaries(
        model,
        &mut diagnostics,
        |span, keyword| {
            let safe = model
                .source
                .get(span.start as usize..span.end as usize)
                .is_some_and(|text| text.eq_ignore_ascii_case(keyword));
            Some((String::new(), span, safe))
        },
    );
    diagnostics
}

pub(crate) fn analyze_controlled(
    model: &Model,
    cancelled: &Arc<AtomicBool>,
) -> Result<Vec<Diagnostic>, crate::engine::control::Cancelled> {
    crate::engine::control::run(Some(Arc::clone(cancelled)), || analyze(model))
}

fn dedupe_macro_diagnostics(diagnostics: impl IntoIterator<Item = Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for diagnostic in diagnostics {
        let key = (
            diagnostic.span.start,
            diagnostic.span.end,
            diagnostic.code.clone(),
            diagnostic.message.clone(),
        );
        if seen.insert(key) {
            out.push(diagnostic);
        }
    }
    out
}

/// Keep analysis positions through every selection and suppression decision.
/// Only the completed collection receives display ranges.
fn analyze_positions(model: &Model) -> Vec<Diagnostic> {
    if let Some(analysis) = &model.invocation_analysis {
        return analysis.diagnostics.as_ref().clone();
    }
    if !model.local_diagnostics.is_enabled() || model.analysis_context.is_some() {
        return analyze_positions_impl(model, None);
    }
    // Keep the unprojected result only. Workspace checks, written origins,
    // fixes and revision-bound writing notes still run on each fresh input.
    Arc::unwrap_or_clone(model.local_diagnostics.get_or_compute_if(
        || analyze_positions_impl(model, None),
        small_local_diagnostics,
    ))
}

/// Only equation text, equation operands and unchanged command flags may
/// contribute. A transfer can change the value of a top-level parameter.
fn equation_check(
    model: &Model,
    clean: &std::sync::OnceLock<()>,
    check: impl FnOnce() -> Vec<Diagnostic>,
) -> Vec<Diagnostic> {
    if clean.get().is_some() {
        return Vec::new();
    }
    let rows = check();
    if rows.is_empty()
        && model.local_diagnostics.is_enabled()
        && !crate::engine::control::cancelled()
    {
        let _ = clean.set(());
    }
    rows
}

const MAX_POSITION_BYTES: usize = 64 * 1024;

pub(crate) fn small_local_diagnostics(rows: &Vec<Diagnostic>) -> bool {
    let mut bytes = rows.capacity() * size_of::<Diagnostic>();
    bytes <= MAX_POSITION_BYTES
        && rows.iter().all(|row| {
            if row.fix.is_some() || row.related.capacity() != 0 {
                return false;
            }
            bytes += row.code.capacity()
                + row.message.capacity()
                + row.tags.capacity() * size_of::<i32>()
                + row.model_dimension.as_ref().map_or(0, String::capacity);
            if let Some(writing) = &row.writing {
                let (WritingRows::Equations(ids) | WritingRows::Declarations(ids)) = &writing.rows;
                bytes += writing.root.capacity()
                    + writing.input_revision.capacity()
                    + (ids.capacity() + writing.statement_ids.capacity()) * size_of::<usize>();
            }
            bytes <= MAX_POSITION_BYTES
        })
}

/// Invocation selectors run after Parse and Check, before Transform.
pub(crate) fn before_equation_selection<'a>(
    model: &'a Model,
    usage: &std::cell::OnceCell<usage::Usage<'a>>,
) -> Vec<Diagnostic> {
    analyze_positions_impl(model, Some(usage))
}

#[cfg(test)]
thread_local! {
    pub(crate) static POSITION_ANALYSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn analyze_positions_impl<'a>(
    model: &'a Model,
    shared_usage: Option<&std::cell::OnceCell<usage::Usage<'a>>>,
) -> Vec<Diagnostic> {
    #[cfg(test)]
    POSITION_ANALYSES.update(|n| n + 1);
    let before_selection = shared_usage.is_some();
    // Macro processing runs before the .mod parser. A failed definition may
    // otherwise turn its later interpolation into a spurious equation error.
    if !model.macro_type_errors.is_empty() {
        return dedupe_macro_diagnostics(model.macro_type_errors.iter().map(
            |(span, code, message)| Diagnostic::new(*span, Severity::Error, *code, message.clone()),
        ));
    }
    if !model.incomplete_reasons.is_empty() || model.macro_incomplete_span.is_some() {
        // The remaining source still contains macro syntax, so any ordinary
        // parse/name/count diagnostic could describe a tree Dynare never sees.
        if !model.incomplete_reasons.is_empty() {
            return dedupe_macro_diagnostics(model.incomplete_reasons.iter().map(|reason| {
                Diagnostic::new(
                    reason.span,
                    Severity::Information,
                    reason.code,
                    reason.message.clone(),
                )
            }));
        }
        if let Some(span) = model.macro_incomplete_span {
            return vec![Diagnostic::new(
                span,
                Severity::Information,
                "I211",
                "Macro expansion is incomplete; some model checks were withheld.",
            )];
        }
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let macro_syntax = crate::engine::diagnostics::check_e060::check_e062(model);
    if !macro_syntax.is_empty() {
        return macro_syntax;
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let parse_diags = crate::engine::diagnostics::check_parse::check_parse(model);
    if !parse_diags.is_empty() {
        let earlier =
            crate::engine::diagnostics::check_d_ms::check_parse_before(model, &parse_diags);
        if !earlier.is_empty() {
            return earlier;
        }
        return parse_diags;
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let pac_parse_diags = crate::engine::diagnostics::check_d_pac::check_parse(model);
    if !pac_parse_diags.is_empty() {
        return pac_parse_diags;
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let hank_parse_diags = crate::engine::diagnostics::check_d_hank::check_parse(model);
    if !hank_parse_diags.is_empty() {
        return hank_parse_diags;
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let calibration = calibration::Calibration::new(model);
    let shape_diags = diag_shape::check_shape(model, &calibration);
    let shape_syntax: Vec<Diagnostic> = shape_diags
        .iter()
        .filter(|d| d.code == "E001")
        .cloned()
        .collect();
    if !shape_syntax.is_empty() {
        return shape_syntax;
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let ms_diags = if before_selection {
        check_d_ms::before_equation_selection(model)
    } else {
        check_d_ms::check_d_ms(model)
    };
    let recorded_syntax: Vec<Diagnostic> = ms_diags
        .iter()
        .filter(|d| d.code == "E001")
        .cloned()
        .collect();
    if !recorded_syntax.is_empty() {
        return recorded_syntax;
    }
    if ms_diags.first().is_some_and(|d| {
        matches!(
            d.code.as_str(),
            "E058"
                | "E059"
                | "E111"
                | "E279"
                | "E282"
                | "E294"
                | "E310"
                | "E317"
                | "E378"
                | "E426"
                | "E427"
                | "E428"
                | "E429"
                | "E430"
                | "E463"
        )
    }) {
        return ms_diags;
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let shock_diags = crate::engine::diagnostics::check_d_shocks::check_d_shocks(model);
    let shock_parse_diags: Vec<Diagnostic> = shock_diags
        .iter()
        .filter(|d| d.code != "E420")
        .cloned()
        .collect();
    if !shock_parse_diags.is_empty() {
        return shock_parse_diags;
    }
    let path_parse_incomplete = model.shock_paths.iter().any(|block| !block.completed);
    let mut clashes = Vec::new();
    if !path_parse_incomplete && !before_selection {
        clashes.extend(crate::engine::diagnostics::check_clash::check_clash(model));
        clashes.extend(crate::engine::diagnostics::check_d_pac::check_transform(
            model,
        ));
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    // The accepted-Parse gate already checks these equations in execution
    // order. Keep the independent path for blocked or oversized results.
    let accepted =
        (!path_parse_incomplete).then(|| crate::engine::analysis::named_callbacks::collect(model));
    let equation_parse = accepted
        .as_ref()
        .and_then(|facts| facts.equation_diagnostics.clone())
        .unwrap_or_else(|| check_e020::check_e020(model));
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let declaration_parse = crate::engine::diagnostics::check_e030::check_e030(model);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let occbin_diags = crate::engine::diagnostics::check_occbin::check_occbin(model);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let observed_diags = crate::engine::diagnostics::check_w090::check_w090(model);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let block_diags = crate::engine::diagnostics::check_d_block::check_d_block(model);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let steady_state_diags = crate::engine::diagnostics::check_w130::check_w130(model);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let open_diags = crate::engine::diagnostics::check_d_open::check_d_open(model);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let surgery_parse = crate::engine::diagnostics::check_d_surgery::check_d_surgery(model);
    // Parse-stage ownership lives with the refusal receipt producers. Check
    // and Transform diagnostics cannot terminate the accepted Parse prefix.
    let parse_refused = accepted.is_none_or(|facts| facts.refusal.is_some());
    let mut out = Vec::new();
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    if !before_selection {
        out.extend(crate::engine::diagnostics::e010::check_e010(model));
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_d_hank::check_square(
        model,
    ));
    out.extend(equation_parse);
    out.extend(declaration_parse);
    out.extend(occbin_diags);
    out.extend(clashes.iter().cloned());
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_estimation::check_estimation(model));
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_context::check_context(
        model,
    ));
    out.extend(shape_diags);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let local_usage = std::cell::OnceCell::new();
    let usage = shared_usage.unwrap_or(&local_usage);
    out.extend(check_w010::check_w010_family_with_usage(
        model,
        usage,
        &calibration,
    ));
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_e060::check_e060_family_on_model(model));
    out.extend(observed_diags);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_estimated_params::check_estimated_params(model));
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_w100::check_w100(model));
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_w110::check_w110(model));
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(check_w120::check_family(model, &calibration));
    out.extend(steady_state_diags);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_symbol_list::check_symbol_list(model));
    // Captured replacement uses also retain unknown names that a later
    // declaration hides from the equation pass. Keep its richer message when
    // both passes found the same written E020 range.
    for diag in block_diags {
        if diag.code != "E020"
            || !out
                .iter()
                .any(|existing| existing.code == "E020" && existing.span == diag.span)
        {
            out.push(diag);
        }
    }
    out.extend(shock_diags);
    // Ordinary assignments already own captured epilogue-role refusals.
    // The command reader can see the same use. Keep maximum multiplicity
    // across these readers, including repeated macro copies at one span.
    let mut epilogue_roles = std::collections::HashMap::new();
    for row in out.iter().filter(|row| row.code == "E294") {
        *epilogue_roles
            .entry((row.span, row.message.clone()))
            .or_insert(0usize) += 1;
    }
    for row in open_diags {
        if row.code == "E294"
            && let Some(existing) = epilogue_roles.get_mut(&(row.span, row.message.clone()))
            && *existing > 0
        {
            *existing -= 1;
            continue;
        }
        out.push(row);
    }
    // E271 is already emitted for each repeated option by check_shape. The
    // dotted parse walk uses the first duplicate only to stop a later head
    // type refusal from pre-empting that statement.
    out.extend(ms_diags.into_iter().filter(|row| row.code != "E271"));
    out.extend(surgery_parse);
    // The moment row-scope pass reads the same captured model-expression
    // uses as the generic role/timing passes. Keep one diagnostic per refusal.
    for diag in crate::engine::diagnostics::check_mom::check_mom(model) {
        if !out.iter().any(|existing| {
            existing.code == diag.code
                && existing.span == diag.span
                && existing.message == diag.message
        }) {
            out.push(diag);
        }
    }
    if !parse_refused {
        out.extend(check_d_pac::check_check_with_usage(model, usage));
    }
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    let hank_mcp = crate::engine::diagnostics::check_d_hank::check_mcp(model);
    let hank_parse_stopped = parse_refused || hank_mcp.iter().any(|diag| diag.code == "E479");
    out.extend(hank_mcp);
    if crate::engine::control::cancelled() {
        return Vec::new();
    }
    out.extend(crate::engine::diagnostics::check_d_hank::check_second_dimension(model));
    if !hank_parse_stopped {
        out.extend(crate::engine::diagnostics::check_d_hank::check_check(model));
    }
    // The subsample type gate is in writeOutput, after every parse, check and
    // transform refusal. A prior Error keeps the writer from running.
    if out
        .iter()
        .any(|d| d.severity == Severity::Error && d.code != "E431")
    {
        out.retain(|d| d.code != "E431");
    }
    // These generic parse refusals can enter through later diagnostic passes.
    // Dynare finishes parsing the whole file before checkPass, so any of them
    // stops E420 regardless of its written position.
    if parse_refused {
        out.retain(|d| {
            !matches!(
                d.code.as_str(),
                "E420" | "E021" | "E251" | "E130" | "W022" | "W042" | "W131"
            )
        });
    }
    // A refusal in an earlier statement also stops a later shock_paths
    // checkPass from reporting the circular self reference.
    let earlier_nonclash_errors: Vec<Span> = out
        .iter()
        .filter(|d| {
            d.severity == Severity::Error
                && d.code != "E420"
                && !clashes
                    .iter()
                    .any(|clash| clash.code == d.code && clash.span == d.span)
        })
        .map(|d| d.span)
        .collect();
    out.retain(|d| {
        d.code != "E420"
            || !earlier_nonclash_errors
                .iter()
                .any(|span| span.start < d.span.start)
    });
    // A parse or check Error stops the file before transformPass. Warnings
    // and other transform clashes do not prevent a written clash from firing.
    if out.iter().any(|d| {
        d.severity == Severity::Error
            && !clashes
                .iter()
                .any(|clash| clash.code == d.code && clash.span == d.span)
    }) {
        out.retain(|d| {
            !clashes
                .iter()
                .any(|clash| clash.code == d.code && clash.span == d.span)
        });
    }
    if before_selection {
        return out;
    }
    finish_model_checks(model, out, &clashes, path_parse_incomplete)
}

pub(crate) fn after_equation_selection(model: &Model, mut out: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let path_parse_incomplete = model.shock_paths.iter().any(|block| !block.completed);
    let mut clashes = check_clash::check_clash(model);
    clashes.extend(check_d_pac::check_transform(model));
    out.extend(clashes.iter().cloned());
    out.extend(e010::check_e010(model));
    let mut out = finish_model_checks(model, out, &clashes, path_parse_incomplete);
    if !out.iter().any(|d| d.severity == Severity::Error) {
        check_d_ms::check_subsample_writer(model, &mut out);
    }
    out
}

fn finish_model_checks(
    model: &Model,
    mut out: Vec<Diagnostic>,
    clashes: &[Diagnostic],
    path_parse_incomplete: bool,
) -> Vec<Diagnostic> {
    if !out.iter().any(|d| d.severity == Severity::Error) {
        out.extend(crate::engine::diagnostics::check_d_surgery::check_w212(
            model,
        ));
    }
    if !out.iter().any(|d| d.code == "E001") {
        out.extend(crate::engine::diagnostics::check_writing::writing_summaries(model));
        out.extend(crate::engine::diagnostics::check_w211::exogenous_leads(
            model,
        ));
    }
    // These written-file transform cases run only after every earlier refusal
    // we currently model is quiet. Keep the official transform source order in
    // `check_written_transform` and leave rewritten-only cases to W013/W208.
    let has_earlier_error = out.iter().any(|diag| {
        diag.severity == Severity::Error
            && !clashes
                .iter()
                .any(|clash| clash.code == diag.code && clash.span == diag.span)
    });
    if !has_earlier_error && !path_parse_incomplete {
        let early = crate::engine::diagnostics::check_written_transform::check_early(model);
        // Constant simplification and unused-endogenous checks precede all
        // current written clashes, including PAC target rewrites.
        if !early.is_empty() {
            out.retain(|diag| {
                !clashes
                    .iter()
                    .any(|clash| clash.code == diag.code && clash.span == diag.span)
            });
        }
        let written = if early.is_empty() && !out.iter().any(|d| d.severity == Severity::Error) {
            crate::engine::diagnostics::check_written_transform::check_late(model)
        } else {
            early
        };
        if let Some(first) = written.first() {
            match first.code.as_str() {
                "E186" => out.retain(|d| {
                    d.code != "W013"
                        && !(d.code == "W020" && written.iter().any(|e| e.span == d.span))
                }),
                "E188" => out.retain(|d| d.code != "W013"),
                "E192" => out.retain(|d| d.code != "W208"),
                _ => {}
            }
            out.extend(written);
        }
    }
    out
}

/// One-document workspace check: `analyze()` plus E061 / W061 / W160 and I050 quiet.
///
/// `abs_path` is the workspace key (includes resolve against that file's
/// directory). Falls back to `analyze(&parse(text))` if setup fails.
/// Does not call `check_e060_family` (that would double-emit E062–E065).
pub fn check_file(text: &str, abs_path: &str) -> Vec<Diagnostic> {
    check_file_with_origins(text, abs_path).diagnostics
}

pub fn check_file_with_origins(text: &str, abs_path: &str) -> DiagnosticSet {
    let mut ws = Workspace::new();
    ws.update_document(abs_path, text);
    check_in_workspace_with_origins(&mut ws, abs_path)
}

/// Same families as [`check_file`] on an existing workspace (open overlays),
/// with the written source of each diagnostic retained for presentation.
pub(crate) fn check_in_workspace_with_origins(ws: &mut Workspace, abs_path: &str) -> DiagnosticSet {
    workspace_check(ws, abs_path).set
}

pub(crate) struct WorkspaceCheck {
    pub set: DiagnosticSet,
    pub incomplete_row: Option<usize>,
}

impl WorkspaceCheck {
    fn new(set: DiagnosticSet, incomplete_row: Option<usize>) -> Self {
        Self {
            set,
            incomplete_row,
        }
    }
}

/// Keep the row that stopped the check alongside its diagnostic and origin.
pub(crate) fn workspace_check(ws: &mut Workspace, abs_path: &str) -> WorkspaceCheck {
    try_workspace_check(ws, abs_path).unwrap_or_else(|| {
        let text = ws.get_source(abs_path).unwrap_or("").to_string();
        let model = crate::engine::language::parser::parse_with_budget(
            &text,
            &mut crate::engine::language::macro_expr::MacroBudget::with_limit(
                ws.root_macro_work_limit(abs_path),
                ws.cancellation(),
            ),
        );
        WorkspaceCheck::new(
            DiagnosticSet {
                root: ws.document_key(abs_path),
                diagnostics: analyze(&model),
                origins: Vec::new(),
            },
            None,
        )
    })
}

#[cfg(any(test, feature = "mcp-perf"))]
thread_local! {
    pub(crate) static ORIGIN_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn check_in_workspace_with_origins_controlled(
    ws: &mut Workspace,
    abs_path: &str,
    cancelled: &Arc<AtomicBool>,
) -> Result<DiagnosticSet, crate::engine::control::Cancelled> {
    ws.set_cancellation(Arc::clone(cancelled));
    crate::engine::control::run(Some(Arc::clone(cancelled)), || {
        #[cfg(any(test, feature = "mcp-perf"))]
        ORIGIN_CHECKS.with(|count| count.set(count.get() + 1));
        // No fallback parser should run after a stopped acquisition.
        try_workspace_check(ws, abs_path)
            .map(|check| check.set)
            .unwrap_or_else(|| {
                if crate::engine::control::cancelled() {
                    return DiagnosticSet {
                        root: ws.document_key(abs_path),
                        diagnostics: Vec::new(),
                        origins: Vec::new(),
                    };
                }
                let text = ws.get_source(abs_path).unwrap_or("").to_string();
                let model = crate::engine::language::parser::parse_with_budget(
                    &text,
                    &mut crate::engine::language::macro_expr::MacroBudget::with_limit(
                        ws.root_macro_work_limit(abs_path),
                        Some(Arc::clone(cancelled)),
                    ),
                );
                DiagnosticSet {
                    root: ws.document_key(abs_path),
                    diagnostics: analyze(&model),
                    origins: Vec::new(),
                }
            })
    })
}

fn try_workspace_check(ws: &mut Workspace, abs_path: &str) -> Option<WorkspaceCheck> {
    let revision = ws.input_revision(abs_path)?;
    if let Some((file, span, code, message)) = ws.macro_file_refusal(abs_path) {
        let text: Arc<str> = Arc::from(crate::engine::language::parser::normalize_newlines(
            ws.get_source(&file)?,
        ));
        return Some(WorkspaceCheck::new(
            DiagnosticSet {
                root: ws.document_key(abs_path),
                diagnostics: vec![Diagnostic::new(span, Severity::Error, code, message)],
                origins: vec![Some(DiagnosticOrigin { file, text, span })],
            },
            Some(0),
        ));
    }
    if let Some((site, reason, chain)) = ws.macro_file_limit(abs_path) {
        let text: Arc<str> = Arc::from(crate::engine::language::parser::normalize_newlines(
            ws.get_source(&site.file)?,
        ));
        let mut diagnostic = Diagnostic::new(
            site.span,
            Severity::Information,
            reason.code,
            reason.message,
        );
        for parent in chain {
            diagnostic = diagnostic.with_related(RelatedDiagnostic::written(
                parent.file,
                parent.span,
                "Included from here",
            ));
        }
        let mut diagnostics = vec![diagnostic];
        crate::engine::diagnostics::diagnostic_links::map_related(
            ws,
            abs_path,
            &mut diagnostics,
            &mut HashMap::new(),
        );
        return Some(WorkspaceCheck::new(
            DiagnosticSet {
                root: ws.document_key(abs_path),
                diagnostics,
                origins: vec![Some(DiagnosticOrigin {
                    file: site.file,
                    text,
                    span: site.span,
                })],
            },
            Some(0),
        ));
    }
    let model = ws.effective_model_snapshot(abs_path)?;
    let mut diags = analyze_positions(&model);
    let records = ws.include_records(abs_path).cloned().unwrap_or_default();
    // Missing includes own the status even when splicing removed the directive
    // and a later name looked undefined. Fall through so E061 is emitted.
    if model.macro_incomplete() && records.unresolved.is_empty() {
        // An unevaluated macro can change declarations, command options, and
        // which includes exist. Keep only the macro result already established
        // by analyze; file and companion checks would use an unfinished tree.
        // `@#includepath` that is not a directory is E304 and stops before the
        // next include, the same way `IncludePath::interpret` does.
        let include_dirs =
            crate::engine::diagnostics::check_d_open::check_workspace_d_open(ws, &model, abs_path);
        let incomplete_row = if include_dirs.iter().any(|diag| diag.code == "E304") {
            diags.retain(|diag| diag.code != "I211");
            let row = diags.len();
            diags.extend(include_dirs.into_iter().filter(|diag| diag.code == "E304"));
            Some(row)
        } else {
            (!diags.is_empty()).then_some(0)
        };
        let mut source_texts = HashMap::new();
        let origins = diags
            .iter()
            .map(|diag| diagnostic_origin(ws, abs_path, diag, &mut source_texts))
            .collect();
        return Some(WorkspaceCheck::new(
            DiagnosticSet {
                root: ws.document_key(abs_path),
                diagnostics: diags,
                origins,
            },
            incomplete_row,
        ));
    }
    diags.extend(
        crate::engine::diagnostics::check_d_open::check_workspace_d_open(ws, &model, abs_path),
    );
    // Missing includes are workspace records. The spliced model no
    // longer contains the directive, so `model_structure_incomplete` cannot see them.
    let expansion_blocked = !records.unresolved.is_empty();
    if expansion_blocked {
        let no_model = model.model_block.is_none() && model.heterogeneous_models.is_empty();
        let unresolved = !records.unresolved.is_empty();
        diags.retain(|d| {
            !(no_model && matches!(d.code.as_str(), "E021" | "W022"))
                && d.code != "W060"
                && d.code != "W208"
                && d.code != "W211"
                // A missing include may define the name; do not invent E063 from it.
                && !(unresolved && d.code == "E063")
                && !(unresolved && d.code == "I211")
                && !matches!(d.code.as_str(), "E186" | "E188" | "E189" | "E190" | "E192")
                && !crate::engine::diagnostics::check_writing::is_writing_code(&d.code)
        });
    } else if !records.resolved.is_empty() {
        diags.retain_mut(|d| {
            if d.code != "W060" {
                return true;
            }
            if let Some(span) = ws.map_effective_span_to_root(abs_path, d.span) {
                d.span = span;
                true
            } else {
                false
            }
        });
    }
    let mut extra = Vec::new();
    if !ws.is_virtual_root(abs_path) {
        extra.extend(crate::engine::diagnostics::check_e060::check_e061(&records));
    }
    extra.extend(crate::engine::diagnostics::check_e060::check_w061(
        ws, abs_path,
    ));
    let companions = ws
        .companion_records(abs_path)
        .map(|r| r.to_vec())
        .unwrap_or_default();
    extra.extend(crate::engine::diagnostics::check_w160::check_w160(
        &companions,
    ));
    diags.extend(extra);
    crate::engine::diagnostics::check_w160::quiet_i050(&mut diags, &companions);
    crate::engine::diagnostics::diagnostic_anchors::apply(&model, &mut diags, |span, keyword| {
        safely_mapped_keyword(ws, abs_path, span, keyword)
    });
    crate::engine::diagnostics::check_writing::group_summaries(
        &model,
        &mut diags,
        |span, keyword| {
            let (file, written) = ws.map_effective_origin(abs_path, span)?;
            Some((
                file,
                written,
                safely_mapped_keyword(ws, abs_path, span, keyword),
            ))
        },
    );
    let root = ws.document_key(abs_path);
    for context in diags
        .iter_mut()
        .filter_map(|diagnostic| diagnostic.writing.as_mut())
    {
        context.root = root.clone();
        context.input_revision = revision.clone();
    }
    let mut source_texts: HashMap<String, Arc<str>> = HashMap::new();
    crate::engine::diagnostics::diagnostic_links::map_related(
        ws,
        abs_path,
        &mut diags,
        &mut source_texts,
    );
    let mut incomplete_row = None;
    let mut missing_includes = records.unresolved.iter();
    let origins: Vec<Option<DiagnosticOrigin>> = diags
        .iter()
        .enumerate()
        .map(|(index, diag)| {
            if diag.code == "E061" {
                // E061 uses the root anchor for direct diagnostic consumers.
                // The same include record also owns its exact written directive.
                let miss = missing_includes.next()?;
                incomplete_row.get_or_insert(index);
                let file = miss.site.file.clone();
                let text = diagnostic_source(ws, &file, &mut source_texts)?;
                return Some(DiagnosticOrigin {
                    file,
                    text,
                    span: miss.site.span,
                });
            }
            diagnostic_origin(ws, abs_path, diag, &mut source_texts)
        })
        .collect();
    // Preserve check_file's written coordinates for writing notes. Their file
    // and source snapshot are now per diagnostic in the ordinary origins list.
    for (diagnostic, origin) in diags.iter_mut().zip(&origins) {
        if crate::engine::diagnostics::check_writing::is_writing_code(&diagnostic.code)
            && let Some(origin) = origin
        {
            diagnostic.span = origin.span;
        }
    }
    let spliced = !records.resolved.is_empty();
    let effective = std::cell::OnceCell::new();
    let mut written = HashMap::new();
    for (diag, origin) in diags.iter_mut().zip(&origins) {
        let Some(fix) = &diag.fix else { continue };
        if !spliced && !fix.new_text.contains('\n') {
            continue;
        }
        let Some(owner) = origin else {
            if spliced {
                diag.fix = None;
            }
            continue;
        };
        let owner_index = written
            .entry(owner.file.as_str())
            .or_insert_with(|| ws.written_index(&owner.file, &owner.text));
        if spliced {
            diag.fix = remap_stored_fix(
                ws,
                abs_path,
                &model.source,
                effective.get_or_init(|| model.line_index()),
                fix,
                owner,
                owner_index,
            );
        }
        if let Some(fix) = &mut diag.fix {
            fix.adapt_stored_breaks(owner_index, &owner.text);
        }
    }
    Some(WorkspaceCheck::new(
        DiagnosticSet {
            root,
            diagnostics: diags,
            origins,
        },
        incomplete_row,
    ))
}

/// A display keyword must be continuous and have the same spelling in its
/// written file. Otherwise the existing diagnostic range remains in force.
fn safely_mapped_keyword(ws: &mut Workspace, root: &str, span: Span, keyword: &str) -> bool {
    let Some((file, mapped)) = ws.map_effective_origin(root, span) else {
        return false;
    };
    let tail = Span {
        start: span.end - 1,
        end: span.end,
    };
    let continuous = ws
        .map_effective_origin(root, tail)
        .is_some_and(|(tail_file, tail_span)| file == tail_file && mapped.end == tail_span.end);
    continuous
        && ws
            .get_source(&file)
            .and_then(|text| text.get(mapped.start as usize..mapped.end as usize))
            .is_some_and(|text| text.eq_ignore_ascii_case(keyword))
}

/// These workspace checks already use root-file coordinates.
pub(crate) fn is_root_text_code(code: &str) -> bool {
    matches!(code, "W060" | "W061" | "W160" | "E061")
}

fn diagnostic_origin(
    ws: &mut Workspace,
    root: &str,
    diag: &Diagnostic,
    source_texts: &mut HashMap<String, Arc<str>>,
) -> Option<DiagnosticOrigin> {
    if is_root_text_code(&diag.code) {
        return None;
    }
    let (file, mut span) = ws.map_effective_origin(root, diag.span)?;
    let text = diagnostic_source(ws, &file, source_texts)?;
    // An anchor spanning two splice segments has no continuous source range.
    // Keep the first source character so the diagnostic still points at its cause.
    if diag.span.end > diag.span.start.saturating_add(1) {
        let tail = Span {
            start: diag.span.end - 1,
            end: diag.span.end,
        };
        let contiguous =
            ws.map_effective_origin(root, tail)
                .is_some_and(|(tail_file, tail_span)| {
                    tail_file == file
                        && tail_span.start == span.start + (diag.span.end - diag.span.start - 1)
                });
        if !contiguous {
            let size = text
                .get(span.start as usize..)
                .and_then(|remaining| remaining.chars().next())
                .map(|ch| ch.len_utf8() as u32)
                .unwrap_or(0);
            span.end = span.start.saturating_add(size);
        }
    }
    Some(DiagnosticOrigin { file, text, span })
}

fn diagnostic_source(
    ws: &mut Workspace,
    file: &str,
    source_texts: &mut HashMap<String, Arc<str>>,
) -> Option<Arc<str>> {
    if let Some(cached) = source_texts.get(file) {
        return Some(Arc::clone(cached));
    }
    let snapshot: Arc<str> = Arc::from(ws.get_source(file)?);
    source_texts.insert(file.to_owned(), Arc::clone(&snapshot));
    Some(snapshot)
}

/// Stored fixes use scalar line/column positions in the effective file. Keep
/// one only when both ends are a contiguous range in the diagnostic's source.
fn remap_stored_fix(
    ws: &mut Workspace,
    root: &str,
    effective: &str,
    effective_index: &LineIndex,
    fix: &TextEdit,
    owner: &DiagnosticOrigin,
    owner_index: &LineIndex,
) -> Option<TextEdit> {
    let Span { start, end } = fix.span_in(effective_index, effective)?;
    let mapped = ws.map_effective_origin(root, Span { start, end: start });
    let (start_file, start_span) = match mapped {
        Some((file, span)) if file == owner.file => (file, span),
        _ if start == end && start > 0 => {
            // An insertion at an include's written EOF is also the following
            // splice segment's start. The preceding byte proves the left owner.
            let (file, tail) = ws.map_effective_origin(
                root,
                Span {
                    start: start - 1,
                    end: start,
                },
            )?;
            if file != owner.file {
                return None;
            }
            (
                file,
                Span {
                    start: tail.end,
                    end: tail.end,
                },
            )
        }
        _ => return None,
    };
    debug_assert_eq!(start_file, owner.file);
    let end_pos = if end == start {
        start_span.start
    } else {
        let (last_file, last_span) = ws.map_effective_origin(
            root,
            Span {
                start: end - 1,
                end,
            },
        )?;
        if last_file != owner.file || last_span.start != start_span.start + end - start - 1 {
            return None;
        }
        last_span.end
    };
    if end_pos as usize > owner.text.len() {
        return None;
    }
    let mapped_start = owner_index.position(&owner.text, start_span.start);
    let mapped_end = owner_index.position(&owner.text, end_pos);
    Some(TextEdit {
        start_line: mapped_start.line,
        start_char: mapped_start.character,
        end_line: mapped_end.line,
        end_char: mapped_end.character,
        new_text: fix.new_text.clone(),
    })
}

#[cfg(test)]
mod request_cancellation_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn aborted_checks_and_public_model_clones_do_not_inherit_an_overlay_result() {
        // A half check must never become the next edit's diagnostics. A
        // caller can also directly mutate the public fields of an owned model.
        let root = "check.mod";
        let source = "var y; varexo e; model; y=e; end; stoch_simul(irf=1);";
        let expected = analyze(&parse(source));
        assert!(expected.iter().any(|d| d.code == "W060"));
        for polls in [2, 4, 8, 16] {
            let mut ws = Workspace::new();
            ws.update_document(root, source);
            let model = ws.get_model(root).unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            crate::engine::control::cancel_after(&flag, polls);
            assert_eq!(
                analyze_controlled(model, &flag),
                Err(crate::engine::control::Cancelled)
            );
            POSITION_ANALYSES.set(0);
            assert_eq!(analyze(model), expected);
            assert_eq!(POSITION_ANALYSES.get(), 1);
            assert_eq!(analyze(model), expected);
            assert_eq!(POSITION_ANALYSES.get(), 1);
            let mut owned = model.clone();
            owned.stoch_simul_requests.clear();
            assert!(!analyze(&owned).iter().any(|d| d.code == "W060"));
        }
    }

    #[test]
    fn large_overlay_results_are_returned_without_keeping_an_extra_copy() {
        // Never truncate diagnostic output to fit the reuse budget.
        for count in [300, 512] {
            let mut ws = Workspace::new();
            let equations = (0..count)
                .map(|i| format!("y=missing{i};\n"))
                .collect::<String>();
            let source = format!("var y; model;\n{equations}end;");
            ws.update_document("large.mod", &source);
            let model = ws.get_model("large.mod").unwrap();
            let expected = analyze(&parse(&source));
            assert!(std::mem::size_of_val(expected.as_slice()) > 64 * 1024);
            POSITION_ANALYSES.set(0);
            for n in 1..=2 {
                assert_eq!(analyze(model), expected);
                assert_eq!(POSITION_ANALYSES.get(), n);
            }
        }
    }

    #[test]
    fn one_parameter_view_drives_usage_and_timing_after_type_changes() {
        use crate::engine::language::model::PARAMETER_VIEWS;

        // Rebuilding the final parameter list in each warning rescans the
        // type events. The warnings must agree even when declarations swap.
        for head in [
            "var y p; parameters q unused;",
            "var y q; parameters p unused; change_type(parameters) q; change_type(var) p;",
        ] {
            let text = format!("{head} model; y=q(-1)+p(-1); p=y; end; steady;");
            let mut ws = Workspace::new();
            ws.update_document("type.mod", text.clone());
            for model in [&parse(&text), ws.get_model("type.mod").unwrap()] {
                let request = calibration::Calibration::new(model);
                PARAMETER_VIEWS.set(0);
                let mut diagnostics = check_w010::check_w010_family_with_usage(
                    model,
                    &std::cell::OnceCell::new(),
                    &request,
                );
                diagnostics.extend(check_w120::check_family(model, &request));
                for (code, expected) in [("W010", "q"), ("W022", "unused"), ("W121", "q(-1)")] {
                    let ranges: Vec<_> = diagnostics
                        .iter()
                        .filter(|d| d.code == code)
                        .map(|d| &text[d.span.start as usize..d.span.end as usize])
                        .collect();
                    assert!(ranges.contains(&expected), "{text} {code} {ranges:?}");
                    assert!(
                        !ranges.iter().any(|s| s.starts_with('p')),
                        "{text} {code} {ranges:?}"
                    );
                }
                assert_eq!(PARAMETER_VIEWS.get(), 1);
            }
        }
    }

    #[test]
    fn calibration_visibility_starts_at_the_first_possible_warning() {
        use super::calibration::VISIBILITY_ROWS;

        // Checking a long clean prefix must not allocate an entry for every
        // name. A good value after a bad one can still hide it before a run.
        for n in [1, 17, 257] {
            let prefix = "p=1;".repeat(n);
            for (value, expected) in [
                ("2", None),
                ("missing", Some("W011")),
                ("-iNF", Some("W122")),
                ("NaN", Some("W122")),
            ] {
                for (tail, visible) in [("", true), ("p=3;", false), ("steady; p=3;", true)] {
                    let source = format!(
                        "var y; parameters p; {prefix} p={value}; {tail} model; y=p; end; steady;"
                    );
                    let model = parse(&source);
                    VISIBILITY_ROWS.set(0);
                    let mut rows = check_w010::check_w011(&model);
                    rows.extend(check_w120::check_w122(&model));
                    let codes: Vec<_> = rows.iter().map(|row| row.code.as_str()).collect();
                    assert_eq!(codes, expected.filter(|_| visible).as_slice(), "{source}");
                    assert!(
                        VISIBILITY_ROWS.get() <= 2,
                        "{} visibility rows for {source}",
                        VISIBILITY_ROWS.get()
                    );
                }
            }
        }
    }

    #[test]
    fn calibration_edits_retain_only_matching_commands_and_clean_parameter_timing() {
        use super::calibration::COMMAND_WALKS;
        use super::check_w120::PARAMETER_TIMING_WALKS;

        // Digits cannot change command positions or parameter timing.
        // A renamed command or a lagged parameter must remain visible.
        for nl in ["\n", "\r", "\r\n"] {
            let mut ws = Workspace::new();
            for (digit, rhs, run, walks) in [
                (1, "p", "stoch_simul", (1, 1)),
                (2, "p", "stoch_simul", (0, 0)),
                (2, "p", "steady", (1, 1)),
                (3, "p", "steady", (0, 0)),
                (3, "p(-1)", "steady", (1, 1)),
                (4, "p(-1)", "steady", (0, 1)),
                (4, "p", "Stoch_SIMUL", (1, 1)),
            ] {
                let text = format!(
                    "parameters p; p={digit};{nl}var y; model; y={rhs}*y(-1); end;{nl}{run};"
                );
                let expected = analyze(&parse(&text));
                ws.update_document("run.mod", text.clone());
                COMMAND_WALKS.set(0);
                PARAMETER_TIMING_WALKS.set(0);
                let actual = analyze(ws.get_effective_model("run.mod").unwrap());
                assert_eq!(actual, expected, "{text:?}");
                assert_eq!(
                    actual.iter().any(|d| d.code == "W120"),
                    run != "steady",
                    "{text:?}"
                );
                assert_eq!(
                    actual.iter().any(|d| d.code == "W121"),
                    rhs != "p",
                    "{text:?}"
                );
                assert_eq!(
                    (COMMAND_WALKS.get(), PARAMETER_TIMING_WALKS.get()),
                    walks,
                    "{text:?}"
                );
            }
        }
    }

    #[test]
    fn calibration_retries_use_complete_current_command_and_timing_facts() {
        use crate::engine::control::within_checks;

        // Neither a scan cancelled before the last hit nor an editable
        // copy can authorize reuse on the next independent request.
        let text = format!(
            "parameters p; p=1; var y; model;\n{}y=p(-1); end; stoch_simul; other_simul;",
            "y=p;\n".repeat(512)
        );
        for polls in [1, 3, 9] {
            let mut ws = Workspace::new();
            ws.update_document("run.mod", text.clone());
            let model = ws.get_model("run.mod").unwrap();
            assert!(within_checks(polls, || check_w120::check_w120(model)).is_err());
            assert!(within_checks(polls, || check_w120::check_w121(model)).is_err());
            assert!(
                check_w120::check_w120(model)
                    .iter()
                    .any(|d| d.code == "W120")
            );
            assert!(
                check_w120::check_w121(model)
                    .iter()
                    .any(|d| d.code == "W121")
            );
            let mut editable = model.clone();
            editable.source = text.replace("stoch_simul; other_simul", "other_simul; stoch_simul");
            let rows = check_w120::check_w120(&editable);
            assert_eq!(
                rows[0].span.start as usize,
                text.find("other_simul").unwrap()
            );
        }

        // Large run lists must be complete but die with the request.
        for n in [1023, 1024, 1025] {
            let mut ws = Workspace::new();
            ws.update_document("run.mod", format!("{}estimation;", "steady;".repeat(n - 1)));
            let model = ws.get_model("run.mod").unwrap();
            calibration::COMMAND_WALKS.set(0);
            for _ in 0..2 {
                assert!(
                    check_w120::check_w120(model)
                        .iter()
                        .any(|d| d.code == "W120")
                );
            }
            assert_eq!(
                calibration::COMMAND_WALKS.get(),
                if n > 1024 { 2 } else { 1 }
            );
        }
    }

    #[test]
    fn cancelled_equation_checks_cannot_authorize_an_empty_retry() {
        use crate::engine::control::within_checks;

        // Both walks return empty on cancellation, even after a hit.
        // An independent retry still has to diagnose the original input.
        let text = format!("var y; model(linear);\n{}end;", "y=log(y);\n".repeat(40));
        for polls in [1, 3, 9, 31] {
            let mut ws = Workspace::new();
            ws.update_document("check.mod", text.clone());
            let model = ws.get_model("check.mod").unwrap();
            assert!(
                within_checks(polls, || diag_shape::check_shape(
                    model,
                    &calibration::Calibration::new(model)
                ))
                .is_err()
            );
            assert!(within_checks(polls, || check_w130::check_w130(model)).is_err());
            let rows = analyze(model);
            assert!(rows.iter().any(|row| row.code == "W054"));
            assert!(rows.iter().any(|row| row.code == "W140"));
        }

        // An editable copy can change both premises independently.
        let mut ws = Workspace::new();
        ws.update_document("check.mod", "var y; model; y=log(y); end;");
        let model = ws.get_model("check.mod").unwrap();
        assert!(
            !analyze(model)
                .iter()
                .any(|d| matches!(d.code.as_str(), "W140" | "W054"))
        );
        let mut editable = model.clone();
        editable.equations.push(editable.equations[0].clone());
        editable.is_linear = true;
        let rows = analyze(&editable);
        assert!(rows.iter().any(|row| row.code == "W054"));
        assert!(rows.iter().any(|row| row.code == "W140"));
    }

    #[test]
    fn cancellation_exits_a_name_family_and_restores_the_default_scope() {
        // Guards checks existing only around analysis, and a cancelled request
        // flag leaking into a later editor analysis on the same worker thread.
        let text = format!("var y;model;\n{}end;", "y=unknown;\n".repeat(1000));
        let model = parse(&text);
        let flag = Arc::new(AtomicBool::new(false));
        crate::engine::control::cancel_after(&flag, 100);
        let result =
            crate::engine::control::run(Some(flag.clone()), || check_e020::check_e020(&model));
        assert_eq!(result, Err(crate::engine::control::Cancelled));
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(
            analyze_controlled(&model, &flag),
            Err(crate::engine::control::Cancelled)
        );
        assert!(analyze(&model).iter().any(|row| row.code == "E020"));
    }
}
