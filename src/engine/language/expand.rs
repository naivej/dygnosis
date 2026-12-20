//! Expand view plus origin map (`expand_report`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicBool};

use crate::engine::analysis::equations::is_counted;
use crate::engine::language::lexer::{Token, TokenKind, tokenize};
#[cfg(test)]
use crate::engine::language::macro_expand::expand_macros_traced_with_lines_and_evaluations_budget;
use crate::engine::language::macro_expand::{FrameRec, MacroMessage, MacroReplay, TokenTrace};
#[cfg(test)]
use crate::engine::language::parser::parse_expanded_controlled;
use crate::engine::language::parser::{join_lexemes_recorded, normalized_source};
use crate::engine::language::span::Span;
use crate::engine::workspace::model_map::{
    EquationOccurrence, SourceFrame, SourceOccurrence, WrittenModelMap, WrittenSegment,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExpandReport {
    pub model_map: WrittenModelMap,
    /// False when macro syntax remains because this expander cannot safely evaluate it.
    pub complete: bool,
    /// Separate proof for preview navigation, including macro block termination.
    /// The legacy expansion/count completeness keeps its existing meaning.
    pub navigation_complete: bool,
    pub effective_text: String,
    /// Exact emitted model-row ranges and independently mapped written targets.
    pub navigation: Vec<PreviewRow>,
    /// Counted equations across the aggregate and all heterogeneous trees.
    pub n_equations: usize,
    /// Equation origins in expanded file order.
    pub origins: Vec<EquationOrigin>,
    /// Aggregate equation origins, indexed by the aggregate equation view.
    pub aggregate_origins: Vec<EquationOrigin>,
    /// Counted equations in each heterogeneous model block, in block order.
    pub heterogeneous_origins: Vec<Vec<EquationOrigin>>,
    /// Every parsed row, including locals and uncounted static rows, for extraction.
    /// Entries follow the parsed aggregate/block vectors.
    pub(crate) aggregate_row_origins: Vec<Option<RowOrigin>>,
    pub(crate) heterogeneous_row_origins: Vec<Vec<Option<RowOrigin>>>,
    /// `@#echo` and `@#echomacrovars` results in execution order. Spans are in
    /// the written file named by `file`, or in the expanded buffer when `file`
    /// is absent.
    pub macro_messages: Vec<MacroMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewRow {
    pub equation: EquationOccurrence,
    pub effective_span: Span,
    pub macro_frames: Vec<PreviewMacroFrame>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewMacroFrame {
    pub kind: String,
    pub variable: Option<String>,
    pub value: Option<String>,
    pub directive_segments: Vec<WrittenSegment>,
    pub body_segments: Vec<WrittenSegment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowOrigin {
    pub order: usize,
    pub origin: EquationOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquationOrigin {
    /// Zero-based position among all counted equations in the expanded file.
    pub index: usize,
    /// Zero-based position in the aggregate tree or named heterogeneity dimension.
    pub scope_index: usize,
    /// `None` for an aggregate equation.
    pub dimension: Option<String>,
    /// Written heterogeneous block index, when `dimension` is set.
    pub block_index: Option<usize>,
    pub origin_span: Span,
    pub origin_uri: Option<String>,
    pub origin_frames: Vec<OriginFrame>,
    /// The equation's own tokens in the origin file. Not the surrounding
    /// `@#if` or `@#for` body.
    pub written_span: Span,
    /// Tokens of this equation come from more than one file.
    pub ambiguous: bool,
    /// This row is one expansion of an `@#for` body.
    pub loop_copy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginFrame {
    pub origin_span: Span,
    pub origin_uri: Option<String>,
    pub kind: String,
    /// `@#for` index name. Empty for an `@#if` frame.
    pub variable: Option<String>,
    /// `@#for` index value for this expanded copy.
    pub value: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpliceSegment {
    pub spliced: Span,
    pub file: Option<String>,
    pub origin: Span,
    /// 1-based line of `origin.start` in the written file.
    pub line: u32,
    /// Original macro header evaluated at this position before copied output.
    /// This metadata is neither emitted text nor a written macro statement.
    pub evaluation: Option<String>,
}

impl SpliceSegment {
    pub(crate) fn written_intersection(&self, span: Span) -> Option<Span> {
        let start = span.start.max(self.spliced.start);
        let end = span.end.min(self.spliced.end);
        (start < end).then(|| Span {
            start: self.origin.start + start - self.spliced.start,
            end: self.origin.start + end - self.spliced.start,
        })
    }
}

pub(crate) fn map_execution_inputs(
    analysis: Arc<crate::engine::analysis_configuration::ResolvedAnalysis>,
    map: &[SpliceSegment],
    budget: &mut crate::engine::language::macro_expr::MacroBudget,
) -> Result<
    Arc<crate::engine::analysis_configuration::MacroExecutionInputs>,
    crate::engine::language::macro_expand::MacroEvalError,
> {
    budget.spend_work(map.len().max(1))?;
    let mut sites = HashMap::new();
    for segment in map {
        if segment.spliced.is_empty()
            || segment.spliced.end - segment.spliced.start
                != segment.origin.end - segment.origin.start
        {
            continue;
        }
        if let Some(original) = segment
            .file
            .as_ref()
            .and_then(|file| analysis.by_file.get(file))
        {
            budget.spend_work(original.len().max(1))?;
            for (span, index) in original.iter() {
                if segment.origin.start <= span.start && span.end <= segment.origin.end {
                    sites.insert(
                        Span {
                            start: segment.spliced.start + span.start - segment.origin.start,
                            end: segment.spliced.start + span.end - segment.origin.start,
                        },
                        *index,
                    );
                }
            }
        }
    }
    Ok(Arc::new(
        crate::engine::analysis_configuration::MacroExecutionInputs {
            analysis,
            sites: Arc::new(sites),
        },
    ))
}

pub(crate) fn splice_evaluations_configured(
    map: &[SpliceSegment],
    retain_overrides: bool,
) -> Vec<MacroReplay> {
    use crate::engine::language::macro_expand::{
        FOR_END_ORIGIN_PREFIX, FOR_INPUT_ORIGIN_PREFIX, FOR_INPUT_PREFIX, FOR_ORIGIN_PREFIX,
        directive_name,
    };
    let mut keys: HashMap<(Option<&str>, Span), Vec<usize>> = HashMap::new();
    let mut next = 0usize;
    map.iter()
        .filter_map(|segment| {
            segment.evaluation.as_ref().map(|directive| MacroReplay {
                span: Span::new(
                    segment.spliced.start as usize,
                    segment.spliced.start as usize,
                ),
                directive: if retain_overrides {
                    let identity = (segment.file.as_deref(), segment.origin);
                    if directive_name(directive).eq_ignore_ascii_case("for") {
                        let id = next;
                        next += 1;
                        keys.entry(identity).or_default().push(id);
                        format!("{FOR_ORIGIN_PREFIX}{id}:{directive}")
                    } else if let Some(value) = directive.strip_prefix(FOR_INPUT_PREFIX) {
                        keys.get(&identity).and_then(|ids| ids.last()).map_or_else(
                            || directive.clone(),
                            |id| format!("{FOR_INPUT_ORIGIN_PREFIX}{id}:{value}"),
                        )
                    } else if directive == FOR_END_ORIGIN_PREFIX {
                        keys.get_mut(&identity).and_then(Vec::pop).map_or_else(
                            || directive.clone(),
                            |id| format!("{FOR_END_ORIGIN_PREFIX}{id}"),
                        )
                    } else {
                        directive.clone()
                    }
                } else {
                    directive.clone()
                },
            })
        })
        .collect()
}

pub fn expand_report(text: &str) -> ExpandReport {
    expand_report_from_spliced(text, &standalone_segments(text), None)
}

fn standalone_segments(text: &str) -> [SpliceSegment; 1] {
    // Normalization replaces a lone CR with one LF, preserving byte offsets.
    let span = Span::new(0, text.len());
    [SpliceSegment {
        spliced: span,
        file: None,
        origin: span,
        line: 1,
        evaluation: None,
    }]
}

/// Standalone callers that need both views have one segment at line one,
/// no supplied definitions or include replay and the default work limit.
/// The renderer charges a completed trace and verifies the parser stream
/// exactly as it does for a checked workspace report.
pub(crate) fn parse_and_expand(
    text: &str,
) -> (crate::engine::language::model::Model, ExpandReport) {
    use crate::engine::language::parser::{ParseReuse, parse_configured_capturing};
    let mut trace = None;
    let model = parse_configured_capturing(
        text,
        &[],
        &[],
        &mut crate::engine::language::macro_expr::MacroBudget::new(),
        None,
        ParseReuse::default(),
        Some(&mut trace),
    )
    .into_editable();
    let report = expand_report_from_spliced_configured(
        text,
        &standalone_segments(text),
        None,
        None,
        Default::default(),
        Some(&model),
        None,
        model.macro_source.clone(),
        trace,
        MapRequest::Full,
    )
    .expect("uncontrolled expansion");
    (model, report)
}

/// Normalize an already emitted fatal prefix without running macro processing.
pub(crate) fn compact_emitted_prefix(prefix: &str) -> String {
    let source = std::sync::Arc::new(crate::engine::language::native_line::EmittedSource {
        text: prefix.to_string(),
        origins: vec![crate::engine::language::native_line::EmittedOrigin {
            emitted: Span::new(0, prefix.len()),
            written: Span::new(0, prefix.len()),
            copied: true,
            frames: Vec::new(),
        }],
        comment_checkpoints: Default::default(),
    });
    let mut tokens = tokenize(prefix);
    for token in &mut tokens {
        // These characters reached the model lexer after macro execution.
        // Retain that fact even when the emitted spelling looks like a macro.
        if matches!(
            token.kind,
            crate::engine::language::lexer::TokenKind::MacroDir
                | crate::engine::language::lexer::TokenKind::MacroInterp
        ) {
            token.lexeme = Some(token.text(prefix).to_string());
        }
        token.emitted = Some(crate::engine::language::native_line::EmittedToken {
            source: source.clone(),
            span: token.span,
        });
    }
    join_lexemes_recorded(prefix, &tokens, |_, _| {})
}

pub(crate) enum NavigationSource<'a> {
    Unavailable,
    Mapped {
        text: &'a str,
        segments: &'a [SpliceSegment],
    },
}

pub(crate) fn expand_report_from_spliced(
    spliced: &str,
    map: &[SpliceSegment],
    written_navigation: Option<&NavigationSource<'_>>,
) -> ExpandReport {
    expand_report_from_spliced_controlled(
        spliced,
        map,
        written_navigation,
        None,
        crate::engine::macro_work::MacroWorkLimit::default(),
    )
    .expect("uncontrolled expansion")
}

pub(crate) fn expand_report_from_spliced_controlled(
    spliced: &str,
    map: &[SpliceSegment],
    written_navigation: Option<&NavigationSource<'_>>,
    cancellation: Option<Arc<AtomicBool>>,
    work_limit: crate::engine::macro_work::MacroWorkLimit,
) -> Result<ExpandReport, crate::engine::control::Cancelled> {
    expand_report_from_spliced_model_controlled(
        spliced,
        map,
        written_navigation,
        cancellation,
        work_limit,
        None,
    )
}

/// The workspace supplies facts from this same joined input. A fresh macro
/// pass must still prove the exact parser input before those facts are reused.
pub(crate) fn expand_report_from_spliced_model_controlled(
    spliced: &str,
    map: &[SpliceSegment],
    written_navigation: Option<&NavigationSource<'_>>,
    cancellation: Option<Arc<AtomicBool>>,
    work_limit: crate::engine::macro_work::MacroWorkLimit,
    parsed_model: Option<&crate::engine::language::model::Model>,
) -> Result<ExpandReport, crate::engine::control::Cancelled> {
    expand_report_from_spliced_configured(
        spliced,
        map,
        written_navigation,
        cancellation,
        work_limit,
        parsed_model,
        None,
        None,
        None,
        MapRequest::Full,
    )
}

// This adapter passes the same explicit replay inputs to the traced renderer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_report_from_spliced_configured(
    spliced: &str,
    map: &[SpliceSegment],
    written_navigation: Option<&NavigationSource<'_>>,
    cancellation: Option<Arc<AtomicBool>>,
    work_limit: crate::engine::macro_work::MacroWorkLimit,
    parsed_model: Option<&crate::engine::language::model::Model>,
    inputs: Option<Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    cached: Option<Arc<crate::engine::language::macro_source::MacroSource>>,
    trace: Option<crate::engine::language::macro_expand::CompletedMacroTrace>,
    request: MapRequest<'_>,
) -> Result<ExpandReport, crate::engine::control::Cancelled> {
    crate::engine::control::run(cancellation.clone(), || {
        expand_spliced(
            spliced,
            map,
            written_navigation,
            cancellation,
            work_limit,
            parsed_model,
            inputs,
            cached,
            trace,
            request,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn expand_spliced(
    spliced: &str,
    map: &[SpliceSegment],
    written_navigation: Option<&NavigationSource<'_>>,
    cancellation: Option<Arc<AtomicBool>>,
    work_limit: crate::engine::macro_work::MacroWorkLimit,
    parsed_model: Option<&crate::engine::language::model::Model>,
    inputs: Option<Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    cached: Option<Arc<crate::engine::language::macro_source::MacroSource>>,
    trace: Option<crate::engine::language::macro_expand::CompletedMacroTrace>,
    request: MapRequest<'_>,
) -> ExpandReport {
    debug_assert!(
        map.windows(2)
            .all(|pair| pair[0].spliced.end <= pair[1].spliced.start)
    );
    #[cfg(test)]
    PREVIEW_BUILDS.update(|n| n + 1);
    let source = normalized_source(spliced);
    let retain_overrides = inputs
        .as_ref()
        .is_some_and(|inputs| inputs.analysis.selection.preview);
    let mut expansion_budget = crate::engine::language::macro_expr::MacroBudget::with_limit(
        work_limit,
        cancellation.clone(),
    );
    let (tokens, traces, arena, incomplete, macro_navigation_complete, messages, discarded) = trace
        .and_then(|trace| trace.replay(&mut expansion_budget))
        .unwrap_or_else(|| {
            let line_segments: Vec<(Span, u32)> = map
                .iter()
                .filter(|segment| !segment.spliced.is_empty())
                .map(|segment| (segment.spliced, segment.line))
                .collect();
            let evaluations = splice_evaluations_configured(map, retain_overrides);
            crate::engine::language::macro_expand::expand_macros_traced_configured(
                &source,
                &line_segments,
                &evaluations,
                &mut expansion_budget,
                inputs.clone(),
                cached.as_deref(),
            )
        });
    if crate::engine::control::cancelled() {
        return ExpandReport::default();
    }
    let macro_messages = locate_macro_messages(map, messages);
    debug_assert!(tokens.len() == traces.len() || (arena.is_empty() && traces.is_empty()));
    use crate::engine::workspace::model_map::{SourceParse, source_parse};
    let reusable = parsed_model
        .filter(|model| {
            !incomplete
                && macro_navigation_complete
                && same_completed_parser_input(model, &source, &tokens, work_limit)
        })
        .and_then(|model| match source_parse(model) {
            SourceParse::Complete => Some((model, true)),
            // Keep refused rows partial. A configured invocation can have
            // distinct selection or callback inputs, so retain its fallback.
            SourceParse::Refused
                if inputs.is_none()
                    && model.analysis_context.is_none()
                    && model.invocation_analysis.is_none() =>
            {
                Some((model, false))
            }
            _ => None,
        });
    let owned_parse;
    let (model, parsed_complete) = if let Some(pair) = reusable {
        pair
    } else {
        let mut model = crate::engine::language::parser::parse_expanded_context_controlled(
            &source,
            tokens.as_ref().clone(),
            cancellation.clone(),
            work_limit,
            inputs.clone(),
            (!discarded.is_empty()).then(|| Arc::from(discarded)),
        );
        // This is the existing fallback for a different parser stream. Its
        // model facts cannot reuse the original input's selection proof.
        if !incomplete
            && parsed_model.is_none_or(|model| {
                model
                    .invocation_analysis
                    .as_ref()
                    .is_none_or(|analysis| analysis.failure.is_none())
            })
            && let Some(selection) = inputs
                .as_ref()
                .and_then(|inputs| inputs.analysis.choices.equation_selection.as_ref())
        {
            crate::engine::analysis::equation_selection::apply(
                &mut model,
                selection,
                &mut expansion_budget,
            );
        }
        if crate::engine::control::cancelled() {
            return ExpandReport::default();
        }
        owned_parse = model;
        let complete =
            !incomplete && crate::engine::workspace::model_map::parser_complete(&owned_parse);
        (&owned_parse, complete)
    };
    if crate::engine::control::cancelled() {
        return ExpandReport::default();
    }
    let map_complete = parsed_complete
        && parsed_model.is_none_or(|model| {
            model
                .invocation_analysis
                .as_ref()
                .is_none_or(|analysis| analysis.failure.is_none())
        });
    let parsed_tokens = &model.expanded_tokens;
    let parsed_traces = project_token_traces(model, traces, &arena, retain_overrides);
    let render_tokens = if map_complete {
        parsed_tokens.as_slice()
    } else {
        &tokens
    };
    let mut emitted = vec![None; render_tokens.len()];
    let mut projection = TokenProjection {
        tokens: parsed_tokens,
        map,
        ordered: 0,
    };
    let direct = map_complete && arena.is_empty() && map.len() == 1;
    let mut edge = map.first().map_or(0, |segment| segment.spliced.start);
    let effective_text = join_lexemes_recorded(&source, render_tokens, |index, span| {
        emitted[index] = Some(span);
        // A skipped, overlapping or out-of-segment token ends the proof.
        // With a complete map the renderer sees the exact parser stream.
        if direct && index == projection.ordered {
            let raw = parsed_tokens[index].span;
            if edge <= raw.start && raw.start < raw.end && raw.end <= map[0].spliced.end {
                edge = raw.end;
                projection.ordered += 1;
            }
        }
    });
    let invocation_unavailable = model
        .invocation_analysis
        .as_ref()
        .is_some_and(|analysis| analysis.failure.is_some())
        || parsed_model.is_some_and(|model| {
            model
                .invocation_analysis
                .as_ref()
                .is_some_and(|analysis| analysis.failure.is_some())
        });
    let mut model_map = build_model_map(
        model,
        &parsed_traces,
        &arena,
        &projection,
        map_complete,
        request,
    );
    if !incomplete && macro_navigation_complete {
        model_map.native_ranges = map_native_ranges(model, parsed_tokens, map);
    }
    if invocation_unavailable {
        for row in &mut model_map.equations {
            row.active = false;
            row.number = None;
        }
    }
    // Compare with an independently proven active-include projection. Matching
    // lexemes alone is insufficient: kinds and order must agree too. It uses
    // the same expander and parser; each projection is parsed once.
    // Identical text and every source segment imply the same traced tokens and
    // parser proof. A different projection retains its independent check.
    // Both projections normalize lone CR before lexing, without moving any
    // byte offsets. The raw text can be identical even when it differs from
    // the normalized parser input.
    let identical_navigation = matches!(written_navigation,
        Some(NavigationSource::Mapped { text, segments })
            if (std::ptr::eq(*segments, map) || *segments == map)
                && (std::ptr::eq(*text, spliced) || *text == spliced || *text == source));
    let verified = (|| {
        if identical_navigation {
            None
        } else if let Some(NavigationSource::Mapped { text, segments }) = written_navigation {
            let text = normalized_source(text);
            let navigation_lines: Vec<(Span, u32)> = segments
                .iter()
                .filter(|segment| !segment.spliced.is_empty())
                .map(|segment| (segment.spliced, segment.line))
                .collect();
            let navigation_evaluations = splice_evaluations_configured(segments, retain_overrides);
            let mut navigation_budget =
                crate::engine::language::macro_expr::MacroBudget::with_limit(
                    work_limit,
                    cancellation.clone(),
                );
            let navigation_inputs = inputs
                .as_ref()
                .map(|inputs| {
                    map_execution_inputs(
                        Arc::clone(&inputs.analysis),
                        segments,
                        &mut navigation_budget,
                    )
                })
                .transpose()
                .ok()?;
            let (
                actual,
                actual_traces,
                actual_arena,
                incomplete,
                macro_navigation_complete,
                _,
                discarded,
            ) = crate::engine::language::macro_expand::expand_macros_traced_configured(
                &text,
                &navigation_lines,
                &navigation_evaluations,
                &mut navigation_budget,
                navigation_inputs.clone(),
                None,
            );
            let matches = !incomplete
                && macro_navigation_complete
                && actual.len() == tokens.len()
                && actual.iter().zip(tokens.iter()).all(|(actual, legacy)| {
                    actual.kind == legacy.kind && actual.text(&text) == legacy.text(&source)
                });
            if matches {
                // Raw terminators and Dynare strings can split or join ordinary
                // lexer tokens. Compare completed parser streams, then use the
                // independently parsed projection's exact written positions.
                let actual_model =
                    crate::engine::language::parser::parse_expanded_context_controlled(
                        &text,
                        Arc::unwrap_or_clone(actual),
                        cancellation,
                        work_limit,
                        navigation_inputs,
                        (!discarded.is_empty()).then(|| Arc::from(discarded)),
                    );
                if crate::engine::control::cancelled() {
                    return None;
                }
                let parsed_matches = actual_model.expanded_tokens.len() == parsed_tokens.len()
                    && actual_model.expanded_tokens.iter().zip(parsed_tokens).all(
                        |(actual, legacy)| {
                            actual.kind == legacy.kind && actual.text(&text) == legacy.text(&source)
                        },
                    );
                let actual_traces = project_token_traces(
                    &actual_model,
                    actual_traces,
                    &actual_arena,
                    retain_overrides,
                );
                parsed_matches.then_some((
                    actual_model.expanded_tokens,
                    actual_traces,
                    actual_arena,
                    *segments,
                ))
            } else {
                None
            }
        } else {
            None
        }
    })();
    let navigation_complete = map_complete
        && if identical_navigation {
            macro_navigation_complete
        } else if written_navigation.is_some() {
            verified.is_some()
        } else {
            macro_navigation_complete
        };
    let (navigation_tokens, navigation_traces, navigation_arena, navigation_map) = verified
        .as_ref()
        .map(|(tokens, traces, arena, map)| {
            (tokens.as_slice(), traces.as_slice(), arena.as_slice(), *map)
        })
        .unwrap_or((parsed_tokens.as_slice(), &parsed_traces, &arena, map));
    let navigation = if navigation_complete {
        model
            .written_equations
            .iter()
            .zip(&model_map.equations)
            .filter_map(|(written, equation)| {
                let range = written.token_range.clone();
                let anchor = written.token_range.start..written.token_range.start + 1;
                let spans = &emitted[range.clone()];
                let start = spans.iter().flatten().next()?.start;
                let end = spans.iter().flatten().next_back()?.end;
                let mut frame_ids = Vec::new();
                if !navigation_arena.is_empty() {
                    let mut seen_frames = HashSet::new();
                    for trace in &navigation_traces[range.clone()] {
                        for &id in &trace.frames {
                            if seen_frames.insert(id) {
                                frame_ids.push(id);
                            }
                        }
                    }
                }
                let mut equation = equation.clone();
                // The model map already holds this exact row's segments and
                // anchor. Only a separately verified projection can differ.
                // Preview frames below use the complete row, not the anchor.
                if verified.is_none() {
                    equation.source.origin_frames.clear();
                } else {
                    let anchors = map_token_segments(navigation_map, &navigation_tokens[anchor]);
                    equation.source = SourceOccurrence {
                        segments: map_token_segments(navigation_map, &navigation_tokens[range]),
                        anchor: if anchors.len() == 1 {
                            anchors.into_iter().next()
                        } else {
                            None
                        },
                        origin_frames: Vec::new(),
                    };
                }
                Some(PreviewRow {
                    equation,
                    effective_span: Span { start, end },
                    macro_frames: frame_ids
                        .into_iter()
                        .map(|id| {
                            let frame = &navigation_arena[id];
                            let origin = frame;
                            PreviewMacroFrame {
                                kind: frame.kind.to_string(),
                                variable: origin.variable.clone(),
                                value: origin.value.clone(),
                                directive_segments: map_written_segments(
                                    navigation_map,
                                    frame.directive_span,
                                ),
                                body_segments: map_written_segments(
                                    navigation_map,
                                    frame.body_span,
                                ),
                            }
                        })
                        .collect(),
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    if incomplete || invocation_unavailable {
        return ExpandReport {
            model_map,
            complete: false,
            navigation_complete,
            effective_text,
            navigation,
            n_equations: 0,
            origins: Vec::new(),
            aggregate_origins: Vec::new(),
            heterogeneous_origins: Vec::new(),
            aggregate_row_origins: Vec::new(),
            heterogeneous_row_origins: Vec::new(),
            macro_messages: macro_messages.clone(),
        };
    }
    let origin_for_range = |index, range: &std::ops::Range<usize>| {
        if let Some(WrittenSegment { file, span }) = projection.direct(range) {
            EquationOrigin {
                index,
                scope_index: index,
                dimension: None,
                block_index: None,
                origin_span: span,
                origin_uri: file,
                origin_frames: Vec::new(),
                written_span: span,
                ambiguous: false,
                loop_copy: false,
            }
        } else {
            origin_for_row(
                index,
                &parsed_tokens[range.clone()],
                if arena.is_empty() {
                    &[]
                } else {
                    &parsed_traces[range.clone()]
                },
                &arena,
                map,
                retain_overrides,
            )
        }
    };
    let mut pending = Vec::new();
    let mut counted_i = 0usize;
    for (eq_index, eq) in model.equations.iter().enumerate() {
        let range = &eq.active_tokens;
        let origin = origin_for_range(counted_i, range);
        pending.push((range.start, None, eq_index, is_counted(eq), origin));
        if is_counted(eq) {
            counted_i += 1;
        }
    }
    let mut dimension_indices = HashMap::new();
    for (block_index, block) in model.heterogeneous_models.iter().enumerate() {
        let scope_index = dimension_indices.entry(block.dimension).or_insert(0usize);
        for (eq_index, eq) in block.equations.iter().enumerate() {
            let range = &eq.active_tokens;
            let mut origin = origin_for_range(*scope_index, range);
            origin.dimension = Some(model.name(block.dimension).to_string());
            origin.block_index = Some(block_index);
            pending.push((
                range.start,
                Some(block_index),
                eq_index,
                is_counted(eq),
                origin,
            ));
            if is_counted(eq) {
                *scope_index += 1;
            }
        }
    }
    pending.sort_by_key(|(token_start, _, _, _, _)| *token_start);
    let mut origins = Vec::with_capacity(pending.len());
    let mut aggregate_origins = Vec::with_capacity(counted_i);
    let mut heterogeneous_origins = vec![Vec::new(); model.heterogeneous_models.len()];
    let mut aggregate_row_origins = vec![None; model.equations.len()];
    let mut heterogeneous_row_origins = model
        .heterogeneous_models
        .iter()
        .map(|block| vec![None; block.equations.len()])
        .collect::<Vec<_>>();
    for (order, (_, block_index, eq_index, is_counted, mut origin)) in
        pending.into_iter().enumerate()
    {
        if is_counted {
            origin.index = origins.len();
            if let Some(block_index) = block_index {
                heterogeneous_origins[block_index].push(origin.clone());
            } else {
                aggregate_origins.push(origin.clone());
            }
            origins.push(origin.clone());
        }
        let row = Some(RowOrigin { order, origin });
        if let Some(block_index) = block_index {
            heterogeneous_row_origins[block_index][eq_index] = row;
        } else {
            aggregate_row_origins[eq_index] = row;
        }
    }
    debug_assert_eq!(counted_i, aggregate_origins.len());
    ExpandReport {
        model_map,
        complete: true,
        navigation_complete,
        effective_text,
        navigation,
        n_equations: origins.len(),
        origins,
        aggregate_origins,
        heterogeneous_origins,
        aggregate_row_origins,
        heterogeneous_row_origins,
        macro_messages,
    }
}

/// Reuse only an unchanged parser stream. Rewritten streams, macro errors and
/// interrupted parses use the existing parser path.
pub(crate) fn same_completed_parser_input(
    model: &crate::engine::language::model::Model,
    source: &str,
    tokens: &[Token],
    work_limit: crate::engine::macro_work::MacroWorkLimit,
) -> bool {
    if !model.parse_completed
        || model.macro_incomplete()
        || !model.macro_type_errors.is_empty()
        || !model.incomplete_reasons.is_empty()
        || model.macro_work_limit != work_limit
        || model.source != source
        || model.expanded_tokens.len() != tokens.len()
        || model.expanded_token_origins.len() != tokens.len()
    {
        return false;
    }
    // Expansion shares one immutable emitted source across its tokens. Compare
    // that complete source once; another source handle takes the fallback.
    let mut emitted_sources = None;
    for (index, ((old, new), origin)) in model
        .expanded_tokens
        .iter()
        .zip(tokens)
        .zip(model.expanded_token_origins.iter())
        .enumerate()
    {
        if index % 256 == 0 && crate::engine::control::cancelled() {
            return false;
        }
        if origin != (index..index + 1)
            || old.kind != new.kind
            || old.span != new.span
            || old.lexeme != new.lexeme
            || old.expanded_adjacent_next != new.expanded_adjacent_next
            || old.glue_left != new.glue_left
            || old.comment_context != new.comment_context
            || old.output_prepaid != new.output_prepaid
        {
            return false;
        }
        match (&old.emitted, &new.emitted) {
            (None, None) => {}
            (Some(old), Some(new)) if old.span == new.span => {
                if let Some((old_source, new_source)) = emitted_sources {
                    if !Arc::ptr_eq(old_source, &old.source)
                        || !Arc::ptr_eq(new_source, &new.source)
                    {
                        return false;
                    }
                } else {
                    if !same_emitted_source(&old.source, &new.source) {
                        return false;
                    }
                    emitted_sources = Some((&old.source, &new.source));
                }
            }
            _ => return false,
        }
    }
    true
}

fn same_emitted_source(
    old: &crate::engine::language::native_line::EmittedSource,
    new: &crate::engine::language::native_line::EmittedSource,
) -> bool {
    old.text == new.text
        && old.origins.len() == new.origins.len()
        && old
            .origins
            .iter()
            .zip(&new.origins)
            .enumerate()
            .all(|(index, (old, new))| {
                (index % 256 != 0 || !crate::engine::control::cancelled())
                    && old.emitted == new.emitted
                    && old.written == new.written
                    && old.copied == new.copied
                    && old.frames == new.frames
            })
}

/// A joined token has only the macro context shared by all its source tokens.
/// This cannot turn a string crossing a loop boundary into one loop occurrence.
fn project_token_traces(
    model: &crate::engine::language::model::Model,
    traces: Vec<TokenTrace>,
    arena: &[FrameRec],
    retain_overrides: bool,
) -> Vec<TokenTrace> {
    // A parser rewrite cannot introduce a macro frame.
    if arena.is_empty() {
        debug_assert!(traces.iter().all(|trace| trace.frames.is_empty()));
        return Vec::new();
    }
    model
        .expanded_token_origins
        .iter()
        .zip(&model.expanded_tokens)
        .map(|(range, token)| {
            let mut frames = if let Some(emitted) = &token.emitted {
                emitted.source.common_frames(emitted.span)
            } else {
                let mut frames = traces[range.start].frames.clone();
                for trace in &traces[range.start + 1..range.end] {
                    let shared = frames
                        .iter()
                        .zip(&trace.frames)
                        .take_while(|(a, b)| a == b)
                        .count();
                    frames.truncate(shared);
                }
                frames
            };
            if retain_overrides {
                let mut append = |ids: &[usize]| {
                    for &id in ids {
                        if arena[id].kind.starts_with("override_") && !frames.contains(&id) {
                            frames.push(id);
                        }
                    }
                };
                if let Some(emitted) = &token.emitted {
                    let start = emitted
                        .source
                        .origins
                        .partition_point(|origin| origin.emitted.end <= emitted.span.start);
                    for origin in emitted
                        .source
                        .origins
                        .iter()
                        .skip(start)
                        .take_while(|origin| origin.emitted.start < emitted.span.end)
                    {
                        append(&origin.frames);
                    }
                } else {
                    for trace in &traces[range.clone()] {
                        append(&trace.frames);
                    }
                }
            }
            TokenTrace { frames }
        })
        .collect()
}

fn locate_macro_messages(map: &[SpliceSegment], messages: Vec<MacroMessage>) -> Vec<MacroMessage> {
    messages
        .into_iter()
        .map(|message| {
            let Some(segment) = map
                .iter()
                .find(|segment| {
                    message.span.start >= segment.spliced.start
                        && message.span.end <= segment.spliced.end
                })
                .or_else(|| {
                    // The directive scanner consumes a newline the splicer added
                    // after a child that did not end with one. The written
                    // directive is still the child segment.
                    map.iter().find(|segment| {
                        message.span.start >= segment.spliced.start
                            && message.span.start < segment.spliced.end
                            && message.span.end > segment.spliced.end
                            && message.span.end - segment.spliced.end <= 2
                    })
                })
            else {
                return message;
            };
            let shift = segment.origin.start as i64 - segment.spliced.start as i64;
            let end = message.span.end.min(segment.spliced.end);
            MacroMessage {
                kind: message.kind,
                message: message.message,
                span: Span::new(
                    (message.span.start as i64 + shift) as usize,
                    (end as i64 + shift) as usize,
                ),
                file: segment.file.clone(),
            }
        })
        .collect()
}

/// Written spans for this exact parser stream. A nonempty prefix is
/// certified during rendering only on a single splice with no frames.
struct TokenProjection<'a> {
    tokens: &'a [Token],
    map: &'a [SpliceSegment],
    ordered: usize,
}

impl TokenProjection<'_> {
    fn span(&self, range: &std::ops::Range<usize>) -> Option<Span> {
        if range.is_empty() || range.end > self.ordered {
            return None;
        }
        let segment = &self.map[0];
        let span = Span {
            start: self.tokens[range.start].span.start,
            end: self.tokens[range.end - 1].span.end,
        };
        segment.written_intersection(span)
    }
    fn direct(&self, range: &std::ops::Range<usize>) -> Option<WrittenSegment> {
        Some(WrittenSegment {
            span: self.span(range)?,
            file: self.map[0].file.clone(),
        })
    }
    fn segments(&self, range: &std::ops::Range<usize>) -> Vec<WrittenSegment> {
        if let Some(segment) = self.direct(range) {
            vec![segment]
        } else {
            map_token_segments(self.map, &self.tokens[range.clone()])
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static MODEL_MAP_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Full expansion callers need the owned map immediately. Inspections
/// can retain one path and just the proven spans for the non-equation rows.
pub(crate) enum MapRequest<'a> {
    Full,
    Inspect(&'a mut Option<DirectSources>),
}

#[derive(Debug)]
pub(crate) struct DirectSources {
    file: String,
    statements: Vec<(Option<Span>, Option<Span>)>,
    declarations: Vec<Option<Span>>,
    type_events: Vec<(usize, Option<Span>)>,
    writes: Vec<Option<Span>>,
}

impl DirectSources {
    fn capture(model: &crate::Model, projection: &TokenProjection<'_>) -> Option<Self> {
        // The ordered prefix is established during rendering, only for a
        // complete single splice without frames. Bound the extra layout
        // that can coexist with a subsequently requested full report.
        let tail = &projection.tokens[projection.ordered..];
        let eof_only = matches!(tail, [t] if t.kind == TokenKind::Eof && t.span.is_empty());
        if projection.ordered == 0
            || !(tail.is_empty() || eof_only)
            || projection.ordered > 65_536
            || model.source.len() > 256 * 1024
        {
            return None;
        }
        // A trailing empty EOF contributes no written intersection.
        let span = |range: &std::ops::Range<usize>| {
            projection.span(&(range.start..range.end.min(projection.ordered)))
        };
        Some(Self {
            file: projection.map[0].file.clone()?,
            statements: model
                .statements
                .iter()
                .map(|row| (span(&row.token_range), span(&row.opener_range)))
                .collect(),
            declarations: model
                .written_declarations
                .iter()
                .map(|row| span(&row.token_range))
                .collect(),
            type_events: model
                .type_event_occurrences
                .iter()
                .map(|(i, range)| (*i, span(range)))
                .collect(),
            writes: model
                .write_targets
                .iter()
                .map(|row| span(&row.token_range))
                .collect(),
        })
    }

    fn source(&self, span: Option<Span>, anchor: Option<Span>) -> SourceOccurrence {
        let segment = |span| WrittenSegment {
            file: Some(self.file.clone()),
            span,
        };
        SourceOccurrence {
            segments: span.into_iter().map(segment).collect(),
            anchor: anchor.map(segment),
            origin_frames: Vec::new(),
        }
    }

    pub(crate) fn statement_count(&self) -> usize {
        self.statements.len()
    }

    pub(crate) fn declaration_count(&self) -> usize {
        self.declarations.len()
    }

    pub(crate) fn statement(&self, index: usize) -> Option<SourceOccurrence> {
        self.statements.get(index).map(|&(s, a)| self.source(s, a))
    }

    pub(crate) fn declaration(&self, index: usize) -> Option<SourceOccurrence> {
        self.declarations.get(index).map(|&s| self.source(s, s))
    }

    pub(crate) fn type_event(&self, index: usize) -> Option<SourceOccurrence> {
        self.type_events
            .iter()
            .find(|(id, _)| *id == index)
            .map(|&(_, s)| self.source(s, s))
    }

    pub(crate) fn fill(&self, map: &mut WrittenModelMap) {
        map.statements = self
            .statements
            .iter()
            .map(|&(s, a)| self.source(s, a))
            .collect();
        map.declarations = self
            .declarations
            .iter()
            .map(|&s| self.source(s, s))
            .collect();
        map.type_events = self
            .type_events
            .iter()
            .map(|&(i, s)| (i, self.source(s, s)))
            .collect();
        map.writes = self.writes.iter().map(|&s| self.source(s, s)).collect();
    }
}

fn build_model_map(
    model: &crate::engine::language::model::Model,
    traces: &[TokenTrace],
    arena: &[FrameRec],
    projection: &TokenProjection<'_>,
    complete: bool,
    request: MapRequest<'_>,
) -> WrittenModelMap {
    #[cfg(test)]
    MODEL_MAP_BUILDS.update(|n| n + 1);
    let map = projection.map;
    let source = |range: &std::ops::Range<usize>, anchor: &std::ops::Range<usize>| {
        let frames = if arena.is_empty() {
            &[][..]
        } else {
            traces[anchor.clone()]
                .iter()
                .max_by_key(|trace| trace.frames.len())
                .map(|trace| trace.frames.as_slice())
                .unwrap_or_default()
        };
        let mut override_frames = Vec::new();
        if !arena.is_empty() && model.is_analysis_preview() {
            for trace in &traces[range.clone()] {
                for &id in &trace.frames {
                    if arena[id].kind.starts_with("override_")
                        && !frames.contains(&id)
                        && !override_frames.contains(&id)
                    {
                        override_frames.push(id);
                    }
                }
            }
        }
        let segments = projection.segments(range);
        let anchor = if range == anchor {
            match segments.as_slice() {
                [only] => Some(only.clone()),
                _ => None,
            }
        } else if let Some(one) = projection.direct(anchor) {
            Some(one)
        } else {
            let anchors = projection.segments(anchor);
            if anchors.len() == 1 {
                anchors.into_iter().next()
            } else {
                None
            }
        };
        SourceOccurrence {
            segments,
            anchor,
            origin_frames: frames
                .iter()
                .copied()
                .chain(override_frames)
                .map(|id| {
                    let frame = &arena[id];
                    let origin = frame;
                    let segments = if frame.kind.starts_with("override_") {
                        map_written_segments(map, frame.directive_span)
                    } else {
                        map_written_segments(map, frame.body_span)
                    };
                    SourceFrame {
                        kind: frame.kind.to_string(),
                        variable: origin.variable.clone(),
                        value: origin.value.clone(),
                        segments,
                    }
                })
                .collect(),
        }
    };
    let mut numbered = HashMap::new();
    let mut active = std::collections::HashSet::new();
    let membership_available = model
        .invocation_analysis
        .as_ref()
        .is_none_or(|analysis| analysis.failure.is_none());
    let mut number = 0;
    for equation in &model.equations {
        let range = &equation.active_tokens;
        if membership_available {
            active.insert(range.start);
        }
        if !equation.is_local && !equation.static_tag {
            number += 1;
            numbered.insert(range.start, number);
        }
    }
    let mut dimension_numbers = HashMap::new();
    for block in &model.heterogeneous_models {
        let number = dimension_numbers.entry(block.dimension).or_insert(0);
        for equation in &block.equations {
            let range = &equation.active_tokens;
            if membership_available {
                active.insert(range.start);
            }
            if !equation.is_local && !equation.static_tag {
                *number += 1;
                numbered.insert(range.start, *number);
            }
        }
    }
    let (statement_objects, statement_children) =
        crate::engine::workspace::model_map::outline_occurrences(model, source);
    let mut result = WrittenModelMap {
        complete,
        statement_objects,
        statement_children,
        equations: model
            .written_equations
            .iter()
            .map(|row| EquationOccurrence {
                id: row.token_range.start,
                statement_id: row.statement_id,
                name: row.equation.name.clone(),
                dimension: row.dimension.map(|name| model.name(name).to_string()),
                number: complete
                    .then(|| numbered.get(&row.token_range.start).copied())
                    .flatten(),
                active: active.contains(&row.token_range.start),
                local: row.equation.is_local,
                static_only: row.equation.static_tag,
                source: source(
                    &row.token_range,
                    &(row.token_range.start..row.token_range.start + 1),
                ),
            })
            .collect(),
        ..WrittenModelMap::default()
    };
    if let MapRequest::Inspect(target) = request
        && let Some(sources) = DirectSources::capture(model, projection)
    {
        *target = Some(sources);
        return result;
    }
    result.statements = model
        .statements
        .iter()
        .map(|statement| source(&statement.token_range, &statement.opener_range))
        .collect();
    result.declarations = model
        .written_declarations
        .iter()
        .map(|decl| source(&decl.token_range, &decl.token_range))
        .collect();
    result.type_events = model
        .type_event_occurrences
        .iter()
        .map(|(index, range)| (*index, source(range, range)))
        .collect();
    result.writes = model
        .write_targets
        .iter()
        .map(|write| source(&write.token_range, &write.token_range))
        .collect();
    result
}

/// A written byte receives tint only if every emitted copy was native.
/// Use the existing copied origins, excluding generated macro text.
fn map_native_ranges(
    model: &crate::engine::language::model::Model,
    tokens: &[Token],
    map: &[SpliceSegment],
) -> Vec<WrittenSegment> {
    if model.native_tint_spans.is_empty() {
        return Vec::new();
    }
    let mut spans = model.native_tint_spans.clone();
    spans.sort_unstable_by_key(|span| (span.start, span.end));
    let mut native: Vec<Span> = Vec::new();
    for span in spans.into_iter().filter(|span| !span.is_empty()) {
        if let Some(last) = native.last_mut().filter(|last| span.start <= last.end) {
            last.end = last.end.max(span.end);
        } else {
            native.push(span);
        }
    }

    // Two coverage counts in written coordinates account for both repeated
    // macro copies and the same file included at more than one site.
    let mut events = Vec::new();
    let mut add = |span: Span, copies: i32, native_copies: i32| {
        let first = map.partition_point(|segment| segment.spliced.end <= span.start);
        for segment in map[first..]
            .iter()
            .take_while(|segment| segment.spliced.start < span.end)
        {
            if let Some(written) = segment.written_intersection(span) {
                let file = segment.file.as_deref();
                events.push((file, written.start, copies, native_copies));
                events.push((file, written.end, -copies, -native_copies));
            }
        }
    };
    if let Some(emitted) = tokens.first().and_then(|token| token.emitted.as_ref()) {
        let mut first = 0;
        for origin in emitted.source.origins.iter().filter(|origin| origin.copied) {
            if crate::engine::control::cancelled() {
                return Vec::new();
            }
            add(origin.written, 1, 0);
            while first < native.len() && native[first].end <= origin.emitted.start {
                first += 1;
            }
            for span in native[first..]
                .iter()
                .take_while(|span| span.start < origin.emitted.end)
            {
                let start = span.start.max(origin.emitted.start);
                let end = span.end.min(origin.emitted.end);
                if start < end {
                    add(
                        Span {
                            start: origin.written.start + start - origin.emitted.start,
                            end: origin.written.start + end - origin.emitted.start,
                        },
                        0,
                        1,
                    );
                }
            }
        }
    } else {
        add(Span::new(0, model.source.len()), 1, 0);
        for span in native {
            add(span, 0, 1);
        }
    }
    events.sort_unstable();
    let mut result: Vec<WrittenSegment> = Vec::new();
    let (mut previous_file, mut previous_end, mut copies, mut native_copies) = (None, 0, 0, 0);
    for (file, end, copy_change, native_change) in events {
        if file == previous_file && previous_end < end && copies > 0 && copies == native_copies {
            if let Some(last) = result
                .last_mut()
                .filter(|last| last.file.as_deref() == file && last.span.end == previous_end)
            {
                last.span.end = end;
            } else {
                result.push(WrittenSegment {
                    file: file.map(str::to_owned),
                    span: Span {
                        start: previous_end,
                        end,
                    },
                });
            }
        }
        previous_file = file;
        previous_end = end;
        copies += copy_change;
        native_copies += native_change;
    }
    result
}

#[cfg(test)]
thread_local! {
    static OWNED_ORIGINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MAPPED_TOKENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SEGMENT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static PREVIEW_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Splicing appends disjoint ranges in joined order. Empty replay points
/// never intersect a token. Token order itself can rewind for a macro loop.
fn intersections(map: &[SpliceSegment], span: Span) -> impl Iterator<Item = (usize, Span)> + '_ {
    let first = map.partition_point(|s| s.spliced.end <= span.start);
    map[first..]
        .iter()
        .enumerate()
        .take_while(move |(_, s)| s.spliced.start < span.end)
        .filter_map(move |(offset, segment)| {
            #[cfg(test)]
            SEGMENT_VISITS.update(|n| n + 1);
            Some((first + offset, segment.written_intersection(span)?))
        })
}

/// Group by segment, not file. Repeated inclusions of one file have
/// independent origins, and a token crossing a boundary must be clipped.
fn map_token_segments(map: &[SpliceSegment], tokens: &[Token]) -> Vec<WrittenSegment> {
    #[cfg(test)]
    MAPPED_TOKENS.update(|n| n + tokens.len());
    let cover = |a: Span, b: Span| Span {
        start: a.start.min(b.start),
        end: a.end.max(b.end),
    };
    if let [segment] = map {
        return tokens
            .iter()
            .filter_map(|token| segment.written_intersection(token.span))
            .reduce(cover)
            .map(|span| WrittenSegment {
                file: segment.file.clone(),
                span,
            })
            .into_iter()
            .collect();
    }
    let mut grouped = std::collections::BTreeMap::new();
    for token in tokens {
        for (index, span) in intersections(map, token.span) {
            grouped
                .entry(index)
                .and_modify(|current| *current = cover(*current, span))
                .or_insert(span);
        }
    }
    grouped
        .into_iter()
        .map(|(index, span)| WrittenSegment {
            file: map[index].file.clone(),
            span,
        })
        .collect()
}

pub(crate) fn map_written_segments(map: &[SpliceSegment], span: Span) -> Vec<WrittenSegment> {
    intersections(map, span)
        .map(|(index, span)| WrittenSegment {
            file: map[index].file.clone(),
            span,
        })
        .collect()
}

fn origin_for_row(
    index: usize,
    tokens: &[Token],
    traces: &[TokenTrace],
    arena: &[FrameRec],
    map: &[SpliceSegment],
    retain_overrides: bool,
) -> EquationOrigin {
    debug_assert!(tokens.len() == traces.len() || (arena.is_empty() && traces.is_empty()));
    // Borrow each path from the splice map until the origin has been
    // selected. Repeated inclusions can share a file but differ in span.
    #[cfg(test)]
    MAPPED_TOKENS.update(|n| n + tokens.len());
    let mapped: Vec<_> = tokens.iter().map(|t| map_span(map, t.span)).collect();
    let mut first_file = None;
    let mut multiple = false;
    let mut saw_missing = false;
    for &(file, _) in &mapped {
        if let Some(uri) = file {
            multiple |= *first_file.get_or_insert(uri) != uri;
        } else {
            saw_missing = true;
        }
    }
    let ambiguous = multiple || (saw_missing && first_file.is_some());

    let mut best: &[usize] = &[];
    let mut override_frames = Vec::new();
    for tr in traces {
        let control = if retain_overrides {
            tr.frames
                .iter()
                .position(|&id| arena[id].kind == "override_definition")
                .unwrap_or(tr.frames.len())
        } else {
            tr.frames.len()
        };
        if control > best.len() {
            best = &tr.frames[..control];
        }
        if retain_overrides {
            for &id in &tr.frames {
                if arena[id].kind == "override_definition" && !override_frames.contains(&id) {
                    override_frames.push(id);
                }
            }
        }
    }

    let origin_uri = if multiple {
        if let Some(&id) = best.last() {
            map_span(map, arena[id].body_span).0
        } else {
            mapped.first().and_then(|row| row.0)
        }
    } else {
        first_file
    };

    let has_shorter = traces.iter().any(|t| if retain_overrides {t.frames.iter().take_while(|&&id|arena[id].kind!="override_definition").count()}else{t.frames.len()} < best.len());
    // Every token sits in a loop, including a one-iteration loop and a loop
    // that also contains an `@#if`. A loop around only part of the equation
    // does not.
    let loop_instance = !traces.is_empty()
        && traces
            .iter()
            .all(|trace| trace.frames.iter().any(|&id| arena[id].kind == "for"));
    let keep_frames = best.len() > 1
        || loop_instance
        || best.iter().any(|&id| arena[id].kind == "override_branch");
    let control_frames = if keep_frames { best } else { &[] };
    let origin_frames = control_frames
        .iter()
        .copied()
        .chain(override_frames)
        .map(|id| {
            let rec = &arena[id];
            let origin = rec;
            let (uri, span) = map_span(
                map,
                if rec.kind.starts_with("override_") {
                    rec.directive_span
                } else {
                    rec.body_span
                },
            );
            OriginFrame {
                origin_span: span,
                origin_uri: own_origin(uri),
                kind: rec.kind.to_string(),
                variable: origin.variable.clone(),
                value: origin.value.clone(),
            }
        })
        .collect();

    let written_span = covering(&mapped, origin_uri);
    let origin_span = match best.last() {
        None => written_span,
        Some(&id) => {
            let innermost = &arena[id];
            if innermost.kind == "for" && has_shorter {
                written_span
            } else {
                map_span(map, innermost.body_span).1
            }
        }
    };

    EquationOrigin {
        index,
        scope_index: index,
        dimension: None,
        block_index: None,
        origin_span,
        origin_uri: own_origin(origin_uri),
        origin_frames,
        written_span,
        ambiguous,
        loop_copy: loop_instance,
    }
}

fn own_origin(uri: Option<&str>) -> Option<String> {
    #[cfg(test)]
    OWNED_ORIGINS.update(|n| n + usize::from(uri.is_some()));
    uri.map(str::to_owned)
}

fn covering(mapped: &[(Option<&str>, Span)], origin_uri: Option<&str>) -> Span {
    let mut start = u32::MAX;
    let mut end = 0u32;
    let mut any = false;
    for (file, span) in mapped {
        if *file != origin_uri {
            continue;
        }
        any = true;
        start = start.min(span.start);
        end = end.max(span.end);
    }
    if any {
        Span { start, end }
    } else {
        Span::default()
    }
}

fn map_span(map: &[SpliceSegment], span: Span) -> (Option<&str>, Span) {
    let Some(seg) = lookup(map, span.start) else {
        return (None, span);
    };
    let delta = span.start.saturating_sub(seg.spliced.start);
    let len = span.end.saturating_sub(span.start);
    let origin = Span {
        start: seg.origin.start + delta,
        end: seg.origin.start + delta + len,
    };
    (seg.file.as_deref(), origin)
}

fn lookup(map: &[SpliceSegment], pos: u32) -> Option<&SpliceSegment> {
    map.get(map.partition_point(|s| s.spliced.end <= pos))
        .filter(|s| pos >= s.spliced.start)
        .or_else(|| map.last().filter(|s| pos == s.spliced.end))
}

#[cfg(test)]
mod parser_reuse_tests {
    use super::*;
    use crate::engine::language::macro_expr::MacroBudget;
    use crate::engine::language::model::Model;
    use crate::engine::language::parser::{PARSE_EXPANDED_BUILDS, parse, parse_with_budget};
    use crate::engine::macro_work::MacroWorkLimit;
    use std::sync::atomic::Ordering;

    #[test]
    fn row_origins_keep_include_ambiguity_without_copying_a_path_per_token() {
        // Missing tokens and two different files are both ambiguous. A
        // loop still chooses its own body for navigation across files.
        use crate::engine::language::lexer::TokenKind;
        for copies in [1, 13, 103] {
            for (files, plain, wrapped, ambiguous) in [
                ([None, None, None], None, None, false),
                (
                    [Some("a"), Some("a"), Some("a")],
                    Some("a"),
                    Some("a"),
                    false,
                ),
                ([None, Some("a"), Some("a")], Some("a"), Some("a"), true),
                (
                    [Some("a"), Some("b"), Some("a")],
                    Some("a"),
                    Some("b"),
                    true,
                ),
                ([None, Some("b"), Some("a")], None, Some("b"), true),
            ] {
                let map: Vec<_> = files
                    .iter()
                    .enumerate()
                    .map(|(i, file)| SpliceSegment {
                        spliced: Span::new(2 * i, 2 * i + 2),
                        origin: Span::new(10 * i, 10 * i + 2),
                        file: file.map(str::to_string),
                        line: 1,
                        evaluation: None,
                    })
                    .collect();
                let tokens: Vec<_> = (0..copies * 3)
                    .map(|i| Token::new(TokenKind::Ident, Span::new(2 * (i % 3), 2 * (i % 3) + 1)))
                    .collect();
                let arena = [FrameRec {
                    kind: "for",
                    directive_span: Span::new(0, 1),
                    body_span: Span::new(2, 4),
                    variable: Some("i".into()),
                    value: Some("1".into()),
                }];
                for (frames, target) in [(vec![], plain), (vec![0], wrapped)] {
                    let traces = vec![TokenTrace { frames }; tokens.len()];
                    OWNED_ORIGINS.set(0);
                    let row = origin_for_row(0, &tokens, &traces, &arena, &map, false);
                    assert_eq!(row.ambiguous, ambiguous, "{files:?}");
                    assert_eq!(row.origin_uri.as_deref(), target, "{files:?}");
                    let mut used = files
                        .iter()
                        .enumerate()
                        .filter(|(_, f)| **f == target)
                        .map(|(i, _)| i * 10);
                    let first = used.next().unwrap();
                    let last = used.next_back().unwrap_or(first);
                    assert_eq!(row.written_span, Span::new(first, last + 1));
                    assert!(
                        OWNED_ORIGINS.get() <= 1 + row.origin_frames.len(),
                        "{} paths for {files:?}",
                        OWNED_ORIGINS.get()
                    );
                }
            }
        }
    }

    #[test]
    fn range_projection_matches_each_written_include_even_after_token_reordering() {
        // Evaluation points, gaps, repeated files and macro rewinds must
        // preserve the old first-hit, clipping and per-segment grouping rules.
        use crate::engine::language::lexer::TokenKind;
        for n in [1, 4, 17, 128] {
            let mut map = Vec::new();
            let mut tokens = Vec::new();
            let mut end = 0;
            for i in 0..n {
                let start = end + i % 3;
                end = start + 1 + i % 5;
                for stop in [start, end] {
                    map.push(SpliceSegment {
                        spliced: Span::new(start, stop),
                        origin: Span::new(10, 10 + stop - start),
                        file: (i % 4 != 0).then(|| format!("part{}.inc", i % 3)),
                        line: 1,
                        evaluation: (stop == start).then(|| "define FLAG=1".into()),
                    });
                }
                tokens.push(Token::new(
                    TokenKind::Ident,
                    Span::new(start.saturating_sub(1), end + 1),
                ));
            }
            for pos in 0..=end as u32 + 1 {
                let expected = map
                    .iter()
                    .find(|s| pos >= s.spliced.start && pos < s.spliced.end)
                    .or_else(|| map.last().filter(|s| pos == s.spliced.end));
                assert_eq!(lookup(&map, pos), expected);
                for width in [0, 1, 4, 11] {
                    let span = Span {
                        start: pos,
                        end: pos + width,
                    };
                    let expected: Vec<_> = map
                        .iter()
                        .filter_map(|s| {
                            Some(WrittenSegment {
                                file: s.file.clone(),
                                span: s.written_intersection(span)?,
                            })
                        })
                        .collect();
                    assert_eq!(map_written_segments(&map, span), expected);
                }
            }
            tokens.reverse();
            tokens.extend_from_within(0..n / 2);
            let expected: Vec<_> = map
                .iter()
                .filter_map(|s| {
                    let span = tokens
                        .iter()
                        .filter_map(|t| s.written_intersection(t.span))
                        .reduce(|a, b| Span {
                            start: a.start.min(b.start),
                            end: a.end.max(b.end),
                        })?;
                    Some(WrittenSegment {
                        file: s.file.clone(),
                        span,
                    })
                })
                .collect();
            SEGMENT_VISITS.set(0);
            assert_eq!(map_token_segments(&map, &tokens), expected);
            assert!(
                SEGMENT_VISITS.get() <= tokens.len() * 5,
                "{n} fragments, {} visits",
                SEGMENT_VISITS.get()
            );
        }
    }

    fn segments(source: &str) -> Vec<SpliceSegment> {
        vec![SpliceSegment {
            spliced: Span::new(0, source.len()),
            file: Some("root.mod".to_string()),
            origin: Span::new(0, source.len()),
            line: 1,
            evaluation: None,
        }]
    }

    fn assert_fallback(source: &str, model: &Model, limit: MacroWorkLimit) -> ExpandReport {
        let map = segments(source);
        let expected =
            expand_report_from_spliced_controlled(source, &map, None, None, limit).unwrap();
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        let actual = expand_report_from_spliced_model_controlled(
            source,
            &map,
            None,
            None,
            limit,
            Some(model),
        )
        .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get),
            1,
            "{source}"
        );
        actual
    }

    #[test]
    fn a_refused_name_keeps_the_exact_partial_map_without_a_second_parse() {
        // A typo stops navigation. It does not change the token stream or
        // justify rerunning a completed parser just to rediscover the refusal.
        for nl in ["\n", "\r\n", "\r"] {
            for statement in [
                "x=oops;",
                "x=ghost+x(-1); x=missing;",
                "x=foo; #foo=1;",
                "@#for i in 1:2\nx=foo@{i};\n@#endfor",
            ] {
                let source = format!("var x;\nmodel;\n{statement}\nend;\n").replace('\n', nl);
                let model = parse(&source);
                let map = segments(&source);
                let nav = NavigationSource::Mapped {
                    text: &source,
                    segments: &map,
                };
                let limit = MacroWorkLimit::default();
                let expected =
                    expand_report_from_spliced_controlled(&source, &map, Some(&nav), None, limit)
                        .unwrap();
                assert!(expected.complete, "{source:?}");
                assert!(!expected.model_map.complete, "{source:?}");
                assert!(!expected.navigation_complete, "{source:?}");
                PARSE_EXPANDED_BUILDS.set(0);
                let actual = expand_report_from_spliced_model_controlled(
                    &source,
                    &map,
                    Some(&nav),
                    None,
                    limit,
                    Some(&model),
                )
                .unwrap();
                assert_eq!(actual, expected, "{source:?}");
                assert_eq!(PARSE_EXPANDED_BUILDS.get(), 0, "{source:?}");
            }
        }
    }

    #[test]
    fn report_falls_back_for_refused_incomplete_and_rewritten_parser_inputs() {
        // Guards reusing refused/recovered facts as a completed report and
        // comparing post-parser tokens as if they were the original stream.
        for source in [
            "@#define bad=missing\nvar y; model; y=0; end;\n",
            "var y; model; y=; end;\n",
            "var y (long_name='line\nbreak'); model; y=0; end;\n",
        ] {
            let model = parse(source);
            assert_fallback(source, &model, MacroWorkLimit::default());
        }
    }

    #[test]
    fn report_keeps_its_own_macro_budget_when_the_effective_pass_stops() {
        // Guards the extra source reservation in the ordinary parse changing
        // the report's independent work stop or complete emitted result.
        let source = "@#for i in 1:3\nvar y@{i};\n@#endfor\nmodel;\n@#for i in 1:3\ny@{i}=0;\n@#endfor\nend;\n";
        let mut budget = MacroBudget::new();
        expand_macros_traced_with_lines_and_evaluations_budget(
            source,
            tokenize(source),
            &[],
            &[],
            &mut budget,
        );
        let macro_work = budget.work_limit().get() - budget.remaining_work();
        let limit = MacroWorkLimit::new((macro_work + source.len() - 1) as u64).unwrap();
        let model = parse_with_budget(source, &mut MacroBudget::with_limit(limit, None));
        assert!(model.macro_incomplete());
        let report = assert_fallback(source, &model, limit);
        assert!(report.complete);
        assert_eq!(report.n_equations, 3);
        let complete_model = parse(source);
        assert_fallback(source, &complete_model, limit);
    }

    #[test]
    fn equal_source_with_different_replay_context_takes_the_fallback() {
        // Guards source equality bypassing changed macro input, including
        // emitted comments that ordinary lexer tokens do not retain.
        for source in [
            "@#for value in [1]\nvar y; model; y=@{value}; end;\n@#endfor\n",
            "@#for value in [1]\nvar y; model; y=0; end; // @{value}\n@#endfor\n",
        ] {
            let replay = |value| {
                let input = crate::engine::language::macro_expr::encode_replay_value(
                    &crate::engine::language::macro_expand::MacroVal::Array(vec![
                        crate::engine::language::macro_expand::MacroVal::Real(value),
                    ]),
                    &mut MacroBudget::new(),
                )
                .unwrap();
                format!(
                    "{}{input}",
                    crate::engine::language::macro_expand::FOR_INPUT_PREFIX
                )
            };
            let evaluation = crate::engine::language::macro_expand::MacroReplay {
                span: Span::new(0, 0),
                directive: replay(1.0),
            };
            let model = crate::engine::language::parser::parse_with_lines_and_evaluations(
                source,
                &[],
                &[evaluation],
            );
            assert!(model.parse_completed && !model.macro_incomplete());
            let mut map = segments(source);
            map.insert(
                0,
                SpliceSegment {
                    spliced: Span::new(0, 0),
                    file: Some("root.mod".to_string()),
                    origin: Span::new(0, 0),
                    line: 1,
                    evaluation: Some(replay(2.0)),
                },
            );
            let expected = expand_report_from_spliced_controlled(
                source,
                &map,
                None,
                None,
                MacroWorkLimit::default(),
            )
            .unwrap();
            assert!(expected.complete && expected.model_map.complete);
            PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
            let actual = expand_report_from_spliced_model_controlled(
                source,
                &map,
                None,
                None,
                MacroWorkLimit::default(),
                Some(&model),
            )
            .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 1);
        }
    }

    #[test]
    fn report_rejects_an_interrupted_parse_and_still_obeys_cancellation() {
        // Guards a canceled core parse with no macro stop reason poisoning
        // later report reuse, and reuse bypassing the current stop signal.
        let source = "var y; model; y=y(-1); end;\n";
        let flag = Arc::new(AtomicBool::new(false));
        crate::engine::control::cancel_after(&flag, 0);
        let interrupted = parse_expanded_controlled(
            source,
            tokenize(source),
            Some(flag.clone()),
            MacroWorkLimit::default(),
        );
        assert!(!interrupted.parse_completed);
        assert!(!interrupted.macro_incomplete());
        flag.store(false, Ordering::Relaxed);
        assert_fallback(source, &interrupted, MacroWorkLimit::default());
        let model = parse(source);
        let map = segments(source);
        flag.store(true, Ordering::Relaxed);
        assert!(
            expand_report_from_spliced_model_controlled(
                source,
                &map,
                None,
                Some(flag.clone()),
                MacroWorkLimit::default(),
                Some(&model)
            )
            .is_err()
        );
        flag.store(false, Ordering::Relaxed);
        let mut budget = MacroBudget::new();
        let (tokens, ..) = expand_macros_traced_with_lines_and_evaluations_budget(
            source,
            tokenize(source),
            &[],
            &[],
            &mut budget,
        );
        let result = crate::engine::control::run(Some(flag.clone()), || {
            crate::engine::control::cancel_after(&flag, 0);
            same_completed_parser_input(&model, source, &tokens, MacroWorkLimit::default())
        });
        assert!(result.is_err());
    }

    #[test]
    fn a_single_ordered_source_maps_equation_endpoints_once() {
        // The renderer already sees every token. Rewalking a long row for
        // its statement, anchor and active equation must not multiply work.
        // An empty trailing splice keeps all coordinates but forces the
        // general path, including on loop copies and syntactic recovery.
        for shift in [0, 41] {
            let mut short = None;
            for count in [1, 9, 67] {
                let terms = " + rho*y(-1)".repeat(count);
                for body in [
                    format!("y=1{terms};"),
                    format!("@#for j in 1:2\ny=@{{j}}{terms};\n@#endfor"),
                    format!("y=1{terms}+;"),
                ] {
                    let text =
                        format!("// π\nvar y; parameters rho; rho=0.5;\nmodel;\n{body}\nend;");
                    let end = text.len();
                    let segment = SpliceSegment {
                        spliced: Span::new(0, end),
                        file: Some("model.mod".into()),
                        origin: Span::new(shift, shift + end),
                        line: 1,
                        evaluation: None,
                    };
                    let empty = SpliceSegment {
                        spliced: Span::new(end, end),
                        origin: Span::new(shift + end, shift + end),
                        ..segment.clone()
                    };
                    let reference =
                        expand_report_from_spliced(&text, &[segment.clone(), empty], None);
                    MAPPED_TOKENS.set(0);
                    let actual = expand_report_from_spliced(&text, &[segment], None);
                    assert_eq!(actual, reference, "{shift} {count} {body}");
                    if body.starts_with("y=1") && !body.ends_with("+;") {
                        assert!(actual.model_map.complete && actual.navigation_complete);
                        assert_eq!(actual.origins.len(), 1);
                        let work = MAPPED_TOKENS.get();
                        assert_eq!(*short.get_or_insert(work), work, "{shift} {count}");
                    }
                }
            }
        }
    }

    #[test]
    fn matching_navigation_keeps_every_origin_without_mapping_the_tokens_again() {
        // A preview must not map a second copy of the same model. It still
        // needs each macro instance and the separate written anchor.
        for count in [1, 3, 19] {
            for wrap in [false, true] {
                let body = if wrap {
                    format!("@#for i in 1:{count}\ny=y(-1)+@{{i}};\n@#endfor\n")
                } else {
                    "y=y(-1)+1;\n".repeat(count)
                };
                let source = format!("var y;\nmodel;\n{body}end;\n");
                let mid = source.find("(-1)").unwrap();
                let map: Vec<_> = [(0, mid), (mid, source.len())]
                    .into_iter()
                    .map(|(start, end)| SpliceSegment {
                        spliced: Span::new(start, end),
                        origin: Span::new(start, end),
                        file: Some("root.mod".into()),
                        line: 1,
                        evaluation: None,
                    })
                    .collect();
                SEGMENT_VISITS.set(0);
                let blind =
                    expand_report_from_spliced(&source, &map, Some(&NavigationSource::Unavailable));
                let work = SEGMENT_VISITS.get();
                assert!(!blind.navigation_complete);
                for navigation in [
                    None,
                    Some(NavigationSource::Mapped {
                        text: &source,
                        segments: &map,
                    }),
                ] {
                    SEGMENT_VISITS.set(0);
                    let full = expand_report_from_spliced(&source, &map, navigation.as_ref());
                    assert!(full.navigation_complete, "{source}");
                    assert_eq!(full.model_map, blind.model_map);
                    assert_eq!(full.navigation.len(), count);
                    assert_eq!(full.origins, blind.origins);
                    for (row, original) in full.navigation.iter().zip(&full.model_map.equations) {
                        assert_eq!(row.equation.source.segments, original.source.segments);
                        assert_eq!(row.equation.source.anchor, original.source.anchor);
                        assert!(row.equation.source.origin_frames.is_empty());
                        assert_eq!(!row.macro_frames.is_empty(), wrap);
                    }
                    // Loop previews additionally map the loop directive
                    // and body once per frame, independent of row mapping.
                    let frame_work: usize = full
                        .navigation
                        .iter()
                        .flat_map(|r| &r.macro_frames)
                        .map(|f| f.directive_segments.len() + f.body_segments.len())
                        .sum();
                    assert_eq!(SEGMENT_VISITS.get(), work + frame_work, "{source}");
                }
            }
        }
    }

    #[test]
    fn report_keeps_the_independent_navigation_parse() {
        // Guards a verified core stream skipping the separate navigation
        // projection when its exact text and written segments differ.
        let source = "var y; model; y=y(-1); end;\n";
        let navigation = "var y;\nmodel;\ny = y(-1);\nend;\n";
        let model = parse(source);
        let map = segments(source);
        let written = NavigationSource::Mapped {
            text: navigation,
            segments: &segments(navigation),
        };
        let expected = expand_report_from_spliced_controlled(
            source,
            &map,
            Some(&written),
            None,
            MacroWorkLimit::default(),
        )
        .unwrap();
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        let actual = expand_report_from_spliced_model_controlled(
            source,
            &map,
            Some(&written),
            None,
            MacroWorkLimit::default(),
            Some(&model),
        )
        .unwrap();
        assert_eq!(actual, expected);
        assert!(actual.navigation_complete);
        assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 1);
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    #[test]
    fn fatal_prefix_uses_the_same_compact_join() {
        let text = "var y; model; y=0; end;\n";
        assert_eq!(
            compact_emitted_prefix(text),
            expand_report(text).effective_text
        );
    }

    #[test]
    fn fatal_prefix_does_not_execute_generated_macro_markers() {
        for marker in ["@#echo 123", "@#define x=1", "@{missing}"] {
            let prefix = format!("{marker}\nvar y; model; y=0; end;\n");
            let compact = compact_emitted_prefix(&prefix);
            assert!(
                compact.starts_with(&format!("{marker}\nvar y")),
                "{compact}"
            );
        }
    }
}
