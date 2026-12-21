//! Native recursive-descent parser over the token stream.

use std::collections::{BTreeMap, HashMap, HashSet, hash_map::Entry};
use std::ops::Range;
use std::sync::{Arc, atomic::AtomicBool};

use crate::engine::language::constructor::{
    ConstructorContext, ConstructorTree, DataTreeScope, NodeId,
};
use crate::engine::language::expr::{BinOp, ExprId, ExprKind, ExprTable, UnOp};
use crate::engine::language::intern::{Interner, Name};
use crate::engine::language::lexer::{Token, TokenKind, tokenize};
use crate::engine::language::model::{
    Assignment, CalibrationRange, ConditionalForecastPath, ConditionalForecastPaths,
    ConstructorReceipt, DataStatement, Decl, DottedHead, DottedKind, DottedStatement, Equation,
    EstimationStatement, FamilyOption, FamilyValueKind, Init2ShocksBlock, Init2ShocksRow,
    IrfCalibrationBlock, IrfCalibrationRow, MatchedIrfsBlock, MatchedIrfsRow, MatchedIrfsWeight,
    MatchedIrfsWeightsBlock, MatchedMoment, Model, MomStatement, MomSyntax, MomentCalibrationBlock,
    MomentCalibrationRow, MsStatement, ObservationTrendRow, OptimWeight, ParseIssue,
    ParseIssueKind, ShapeRefuse, ShockGroup, ShockGroupBlock, SvarEquation, SvarIdentification,
    SvarIdentificationElement, WrittenExpression,
};
use crate::engine::language::model::{
    ChangeTypeKind, ChangeTypeStmt, CommandSymbol, Complementarity, ComplementarityTriple,
    DeprecatedOption, DerivSpec, EquationSurgery, EstimatedNameRole, EstimatedParam,
    EstimatedParamKind, EstimationDsgeVarStmt, ExternalFunctionStmt, GenerateIrfsElement,
    HeterogeneityCommand, HeterogeneityCommandKind, HeterogeneityDimension, HeterogeneityOption,
    HeterogeneousModelBlock, HistvalEntry, HomotopyRow, IncludeDirective, IncludePathDirective,
    MacroDirective, MacroInterp, NonstationaryVar, ObservedVar, OccbinConstraint, OccbinExpr,
    OsrBound, PolicyCommand, PolicyCommandStatement, PolicyInstrumentUse, PrunedInitialization,
    RamseyConstraint, RemovedEquation, ShockKind, ShockStmt, ShocksSemiFamily, SurgeryExit,
    SurgeryKind, SymbolTypeEvent, TrendVar, VarRemovedName,
};
use crate::engine::language::model::{
    FunctionCall, NamedSlot, NamedSlotKind, NamedSlotOwner, SubsampleUse, TokenOrigins,
};
use crate::engine::language::span::{Span, SpanCoverage};

pub(crate) mod expression_boundary;
use expression_boundary::PowerRow;
mod pac_parser;
mod resid_parser;
mod shock_parser;
mod statement_keywords;

#[cfg(any(test, feature = "mcp-perf"))]
thread_local! {
    pub(crate) static PARSE_EXPANDED_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static TAG_MATCH_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static LOCAL_NAME_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static DECLARATION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static PARAMETER_FOLDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn parse(text: &str) -> Model {
    parse_with_lines(text, &[]).into_editable()
}

pub(crate) fn parse_with_lines(
    text: &str,
    line_segments: &[(crate::engine::language::span::Span, u32)],
) -> Model {
    parse_with_lines_and_evaluations(text, line_segments, &[])
}

pub(crate) fn parse_with_lines_and_evaluations(
    text: &str,
    line_segments: &[(crate::engine::language::span::Span, u32)],
    evaluations: &[crate::engine::language::macro_expand::MacroReplay],
) -> Model {
    parse_with_lines_and_evaluations_budget(
        text,
        line_segments,
        evaluations,
        &mut crate::engine::language::macro_expr::MacroBudget::new(),
    )
}

/// Parse a loaded child while charging its work to the root include walk.
pub(crate) fn parse_with_budget(
    text: &str,
    budget: &mut crate::engine::language::macro_expr::MacroBudget,
) -> Model {
    parse_with_lines_and_evaluations_budget(text, &[], &[], budget)
}

pub(crate) fn parse_with_lines_and_evaluations_budget(
    text: &str,
    line_segments: &[(crate::engine::language::span::Span, u32)],
    evaluations: &[crate::engine::language::macro_expand::MacroReplay],
    budget: &mut crate::engine::language::macro_expr::MacroBudget,
) -> Model {
    parse_configured_with_budget(text, line_segments, evaluations, budget, None, None)
}

pub(crate) fn parse_configured_with_budget(
    text: &str,
    line_segments: &[(crate::engine::language::span::Span, u32)],
    evaluations: &[crate::engine::language::macro_expand::MacroReplay],
    budget: &mut crate::engine::language::macro_expr::MacroBudget,
    context: Option<Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    cached_source: Option<Arc<crate::engine::language::macro_source::MacroSource>>,
) -> Model {
    parse_configured_capturing(
        text,
        line_segments,
        evaluations,
        budget,
        context,
        ParseReuse {
            source: cached_source,
            previous: None,
            keep_model_names: false,
        },
        None,
    )
}

mod reuse;
pub(crate) use reuse::ReusableBody;

#[derive(Default)]
pub(crate) struct ParseReuse {
    pub source: Option<Arc<crate::engine::language::macro_source::MacroSource>>,
    pub previous: Option<ReusableBody>,
    pub keep_model_names: bool,
}

pub(crate) fn parse_configured_capturing(
    text: &str,
    line_segments: &[(Span, u32)],
    evaluations: &[crate::engine::language::macro_expand::MacroReplay],
    budget: &mut crate::engine::language::macro_expr::MacroBudget,
    context: Option<Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    reuse: ParseReuse,
    capture: Option<&mut Option<crate::engine::language::macro_expand::CompletedMacroTrace>>,
) -> Model {
    // Reserve source work before normalization, raw token allocation, or the
    // independent written-macro scan. A refused guard copies no source text.
    if let Err(crate::engine::language::macro_expand::MacroEvalError::Limit(limit)) =
        budget.spend_work(text.len().max(1))
    {
        let span = Span::new(0, 0);
        return Model {
            analysis_context: context,
            macro_work_limit: budget.work_limit(),
            macro_incomplete_span: Some(span),
            incomplete_reasons: vec![crate::engine::language::macro_expand::IncompleteReason {
                span,
                code: "I211",
                message: crate::engine::language::macro_expand::i211_limit_message(
                    limit,
                    budget.work_limit(),
                ),
                limit_name: Some(limit),
                limit_ceiling: budget.limit_ceiling(limit),
            }],
            ..Model::default()
        };
    }
    let macro_source = match reuse.source {
        Some(source) => source,
        None => match crate::engine::language::macro_source::MacroSource::build(
            Arc::new(text.to_owned()),
            budget,
        ) {
            Ok(source) => source,
            Err(crate::engine::language::macro_expand::MacroEvalError::Limit(limit)) => {
                return Model {
                    analysis_context: context,
                    macro_work_limit: budget.work_limit(),
                    macro_incomplete_span: Some(Span::default()),
                    incomplete_reasons: vec![
                        crate::engine::language::macro_expand::IncompleteReason {
                            span: Span::default(),
                            code: "I211",
                            message: crate::engine::language::macro_expand::i211_limit_message(
                                limit,
                                budget.work_limit(),
                            ),
                            limit_name: Some(limit),
                            limit_ceiling: budget.limit_ceiling(limit),
                        },
                    ],
                    ..Model::default()
                };
            }
            Err(_) => {
                return Model {
                    analysis_context: context,
                    ..Model::default()
                };
            }
        },
    };
    let source = macro_source.normalized.as_str();
    let previous = reuse
        .previous
        .filter(|_| {
            context.is_none()
                && line_segments.is_empty()
                && evaluations.is_empty()
                && macro_source.is_plain()
        })
        .and_then(|previous| previous.recover(&macro_source));
    let (includes, includepaths, macro_directives, macro_interps) =
        collect_include_dirs(source, &macro_source.tokens);
    let (tokens, macro_type_errors, macro_incomplete_span, incomplete_reasons, discarded) =
        crate::engine::language::macro_expand::expand_macros_with_status_configured(
            source,
            line_segments,
            evaluations,
            budget,
            context.clone(),
            Some(&macro_source),
            capture,
        );
    let mut model = if let Some(mut previous) = previous
        && macro_type_errors.is_empty()
        && macro_incomplete_span.is_none()
        && incomplete_reasons.is_empty()
        && discarded.is_empty()
        && ReusableBody::refresh_tokens(&mut previous, &tokens)
    {
        previous.source.clear();
        previous.source.push_str(source);
        previous
    } else {
        parse_execution(
            source,
            Arc::unwrap_or_clone(tokens),
            budget.cancellation(),
            budget.work_limit(),
            context,
            (!discarded.is_empty()).then(|| Arc::from(discarded)),
            reuse.keep_model_names
                && macro_type_errors.is_empty()
                && macro_incomplete_span.is_none(),
        )
    };
    model.macro_source = Some(macro_source);
    model.includes = includes;
    model.includepaths = includepaths;
    model.macro_directives = macro_directives;
    model.macro_interps = macro_interps;
    model.macro_type_errors = macro_type_errors;
    model.macro_incomplete_span = macro_incomplete_span;
    model.incomplete_reasons = incomplete_reasons;
    model
}

#[cfg(test)]
pub(crate) fn parse_expanded(src: &str, tokens: Vec<Token>) -> Model {
    parse_expanded_controlled(src, tokens, None, Default::default())
}

pub(crate) fn parse_expanded_controlled(
    src: &str,
    tokens: Vec<Token>,
    cancellation: Option<Arc<AtomicBool>>,
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
) -> Model {
    parse_expanded_context_controlled(src, tokens, cancellation, macro_work_limit, None, None)
}

pub(crate) fn parse_expanded_context_controlled(
    src: &str,
    tokens: Vec<Token>,
    cancellation: Option<Arc<AtomicBool>>,
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    context: Option<Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    discarded: Option<Arc<[Span]>>,
) -> Model {
    parse_execution(
        src,
        tokens,
        cancellation,
        macro_work_limit,
        context,
        discarded,
        false,
    )
}

fn parse_execution(
    src: &str,
    tokens: Vec<Token>,
    cancellation: Option<Arc<AtomicBool>>,
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    context: Option<Arc<crate::engine::analysis_configuration::MacroExecutionInputs>>,
    discarded: Option<Arc<[Span]>>,
    keep_model_names: bool,
) -> Model {
    #[cfg(any(test, feature = "mcp-perf"))]
    PARSE_EXPANDED_BUILDS.with(|builds| builds.set(builds.get() + 1));
    let cancellation = cancellation.or_else(crate::engine::control::current);
    let mut p = Parser {
        cancellation,
        src,
        token_origins: TokenOrigins::Identity(tokens.len()),
        tokens,
        i: 0,
        intern: Interner::default(),
        model: Model {
            analysis_context: context,
            macro_discarded: discarded,
            macro_work_limit,
            ..Model::default()
        },
        symbol_roles: HashMap::new(),
        folded_assignments: 0,
        known_params: HashMap::new(),
        generated_policy_discount: None,
        constructors: ConstructorTree::default(),
        constructed: ExprTable::default(),
        constructor_spans: ExprTable::default(),
        refused_constructors: HashSet::new(),
        constructor_context: DataTreeScope::Dynamic,
        constructor_locals: HashMap::new(),
        local_mentions: LocalMentions::default(),
        in_constructor_target: false,
        path_context: None,
        path_call_refs: HashMap::new(),
        verbatim_ranges: Vec::new(),
        raw_comment_checkpoints: None,
        native_ranges: Vec::new(),
        initial_source_cursor: 0,
        completed_block_separator: None,
        refused_row_ends: HashSet::new(),
        deferred_end_refusals: HashSet::new(),
        symbol_list_id: 1,
        in_model: false,
        in_equation_body: false,
        nonassociative_power: false,
        ungrouped_power_refusals: 0,
        in_native_assignment: false,
        in_steady_state_rhs: false,
        steady_state_read_refused: false,
        in_dynare_block: false,
        in_epilogue: false,
        model_function_context: false,
        model_expression_command: "",
        in_model_call_args: false,
        supplemental_names: HashMap::new(),
    };
    p.model.history.local_reads = Some(Vec::new());
    p.model.history.dimensions = Some(HashMap::new());
    p.parse_file();
    if !p.cancelled() {
        p.record_double_quoted_strings();
    }
    p.model
        .exogenous
        .extend(p.model.deterministic_exogenous.iter().cloned());
    p.model
        .exogenous
        .sort_by_key(|d| (d.span.start, d.span.end));
    if !p.cancelled() {
        let blocks = std::cell::OnceCell::new();
        p.record_keyword_typos(&blocks);
        if !p.cancelled() {
            p.record_missing_assign_semis(&blocks);
        }
    }
    if keep_model_names && !p.cancelled() {
        p.keep_model_names();
    }
    p.model.parse_completed = !p.cancelled();
    let Parser {
        intern,
        mut model,
        tokens,
        token_origins,
        ..
    } = p;
    model.source = src.to_string();
    model.intern = intern;
    model.expanded_tokens = tokens;
    model.expanded_token_origins = token_origins;
    model
}

struct TopOption {
    token_index: usize,
    active_tokens: std::ops::Range<usize>,
    ident: String,
    span: Span,
    eq: bool,
    value_lex: String,
    value_span: Span,
}

/// One option value read for a family statement record.
struct FamilyValue {
    kind: FamilyValueKind,
    span: Span,
    text: String,
    names: Vec<(Name, Span)>,
    /// Token offset after the value.
    next: usize,
}

impl FamilyValue {
    /// A bare flag: no value text. `span` is the option name's span, matching
    /// `FamilyOption::value_span`'s documented meaning.
    fn empty(span: Span, next: usize) -> Self {
        Self {
            kind: FamilyValueKind::Flag,
            span,
            text: String::new(),
            names: Vec::new(),
            next,
        }
    }
}
struct ParsedTag {
    endogenous: Option<(Name, Span, usize)>,
    static_tag: bool,
    dynamic_tag: bool,
    flags: Vec<String>,
    map: BTreeMap<String, String>,
    twice: Vec<(String, Span)>,
}

fn parse_int_lexeme(lex: &str) -> Option<i32> {
    lex.parse::<i32>().ok()
}

/// Built only for change_type. The constructor and surgery logs are
/// append-only. Declaration lists can shrink between separate commands.
#[derive(Default)]
struct TypeChangeInputs {
    nodes: usize,
    exits: usize,
    used: Vec<bool>,
    listed: Vec<bool>,
    end: Option<usize>,
}

fn change_type_kind(lex: &str) -> Option<ChangeTypeKind> {
    if lex.eq_ignore_ascii_case("parameters") {
        Some(ChangeTypeKind::Parameters)
    } else if lex.eq_ignore_ascii_case("var") {
        Some(ChangeTypeKind::Var)
    } else if lex.eq_ignore_ascii_case("varexo_det") {
        Some(ChangeTypeKind::VarexoDet)
    } else if lex.eq_ignore_ascii_case("varexo") {
        Some(ChangeTypeKind::Varexo)
    } else {
        None
    }
}

fn change_type_event_kind(kind: ChangeTypeKind) -> crate::engine::language::model::SymbolKind {
    match kind {
        ChangeTypeKind::Parameters => crate::engine::language::model::SymbolKind::Parameters,
        ChangeTypeKind::Var => crate::engine::language::model::SymbolKind::Var,
        ChangeTypeKind::Varexo => crate::engine::language::model::SymbolKind::Varexo,
        ChangeTypeKind::VarexoDet => crate::engine::language::model::SymbolKind::VarexoDet,
    }
}

fn take_named_decl(list: &mut Vec<Decl>, name: Name, kept: &mut Option<Decl>) {
    let mut i = 0;
    while i < list.len() {
        if list[i].name == name {
            if kept.is_none() {
                *kept = Some(list[i].clone());
            }
            list.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Commands whose `(?)` option list may carry `with_epilogue`.
fn is_decomposition_command(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("shock_decomposition")
        || cmd.eq_ignore_ascii_case("realtime_shock_decomposition")
        || cmd.eq_ignore_ascii_case("initial_condition_decomposition")
}

fn is_trailing_symbol_command(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("stoch_simul")
        || cmd.eq_ignore_ascii_case("estimation")
        || cmd.eq_ignore_ascii_case("calib_smoother")
        || cmd.eq_ignore_ascii_case("ms_irf")
        || cmd.eq_ignore_ascii_case("plot_conditional_forecast")
        || cmd.eq_ignore_ascii_case("forecast")
        || cmd.eq_ignore_ascii_case("rplot")
        || cmd.eq_ignore_ascii_case("dynasave")
        || cmd.eq_ignore_ascii_case("dynatype")
        || cmd.eq_ignore_ascii_case("shock_decomposition")
        || cmd.eq_ignore_ascii_case("realtime_shock_decomposition")
        || cmd.eq_ignore_ascii_case("initial_condition_decomposition")
        || cmd.eq_ignore_ascii_case("plot_shock_decomposition")
        || cmd.eq_ignore_ascii_case("squeeze_shock_decomposition")
}

fn handed_option_command(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("forecast")
        || cmd.eq_ignore_ascii_case("shock_decomposition")
        || cmd.eq_ignore_ascii_case("realtime_shock_decomposition")
        || cmd.eq_ignore_ascii_case("initial_condition_decomposition")
        || cmd.eq_ignore_ascii_case("plot_shock_decomposition")
}

/// The internal option name 7.2's twice-refusal prints (`option check.tolf
/// declared twice` on a repeated `tolf`; `DynareBison.yy` maps each `o_` rule).
/// `heterogeneity_solve` and `heterogeneity_simulate` options map to their
/// written names.
fn hetero_option_path(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "filename" => "steady_state_file_name".to_string(),
        "variable" => "steady_state_variable_name".to_string(),
        "tolf" => "check.tolf".to_string(),
        "forward_max_iter" => "forward.max_iter".to_string(),
        "forward_tol" => "forward.tol".to_string(),
        "forward_check_every" => "forward.check_every".to_string(),
        "forward_verbosity" => "forward.verbosity".to_string(),
        "time_iteration_max_iter" => "time_iteration.max_iter".to_string(),
        "time_iteration_tol" => "time_iteration.tol".to_string(),
        "time_iteration_learning_rate" => "time_iteration.learning_rate".to_string(),
        "time_iteration_verbosity" => "time_iteration.verbosity".to_string(),
        "time_iteration_solver_tolf" => "time_iteration.solver_tolf".to_string(),
        "time_iteration_solver_tolx" => "time_iteration.solver_tolx".to_string(),
        "time_iteration_solver_factor" => "time_iteration.solver_factor".to_string(),
        "time_iteration_solver_max_iter" => "time_iteration.solver_max_iter".to_string(),
        "time_iteration_solver_stop_on_error" => "time_iteration.solver_stop_on_error".to_string(),
        "time_iteration_early_stopping" => "time_iteration.early_stopping".to_string(),
        "calibration_tolf" => "calibration.tolf".to_string(),
        "calibration_max_iter" => "calibration.max_iter".to_string(),
        "calibration_verbosity" => "calibration.verbosity".to_string(),
        "calibration_target_equations" => "calibration.target_equations".to_string(),
        "tex" => "TeX".to_string(),
        "irf_plot_threshold" => "impulse_responses.plot_threshold".to_string(),
        "print" | "noprint" => "noprint".to_string(),
        other => other.to_string(),
    }
}

fn date_option_consumer(command: &str, option: &str) -> bool {
    let name = option.to_ascii_lowercase();
    let first_last_obs = matches!(name.as_str(), "first_obs" | "last_obs");
    let simulation_bound = matches!(
        name.as_str(),
        "first_simulation_period" | "last_simulation_period"
    );
    let plot_date = matches!(name.as_str(), "plot_init_date" | "plot_end_date");
    if command.eq_ignore_ascii_case("data") {
        first_last_obs
    } else if command.eq_ignore_ascii_case("histval_file") {
        first_last_obs || name == "first_simulation_period"
    } else if command.eq_ignore_ascii_case("initval_file") {
        first_last_obs || simulation_bound
    } else if command.eq_ignore_ascii_case("perfect_foresight_setup")
        || command.eq_ignore_ascii_case("perfect_foresight_with_expectation_errors_setup")
    {
        simulation_bound
    } else if command.eq_ignore_ascii_case("plot_shock_decomposition")
        || command.eq_ignore_ascii_case("initial_condition_decomposition")
    {
        plot_date
    } else {
        false
    }
}

/// Flex returns these 7.2 option words as tokens in a trailing symbol list.
/// The 03b handoff found them being misreported as undeclared names.
fn reserved_trailing_option_error(word: &str) -> Option<&'static str> {
    Some(match word.to_ascii_lowercase().as_str() {
        "nograph" => "syntax error, unexpected NOGRAPH",
        "conf_sig" => "syntax error, unexpected CONF_SIG",
        "periods" => "syntax error, unexpected PERIODS",
        "datafile" => "syntax error, unexpected DATAFILE",
        "type" => "syntax error, unexpected TYPE",
        "detail_plot" => "syntax error, unexpected DETAIL_PLOT",
        "colormap" => "syntax error, unexpected COLORMAP",
        "with_epilogue" => "syntax error, unexpected WITH_EPILOGUE",
        "parameter_set" => "syntax error, unexpected PARAMETER_SET",
        "graph_format" => "syntax error, unexpected GRAPH_FORMAT",
        "nodisplay" => "syntax error, unexpected NODISPLAY",
        "fig_name" => "syntax error, unexpected FIG_NAME",
        "first_obs" => "syntax error, unexpected FIRST_OBS",
        "last_obs" => "syntax error, unexpected LAST_OBS",
        "init_state" => "syntax error, unexpected INIT_STATE",
        "nobs" => "syntax error, unexpected NOBS",
        _ => return None,
    })
}

/// The three words the pin's grammar keys a dotted statement's body on.
fn is_dotted_body_word(word: &str) -> bool {
    word.eq_ignore_ascii_case("prior")
        || word.eq_ignore_ascii_case("options")
        || word.eq_ignore_ascii_case("subsamples")
}

/// One family `;` statement whose grammar production requires its `(…)` list.
/// `plot_conditional_forecast` requires the trailing symbol list instead.
fn requires_option_list(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("data")
        || cmd.eq_ignore_ascii_case("markov_switching")
        || cmd.eq_ignore_ascii_case("svar")
        || cmd.eq_ignore_ascii_case("conditional_forecast")
}

fn requires_symbol_list(cmd: &str) -> bool {
    cmd.eq_ignore_ascii_case("plot_conditional_forecast")
}

fn top_options(tokens: &[Token], src: &str, from: usize, to: usize) -> Vec<TopOption> {
    let mut out = Vec::new();
    let mut i = from;
    let mut depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut want_option = false;
    let end = to.min(tokens.len());
    while i < end {
        match tokens[i].kind {
            TokenKind::LParen => {
                depth += 1;
                if depth == 1 {
                    want_option = true;
                }
                i += 1;
            }
            TokenKind::RParen => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            TokenKind::LBrack => {
                bracket_depth += 1;
                i += 1;
            }
            TokenKind::RBrack => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            TokenKind::Comma if depth == 1 && bracket_depth == 0 => {
                want_option = true;
                i += 1;
            }
            TokenKind::Ident if depth == 1 && bracket_depth == 0 && want_option => {
                want_option = false;
                let token_index = i;
                let ident = tokens[i].text(src).to_string();
                let span = tokens[i].span;
                i += 1;
                let eq = i < end && tokens[i].kind == TokenKind::Eq;
                let mut value_lex = String::new();
                let mut value_span = span;
                if eq {
                    i += 1;
                    if i < end {
                        match tokens[i].kind {
                            TokenKind::Comma | TokenKind::RParen => {}
                            TokenKind::LParen => {
                                value_span = tokens[i].span;
                                let mut d = 1;
                                i += 1;
                                while i < end && d > 0 {
                                    match tokens[i].kind {
                                        TokenKind::LParen => d += 1,
                                        TokenKind::RParen => d -= 1,
                                        _ => {}
                                    }
                                    i += 1;
                                }
                            }
                            _ => {
                                value_lex = tokens[i].text(src).to_string();
                                value_span = tokens[i].span;
                                i += 1;
                            }
                        }
                    }
                }
                out.push(TopOption {
                    token_index,
                    active_tokens: token_index..i,
                    ident,
                    span,
                    eq,
                    value_lex,
                    value_span,
                });
                // Some opener productions concatenate bare flags without commas
                // (`mshocks(overwrite overwrite)` is a duplicate-option refuse).
                if !eq {
                    want_option = true;
                } else if i + 1 < end
                    && tokens[i].kind == TokenKind::Ident
                    && tokens[i + 1].kind == TokenKind::Eq
                    && tokens[i].span.start > value_span.end
                {
                    // Shock/path opener options can also be separated by space.
                    // Require a fresh `name=` after a gap so a DATE suffix like
                    // `2000Q1` is not mistaken for an option name.
                    want_option = true;
                }
            }
            _ => i += 1,
        }
    }
    out
}

const UNARY_BP: u8 = 7;

fn infix_binding(kind: TokenKind, nonassociative_power: bool) -> Option<(u8, u8, BinOp)> {
    match kind {
        TokenKind::Plus => Some((3, 4, BinOp::Add)),
        TokenKind::Minus => Some((3, 4, BinOp::Sub)),
        TokenKind::Star => Some((5, 6, BinOp::Mul)),
        TokenKind::Slash => Some((5, 6, BinOp::Div)),
        TokenKind::Caret => Some((9, if nonassociative_power { 10 } else { 8 }, BinOp::Pow)),
        TokenKind::Lt => Some((1, 2, BinOp::Lt)),
        TokenKind::Gt => Some((1, 2, BinOp::Gt)),
        TokenKind::Le => Some((1, 2, BinOp::Le)),
        TokenKind::Ge => Some((1, 2, BinOp::Ge)),
        TokenKind::EqEq => Some((1, 2, BinOp::EqEq)),
        TokenKind::Ne => Some((1, 2, BinOp::Ne)),
        _ => None,
    }
}

/// Static copy of Python `_KEYWORD_TYPO_MAP`.
const KEYWORD_TYPO_MAP: &[(&str, &str)] = &[
    ("mdoel", "model"),
    ("modle", "model"),
    ("modl", "model"),
    ("modelo", "model"),
    ("mdel", "model"),
    ("moel", "model"),
    ("modeel", "model"),
    ("moedl", "model"),
    ("mmodel", "model"),
    ("modell", "model"),
    ("paramters", "parameters"),
    ("parametrs", "parameters"),
    ("paramaters", "parameters"),
    ("paremeters", "parameters"),
    ("parametres", "parameters"),
    ("paraemters", "parameters"),
    ("paramteres", "parameters"),
    ("parmaeters", "parameters"),
    ("prameters", "parameters"),
    ("parmeters", "parameters"),
    ("parametes", "parameters"),
    ("parametera", "parameters"),
    ("paramter", "parameters"),
    ("parametr", "parameters"),
    ("variable", "var"),
    ("vars", "var"),
    ("vasr", "var"),
    ("varexoo", "varexo"),
    ("varrexo", "varexo"),
    ("vaarexo", "varexo"),
    ("varxeo", "varexo"),
    ("vaxero", "varexo"),
    ("varexo0", "varexo"),
    ("shokcs", "shocks"),
    ("shcoks", "shocks"),
    ("shokc", "shocks"),
    ("schocks", "shocks"),
    ("shoks", "shocks"),
    ("initvla", "initval"),
    ("inival", "initval"),
    ("intivals", "initval"),
    ("initvall", "initval"),
    ("initavl", "initval"),
    ("staedy", "steady"),
    ("steday", "steady"),
];

const ASSIGN_FOLLOWERS: &[&str] = &[
    "model",
    "model_remove",
    "model_replace",
    "var",
    "var_remove",
    "varexo",
    "varexo_det",
    "parameters",
    "predetermined_variables",
    "initval",
    "endval",
    "shocks",
    "occbin_constraints",
    "steady_state_model",
    "steady",
    "check",
    "resid",
    "stoch_simul",
    "simul",
    "estimation",
    "osr",
    "calib_smoother",
    "forecast",
    "identification",
    "dynasave",
    "dynatype",
    "model_diagnostics",
    "model_info",
    "perfect_foresight_setup",
    "perfect_foresight_solver",
];

const ASSIGN_BLOCK_LIKE: &[&str] = &[
    "var",
    "varexo",
    "varexo_det",
    "parameters",
    "model",
    "predetermined_variables",
    "initval",
    "endval",
    "shocks",
    "occbin_constraints",
    "steady_state_model",
    "end",
    "log",
];

pub(crate) const BLOCK_OPENERS: &[&str] = &[
    "model",
    "initval",
    "endval",
    "histval",
    "shocks",
    "occbin_constraints",
    "steady_state_model",
    "estimated_params_init",
    "estimated_params_bounds",
    "osr_params_bounds",
    "generate_irfs",
    "epilogue",
    "filter_initial_state",
    "optim_weights",
    "ramsey_constraints",
    "init2shocks",
    "homotopy_setup",
    "shock_groups",
    // Every Dynare block keyword. `consume_until_end` / `at_block_opener` stop a
    // body at the next one. The five moment/calibration names are parsed below;
    // the rest still go through `at_skipped_block`.
    "matched_irfs",
    "matched_irfs_weights",
    "matched_moments",
    "moment_calibration",
    "irf_calibration",
    "pac_target_info",
    "priors",
    "deterministic_trends",
    "estimated_params_remove",
    "observation_trends",
    "heteroskedastic_shocks",
    "shock_paths",
    "perfect_foresight_controlled_paths",
];

/// Command words whose lexer rule is `<INITIAL>`. Four of them (`stoch_simul`,
/// `simul`, `forecast`, `identification`) also have a `<DYNARE_STATEMENT>` rule;
/// `varobs` is the fifth such word and is not here, because the declaration scan
/// already ends the list on it. At statement head, `name = …` is the keyword
/// token followed by `=`, which 7.1 refuses. Inside a block the `<INITIAL>`-only
/// spellings can be declared names; that reading is not this list.
const INITIAL_COMMANDS: &[&str] = &[
    "steady",
    "check",
    "resid",
    "stoch_simul",
    "simul",
    "estimation",
    "osr",
    "calib_smoother",
    "forecast",
    "identification",
    "dynasave",
    "dynatype",
    "model_diagnostics",
    "model_info",
    "perfect_foresight_setup",
    "perfect_foresight_solver",
    "estimated_params",
];

const PRIOR_SHAPES: &[&str] = &[
    "beta_pdf",
    "gamma_pdf",
    "normal_pdf",
    "inv_gamma_pdf",
    "inv_gamma1_pdf",
    "inv_gamma2_pdf",
    "uniform_pdf",
    "weibull_pdf",
];

#[derive(Clone, Copy)]
enum EstimatedParamsTarget {
    Params,
    Init,
    Bounds,
    Remove,
}

enum ExprStop {
    EqOrSemi,
    Semi,
}

// The written form can differ from the executed RHS even for one number.
// Stop at the first disqualifying token without collecting the whole RHS.
fn written_plain_number(text: &str, rhs: &[Token], src: &str) -> bool {
    // A number already recognized in the executed stream can prove the
    // written form only when its spelling fills the whole unsigned body.
    // Comments, expansions and irregular gaps keep the raw lexer below.
    if let [.., number] = rhs
        && rhs.len() <= 2
        && number.kind == TokenKind::Number
        && number.lexeme.is_none()
        && number.span.start < number.span.end
    {
        let spaces = [' ', '\t', '\n', '\r'];
        let literal = text.trim_matches(spaces);
        let unsigned = literal
            .strip_prefix(['+', '-'])
            .map_or(literal, |rest| rest.trim_start_matches(spaces));
        if unsigned == number.text(src) {
            return true;
        }
    }
    #[cfg(test)]
    RELEXED_ASSIGNMENTS.update(|n| n + 1);
    let mut kinds =
        crate::engine::language::lexer::tokenize_from(text, 0, None).map(|token| token.kind);
    let number = match kinds.next() {
        Some(TokenKind::Plus | TokenKind::Minus) => kinds.next(),
        first => first,
    };
    number == Some(TokenKind::Number) && kinds.next() == Some(TokenKind::Eof)
}

fn arithmetic_gap(mut text: &str) -> bool {
    loop {
        text = text.trim_start();
        if text.is_empty() {
            return true;
        }
        if text.starts_with("//") {
            text = text.find('\n').map(|end| &text[end..]).unwrap_or("");
        } else if text.starts_with("/*") {
            let Some(end) = text.find("*/") else {
                return false;
            };
            text = &text[end + 2..];
        } else {
            return false;
        }
    }
}

pub(crate) fn normalize_newlines(text: &str) -> String {
    normalized_source(text).into_owned()
}

pub(crate) fn normalized_source(text: &str) -> std::borrow::Cow<'_, str> {
    // Preserve byte positions. LF and CRLF are already valid parser input.
    let mut out = std::borrow::Cow::Borrowed(text);
    for (i, _) in text.match_indices('\r') {
        if text.as_bytes().get(i + 1) != Some(&b'\n') {
            out.to_mut().replace_range(i..i + 1, "\n");
        }
    }
    out
}

fn collect_include_dirs(
    src: &str,
    tokens: &[Token],
) -> (
    Vec<IncludeDirective>,
    Vec<IncludePathDirective>,
    Vec<MacroDirective>,
    Vec<MacroInterp>,
) {
    let mut includes = Vec::new();
    let mut includepaths = Vec::new();
    let mut macro_directives = Vec::new();
    let mut macro_interps = Vec::new();
    for tok in tokens {
        match tok.kind {
            TokenKind::MacroDir => {
                let text = collapse_continuations(tok.text(src));
                if let Some(filename) = literal_include_filename(&text) {
                    includes.push(IncludeDirective {
                        filename,
                        span: tok.span,
                    });
                } else if let Some(argument) = includepath_argument(&text) {
                    includepaths.push(IncludePathDirective {
                        argument,
                        span: tok.span,
                    });
                }
                if let Some((kind, argument)) = parse_dir_kind_arg(&text)
                    && kind != "include"
                {
                    macro_directives.push(MacroDirective {
                        kind,
                        argument,
                        span: tok.span,
                    });
                }
            }
            TokenKind::MacroInterp => {
                let text = tok.text(src);
                macro_interps.push(MacroInterp {
                    inner: interp_inner(text),
                    span: tok.span,
                });
            }
            _ => {}
        }
    }
    (includes, includepaths, macro_directives, macro_interps)
}

fn parse_dir_kind_arg(text: &str) -> Option<(String, Option<String>)> {
    let rest = text.trim_start().strip_prefix("@#")?;
    let rest = rest.trim_start();
    let ident = crate::engine::language::macro_expand::directive_name(text);
    if ident.is_empty() {
        return None;
    }
    let kind = ident.to_ascii_lowercase();
    let arg = rest[ident.len()..].trim();
    let argument = if arg.is_empty() {
        None
    } else {
        Some(arg.to_string())
    };
    Some((kind, argument))
}

fn interp_inner(text: &str) -> String {
    let rest = text.strip_prefix("@{").unwrap_or(text);
    rest.strip_suffix('}').unwrap_or(rest).to_string()
}

pub(crate) fn collapse_continuations(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_string = !in_string;
        }
        if !in_string && bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if j + 1 < bytes.len() && bytes[j] == b'/' && bytes[j + 1] == b'/' {
                while j < bytes.len() && bytes[j] != b'\n' && bytes[j] != b'\r' {
                    j += 1;
                }
            }
            if j < bytes.len() && (bytes[j] == b'\n' || bytes[j] == b'\r') {
                let mut k = i;
                while k > 0 && (bytes[k - 1] == b' ' || bytes[k - 1] == b'\t') {
                    k -= 1;
                }
                while out.len() > k {
                    out.pop();
                }
                out.push(' ');
                if bytes[j] == b'\r' && j + 1 < bytes.len() && bytes[j + 1] == b'\n' {
                    j += 2;
                } else {
                    j += 1;
                }
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn directive_arg<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = text.trim_start().strip_prefix("@#")?;
    strip_word_ci(rest.trim_start(), keyword)
}

fn strip_word_ci<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let head = text.get(..word.len())?;
    if !head.eq_ignore_ascii_case(word) {
        return None;
    }
    let after = text.get(word.len()..)?;
    if after
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(after)
}

pub(crate) fn literal_include_filename(text: &str) -> Option<String> {
    let rest = directive_arg(text, "include")?;
    let argument = rest.trim();
    if argument.is_empty() {
        return None;
    }
    if let Some(inner) = strip_quoted(argument) {
        return Some(inner.to_string());
    }
    bare_include_literal(argument)
}

fn includepath_argument(text: &str) -> Option<String> {
    let rest = directive_arg(text, "includepath")?;
    let argument = rest.trim();
    if argument.is_empty() {
        return None;
    }
    Some(argument.to_string())
}

fn strip_quoted(s: &str) -> Option<&str> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if q != b'"' && q != b'\'' {
        return None;
    }
    if bytes[bytes.len() - 1] != q {
        return None;
    }
    let inner = &s[1..s.len() - 1];
    if inner.as_bytes().contains(&q) {
        return None;
    }
    Some(inner)
}

/// Python `_bare_include_literal`: a path, not a bare identifier / expression.
fn bare_include_literal(argument: &str) -> Option<String> {
    let raw = argument.trim();
    if raw.is_empty() {
        return None;
    }
    if raw
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '[' | ']' | '+'))
    {
        return None;
    }
    if is_ident_only(raw) {
        return None;
    }
    Some(raw.to_string())
}

/// Whether a block opener's `(…)` held this one bare word.
fn is_flag_word(word: &Option<String>, flag: &str) -> bool {
    word.as_deref()
        .is_some_and(|lex| lex.eq_ignore_ascii_case(flag))
}

/// Inner text of a closed `$…$` token. An unclosed `$` is not a TeX name.
fn closed_tex_name(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('$')?.strip_suffix('$')?;
    Some(inner.to_string())
}

fn is_ident_only(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Names reached by written equations, in execution order. Only an implicit
/// pound declaration asks whether its target was already used. Defer the
/// walk until then and account for each row at most once, including rows
/// whose expressions were refused by a constructor.
#[derive(Default)]
struct LocalMentions {
    through: usize,
    names: HashSet<Name>,
    pending: Vec<ExprId>,
}

/// The symbol history covers all declarations with a type. These few
/// additional facts matter even when the type is absent, or when an
/// external call appeared before its declaration. Discard them after parsing.
#[derive(Default)]
struct SupplementalName {
    predetermined: bool,
    external: bool,
    implicit_call: bool,
    untyped_locals: usize,
}

#[derive(Default)]
struct DeclarationOptions {
    log: bool,
    log_deflator: bool,
    deflator: Option<ExprId>,
    heterogeneity: Option<(Name, Span)>,
}

struct Parser<'a> {
    cancellation: Option<Arc<AtomicBool>>,
    src: &'a str,
    tokens: Vec<Token>,
    token_origins: TokenOrigins,
    i: usize,
    intern: Interner,
    model: Model,
    /// Current symbol roles in effective token order (macro copies reuse source spans).
    symbol_roles: HashMap<Name, EstimatedNameRole>,
    /// Values in assignment order at the last row that asked for them.
    folded_assignments: usize,
    known_params: HashMap<Name, f64>,
    /// A policy-created parameter is known to later expressions, without a written declaration.
    generated_policy_discount: Option<Name>,
    /// Incremental Parse evidence, separate from Check's final collection tree.
    constructors: ConstructorTree,
    constructed: ExprTable<NodeId>,
    /// Completed written grouping for refusal ranges; the public AST stays intact.
    constructor_spans: ExprTable<Span>,
    refused_constructors: HashSet<ExprId>,
    constructor_context: DataTreeScope,
    constructor_locals: HashMap<(DataTreeScope, Name), NodeId>,
    local_mentions: LocalMentions,
    /// A pound binding target stays in the written AST, but is not a DataTree read.
    in_constructor_target: bool,
    path_context: Option<shock_parser::PathExpressionContext>,
    path_call_refs: HashMap<ExprId, crate::engine::language::model::PathReference>,
    /// Token ranges of `verbatim; ? end;` bodies, whose text 7.1 passes through raw.
    verbatim_ranges: Vec<Range<usize>>,
    /// Standalone display proof has no emitted-source cache.
    raw_comment_checkpoints: Option<Vec<usize>>,
    /// Token ranges already read as native text, independently of written spans.
    native_ranges: Vec<Range<usize>>,
    /// End of consumed emitted text, including trivia omitted by the lexer.
    initial_source_cursor: usize,
    /// The END token and the parser position after its INITIAL semicolon.
    completed_block_separator: Option<(usize, usize)>,
    /// Original delimiter tokens left after a lexer-refused collected row.
    refused_row_ends: HashSet<usize>,
    deferred_end_refusals: HashSet<usize>,
    /// Bumped once per statement that lists names, so `CommandSymbol::list_id`
    /// groups one statement's list.
    symbol_list_id: u32,
    in_model: bool,
    /// Inside a `model` / `model_replace` body, whose rows are expressions.
    in_equation_body: bool,
    /// Set by readers that can discard a row after an ungrouped power refusal.
    nonassociative_power: bool,
    /// Lets the surrounding reader discard the refused statement after recovery.
    ungrouped_power_refusals: usize,
    /// Native MATLAB assignment text is retained for guidance, but declares no symbols.
    in_native_assignment: bool,
    /// Ordinary expression grammar while reading a steady-state assignment RHS.
    in_steady_state_rhs: bool,
    steady_state_read_refused: bool,
    /// Dynare's reserved block tokens also apply to the opener's options.
    in_dynare_block: bool,
    in_epilogue: bool,
    /// Function-call contexts using the pinned grammar's model_expression rule.
    model_function_context: bool,
    /// The written consumer whose grammar reads MODEL_EXPRESSION.
    model_expression_command: &'static str,
    /// Validate complete expressions in every model-call argument slot.
    in_model_call_args: bool,
    supplemental_names: HashMap<Name, SupplementalName>,
}

impl Parser<'_> {
    fn record_named_slot(
        &mut self,
        kind: NamedSlotKind,
        name: Name,
        span: Span,
        order: usize,
        declaration: bool,
        owner: NamedSlotOwner,
    ) {
        self.model.named_slots.push(NamedSlot {
            kind,
            name,
            span,
            order,
            declaration,
            owner,
            callback_order: self.i,
        });
    }

    // With no refusals, local bindings, or separate Check roots, Parse
    // and Check use the very same constructor nodes. Keep the surviving
    // names, never the constructor graph. A direct parameter assignment
    // cannot change them because Check does not substitute its value.
    fn keep_model_names(&mut self) {
        let model = &self.model;
        if model.equations.is_empty()
            || model.analysis_context.is_some()
            || !model.parse_issues.is_empty()
            || !model.shape_refuses.is_empty()
            || !self.refused_constructors.is_empty()
            || !self.constructor_locals.is_empty()
            || self.constructed.len() != model.exprs.len()
            || !model.heterogeneous_models.is_empty()
            || !model.model_local_variables.is_empty()
            || !model.steady_state_equations.is_empty()
            || !model.semi_structural_commands.is_empty()
            || !model.pac_target_info.is_empty()
        {
            return;
        }
        self.model.history.model_names = self
            .constructors
            .surviving_names(
                model.usage_roots(),
                &self.constructed,
                &HashMap::new(),
                || if self.cancelled() { Err(()) } else { Ok(()) },
            )
            .ok();
    }

    fn cancelled(&self) -> bool {
        crate::engine::control::flag_cancelled(self.cancellation.as_deref())
    }
    fn record_shape_refusal(&mut self, mut refuse: ShapeRefuse) {
        if refuse.parse_order.is_none() {
            refuse.parse_order = Some(
                self.token_origins
                    .order(self.i.min(self.token_origins.len() - 1)),
            );
        }
        self.model.shape_refuses.push(refuse);
    }

    fn record_symbol_declaration(
        &mut self,
        name: Name,
        span: Span,
        kind: crate::engine::language::model::SymbolKind,
    ) {
        if self.i > 0 && self.tokens[self.i - 1].span == span {
            self.model
                .type_event_occurrences
                .push((self.model.symbol_type_events.len(), self.i - 1..self.i));
        }
        self.model.push_symbol_event(SymbolTypeEvent {
            name,
            span,
            kind,
            changed: false,
        });
    }

    fn retain_last_symbol_occurrence(&mut self, token: usize) {
        let index = self.model.symbol_type_events.len() - 1;
        // Occurrences are appended with their events. Only the last event
        // can have an implicit occurrence to replace.
        let occurrences = &mut self.model.type_event_occurrences;
        while occurrences.last().is_some_and(|(event, _)| *event == index) {
            occurrences.pop();
        }
        self.model
            .type_event_occurrences
            .push((index, token..token + 1));
    }

    fn record_symbol_change(
        &mut self,
        name: Name,
        span: Span,
        kind: crate::engine::language::model::SymbolKind,
    ) -> crate::engine::language::model::SymbolContext {
        let order = self.model.symbol_context();
        self.model
            .type_event_callback_orders
            .insert(self.model.symbol_type_events.len(), self.i);
        self.model.push_symbol_event(SymbolTypeEvent {
            name,
            span,
            kind,
            changed: true,
        });
        order
    }

    fn record_initializations_before_removal(
        &mut self,
        name: Name,
        removal_kind: &'static str,
        removal_event: crate::engine::language::model::SymbolContext,
    ) {
        for (block, entries) in [
            ("initval", &self.model.initval),
            ("endval", &self.model.endval),
        ] {
            self.model.pruned_initializations.extend(
                entries
                    .iter()
                    .filter(|entry| entry.name == name)
                    .map(|entry| PrunedInitialization {
                        name,
                        span: entry.span,
                        block,
                        removal_kind,
                        removal_event: removal_event.index(),
                    }),
            );
        }
    }

    fn parse_file(&mut self) {
        let mut type_changes = TypeChangeInputs::default();
        loop {
            if self.cancelled() {
                break;
            }
            if self.skip_initial_native_region(true) {
                continue;
            }
            if self.at(TokenKind::Eof) {
                break;
            }
            let assignment = self.looks_like_assignment_start();
            let declared_assignment = if assignment {
                self.intern
                    .lookup(self.tokens[self.i].text(self.src))
                    .filter(|&name| !self.assignment_head_is_native(name))
            } else {
                None
            };
            let native_assignment = assignment && declared_assignment.is_none();
            let resid_limit = (self.at_ident_ci("resid") && self.at_statement_boundary())
                .then(|| self.resid_syntax_limit());
            if !native_assignment
                && self.refuse_active_row_with_limit(false, false, resid_limit, None)
            {
                self.advance_initial_source_cursor();
                continue;
            }
            let from = self.i;
            let mut recognized = true;
            let mut format_fallback = false;
            let format_rows_before = self.model.format_rows.len();
            let format_issues_before = self.model.parse_issues.len();
            let format_shapes_before = self.model.shape_refuses.len();
            let parameters_before = self.model.param_assignments.len();
            let helpers_before = self.model.helper_assignments.len();
            let dotted_before = self.model.dotted_statements.len();
            let shapes_before = self.model.shape_refuses.len();
            let identifications_before = self.model.svar_identifications.len();
            let paths_before = self.model.conditional_forecast_paths.len();
            // Classify the executed spelling once. Keep the original token
            // for case-sensitive name lookup and all statement readers.
            let written = if self.at(TokenKind::Ident) {
                self.tokens[from].text(self.src)
            } else {
                ""
            };
            let folded = written
                .bytes()
                .any(|b| b.is_ascii_uppercase())
                .then(|| written.to_ascii_lowercase());
            let head = folded.as_deref().unwrap_or(written);
            self.model_expression_command = [
                "model",
                "model_replace",
                "epilogue",
                "planner_objective",
                "ramsey_constraints",
                "occbin_constraints",
                "matched_moments",
                "pac_model",
                "var_expectation_model",
                "pac_target_info",
                "trend_var",
                "log_trend_var",
                "var",
            ]
            .iter()
            .copied()
            .find(|word| *word == head)
            .unwrap_or("");
            self.model_function_context = !self.model_expression_command.is_empty();
            #[cfg(test)]
            STATEMENT_BLOCK_TESTS.update(|n| n + 1);
            let block = BLOCK_OPENERS.contains(&head);
            self.in_dynare_block = block
                || matches!(
                    head,
                    "mshocks"
                        | "estimated_params"
                        | "model_replace"
                        | "svar_identification"
                        | "conditional_forecast_paths"
                );
            // `model = 0.2;` and `steady = 0.9;` are not assignments and not
            // blocks. The `<INITIAL>` rule returns the keyword, and the grammar
            // wants `;` or `(`.
            if head == "resid" && self.at_statement_boundary() {
                recognized = self.parse_resid();
            } else if self.peek_kind(1) == Some(TokenKind::Eq)
                && (block || INITIAL_COMMANDS.contains(&head))
            {
                self.record_issue(ParseIssue {
                    kind: ParseIssueKind::UnexpectedEqual,
                    span: self.tokens[self.i + 1].span,
                });
                while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
                    self.bump();
                }
                self.eat(TokenKind::Semi);
                self.record_statement(from, None, None);
                self.advance_initial_source_cursor();
                continue;
            } else if head == "var" {
                let before = self.ungrouped_power_refusals;
                let decls = self.parse_declaration("var");
                recognized = self.ungrouped_power_refusals == before;
                self.record_decl_roles(&decls, EstimatedNameRole::Endogenous);
                self.model.endogenous.extend(decls);
            } else if head == "varexo_det" {
                let decls = self.parse_declaration("varexo_det");
                self.record_decl_roles(&decls, EstimatedNameRole::Other);
                self.model.deterministic_exogenous.extend(decls);
            } else if head == "varexo" {
                let decls = self.parse_declaration("varexo");
                self.record_decl_roles(&decls, EstimatedNameRole::Exogenous);
                self.model.exogenous.extend(decls);
            } else if head == "parameters" {
                let decls = self.parse_declaration("parameters");
                self.record_decl_roles(&decls, EstimatedNameRole::Parameter);
                self.model.parameters.extend(decls);
            } else if head == "model_local_variable" {
                let decls = self.parse_model_local_declaration();
                self.record_decl_roles(&decls, EstimatedNameRole::Other);
                self.model.model_local_variables.extend(decls);
            } else if head == "predetermined_variables" {
                let decls = self.parse_declaration("predetermined_variables");
                self.model.predetermined.extend(decls);
            } else if head == "model" {
                self.in_model = true;
                self.parse_model_block();
                self.in_model = false;
            } else if let Some(kind) = Self::semi_structural_command(head) {
                self.parse_semi_structural_command(kind);
            } else if head == "pac_target_info" {
                self.parse_pac_target_info_block();
            } else if head == "deterministic_trends" {
                self.parse_deterministic_trends_block();
            } else if head == "steady_state_model" {
                self.parse_ss_block();
            } else if head == "initval" {
                self.parse_initval_block();
            } else if head == "endval" {
                self.parse_endval_block();
            } else if head == "histval" {
                self.parse_histval_block();
            } else if head == "shocks" || head == "mshocks" {
                self.parse_shocks_block(true);
            } else if head == "heteroskedastic_shocks" {
                self.parse_shocks_block(false);
            } else if head == "shock_paths" {
                self.parse_path_block(false);
            } else if head == "perfect_foresight_controlled_paths" {
                self.parse_path_block(true);
            } else if head == "database" && self.at_statement_boundary() {
                self.parse_database_statement();
            } else if head == "set_time" && self.at_statement_boundary() {
                self.parse_set_time_statement();
            } else if head == "occbin_constraints" {
                self.parse_occbin_constraints_block();
            } else if head == "varobs" {
                self.parse_varobs();
            } else if head == "varexobs" {
                self.parse_varexobs();
            } else if head == "estimated_params_init" {
                self.parse_estimated_params_init_block();
            } else if head == "estimated_params_bounds" {
                self.parse_estimated_params_bounds_block();
            } else if head == "estimated_params_remove" {
                self.parse_estimated_params_remove_block();
            } else if head == "estimated_params" || head == "priors" {
                self.parse_estimated_params_block();
            } else if head == "observation_trends" {
                self.parse_observation_trends_block();
            } else if head == "planner_objective" {
                recognized = self.parse_planner_objective();
            } else if head == "osr_params_bounds" {
                self.parse_osr_params_bounds();
            } else if head == "osr_params" {
                self.parse_osr_params();
            } else if head == "generate_irfs" {
                self.parse_generate_irfs_block();
            } else if head == "log_trend_var" {
                self.parse_trend_declaration(true);
            } else if head == "trend_var" {
                self.parse_trend_declaration(false);
            } else if head == "load_params_and_steady_state" {
                self.parse_load_params();
            } else if head == "filter_initial_state" {
                self.parse_filter_initial_state_block();
            } else if head == "external_function" {
                self.parse_external_function();
            } else if head == "init2shocks" {
                self.parse_init2shocks_block();
            } else if head == "homotopy_setup" {
                self.parse_homotopy_setup_block();
            } else if head == "shock_groups" {
                self.parse_shock_groups_block();
            } else if head == "moment_calibration" && self.at_command_shape(1) {
                self.parse_moment_calibration_block();
            } else if head == "irf_calibration" && self.at_command_shape(1) {
                self.parse_irf_calibration_block();
            } else if head == "matched_moments" && self.at_command_shape(1) {
                self.parse_matched_moments_block();
            } else if head == "matched_irfs_weights" && self.at_command_shape(1) {
                self.parse_matched_irfs_weights_block();
            } else if head == "matched_irfs" && self.at_command_shape(1) {
                self.parse_matched_irfs_block();
            } else if head == "method_of_moments" && self.at_statement_boundary() {
                self.parse_mom_statement();
            } else if head == "bvar_density" || head == "bvar_forecast" || head == "bvar_irf" {
                self.parse_bvar_statement();
            } else if head == "change_type" {
                self.parse_change_type(&mut type_changes);
            } else if head == "epilogue" {
                self.in_epilogue = true;
                self.parse_epilogue_block();
                self.in_epilogue = false;
            } else if head == "optim_weights" {
                if !self.model.has_optim_weights {
                    self.record_setting_receipt("has_optim_weights", self.i..self.i + 1, None);
                }
                self.model.has_optim_weights = true;
                self.parse_optim_weights_block();
            } else if head == "ramsey_constraints" {
                self.parse_ramsey_constraints_block();
            } else if head == "model_remove" {
                self.parse_equation_surgery(false);
            } else if head == "model_replace" {
                self.parse_equation_surgery(true);
            } else if head == "var_remove" && self.peek_kind(1) == Some(TokenKind::Ident) {
                self.parse_var_remove_statement();
            } else if let Some(command) = self.ms_family_command(head)
                && self.at_statement_boundary()
            {
                self.parse_ms_statement(command);
            } else if head == "svar_identification"
                && self.at_command_shape(1)
                && self.at_statement_boundary()
            {
                self.parse_svar_identification_block();
            } else if head == "conditional_forecast_paths"
                && self.at_command_shape(1)
                && self.at_statement_boundary()
            {
                self.parse_conditional_forecast_paths_block();
            } else if head == "data" && self.at_command_shape(1) && self.at_statement_boundary() {
                self.parse_data_statement();
            } else if head == "heterogeneity_dimension" {
                self.parse_heterogeneity_dimension();
            } else if matches!(
                head,
                "heterogeneity_load_steady_state"
                    | "heterogeneity_compute_steady_state"
                    | "heterogeneity_solve"
                    | "heterogeneity_simulate"
            ) {
                self.parse_heterogeneity_command();
            } else if self.at_dotted_statement().is_some() && self.at_statement_boundary() {
                self.parse_dotted_statement();
            } else if self.at_handed_over_statement() && self.at_statement_boundary() {
                self.parse_handed_over_statement();
            } else if self.skip_generated_native_line() {
                recognized = false;
            } else if let Some(command) = self.at_policy_command() {
                self.parse_policy_command(command);
            } else if self.at_skipped_block() {
                format_fallback = true;
                self.record_skipped_block_opener();
                self.skip_block();
            } else if self.at_ident("end") {
                self.bump();
                self.eat(TokenKind::Semi);
                recognized = false;
            } else if self.at(TokenKind::Ident) && self.peek_kind(1) == Some(TokenKind::Eq) {
                let power_refusals_before = self.ungrouped_power_refusals;
                // A declared assignment has already passed the same full row
                // check here. Limited scans and block readers still need theirs.
                let checked = declared_assignment
                    .filter(|_| from == self.i && !self.in_dynare_block && resid_limit.is_none());
                self.parse_top_assignment(checked);
                recognized &= self.ungrouped_power_refusals == power_refusals_before;
            } else {
                recognized = self.at(TokenKind::Ident)
                    && crate::engine::language::command_skip::is_pin_statement_keyword(
                        self.lexeme(&self.tokens[from]),
                    )
                    && self.at_statement_boundary();
                format_fallback = true;
                self.skip_until_semi();
                // These commands have an accepted no-argument production.
                // The recovery reader does not prove their option forms.
                if recognized
                    && self.i == from + 2
                    && self.tokens[from + 1].kind == TokenKind::Semi
                    && ["steady", "check", "resid", "model_diagnostics"]
                        .iter()
                        .any(|word| self.lexeme(&self.tokens[from]).eq_ignore_ascii_case(word))
                {
                    format_fallback = false;
                }
            }
            if self.model.parse_issues.len() != format_issues_before
                || self.model.shape_refuses.len() != format_shapes_before
            {
                self.model.format_rows.truncate(format_rows_before);
            }
            self.capture_shape_orders(from, shapes_before, identifications_before, paths_before);
            self.advance_initial_source_cursor();
            let assignment = if self.model.param_assignments.len() > parameters_before {
                Some(crate::engine::language::model::AssignmentIndex::Parameter(
                    parameters_before,
                ))
            } else if self.model.helper_assignments.len() > helpers_before {
                recognized = true;
                Some(crate::engine::language::model::AssignmentIndex::Helper(
                    helpers_before,
                ))
            } else {
                None
            };
            if recognized {
                let dotted_index =
                    (self.model.dotted_statements.len() > dotted_before).then_some(dotted_before);
                self.record_statement(from, assignment, dotted_index);
                let statement = self.model.statements.last().unwrap();
                if !format_fallback
                    && statement.complete
                    && !statement.native
                    && self.model.parse_issues.len() == format_issues_before
                    && self.model.shape_refuses.len() == format_shapes_before
                {
                    if statement.kind == crate::engine::language::model::StatementKind::Block {
                        if let Some((end, after)) = self.completed_block_separator
                            && statement.opener_range.end > from
                            && self.tokens[statement.opener_range.end - 1].kind == TokenKind::Semi
                        {
                            self.model
                                .format_blocks
                                .push((statement.opener_range.clone(), end..after));
                        }
                    } else {
                        self.model.format_rows.push(from..self.i);
                    }
                }
            } else if from < self.i {
                let span = self.covering_tokens(from..self.i);
                self.model.opaque_tokens.insert(
                    self.model.execution_steps.len(),
                    self.tokens[from..self.i].to_vec(),
                );
                self.model
                    .execution_steps
                    .push(crate::engine::language::model::ExecutionStep::Opaque(span));
            }
        }
    }

    fn covering_tokens(&self, range: Range<usize>) -> Span {
        let tokens = &self.tokens[range];
        Span {
            start: tokens
                .iter()
                .map(|token| token.span.start)
                .min()
                .unwrap_or(0),
            end: tokens.iter().map(|token| token.span.end).max().unwrap_or(0),
        }
    }

    /// A written span can occur in several macro executions. Capture each new
    /// refusal beside the tokens consumed for its own executed statement.
    fn capture_shape_orders(
        &mut self,
        from: usize,
        shapes_before: usize,
        identifications_before: usize,
        paths_before: usize,
    ) {
        let tokens = &self.tokens;
        let origins = &self.token_origins;
        let end = if self.at(TokenKind::Eof) {
            (self.i + 1).min(tokens.len())
        } else {
            self.i
        };
        let execution = origins
            .get(from)
            .zip(origins.get(end.saturating_sub(1)))
            .map(|(first, last)| first.start..last.end);
        let capture = |refuse: &mut ShapeRefuse| {
            refuse.parse_execution = execution.clone();
            if refuse.parse_order.is_some() {
                return;
            }
            let mut matching =
                (from..end).filter(|&index| tokens[index].span.start == refuse.span.start);
            let first = matching.next();
            refuse.parse_order = if matching.next().is_none() {
                first.map(|index| origins.order(index))
            } else {
                None
            };
        };
        for refuse in &mut self.model.shape_refuses[shapes_before..] {
            capture(refuse);
        }
        for block in &mut self.model.svar_identifications[identifications_before..] {
            for refuse in &mut block.shape_refuses {
                capture(refuse);
            }
        }
        for block in &mut self.model.conditional_forecast_paths[paths_before..] {
            for refuse in &mut block.shape_refuses {
                capture(refuse);
            }
        }
    }

    /// Capture a consumed branch without changing what that branch parses.
    fn record_statement(
        &mut self,
        from: usize,
        assignment: Option<crate::engine::language::model::AssignmentIndex>,
        dotted_index: Option<usize>,
    ) {
        use crate::engine::language::model::{Statement, StatementKind};
        if from == self.i {
            return;
        }
        let mut name = if assignment.is_some() {
            self.lexeme(&self.tokens[from]).to_string()
        } else {
            self.lexeme(&self.tokens[from]).to_ascii_lowercase()
        };
        if let Some(index) = dotted_index
            && let Some(statement) = self.model.dotted_statements.get(index)
        {
            let command = match statement.kind {
                DottedKind::Prior => "prior",
                DottedKind::Options => "options",
                DottedKind::Subsamples => "subsamples",
            };
            if let Some(word) = (from + 1..self.i).find(|&i| {
                self.tokens[i - 1].kind == TokenKind::Dot
                    && self.tokens[i].text(self.src).eq_ignore_ascii_case(command)
            }) {
                name = self.tokens[from..word + 1]
                    .iter()
                    .map(|token| token.text(self.src))
                    .collect();
            }
        }
        let block = crate::engine::workspace::model_map::is_supported_block(&name);
        let kind = if block {
            StatementKind::Block
        } else if assignment.is_some() {
            StatementKind::Assignment
        } else if name == "heterogeneity_dimension" {
            StatementKind::Dimension
        } else if [
            "var",
            "varexo",
            "varexo_det",
            "parameters",
            "predetermined_variables",
            "model_local_variable",
            "trend_var",
            "log_trend_var",
            "external_function",
        ]
        .contains(&name.as_str())
        {
            StatementKind::Declaration
        } else {
            StatementKind::Command
        };
        // Match the assignment-value execution barriers without another walk
        // during comparison. This receipt does not change parsing or values.
        if let Some(crate::engine::language::model::AssignmentIndex::Parameter(index)) = assignment
        {
            self.model
                .parameter_assignment_epochs
                .resize(index + 1, usize::MAX);
            self.model.parameter_assignment_epochs[index] = self.model.comparison_barrier_epoch;
        } else if assignment.is_none()
            && kind != StatementKind::Declaration
            && kind != StatementKind::Dimension
            && !(kind == StatementKind::Block
                && ["model", "model_replace", "steady_state_model"].contains(&name.as_str()))
        {
            self.model.comparison_barrier_epoch =
                self.model.comparison_barrier_epoch.saturating_add(1);
        }
        let opener_end = if block {
            let mut depth = 0;
            (from..self.i)
                .find(|&i| {
                    match self.tokens[i].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => depth -= 1,
                        _ => {}
                    }
                    self.tokens[i].kind == TokenKind::Semi && depth == 0
                })
                .map_or((from + 1).min(self.i), |i| i + 1)
        } else {
            from + 1
        };
        let options = if block {
            top_options(&self.tokens, self.src, from + 1, opener_end)
        } else {
            Vec::new()
        };
        let option = |key: &str| {
            options
                .iter()
                .find(|row| row.ident.eq_ignore_ascii_case(key))
        };
        let dimension = option("heterogeneity").map(|row| row.value_lex.clone());
        let subtype = if block {
            if dimension.is_some() {
                Some("heterogeneous".to_string())
            } else if option("learnt_in").is_some() {
                Some("learnt_in".to_string())
            } else if option("surprise").is_some() {
                Some("surprise".to_string())
            } else {
                None
            }
        } else {
            None
        };
        let category = if block {
            crate::engine::workspace::model_map::block_category(&name, subtype.as_deref())
                .map(str::to_owned)
        } else {
            None
        };
        let subtype = category
            .as_ref()
            .and_then(|key| key.split_once('.').map(|(_, subtype)| subtype.to_string()))
            .or(subtype);
        let complete = name == "verbatim"
            || self.tokens[self.i - 1].kind == TokenKind::Semi
                && (!block
                    || self
                        .completed_block_separator
                        .is_some_and(|(end, after)| from <= end && end < after && after == self.i));
        let id = self.model.statements.len();
        let native = assignment.is_some_and(|index| match index {
            crate::engine::language::model::AssignmentIndex::Parameter(i) => {
                self.model.param_assignments[i].native
            }
            crate::engine::language::model::AssignmentIndex::Helper(i) => {
                self.model.helper_assignments[i].native
            }
        });
        let span = match assignment {
            _ if name == "verbatim" => {
                let head = &self.tokens[from];
                Span {
                    start: head.span.start,
                    end: head
                        .emitted
                        .as_ref()
                        .map_or(self.initial_source_cursor as u32, |token| {
                            token.source.written_end(self.initial_source_cursor)
                        })
                        .max(head.span.start),
                }
            }
            Some(crate::engine::language::model::AssignmentIndex::Helper(i))
                if native && self.model.helper_assignments[i].expr.is_none() =>
            {
                self.model.helper_assignments[i].span
            }
            _ => self.covering_tokens(from..self.i),
        };
        self.model.push_statement(Statement {
            id,
            kind,
            name,
            token_range: from..self.i,
            opener_range: from..opener_end,
            keyword_span: self.tokens[from].span,
            span,
            complete,
            category,
            subtype,
            dimension,
            assignment,
            native,
        });
    }

    fn record_decl_roles(&mut self, decls: &[Decl], role: EstimatedNameRole) {
        for decl in decls {
            self.symbol_roles.insert(
                decl.name,
                if decl.heterogeneity.is_some() {
                    EstimatedNameRole::Other
                } else {
                    role
                },
            );
        }
    }

    fn removal_role(&self, name: Name) -> EstimatedNameRole {
        self.symbol_roles.get(&name).copied().unwrap_or_else(|| {
            if self.model.trend_vars.iter().any(|row| row.name == name) || self.external_name(name)
            {
                EstimatedNameRole::Other
            } else {
                EstimatedNameRole::Unknown
            }
        })
    }

    fn at_local_symbol(&self, block: bool) -> bool {
        if !self.at(TokenKind::Ident) {
            return false;
        }
        let keyword = if block {
            self.ss_block_word_token(self.i).map(str::to_string)
        } else {
            statement_keywords::keyword_token(self.lexeme(&self.tokens[self.i]))
        };
        keyword.is_none_or(|token| Self::ss_symbol_token(&token))
    }

    fn refuse_local_symbol(&mut self, block: bool) {
        let token = if block {
            self.ss_block_word_token(self.i).map(str::to_string)
        } else {
            statement_keywords::keyword_token(self.lexeme(&self.tokens[self.i]))
        };
        if let Some(token) = token {
            self.push_bison(
                self.tokens[self.i].span,
                format!("syntax error, unexpected {token}"),
            );
        } else {
            self.hetero_bison_refuse(self.i, None);
        }
    }

    /// The pin permits names and optional TeX labels, without partitions or options.
    /// The declaration callback runs only after the whole list and `;` complete.
    fn parse_model_local_declaration(&mut self) -> Vec<Decl> {
        self.advance();
        let mut names = Vec::new();
        loop {
            if !self.at_local_symbol(false) {
                self.refuse_local_symbol(false);
                self.skip_to_stmt_end();
                self.eat(TokenKind::Semi);
                return Vec::new();
            }
            let token = self.advance();
            let tok = &self.tokens[token];
            let span = tok.span;
            let name = self.intern.intern(tok.text(self.src));
            let tex_name = if self.at(TokenKind::Latex) {
                let index = self.advance();
                let tex = &self.tokens[index];
                let Some(value) = closed_tex_name(tex.text(self.src)) else {
                    self.push_bison(tex.span, "syntax error, unclosed TeX name".to_string());
                    self.skip_to_stmt_end();
                    self.eat(TokenKind::Semi);
                    return Vec::new();
                };
                Some(value)
            } else {
                None
            };
            names.push((name, span, token, tex_name));
            if self.at(TokenKind::Semi) {
                self.advance();
                break;
            }
            if self.at(TokenKind::Comma) {
                self.advance();
            } else if !self.at_local_symbol(false) {
                self.hetero_bison_refuse(self.i, None);
                self.skip_to_stmt_end();
                self.eat(TokenKind::Semi);
                return Vec::new();
            }
        }
        let mut declarations = Vec::new();
        for (name, span, token, tex_name) in names {
            self.record_symbol_declaration(
                name,
                span,
                crate::engine::language::model::SymbolKind::ModelLocalVariable,
            );
            self.retain_last_symbol_occurrence(token);
            let declaration = Decl {
                parse_order: token + 1,
                symbol_type_context: self.model.symbol_context(),
                name,
                span,
                long_name: None,
                tex_name,
                log_transform: false,
                heterogeneity: None,
            };
            self.model.written_declarations.push(
                crate::engine::language::model::WrittenDeclaration {
                    statement_id: self.model.statements.len(),
                    written_kind: "model_local_variable".to_string(),
                    token_range: token..token + 1,
                    declaration: declaration.clone(),
                },
            );
            declarations.push(declaration);
        }
        declarations
    }

    fn parse_declaration(&mut self, keyword: &str) -> Vec<Decl> {
        let declaration_from = self.i;
        let named_start = self.model.named_slots.len();
        let issues_before = self.model.parse_issues.len();
        let start = self.current_start();
        let keyword_is_var = self.at_ident_ci("var");
        let keyword_is_varexo = self.at_ident_ci("varexo");
        let keyword_is_parameters = self.at_ident_ci("parameters");
        self.advance();
        let DeclarationOptions {
            log,
            log_deflator,
            deflator,
            mut heterogeneity,
        } = if self.at(TokenKind::LParen) {
            let Some(options) = self.parse_declaration_options() else {
                self.eat(TokenKind::Semi);
                return Vec::new();
            };
            options
        } else {
            DeclarationOptions::default()
        };
        let log_transform = keyword_is_var && log;
        // Only these three declaration types take heterogeneity= in Dynare 7.2.
        if !(keyword_is_var || keyword_is_varexo || keyword_is_parameters) {
            heterogeneity = None;
        }
        let kw_range_end = self.current_start();
        let mut decls: Vec<Decl> = Vec::new();
        let kind = (keyword != "predetermined_variables")
            .then(|| crate::engine::language::model::SymbolKind::declaration_keyword(keyword));
        let mut recorded_missing = false;
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Latex) {
                let index = self.advance();
                if let Some(tex) = closed_tex_name(self.tokens[index].text(self.src))
                    && let Some(decl) = decls.last_mut()
                {
                    decl.tex_name = Some(tex);
                }
                continue;
            }
            if self.at(TokenKind::LParen) {
                let long_name = self.take_symbol_long_name();
                if let Some(text) = long_name
                    && let Some(decl) = decls.last_mut()
                {
                    decl.long_name = Some(text);
                }
                continue;
            }
            if self.at(TokenKind::Comma) {
                self.advance();
                continue;
            }
            if self.at(TokenKind::Ident) {
                if self.at_decl_or_block_keyword() {
                    let next = self.tokens[self.i].span;
                    self.record_issue(ParseIssue {
                        kind: ParseIssueKind::MissingDeclSemi {
                            keyword: keyword.to_string(),
                            next_is_assign: false,
                            next_span: Some(next),
                        },
                        span: Span {
                            start,
                            end: kw_range_end,
                        },
                    });
                    recorded_missing = true;
                    break;
                }
                if self.peek_kind(1) == Some(TokenKind::Eq) {
                    let next = self.tokens[self.i + 1].span;
                    self.record_issue(ParseIssue {
                        kind: ParseIssueKind::MissingDeclSemi {
                            keyword: keyword.to_string(),
                            next_is_assign: true,
                            next_span: Some(next),
                        },
                        span: Span {
                            start,
                            end: kw_range_end,
                        },
                    });
                    recorded_missing = true;
                    break;
                }
                let index = self.advance();
                let tok = &self.tokens[index];
                let span = tok.span;
                let name = tok.text(self.src);
                if matches!(name, "long_name" | "latex_name" | "long") {
                    continue;
                }
                let id = self.intern.intern(name);
                if let Some(kind) = kind {
                    self.record_symbol_declaration(id, span, kind);
                } else if self.model.final_symbol_kind(id).is_none() {
                    // A premature predetermined_variables statement has
                    // no type event, but still claims the assignment head.
                    self.supplemental_names.entry(id).or_default().predetermined = true;
                }
                decls.push(Decl {
                    parse_order: self.i,
                    symbol_type_context: self.model.symbol_context(),
                    name: id,
                    span,
                    long_name: None,
                    tex_name: None,
                    log_transform,
                    heterogeneity,
                });
                continue;
            }
            self.advance();
        }
        if !recorded_missing && !self.at(TokenKind::Semi) {
            self.record_issue(ParseIssue {
                kind: ParseIssueKind::MissingDeclSemi {
                    keyword: keyword.to_string(),
                    next_is_assign: false,
                    next_span: None,
                },
                span: Span {
                    start,
                    end: kw_range_end,
                },
            });
        }
        let named_callback_completed = self.at(TokenKind::Semi)
            && !decls.is_empty()
            && !recorded_missing
            && self.model.parse_issues.len() == issues_before;
        self.eat(TokenKind::Semi);
        // The declaration driver looks up the dimension inside its per-name
        // loop. parameters() refuses dsge_prior_weight before that lookup.
        let lookup_attempted = !keyword_is_parameters
            || decls
                .first()
                .is_some_and(|decl| self.intern.get(decl.name) != "dsge_prior_weight");
        if !named_callback_completed || !lookup_attempted {
            let provisional = self.model.named_slots.split_off(named_start);
            self.model.named_slots.extend(
                provisional
                    .into_iter()
                    .filter(|slot| slot.kind != NamedSlotKind::Dimension),
            );
        } else {
            for slot in &mut self.model.named_slots[named_start..] {
                if slot.owner == NamedSlotOwner::DimensionLookup {
                    slot.callback_order = self.i;
                }
            }
        }
        if keyword_is_var && (log_deflator || deflator.is_some()) {
            if let Some(id) = deflator {
                let names = self.constructors.variables(self.constructed[&id], |name| {
                    self.constructor_locals
                        .get(&(DataTreeScope::Dynamic, name))
                        .copied()
                });
                self.model.deflator_variables.insert(id, names);
            }
            for decl in &decls {
                self.retain_fact_receipt(
                    "nonstationary_callback",
                    self.i,
                    std::iter::once(declaration_from..self.i).collect(),
                );
                self.model.nonstationary_vars.push(NonstationaryVar {
                    name: decl.name,
                    span: decl.span,
                    log_deflator,
                    log_option: log_transform,
                    deflator,
                });
            }
        }
        for decl in &decls {
            if keyword_is_parameters
                && self.model.dsge_prior_weight_param.is_none()
                && self.intern.get(decl.name) == "dsge_prior_weight"
            {
                self.model.dsge_prior_weight_param = Some(decl.span);
            }
            if decl.heterogeneity.is_some()
                && let Some(dimensions) = &mut self.model.history.dimensions
            {
                dimensions
                    .entry(decl.name)
                    .or_insert(decl.symbol_type_context);
            }
            self.model.written_declarations.push(
                crate::engine::language::model::WrittenDeclaration {
                    statement_id: self.model.statements.len(),
                    written_kind: keyword.to_string(),
                    token_range: decl.parse_order - 1..decl.parse_order,
                    declaration: decl.clone(),
                },
            );
        }
        decls
    }

    /// Per-name partition `(long_name='…')`. Dynare stores that string on the
    /// symbol. Other keys in the same parentheses are left unread. `None` when
    /// the group has no `long_name` key. An empty quoted value is `Some("")`.
    fn take_symbol_long_name(&mut self) -> Option<String> {
        self.advance();
        let mut found: Option<String> = None;
        let mut depth = 1i32;
        while depth > 0 && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::LParen) {
                depth += 1;
                self.advance();
                continue;
            }
            if self.at(TokenKind::RParen) {
                depth -= 1;
                self.advance();
                continue;
            }
            if depth == 1 && self.at(TokenKind::Ident) {
                let index = self.advance();
                if self.tokens[index].text(self.src) == "long_name" && self.at(TokenKind::Eq) {
                    self.advance();
                    if self.at(TokenKind::String) {
                        let value = self.advance();
                        found = Some(unquote_string(self.tokens[value].text(self.src)));
                    }
                }
                continue;
            }
            self.advance();
        }
        found
    }

    /// `var(?)` option list: `log`, `deflator=`, `log_deflator=`, other `=value`s
    /// skipped, and 7.2's `heterogeneity=<symbol>`. Once `heterogeneity` opens the
    /// list the grammar takes no second option, so the pinned parser stops on the
    /// next token with `syntax error, unexpected COMMA, expecting ')'` — recorded
    /// on that token. A `heterogeneity` that is not the list's first option keeps
    /// today's lenient reading.
    fn parse_declaration_options(&mut self) -> Option<DeclarationOptions> {
        let mut log = false;
        let mut log_deflator = false;
        let mut deflator = None;
        let mut saw_deflator = false;
        let mut heterogeneity = None;
        let mut first_option = true;
        self.bump();
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) {
            if self.at(TokenKind::Ident) {
                let lex = self.lexeme(&self.tokens[self.i]).to_string();
                if lex.eq_ignore_ascii_case("heterogeneity") {
                    if !first_option {
                        self.push_bison(
                            self.tokens[self.i].span,
                            "syntax error, unexpected HETEROGENEITY, expecting DEFLATOR"
                                .to_string(),
                        );
                        self.bump();
                        continue;
                    }
                    first_option = false;
                    self.bump();
                    if self.at(TokenKind::Eq) {
                        self.bump();
                        if self.at(TokenKind::Ident) {
                            let tok = self.bump();
                            let name = self.lexeme(&tok).to_string();
                            let name = self.intern.intern(&name);
                            heterogeneity = Some((name, tok.span));
                            self.record_named_slot(
                                NamedSlotKind::Dimension,
                                name,
                                tok.span,
                                self.i - 1,
                                false,
                                NamedSlotOwner::DimensionLookup,
                            );
                            if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                                self.hetero_bison_refuse(self.i, Some("')'"));
                            }
                        }
                    } else {
                        self.hetero_bison_refuse(self.i, Some("EQUAL"));
                    }
                    continue;
                }
                first_option = false;
                if lex.eq_ignore_ascii_case("log") {
                    log = true;
                    self.bump();
                    continue;
                }
                if lex.eq_ignore_ascii_case("deflator") || lex.eq_ignore_ascii_case("log_deflator")
                {
                    let is_log = lex.eq_ignore_ascii_case("log_deflator");
                    self.bump();
                    if self.at(TokenKind::Eq) {
                        self.bump();
                        let expr = self.check_row_power(Self::parse_expr)?;
                        if !saw_deflator {
                            saw_deflator = true;
                            deflator = expr;
                            log_deflator = is_log;
                        }
                    }
                    continue;
                }
                self.bump();
                if self.at(TokenKind::Eq) {
                    self.bump();
                    self.skip_option_value();
                }
                continue;
            }
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            self.bump();
        }
        self.eat(TokenKind::RParen);
        Some(DeclarationOptions {
            log,
            log_deflator,
            deflator,
            heterogeneity,
        })
    }

    fn skip_option_value(&mut self) {
        if self.at(TokenKind::LParen) {
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
        } else if !self.at(TokenKind::Comma)
            && !self.at(TokenKind::RParen)
            && !self.at(TokenKind::Semi)
            && !self.at(TokenKind::Eof)
        {
            self.bump();
        }
    }

    fn parse_model_block(&mut self) {
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen)
            && let Some((dimension, dimension_span)) = self.heterogeneous_model_dimension()
        {
            self.parse_heterogeneous_model_body(start, dimension, dimension_span);
            return;
        }
        let mut linear = false;
        let mut linear_tokens = None;
        let mut linear_option_list = None;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            let opt = self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            self.record_deprecated_options_in_range(from, self.i);
            self.record_model_option_flags(from, self.i);
            self.record_option_twice(from, self.i);
            self.record_pinned_option_membership("model", from, self.i);
            self.record_option_commas("model", from, self.i);
            self.record_simple_option_values("model", from, self.i);
            linear = self.src[opt.start as usize..opt.end as usize]
                .to_ascii_lowercase()
                .contains("linear");
            linear_tokens = (from..self.i)
                .find(|&index| {
                    self.tokens[index].kind == TokenKind::Ident
                        && self.tokens[index]
                            .text(self.src)
                            .eq_ignore_ascii_case("linear")
                })
                .map(|index| index..index + 1);
            linear_option_list = Some(from..self.i);
        }
        let opener_end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let opener_span = Span {
            start,
            end: opener_end,
        };
        if linear {
            if !self.model.is_linear
                && let Some(tokens) = linear_tokens
            {
                self.record_setting_receipt("is_linear", tokens, linear_option_list);
            }
            self.model.is_linear = true;
        }
        let body_i = self.i;
        self.in_equation_body = true;
        while !self.at(TokenKind::Eof) && !self.at_block_stop() {
            if let Some(eq) = self.parse_equation_statement() {
                let range = &eq.active_tokens;
                if self.i > range.end && self.tokens[self.i - 1].kind == TokenKind::Semi {
                    self.model.format_rows.push(range.start..self.i);
                }
                self.record_written_equation(&eq, None);
                self.model.equations.push(eq);
            }
        }
        self.in_equation_body = false;
        if self.at_block_end() {
            if self.i == body_i {
                self.record_issue(ParseIssue {
                    kind: ParseIssueKind::UnexpectedEnd,
                    span: self.tokens[self.i].span,
                });
            }
            self.record_missing_final("model", body_i, self.i);
        }
        let end = self.finish_block_named("model", opener_span, body_i);
        self.model.model_block = Some(Span { start, end });
    }

    /// `(dimension, span)` when the `model(…)` option list opens a heterogeneous
    /// body: exactly `heterogeneity=<symbol>`, or that shape followed by tokens
    /// the grammar refuses — the pinned parser stops on the offending token with
    /// `syntax error, unexpected COMMA, expecting ')'`. Any other list keeps the
    /// aggregate reading.
    fn heterogeneous_model_dimension(&mut self) -> Option<(Name, Span)> {
        let first = self.tokens.get(self.i + 1)?;
        if first.kind != TokenKind::Ident
            || !self.lexeme(first).eq_ignore_ascii_case("heterogeneity")
        {
            return None;
        }
        if self.peek_kind(2) != Some(TokenKind::Eq) {
            // `model(heterogeneity)` with no value: the grammar wants EQUAL, and
            // the pinned parser stops on the next token (the closing paren).
            if self.tokens.get(self.i + 2).is_some() {
                self.hetero_bison_refuse(self.i + 2, Some("EQUAL"));
            }
            return None;
        }
        let value_index = self.i + 3;
        let (dimension_span, dimension_lex) = {
            let value = self.tokens.get(value_index)?;
            if value.kind != TokenKind::Ident {
                return None;
            }
            (value.span, self.lexeme(value).to_string())
        };
        match self.tokens.get(value_index + 1).map(|t| t.kind) {
            None | Some(TokenKind::RParen) => {}
            _ => self.hetero_bison_refuse(value_index + 1, Some("')'")),
        }
        let dimension = self.intern.intern(&dimension_lex);
        if self
            .tokens
            .get(value_index + 1)
            .is_some_and(|token| token.kind == TokenKind::RParen)
        {
            self.record_named_slot(
                NamedSlotKind::Dimension,
                dimension,
                dimension_span,
                value_index,
                false,
                NamedSlotOwner::DimensionLookup,
            );
        }
        Some((dimension, dimension_span))
    }

    /// The body of `model(heterogeneity=d); … end;`. Equations go into the
    /// per-dimension record; the aggregate list, `model_block`, and `is_linear`
    /// are untouched. An empty body is the pinned `unexpected END` sentence.
    fn parse_heterogeneous_model_body(
        &mut self,
        start: u32,
        dimension: Name,
        dimension_span: Span,
    ) {
        if self.at(TokenKind::LParen) {
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
        }
        let opener_end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let opener_span = Span {
            start,
            end: opener_end,
        };
        let body_i = self.i;
        let body_issues_before = self.model.parse_issues.len();
        let previous_context = self.constructor_context;
        self.constructor_context = DataTreeScope::Heterogeneous(dimension);
        self.in_equation_body = true;
        let mut equations = Vec::new();
        while !self.at(TokenKind::Eof) && !self.at_block_stop() {
            if let Some(eq) = self.parse_equation_statement() {
                self.record_written_equation(&eq, Some(dimension));
                equations.push(eq);
            }
        }
        self.in_equation_body = false;
        self.constructor_context = previous_context;
        if equations.is_empty()
            && self.at_block_end()
            && self.model.parse_issues.len() == body_issues_before
        {
            self.hetero_bison_refuse(self.i, None);
        }
        if self.at_block_end() {
            self.record_missing_final("model", body_i, self.i);
        }
        let end = self.finish_block_named("model", opener_span, body_i);
        self.model
            .heterogeneous_models
            .push(HeterogeneousModelBlock {
                dimension,
                dimension_span,
                span: Span { start, end },
                equations,
            });
    }

    /// `symbol_list ';'` has one callback after the complete list. Recovery
    /// tokens are not accepted declarations in dimension/database tables.
    fn read_named_declaration_list(&mut self) -> Option<Vec<(Name, Span, usize)>> {
        let mut names = Vec::new();
        loop {
            if !self.at_local_symbol(false) {
                self.refuse_local_symbol(false);
                self.skip_to_stmt_end();
                self.eat(TokenKind::Semi);
                return None;
            }
            let order = self.i;
            let token = self.bump();
            names.push((self.intern.intern(token.text(self.src)), token.span, order));
            if self.at(TokenKind::Semi) {
                self.bump();
                return Some(names);
            }
            if self.at(TokenKind::Comma) {
                self.bump();
            } else if !self.at_local_symbol(false) {
                self.hetero_bison_refuse(self.i, None);
                self.skip_to_stmt_end();
                self.eat(TokenKind::Semi);
                return None;
            }
        }
    }

    /// `heterogeneity_dimension name1, name2;` — one record per name, file order.
    fn parse_heterogeneity_dimension(&mut self) {
        let start = self.bump().span.start;
        let Some(names) = self.read_named_declaration_list() else {
            return;
        };
        let span = Span {
            start,
            end: self.tokens[self.i - 1].span.end,
        };
        for (name, name_span, order) in names {
            self.record_named_slot(
                NamedSlotKind::Dimension,
                name,
                name_span,
                order,
                true,
                NamedSlotOwner::DimensionDeclaration,
            );
            self.model.written_declarations.push(
                crate::engine::language::model::WrittenDeclaration {
                    statement_id: self.model.statements.len(),
                    written_kind: "heterogeneity_dimension".to_string(),
                    token_range: order..order + 1,
                    declaration: Decl {
                        parse_order: order + 1,
                        symbol_type_context: self.model.symbol_context(),
                        name,
                        span: name_span,
                        long_name: None,
                        tex_name: None,
                        log_transform: false,
                        heterogeneity: None,
                    },
                },
            );
            self.model
                .heterogeneity_dimensions
                .push(HeterogeneityDimension {
                    parse_order: self.i,
                    name,
                    name_span,
                    span,
                });
        }
    }

    /// One `heterogeneity_*` statement: written options with spans (the twice
    /// refusal keys on 7.2's internal option name), and `heterogeneity_simulate`'s
    /// trailing symbol list. A malformed list recovers to the next `;`.
    fn parse_heterogeneity_command(&mut self) {
        let parse_order = self.i;
        let mut owned_tokens = std::iter::once(self.i..self.i + 1).collect::<Vec<_>>();
        let opener = self.bump();
        let start = opener.span.start;
        let command = self.lexeme(&opener).to_string();
        let kind = if command.eq_ignore_ascii_case("heterogeneity_load_steady_state") {
            HeterogeneityCommandKind::LoadSteadyState
        } else if command.eq_ignore_ascii_case("heterogeneity_compute_steady_state") {
            HeterogeneityCommandKind::ComputeSteadyState
        } else if command.eq_ignore_ascii_case("heterogeneity_solve") {
            HeterogeneityCommandKind::Solve
        } else {
            HeterogeneityCommandKind::Simulate
        };
        let mut options = Vec::new();
        let mut seen: HashMap<String, ()> = HashMap::new();
        if self.at(TokenKind::LParen) {
            self.bump();
            if self.at(TokenKind::RParen)
                && matches!(
                    kind,
                    HeterogeneityCommandKind::Solve | HeterogeneityCommandKind::Simulate
                )
            {
                let expected = if kind == HeterogeneityCommandKind::Solve {
                    Some("TRUNCATION_HORIZON")
                } else {
                    None
                };
                self.hetero_bison_refuse(self.i, expected);
            }
            while !self.at(TokenKind::RParen)
                && !self.at(TokenKind::Semi)
                && !self.at(TokenKind::Eof)
            {
                if !self.at(TokenKind::Ident) {
                    self.bump();
                    continue;
                }
                let option_i = self.i;
                let name_tok = self.bump();
                let name = self.lexeme(&name_tok).to_string();
                if kind != HeterogeneityCommandKind::Simulate && name.eq_ignore_ascii_case("print")
                {
                    self.push_bison(
                        name_tok.span,
                        "syntax error, unexpected PRINT, expecting FILENAME or TOLF or VARIABLE"
                            .to_string(),
                    );
                }
                let mut value = None;
                if self.at(TokenKind::Eq) {
                    self.bump();
                    if name.eq_ignore_ascii_case("tolf") && self.at(TokenKind::Minus) {
                        self.hetero_bison_refuse(self.i, Some("FLOAT_NUMBER or INT_NUMBER"));
                    }
                    value = self.read_hetero_option_value();
                }
                // `option_num` refuses on the internal name. `print` and
                // `noprint` are both `noprint`, and only `heterogeneity_simulate`
                // accepts that pair; the other commands reject `print` as a token.
                let internal = hetero_option_path(&name);
                let key = if kind == HeterogeneityCommandKind::Simulate {
                    internal.clone()
                } else {
                    name.to_ascii_lowercase()
                };
                if seen.insert(key, ()).is_some() {
                    self.retain_fact_receipt(
                        "option_duplicate_callback",
                        self.i,
                        std::iter::once(option_i..self.i).collect(),
                    );
                    self.model.option_twice.push((internal, name_tok.span));
                }
                let option_end = if value.is_some() {
                    self.i
                } else {
                    option_i + 1
                };
                options.push(HeterogeneityOption {
                    name,
                    name_span: name_tok.span,
                    value,
                });
                owned_tokens.push(option_i..option_end);
            }
            if self.at(TokenKind::Semi) {
                self.hetero_bison_refuse(self.i, Some("COMMA or ')'"));
            }
            if self.at(TokenKind::RParen) {
                self.bump();
            }
        }
        let mut simulate_names = Vec::new();
        if kind == HeterogeneityCommandKind::Simulate {
            loop {
                match self.tokens.get(self.i).map(|t| t.kind) {
                    Some(TokenKind::Ident) => {
                        owned_tokens.push(self.i..self.i + 1);
                        let tok = self.bump();
                        let name = self.lexeme(&tok).to_string();
                        simulate_names.push((self.intern.intern(&name), tok.span));
                    }
                    Some(TokenKind::Comma) => {
                        self.bump();
                    }
                    _ => break,
                }
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        self.eat(TokenKind::Semi);
        self.model
            .heterogeneity_commands
            .push(HeterogeneityCommand {
                kind,
                command,
                span: Span { start, end },
                options,
                simulate_names,
            });
        self.retain_fact_receipt("heterogeneity_command", parse_order, owned_tokens);
    }

    /// The raw written value of a `heterogeneity_*` option, through the comma,
    /// closing paren, or semicolon at nesting depth zero.
    fn read_hetero_option_value(&mut self) -> Option<(String, Span)> {
        let start = self.current_start();
        let from = self.i;
        let mut depth = 0_i32;
        while !self.at(TokenKind::Eof) {
            match self.tokens[self.i].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen if depth == 0 => break,
                TokenKind::RParen => depth -= 1,
                TokenKind::Comma | TokenKind::Semi if depth == 0 => break,
                _ => {}
            }
            self.bump();
        }
        if self.i == from {
            return None;
        }
        let end = self.tokens[self.i - 1].span.end;
        let text = self.src[start as usize..end as usize].trim().to_string();
        Some((text, Span { start, end }))
    }

    /// The pinned Bison sentence on the token at `index`, as a parse-stage E001
    /// with the official text verbatim (P-pac's mechanism).
    fn hetero_bison_refuse(&mut self, index: usize, expected: Option<&str>) {
        let Some(tok) = self.tokens.get(index) else {
            return;
        };
        let unexpected = self.bison_token_name(index);
        let message = match expected {
            Some(expected) => {
                format!("syntax error, unexpected {unexpected}, expecting {expected}")
            }
            None => format!("syntax error, unexpected {unexpected}"),
        };
        self.push_bison(tok.span, message);
    }

    fn push_bison(&mut self, span: Span, message: String) {
        self.record_issue(ParseIssue {
            kind: ParseIssueKind::BisonSyntax(message),
            span,
        });
    }

    /// `model_remove(TAGS);` and `model_replace(TAGS); BODY end;`. 7.1 removes the
    /// matching equations during parse, so the model object is post-removal everywhere.
    fn parse_equation_surgery(&mut self, replace: bool) {
        let parse_order = self.i;
        let keyword = if replace {
            "model_replace"
        } else {
            "model_remove"
        };
        let start = self.bump().span.start;
        let mut tag_sets: Vec<Vec<(String, String)>> = Vec::new();
        let mut tag_twice: Vec<(String, Span)> = Vec::new();
        let mut saw_tag = false;
        if self.at(TokenKind::LParen) {
            self.bump();
            self.parse_surgery_tag_selection(keyword, &mut tag_sets, &mut tag_twice, &mut saw_tag);
            self.eat(TokenKind::RParen);
        }
        let opener_end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let span = Span {
            start,
            end: opener_end,
        };
        if !saw_tag {
            self.record_issue(ParseIssue {
                kind: ParseIssueKind::MissingSurgeryTag {
                    keyword: keyword.to_string(),
                },
                span,
            });
        }
        let (removed, unmatched) = self.take_surgery_equations(&tag_sets);
        if !replace {
            self.apply_excluded_type_change(&removed, span);
        }
        self.model.equation_surgery.push(EquationSurgery {
            parse_order,
            opener_tokens: parse_order..self.i,
            span,
            replace,
            tag_sets,
            unmatched,
            tag_twice,
            removed,
        });
        if !replace {
            return;
        }
        let body_i = self.i;
        let mut n_equations = 0usize;
        let power_refusals_before = self.ungrouped_power_refusals;
        self.in_equation_body = true;
        while !self.at(TokenKind::Eof) && !self.at_block_stop() {
            if let Some(eq) = self.parse_equation_statement() {
                let range = &eq.active_tokens;
                if self.i > range.end && self.tokens[self.i - 1].kind == TokenKind::Semi {
                    self.model.format_rows.push(range.start..self.i);
                }
                self.record_written_equation(&eq, None);
                self.model.equations.push(eq);
                n_equations += 1;
            }
        }
        self.in_equation_body = false;
        if n_equations == 0 && self.ungrouped_power_refusals == power_refusals_before {
            let issue_span = self.tokens.get(self.i).map(|tok| tok.span).unwrap_or(span);
            self.record_issue(ParseIssue {
                kind: ParseIssueKind::EmptyReplaceBody,
                span: issue_span,
            });
        }
        if self.at_block_end() {
            self.record_missing_final("model_replace", body_i, self.i);
        }
        self.finish_block_named("model_replace", span, body_i);
    }

    fn record_written_equation(&mut self, equation: &Equation, dimension: Option<Name>) {
        let range = &equation.active_tokens;
        if equation.is_local {
            if let Some(target) = equation.lhs_expr {
                self.model
                    .model_local_target_contexts
                    .insert(target, self.model.symbol_context());
            }
            let rhs_completed = equation.rhs_expr.is_some_and(|rhs| {
                !matches!(self.model.exprs.get(rhs).kind, ExprKind::Error)
                    && !self.refused_constructors.contains(&rhs)
            });
            if !rhs_completed && let Some(target) = equation.lhs_expr {
                self.model.unattempted_model_local_targets.insert(target);
            }
            if rhs_completed {
                self.record_local_write(equation, range);
            }
            if dimension.is_none()
                && let Some(name) = self.untyped_local(equation)
            {
                // An incomplete or rejected pound row can reserve a name
                // without declaring it. Only live aggregate rows count.
                self.supplemental_names
                    .entry(name)
                    .or_default()
                    .untyped_locals += 1;
            }
            if let (Some(lhs), Some(rhs)) = (equation.lhs_expr, equation.rhs_expr)
                && let ExprKind::Ident { name, .. } = self.model.exprs.get(lhs).kind
            {
                // A local's value is available only after its RHS is read.
                // The first definition owns it; a later duplicate is refused.
                if self.model.valid_model_local_targets.contains(&lhs)
                    && !self.refused_constructors.contains(&rhs)
                {
                    self.constructor_locals
                        .entry((self.constructor_context, name))
                        .or_insert(self.constructed[&rhs]);
                }
            }
        }
        self.model
            .written_equations
            .push(crate::engine::language::model::WrittenEquation {
                statement_id: self.model.statements.len(),
                equation: equation.clone(),
                token_range: range.clone(),
                dimension,
            });
    }

    fn record_write(&mut self, name: Name, token: usize) {
        self.model
            .write_targets
            .push(crate::engine::language::model::WrittenWrite {
                name,
                token_range: token..token + 1,
            });
    }

    fn untyped_local(&self, equation: &Equation) -> Option<Name> {
        let ExprKind::Ident { name, .. } = self.model.exprs.get(equation.lhs_expr?).kind else {
            return None;
        };
        self.model.final_symbol_kind(name).is_none().then_some(name)
    }

    fn record_local_write(&mut self, equation: &Equation, range: &Range<usize>) {
        let (Some(lhs), Some(rhs)) = (equation.lhs_expr, equation.rhs_expr) else {
            return;
        };
        let ExprKind::Ident {
            name,
            timing: 0,
            timing_span: None,
            ident_span,
        } = self.model.exprs.get(lhs).kind
        else {
            return;
        };
        let Some(token) = range.clone().find(|&token| {
            self.tokens[token].kind == TokenKind::Ident
                && self.tokens[token].span == ident_span
                && self.tokens[token].text(self.src) == self.intern.get(name)
        }) else {
            return;
        };
        let implicit = match self.model.final_symbol_kind(name) {
            Some("model_local_variable") => false,
            None if !self.local_name_used(name, rhs) => true,
            _ => return,
        };
        if self
            .constructor_locals
            .contains_key(&(self.constructor_context, name))
        {
            return;
        }
        self.model.valid_model_local_targets.insert(lhs);
        if implicit {
            // The pinned pound action declares an unknown name after
            // reading its RHS. Later parse-time contexts need its role.
            self.record_symbol_declaration(
                name,
                self.tokens[token].span,
                crate::engine::language::model::SymbolKind::ModelLocalVariable,
            );
            self.retain_last_symbol_occurrence(token);
        }
        self.record_write(name, token);
    }

    fn local_name_used(&mut self, name: Name, rhs: ExprId) -> bool {
        let mentions = &mut self.local_mentions;
        let rows = &self.model.written_equations;
        let prior = rows[mentions.through..].iter().flat_map(|row| {
            [row.equation.lhs_expr, row.equation.rhs_expr]
                .into_iter()
                .flatten()
        });
        for root in prior.chain([rhs]) {
            mentions.pending.push(root);
            while let Some(expr) = mentions.pending.pop() {
                if crate::engine::control::flag_cancelled(self.cancellation.as_deref()) {
                    return true;
                }
                #[cfg(test)]
                LOCAL_NAME_VISITS.update(|n| n + 1);
                match &self.model.exprs.get(expr).kind {
                    ExprKind::Ident { name, .. } => {
                        mentions.names.insert(*name);
                    }
                    ExprKind::Call { callee, args } => {
                        mentions.names.insert(*callee);
                        mentions.pending.extend(args);
                    }
                    ExprKind::Unary { arg, .. }
                    | ExprKind::SteadyState { arg }
                    | ExprKind::Expectation { arg, .. } => mentions.pending.push(*arg),
                    ExprKind::Binary { lhs, rhs, .. } => mentions.pending.extend([*lhs, *rhs]),
                    ExprKind::Number
                    | ExprKind::String
                    | ExprKind::Error
                    | ExprKind::PathNamespace { .. } => {}
                }
            }
        }
        // record_written_equation appends this row even when the definition
        // is refused. Include its target only after testing its own RHS.
        mentions.through = rows.len() + 1;
        !mentions.names.insert(name)
    }
    fn parse_var_remove_statement(&mut self) {
        let start = self.bump().span.start;
        let mut names = Vec::new();
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let spelling = self.lexeme(&tok).to_string();
                names.push((self.intern.intern(&spelling), tok.span));
                continue;
            }
            let tok = self.bump();
            self.record_shape_refusal(
                ShapeRefuse::new(tok.span, "var_remove", "a list of symbols")
                    .with_parse_order(self.token_origins.order(self.i - 1)),
            );
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let parse_order = self.token_origins.order(self.i.saturating_sub(1));
        let statement = Span { start, end };
        for (name, name_span) in names {
            if self.symbol_roles.contains_key(&name) {
                self.symbol_roles.insert(name, EstimatedNameRole::Other);
            }
            let removal_event = self.record_symbol_change(
                name,
                statement,
                crate::engine::language::model::SymbolKind::Excluded,
            );
            self.record_initializations_before_removal(name, "var_remove", removal_event);
            self.model.var_removed.push(VarRemovedName {
                symbol_type_context: removal_event,
                parse_order,
                name,
                name_span,
                statement,
            });
        }
    }

    /// A surgery tag list: `'value'`, `key='value'`, or a bracketed pair list. Each
    /// comma-separated element is one conjunctive set.
    fn parse_surgery_tag_selection(
        &mut self,
        keyword: &str,
        sets: &mut Vec<Vec<(String, String)>>,
        twice: &mut Vec<(String, Span)>,
        saw_tag: &mut bool,
    ) {
        loop {
            if self.at(TokenKind::String) {
                *saw_tag = true;
                sets.push(vec![("name".to_string(), self.surgery_tag_string())]);
            } else if self.at(TokenKind::LBrack) {
                *saw_tag = true;
                let open = self.bump().span;
                let mut pairs: Vec<(String, String)> = Vec::new();
                let mut refused = false;
                while !self.at(TokenKind::RBrack) && !self.at(TokenKind::Eof) {
                    if self.at(TokenKind::Ident) {
                        refused |= !self.parse_surgery_tag_pair(keyword, &mut pairs, twice);
                    } else {
                        self.bump();
                    }
                    if self.at(TokenKind::Comma) {
                        self.bump();
                    }
                }
                self.eat(TokenKind::RBrack);
                if refused {
                    // The set names a tag 7.1 refuses; it must not select equations.
                } else if pairs.is_empty() {
                    self.record_issue(ParseIssue {
                        kind: ParseIssueKind::MissingSurgeryTag {
                            keyword: keyword.to_string(),
                        },
                        span: Span {
                            start: open.start,
                            end: self.current_start(),
                        },
                    });
                } else {
                    sets.push(pairs);
                }
            } else if self.at(TokenKind::Ident) {
                *saw_tag = true;
                let mut pairs: Vec<(String, String)> = Vec::new();
                let mut no_twice = Vec::new();
                if self.parse_surgery_tag_pair(keyword, &mut pairs, &mut no_twice) {
                    sets.push(pairs);
                }
            } else {
                break;
            }
            if self.at(TokenKind::Comma) {
                self.bump();
            } else {
                break;
            }
        }
    }

    /// One `key` / `key='value'` pair of a surgery tag list. 7.1 lowercases the key and
    /// wants the value in single quotes; an unquoted value is refused, so `false` means
    /// the pair ? and the tag set it belongs to ? is dropped.
    fn parse_surgery_tag_pair(
        &mut self,
        keyword: &str,
        pairs: &mut Vec<(String, String)>,
        twice: &mut Vec<(String, Span)>,
    ) -> bool {
        let tok = self.bump();
        let key = self.lexeme(&tok).to_ascii_lowercase();
        let mut value = String::new();
        if self.at(TokenKind::Eq) {
            self.bump();
            if self.at(TokenKind::String) {
                value = self.surgery_tag_string();
            } else if self.at(TokenKind::Ident) || self.at(TokenKind::Number) {
                let v = self.bump();
                self.record_issue(ParseIssue {
                    kind: ParseIssueKind::SurgeryTagUnquoted {
                        keyword: keyword.to_string(),
                    },
                    span: v.span,
                });
                return false;
            }
        }
        if pairs.iter().any(|(seen, _)| seen == &key) {
            twice.push((key.clone(), tok.span));
        }
        pairs.push((key, value));
        true
    }

    /// A quoted tag value.
    fn surgery_tag_string(&mut self) -> String {
        let tok = self.bump();
        unquote_string(self.lexeme(&tok))
    }

    /// Match each selector at most once per candidate equation. Index a
    /// conjunction by its least shared pair, so a common group tag does
    /// not hide a selective name later in the bracketed list.
    fn surgery_matches(&self, sets: &[Vec<(String, String)>]) -> (Vec<bool>, Vec<bool>) {
        let equations = &self.model.equations;
        let mut selected = vec![false; equations.len()];
        let mut matched = vec![false; sets.len()];
        let mut check = |i: usize, eq: &Equation, j: usize| {
            #[cfg(test)]
            TAG_MATCH_ATTEMPTS.with(|c| c.set(c.get() + 1));
            if sets[j]
                .iter()
                .all(|(key, value)| eq.tag_map.get(key) == Some(value))
            {
                selected[i] = true;
                matched[j] = true;
            }
        };
        // A short list is cheaper to test directly and needs no index.
        if sets.len() <= 3 {
            for (i, eq) in equations.iter().enumerate() {
                if self.cancelled() {
                    break;
                }
                for j in 0..sets.len() {
                    check(i, eq, j);
                }
            }
            return (selected, matched);
        }
        #[derive(Default)]
        struct Bucket {
            frequency: usize,
            selectors: Vec<usize>,
        }
        let mut index: HashMap<(&String, &String), Bucket> = HashMap::new();
        for (key, value) in sets.iter().flatten() {
            index.entry((key, value)).or_default().frequency += 1;
        }
        for (j, set) in sets.iter().enumerate() {
            // Empty selectors have already been refused by the parser.
            if let Some(pair) = set
                .iter()
                .map(|(k, v)| (k, v))
                .min_by_key(|pair| index[pair].frequency)
            {
                index.get_mut(&pair).unwrap().selectors.push(j);
            }
        }
        for (i, eq) in equations.iter().enumerate() {
            if self.cancelled() {
                break;
            }
            for pair in &eq.tag_map {
                if let Some(bucket) = index.get(&pair) {
                    for &j in &bucket.selectors {
                        check(i, eq, j);
                    }
                }
            }
        }
        (selected, matched)
    }

    /// Keep unmatched selectors in request order and removed rows in their
    /// original equation order, including overlaps between selectors.
    fn take_surgery_equations(
        &mut self,
        tag_sets: &[Vec<(String, String)>],
    ) -> (Vec<RemovedEquation>, Vec<Vec<(String, String)>>) {
        if tag_sets.is_empty() {
            return Default::default();
        }
        let (selected, matched) = self.surgery_matches(tag_sets);
        let unmatched = tag_sets
            .iter()
            .zip(matched)
            .filter_map(|(set, hit)| (!hit).then_some(set))
            .cloned()
            .collect();
        let count = selected.iter().filter(|&&yes| yes).count();
        if count == 0 || self.cancelled() {
            return (Vec::new(), unmatched);
        }
        let mut removed = Vec::with_capacity(count);
        let mut retained = Vec::with_capacity(selected.len() - count);
        let endogenous = self.model.endogenous.iter().map(|decl| decl.name).collect();
        for (i, eq) in std::mem::take(&mut self.model.equations)
            .into_iter()
            .enumerate()
        {
            if selected[i] {
                if eq.is_local
                    && let Some(name) = self.untyped_local(&eq)
                    && let Some(entry) = self.supplemental_names.get_mut(&name)
                {
                    entry.untyped_locals -= 1;
                }
                removed.push(RemovedEquation {
                    number: i + 1,
                    endogenous: self.equation_named_endogenous(&eq, &endogenous),
                    equation: eq,
                });
            } else {
                retained.push(eq);
            }
        }
        self.model.equations = retained;
        (removed, unmatched)
    }

    /// A tag wins over the inferred name. Repeated occurrences of the same
    /// endogenous on the left still name just one variable.
    fn equation_named_endogenous(
        &self,
        eq: &Equation,
        endogenous: &HashSet<Name>,
    ) -> Option<String> {
        if let Some(name) = eq.tag_map.get("endogenous").filter(|name| !name.is_empty()) {
            return Some(name.clone());
        }
        let mut names = self
            .model
            .exprs
            .walk_idents(eq.lhs_expr?)
            .map(|ident| ident.name)
            .filter(|name| endogenous.contains(name));
        let first = names.next()?;
        names
            .all(|name| name == first)
            .then(|| self.intern.get(first).to_owned())
    }

    /// A remaining reference changes a removed endogenous to an exogenous.
    /// Match declarations in their original order, then apply exits in
    /// equation order, including repeated names in a refused model.
    fn apply_excluded_type_change(&mut self, removed: &[RemovedEquation], span: Span) {
        let mut slots: HashMap<Name, Vec<usize>> = HashMap::new();
        for (i, row) in removed.iter().enumerate().rev() {
            if let Some(name) = row
                .endogenous
                .as_deref()
                .and_then(|name| self.intern.lookup(name))
            {
                slots.entry(name).or_default().push(i);
            }
        }
        if slots.is_empty() {
            return;
        }
        let mut used = HashSet::new();
        for eq in &self.model.equations {
            if self.cancelled() {
                return;
            }
            for id in [eq.lhs_expr, eq.rhs_expr].into_iter().flatten() {
                for ident in self.model.exprs.walk_idents(id) {
                    if slots.contains_key(&ident.name) {
                        used.insert(ident.name);
                    }
                }
            }
        }
        let mut exits = vec![None; removed.len()];
        self.model.endogenous = std::mem::take(&mut self.model.endogenous)
            .into_iter()
            .filter_map(|decl| {
                if let Some(i) = slots.get_mut(&decl.name).and_then(Vec::pop) {
                    exits[i] = Some(decl);
                    None
                } else {
                    Some(decl)
                }
            })
            .collect();
        let mut dropped = HashMap::new();
        for decl in exits.into_iter().flatten() {
            let name = decl.name;
            let kind = if used.contains(&name) {
                self.model.exogenous.push(decl);
                self.record_symbol_change(
                    name,
                    span,
                    crate::engine::language::model::SymbolKind::Varexo,
                );
                SurgeryKind::Exogenous
            } else {
                let event = self.record_symbol_change(
                    name,
                    span,
                    crate::engine::language::model::SymbolKind::Excluded,
                );
                let order = dropped.len();
                dropped.entry(name).or_insert((order, event.index()));
                self.model.excluded_endogenous.push(decl);
                SurgeryKind::Dropped
            };
            self.model.surgery_exits.push(SurgeryExit {
                name,
                statement: span,
                kind,
            });
        }
        if !dropped.is_empty() {
            self.prune_dropped_symbols(&dropped);
        }
    }

    /// Preserve initialization receipts in removal order, then block and row
    /// order. Observation trends and filter_initial_state still need checks.
    fn prune_dropped_symbols(&mut self, dropped: &HashMap<Name, (usize, usize)>) {
        if !self.model.initval.is_empty() || !self.model.endval.is_empty() {
            let mut receipts = vec![Vec::new(); dropped.len()];
            for (block, entries) in [
                ("initval", &mut self.model.initval),
                ("endval", &mut self.model.endval),
            ] {
                entries.retain(|entry| {
                    let Some(&(order, removal_event)) = dropped.get(&entry.name) else {
                        return true;
                    };
                    receipts[order].push(PrunedInitialization {
                        name: entry.name,
                        span: entry.span,
                        block,
                        removal_kind: "model_remove",
                        removal_event,
                    });
                    false
                });
            }
            self.model
                .pruned_initializations
                .extend(receipts.into_iter().flatten());
        }
        self.model
            .histval
            .retain(|entry| !dropped.contains_key(&entry.name));
        self.model
            .varobs
            .retain(|observed| !dropped.contains_key(&observed.name));
    }

    fn parse_ss_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let issues_before = self.model.parse_issues.len();
        let shapes_before = self.model.shape_refuses.len();
        let folds_before = self.model.const_fold_errors.len();
        let namespaces_before = self.model.namespace_qualified.len();
        self.steady_state_read_refused = false;
        let mut completed_assignment = false;
        let mut refused_assignment = false;
        // Same body as `model`: an opener spelling is an identifier here.
        self.in_equation_body = true;
        while !self.at(TokenKind::Eof) && !self.at_block_stop() {
            // END in a closed output list belongs to the scalar/list target
            // refusal, which recovers through that row's own semicolon.
            let end_in_targets = self.at(TokenKind::LBrack)
                && self.tokens[self.i..]
                    .iter()
                    .take_while(|token| {
                        !matches!(
                            token.kind,
                            TokenKind::RBrack | TokenKind::Semi | TokenKind::Eof
                        )
                    })
                    .any(|token| {
                        token.kind == TokenKind::Ident
                            && token.text(self.src).eq_ignore_ascii_case("end")
                    });
            if let Some((index, expected)) = self.ss_scalar_target_refusal() {
                if self.refuse_active_row_with_limit(true, end_in_targets, Some(index), None) {
                    continue;
                }
                self.refuse_ss_target(index, expected);
                continue;
            }
            if self.refuse_active_row_with_embedded_end(true, end_in_targets) {
                continue;
            }
            let row_start = self.i;
            if let Some(eq) = self.parse_ss_equation() {
                let valid_rhs = eq
                    .rhs_expr
                    .is_some_and(|id| !matches!(self.model.exprs.get(id).kind, ExprKind::Error));
                let valid_targets = eq
                    .steady_state_targets
                    .iter()
                    .all(|target| self.model.steady_state_target_is_valid(target));
                if valid_rhs
                    && valid_targets
                    && self.i > row_start
                    && self.tokens[self.i - 1].kind == TokenKind::Semi
                {
                    self.model.format_rows.push(row_start..self.i);
                }
                completed_assignment |= valid_rhs && valid_targets;
                refused_assignment |= !valid_rhs || !valid_targets;
                self.model.steady_state_equations.push(eq);
            }
        }
        self.in_equation_body = false;
        let body_refused = refused_assignment
            || self.model.parse_issues.len() != issues_before
            || self.model.shape_refuses.len() != shapes_before
            || self.model.const_fold_errors.len() != folds_before
            || self.model.namespace_qualified.len() != namespaces_before
            || self.steady_state_read_refused;
        let empty_refusal = self.at_block_end() && !completed_assignment && !body_refused;
        if empty_refusal {
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected END".to_string(),
            );
        }
        if self.at_block_end() {
            self.record_missing_final("steady_state_model", body_i, self.i);
        }
        let end = self.finish_block_named("steady_state_model", opener_span, body_i);
        let span = Span { start, end };
        if body_refused || empty_refusal || self.model.parse_issues.len() != issues_before {
            // Retain completed rows for editor recovery, but do not replace a
            // previously accepted block with this refused block. Its text is
            // claimed so generic source scans cannot invent another statement.
            self.model.ms_unparsed_spans.push(span);
        } else {
            self.model.ss_block = Some(span);
        }
    }

    /// 7.2's `steady_state_equation` takes `symbol EQUAL`, rather than a
    /// model-expression LHS. Its bracketed multiple-output form is separate.
    /// Refuse before parsing an invalid target as a use or an implicit local.
    fn ss_scalar_target_refusal(&self) -> Option<(usize, Option<&'static str>)> {
        let (index, expected) = if self.at(TokenKind::Ident) {
            if self
                .ss_block_word_token(self.i)
                .is_some_and(|token| token != "END" && !Self::ss_symbol_token(token))
            {
                (self.i, None)
            } else if self.peek_kind(1) == Some(TokenKind::Eq) {
                return None;
            } else {
                (self.i + 1, Some("EQUAL"))
            }
        } else if matches!(
            self.tokens[self.i].kind,
            TokenKind::LParen
                | TokenKind::Number
                | TokenKind::Hash
                | TokenKind::Plus
                | TokenKind::Minus
        ) {
            (self.i, None)
        } else {
            return None;
        };
        Some((index, expected))
    }

    fn ss_unexpected_token(&self, index: usize) -> (Span, String) {
        let token = &self.tokens[index];
        let mut span = token.span;
        let combined_equal = self.tokens.get(index + 1).is_some_and(|next| {
            next.kind == TokenKind::Eq
                && token
                    .expanded_adjacent_next
                    .unwrap_or(next.span.start == span.end)
        });
        let unexpected = match token.kind {
            TokenKind::Plus | TokenKind::Star if combined_equal => {
                span.end = self.tokens[index + 1].span.end;
                if token.kind == TokenKind::Plus {
                    "PLUS_EQUAL".to_string()
                } else {
                    "TIMES_EQUAL".to_string()
                }
            }
            TokenKind::Star => "TIMES".to_string(),
            TokenKind::Slash => "DIVIDE".to_string(),
            TokenKind::Caret => "POWER".to_string(),
            TokenKind::Dot => "'.'".to_string(),
            TokenKind::Hash => "'#'".to_string(),
            TokenKind::LBrack => "'['".to_string(),
            TokenKind::RBrack => "']'".to_string(),
            TokenKind::EqEq => "EQUAL_EQUAL".to_string(),
            TokenKind::Ne => "EXCLAMATION_EQUAL".to_string(),
            TokenKind::Lt => "LESS".to_string(),
            TokenKind::Gt => "GREATER".to_string(),
            TokenKind::Le => "LESS_EQUAL".to_string(),
            TokenKind::Ge => "GREATER_EQUAL".to_string(),
            TokenKind::String => "QUOTED_STRING".to_string(),
            TokenKind::Perpendicular => "PERPENDICULAR".to_string(),
            TokenKind::Eof => "end of file".to_string(),
            TokenKind::Ident => self
                .ss_block_word_token(index)
                .map(str::to_string)
                .unwrap_or_else(|| self.bison_token_name(index)),
            _ => self.bison_token_name(index),
        };
        (span, unexpected)
    }

    fn refuse_ss_target(&mut self, index: usize, expected: Option<&str>) {
        let (span, unexpected) = self.ss_unexpected_token(index);
        let message = match expected {
            Some(expected) => {
                format!("syntax error, unexpected {unexpected}, expecting {expected}")
            }
            None => format!("syntax error, unexpected {unexpected}"),
        };
        self.push_bison(span, message);
        // A rejected `y end=...` target owns this END token. A later END
        // without EQUAL still belongs to the enclosing block's recovery.
        if self.tokens[index].kind == TokenKind::Ident
            && self.tokens[index]
                .text(self.src)
                .eq_ignore_ascii_case("end")
            && self
                .tokens
                .get(index + 1)
                .is_some_and(|t| t.kind == TokenKind::Eq)
        {
            self.i = index + 1;
        }
        // A refused target may have unmatched parentheses. Its semicolon or
        // block boundary still ends recovery; balancing would consume later rows.
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) && !self.at_block_stop() {
            self.bump();
        }
        self.eat(TokenKind::Semi);
    }

    fn parse_ss_equation(&mut self) -> Option<Equation> {
        if self.at(TokenKind::Semi) {
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected ';'".to_string(),
            );
            self.bump();
            return None;
        }
        let start = self.i;
        let bracketed = self.at(TokenKind::LBrack);
        if bracketed {
            self.bump();
        }
        let mut targets = Vec::new();
        loop {
            if !self.at(TokenKind::Ident)
                || self
                    .ss_block_word_token(self.i)
                    .is_some_and(|token| !Self::ss_symbol_token(token))
            {
                let bad = self.i;
                // END inside a closed target list is not the block closer.
                if self.at_ident_ci("end")
                    && self.tokens[self.i + 1..]
                        .iter()
                        .take_while(|token| !matches!(token.kind, TokenKind::Semi | TokenKind::Eof))
                        .any(|token| token.kind == TokenKind::RBrack)
                {
                    self.bump();
                }
                self.refuse_ss_target(bad, None);
                return None;
            }
            let token = self.i;
            let target = self.bump();
            let spelling = self.lexeme(&target).to_string();
            targets.push((self.intern.intern(&spelling), token));
            if !bracketed {
                break;
            }
            if self.at(TokenKind::RBrack) {
                self.bump();
                break;
            }
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::Ident) {
                continue;
            }
            self.refuse_ss_target(self.i, None);
            return None;
        }
        let equal = self.i;
        if !self.at(TokenKind::Eq) {
            self.refuse_ss_target(self.i, Some("EQUAL"));
            return None;
        }
        self.bump();
        let rhs_start = self.i;
        let power_refusals_before = self.ungrouped_power_refusals;
        self.in_steady_state_rhs = true;
        let (rhs, clean, _) = self.parse_expr_side(ExprStop::Semi);
        self.in_steady_state_rhs = false;
        if rhs.is_none() {
            let (span, unexpected) = self.ss_unexpected_token(rhs_start);
            self.push_bison(span, format!("syntax error, unexpected {unexpected}"));
        }
        let end = self.i;
        let span = Span {
            start: self.tokens[start].span.start,
            end: self.current_start(),
        };
        let completed = self.at(TokenKind::Semi);
        self.eat(TokenKind::Semi);
        if self.ungrouped_power_refusals != power_refusals_before {
            return None;
        }
        let rhs_expr = Some(if clean {
            rhs.unwrap_or_else(|| self.alloc_error(span))
        } else {
            self.alloc_error(span)
        });
        let valid_rhs = completed
            && rhs_expr.is_some_and(|id| {
                !matches!(self.model.exprs.get(id).kind, ExprKind::Error)
                    && !self.refused_constructors.contains(&id)
            });
        let mut outputs = Vec::new();
        let mut target_actions_valid = valid_rhs;
        for &(name, token) in &targets {
            let target_span = self.tokens[token].span;
            let context = self.model.symbol_context();
            let target = crate::engine::language::model::SteadyStateTarget {
                name,
                span: target_span,
                symbol_type_context: context,
                action_attempted: target_actions_valid,
            };
            if target_actions_valid && !self.is_known_symbol(name) {
                self.model.mod_file_locals.push(name);
                self.record_symbol_declaration(
                    name,
                    target_span,
                    crate::engine::language::model::SymbolKind::ModFileLocal,
                );
                self.retain_last_symbol_occurrence(token);
            }
            target_actions_valid &= self.model.steady_state_target_is_valid(&target);
            outputs.push(target);
        }
        if target_actions_valid {
            for &(name, token) in &targets {
                self.record_write(name, token);
            }
        }
        let lhs_expr = if bracketed {
            None
        } else {
            let (name, token) = targets[0];
            let span = self.tokens[token].span;
            // This written target is a binding, not an ordinary expression
            // read. Keep navigation without adding it to a constructor tree.
            Some(self.model.exprs.alloc(
                ExprKind::Ident {
                    name,
                    timing: 0,
                    ident_span: span,
                    timing_span: None,
                },
                span,
            ))
        };
        Some(Equation {
            parse_order: start,
            text: join_lexemes(self.src, &self.tokens[start..end]),
            name: String::new(),
            span,
            lhs: join_lexemes(self.src, &self.tokens[start..equal]),
            rhs: join_lexemes(self.src, &self.tokens[rhs_start..end]),
            lhs_expr,
            rhs_expr,
            steady_state_targets: outputs,
            is_local: false,
            model_local: false,
            static_tag: false,
            dynamic_tag: false,
            tags: Vec::new(),
            tag_map: BTreeMap::new(),
            tag_twice: Vec::new(),
            complementarity: None,
            active_tokens: start..end,
        })
    }

    fn ss_block_word_token(&self, index: usize) -> Option<&'static str> {
        let token = self.tokens.get(index)?;
        if token.kind != TokenKind::Ident {
            return None;
        }
        model_block_keyword_token(self.lexeme(token))
    }

    fn ss_symbol_token(token: &str) -> bool {
        // DynareBison.yy:5165, not a list of words that happen to look reserved.
        matches!(
            token,
            "IDENTIFIER"
                | "ALPHA"
                | "BETA"
                | "NINV"
                | "ABAND"
                | "CMS"
                | "NCMS"
                | "CNUM"
                | "GAMMA"
                | "INV_GAMMA"
                | "INV_GAMMA1"
                | "INV_GAMMA2"
                | "NORMAL"
                | "UNIFORM"
                | "EPS"
                | "PDF"
                | "FIG"
                | "NONE"
                | "DR"
                | "PRIOR"
                | "TRUE"
                | "FALSE"
                | "BIND"
                | "RELAX"
                | "ERROR_BIND"
                | "ERROR_RELAX"
                | "KIND"
                | "LL"
                | "DL"
                | "DD"
                | "ADD"
                | "MULTIPLY"
                | "MFS"
                | "RESIDUAL"
                | "AIM"
                | "NAME"
        )
    }

    fn parse_initval_block(&mut self) {
        let opener_span = self.bump_init_end_opener(true);
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("initval", opener_span, body_i, body_end_i);
        if self.i > body_end_i {
            self.record_missing_final("initval", body_i, body_end_i);
        }
        let end = self.block_end_after_consume();
        self.model.initval_block = Some(Span { start, end });
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            if self.refuse_end_word(body_end_i) {
                continue;
            }
            let before = self.i;
            if let Some(a) = self.parse_named_assignment(None) {
                if self.i > before
                    && self.tokens[self.i - 1].kind == TokenKind::Semi
                    && a.expr.is_some_and(|expr| {
                        self.model
                            .assignment_syntax
                            .get(&expr)
                            .is_some_and(|syntax| syntax.full_rhs)
                    })
                {
                    self.model.format_rows.push(before..self.i);
                }
                self.model.initval.push(a);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    fn parse_endval_block(&mut self) {
        let opener_i = self.i;
        let opener_span = self.bump_init_end_opener(false);
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_block_end(Some(PowerRow::Assignment));
        self.record_missing_end_if_unclosed("endval", opener_span, body_i, body_end_i);
        if self.i > body_end_i {
            self.record_missing_final("endval", body_i, body_end_i);
        }
        let end = self.block_end_after_consume();
        self.model.endval_block = Some(Span { start, end });
        self.collect_endval_instruction(opener_i, body_i, body_end_i, end);
    }

    fn parse_histval_block(&mut self) {
        let opener_span = self.bump_histval_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_block_end(Some(PowerRow::Assignment));
        self.record_missing_end_if_unclosed("histval", opener_span, body_i, body_end_i);
        let end = self.block_end_after_consume();
        if self.model.histval_block.is_none() {
            self.model.histval_block = Some(Span { start, end });
        }
        self.model
            .histval_block_starts
            .push(self.model.histval.len());
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            if self.refuse_end_word(body_end_i) {
                continue;
            }
            let before = self.i;
            if let Some(entry) = self.parse_histval_entry(body_end_i) {
                if self.i > before && self.tokens[self.i - 1].kind == TokenKind::Semi {
                    self.model.format_rows.push(before..self.i);
                }
                self.model.histval.push(entry);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    fn bump_histval_opener(&mut self) -> Span {
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            self.record_option_twice(from, self.i);
            if self.option_ident_in_range(from, self.i, "all_values_required") {
                if !self.model.histval_all_values_required {
                    self.record_bare_setting(
                        "histval_all_values_required",
                        "all_values_required",
                        from,
                        self.i,
                    );
                }
                self.model.histval_all_values_required = true;
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        Span { start, end }
    }

    fn parse_histval_entry(&mut self, end_i: usize) -> Option<HistvalEntry> {
        if self.i >= end_i || !self.at(TokenKind::Ident) {
            return None;
        }
        let name_token_i = self.i;
        let name_tok = self.bump();
        let lexeme = self.lexeme(&name_tok).to_string();
        let name = self.intern.intern(&lexeme);
        if !self.at(TokenKind::LParen) {
            return None;
        }
        let lag_start = self.i;
        let (lag, _) = self.parse_signed_int_in_parens();
        let lag_tokens = &self.tokens[lag_start..self.i];
        let valid_lag = match lag_tokens {
            [open, number, close] => {
                open.kind == TokenKind::LParen
                    && number.kind == TokenKind::Number
                    && number.text(self.src).parse::<i32>().is_ok()
                    && close.kind == TokenKind::RParen
            }
            [open, sign, number, close] => {
                open.kind == TokenKind::LParen
                    && matches!(sign.kind, TokenKind::Plus | TokenKind::Minus)
                    && number.kind == TokenKind::Number
                    && number.text(self.src).parse::<i32>().is_ok()
                    && close.kind == TokenKind::RParen
            }
            _ => false,
        };
        let has_equal = self.at(TokenKind::Eq);
        self.eat(TokenKind::Eq);
        let expr = self.check_row_power(Self::parse_expr)?;
        let accepted_assignment = valid_lag
            && has_equal
            && self.i < end_i
            && self.at(TokenKind::Semi)
            && expr.is_some_and(|id| {
                !matches!(self.model.exprs.get(id).kind, ExprKind::Error)
                    && !self.refused_constructors.contains(&id)
            });
        let end = self.finish_shock_stmt(end_i);
        if has_equal {
            self.record_write(name, name_token_i);
        }
        Some(HistvalEntry {
            symbol_type_context: self.model.symbol_context(),
            name,
            lag,
            span: Span {
                start: name_tok.span.start,
                end,
            },
            expr,
            active_tokens: name_token_i..self.i,
            accepted_assignment,
        })
    }

    fn parse_osr_params_bounds(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("osr_params_bounds", opener_span, body_i, body_end_i);
        let end = self.current_start();
        if self.model.osr_params_bounds_span.is_none() {
            self.model.osr_params_bounds_span = Some(Span { start, end });
        }
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(bound) = self.parse_osr_bound(body_end_i) {
                self.model.osr_params_bounds.push(bound);
            }
            if self.i <= before {
                self.bump();
            }
        }
        self.i = saved;
    }

    fn parse_osr_bound(&mut self, end_i: usize) -> Option<OsrBound> {
        if self.i >= end_i || !self.at(TokenKind::Ident) {
            return None;
        }
        let row_i = self.i;
        let name_tok = self.bump();
        let lexeme = self.lexeme(&name_tok).to_string();
        let name = self.intern.intern(&lexeme);
        self.eat(TokenKind::Comma);
        let lower = self.parse_expr();
        self.eat(TokenKind::Comma);
        let upper = self.parse_expr();
        let end = self.finish_shock_stmt(end_i);
        Some(OsrBound {
            active_tokens: row_i..self.i,
            name,
            span: Span {
                start: name_tok.span.start,
                end,
            },
            lower,
            upper,
        })
    }

    fn parse_generate_irfs_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("generate_irfs", opener_span, body_i, body_end_i);
        let end = self.current_start();
        if self.model.generate_irfs_span.is_none() {
            self.model.generate_irfs_span = Some(Span { start, end });
        }
        self.model
            .generate_irfs_block_starts
            .push(self.model.generate_irfs.len());
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(el) = self.parse_generate_irfs_element(body_end_i) {
                self.model.generate_irfs.push(el);
            }
            if self.i <= before {
                self.bump();
            }
        }
        self.i = saved;
    }

    fn parse_generate_irfs_element(&mut self, end_i: usize) -> Option<GenerateIrfsElement> {
        if self.i >= end_i || !self.at(TokenKind::Ident) {
            return None;
        }
        let row_from = self.i;
        let name_tok = self.bump();
        let lexeme = self.lexeme(&name_tok).to_string();
        let name = self.intern.intern(&lexeme);
        let mut exos = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::Ident) {
                let exo_tok = self.bump();
                let exo_lex = self.lexeme(&exo_tok).to_string();
                let exo = self.intern.intern(&exo_lex);
                self.eat(TokenKind::Eq);
                if self.at(TokenKind::Plus) || self.at(TokenKind::Minus) {
                    self.bump();
                }
                if self.at(TokenKind::Number) {
                    self.bump();
                }
                self.retain_fact_receipt("generate_irfs_exog_callback", self.i, Vec::new());
                exos.push((exo, exo_tok.span));
                continue;
            }
            self.bump();
        }
        let end = self.finish_shock_stmt(end_i);
        self.retain_fact_receipt(
            "generate_irfs_callback",
            self.i,
            std::iter::once(row_from..self.i).collect(),
        );
        Some(GenerateIrfsElement {
            name,
            span: Span {
                start: name_tok.span.start,
                end,
            },
            exos,
        })
    }

    /// `epilogue; ident = expr; ? end;` Names are epilogue-typed, not endogenous.
    fn parse_epilogue_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("epilogue", opener_span, body_i, body_end_i);
        let end = self.block_end_after_consume();
        if self.model.epilogue_block.is_none() {
            self.model.epilogue_block = Some(Span { start, end });
        }
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            if self.refuse_end_word(body_end_i) {
                continue;
            }
            let before = self.i;
            // Bison declares the epilogue LHS before reading its RHS, so a
            // self-reference is already in scope at its constructor action.
            if self.looks_like_assignment_start() {
                let token = self.tokens[self.i].clone();
                let name = self.intern.intern(token.text(self.src));
                self.record_symbol_declaration(
                    name,
                    token.span,
                    crate::engine::language::model::SymbolKind::Epilogue,
                );
                self.retain_last_symbol_occurrence(before);
                self.model
                    .type_event_callback_orders
                    .insert(self.model.symbol_type_events.len() - 1, before + 1);
            }
            if let Some(assignment) = self.parse_named_assignment(None) {
                self.model.epilogue.push(assignment);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    /// `trend_var(options) A, B;` / `log_trend_var(options) A;`
    fn parse_trend_declaration(&mut self, log_trend: bool) {
        self.bump();
        let mut growth = None;
        if self.at(TokenKind::LParen) {
            self.bump();
            while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) {
                if self.at_ident_ci("growth_factor") || self.at_ident_ci("log_growth_factor") {
                    self.bump();
                    if self.at(TokenKind::Eq) {
                        self.bump();
                        let expr = self.parse_expr();
                        if growth.is_none() {
                            growth = expr;
                        }
                    }
                    continue;
                }
                if self.at(TokenKind::LParen) {
                    self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                    continue;
                }
                self.bump();
            }
            self.eat(TokenKind::RParen);
        }
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Latex) {
                let tok = self.bump();
                let tex_name = closed_tex_name(self.lexeme(&tok));
                if let Some(row) = self.model.written_declarations.last_mut()
                    && row.statement_id == self.model.statements.len()
                {
                    row.declaration.tex_name = tex_name;
                    row.token_range.end = self.i;
                }
                continue;
            }
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                let name = self.intern.intern(&lex);
                self.record_symbol_declaration(
                    name,
                    tok.span,
                    if log_trend {
                        crate::engine::language::model::SymbolKind::LogTrendVar
                    } else {
                        crate::engine::language::model::SymbolKind::TrendVar
                    },
                );
                self.model.trend_vars.push(TrendVar {
                    parse_order: self.i,
                    name,
                    span: tok.span,
                    log_trend,
                    growth,
                });
                self.model.written_declarations.push(
                    crate::engine::language::model::WrittenDeclaration {
                        statement_id: self.model.statements.len(),
                        written_kind: if log_trend {
                            "log_trend_var"
                        } else {
                            "trend_var"
                        }
                        .to_string(),
                        token_range: self.i - 1..self.i,
                        declaration: Decl {
                            parse_order: self.i,
                            symbol_type_context: self.model.symbol_context(),
                            name,
                            span: tok.span,
                            long_name: None,
                            tex_name: None,
                            log_transform: false,
                            heterogeneity: None,
                        },
                    },
                );
                continue;
            }
            self.bump();
        }
        self.eat(TokenKind::Semi);
    }

    /// `load_params_and_steady_state('file');`
    fn parse_load_params(&mut self) {
        let start = self.current_start();
        self.bump();
        let mut filename = None;
        let mut filename_tokens = None;
        if self.at(TokenKind::LParen) {
            self.bump();
            if self.at(TokenKind::String) || self.at(TokenKind::Ident) {
                filename_tokens = Some(self.i..self.i + 1);
                let tok = self.bump();
                filename = Some(self.lexeme(&tok).to_string());
            }
            while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) {
                self.bump();
            }
            self.eat(TokenKind::RParen);
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        if self.model.load_params_file.is_none()
            && let Some(raw) = filename
        {
            let file = unquote_string(&raw).replace('\\', "/");
            self.model.load_params_file = Some((file, Span { start, end }));
            if let Some(tokens) = filename_tokens {
                self.record_setting_receipt("load_params_file", tokens, None);
            }
        }
    }

    /// `filter_initial_state; name(lag) = expr; ? end;`
    fn parse_filter_initial_state_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed(
            "filter_initial_state",
            opener_span,
            body_i,
            body_end_i,
        );
        let end = self.block_end_after_consume();
        if self.model.filter_initial_state_block.is_none() {
            self.model.filter_initial_state_block = Some(Span { start, end });
        }
        self.model
            .filter_initial_state_block_starts
            .push(self.model.filter_initial_state.len());
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(entry) = self.parse_histval_entry(body_end_i) {
                self.model.filter_initial_state.push(entry);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    /// `external_function(name=?, nargs=?, first_deriv_provided[, =?], ?);`
    fn parse_external_function(&mut self) {
        let statement_from = self.i;
        let start = self.current_start();
        self.bump();
        let mut stmt = ExternalFunctionStmt {
            parse_order: self.i,
            name: None,
            nargs: None,
            first_deriv: None,
            second_deriv: None,
            span: Span { start, end: start },
        };
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.bump();
            while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) {
                let Some(opt) = self.parse_external_function_option() else {
                    self.bump();
                    continue;
                };
                let value = if opt.value_lex.is_empty() {
                    None
                } else {
                    Some((opt.value_lex.clone(), opt.value_span))
                };
                match opt.ident.to_ascii_lowercase().as_str() {
                    "name" if stmt.name.is_none() => {
                        if let Some((raw, span)) = value {
                            let id = self.intern.intern(&unquote_string(&raw));
                            stmt.name = Some((id, span));
                            self.push_external_function_name(id);
                        }
                    }
                    "nargs" if stmt.nargs.is_none() => {
                        stmt.nargs = value.as_ref().and_then(|(v, _)| parse_int_lexeme(v));
                    }
                    "first_deriv_provided" if stmt.first_deriv.is_none() => {
                        stmt.first_deriv = Some(self.deriv_spec(opt.span, value));
                    }
                    "second_deriv_provided" if stmt.second_deriv.is_none() => {
                        stmt.second_deriv = Some(self.deriv_spec(opt.span, value));
                    }
                    _ => {}
                }
            }
            self.eat(TokenKind::RParen);
            // This grammar keeps the first repeated option. Nameless malformed
            // forms retain the reviewed E322 missing-name substitution.
            if stmt.name.is_some() {
                self.record_pinned_option_membership("external_function", from, self.i);
                self.record_simple_option_values("external_function", from, self.i);
                self.record_option_commas("external_function", from, self.i);
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        stmt.span = Span { start, end };
        let mut declared = Vec::new();
        if let Some((name, span)) = stmt.name {
            declared.push((name, span));
        }
        for deriv in [stmt.first_deriv, stmt.second_deriv].into_iter().flatten() {
            if let DerivSpec::Named(name, span) = deriv {
                declared.push((name, span));
            }
        }
        declared.sort_by_key(|(_, span)| (span.start, span.end));
        for (name, span) in declared {
            self.record_symbol_declaration(
                name,
                span,
                crate::engine::language::model::SymbolKind::ExternalFunction,
            );
            if let Some(at) =
                (statement_from..self.i).find(|&at| self.tokens[at].span.start == span.start)
            {
                let end = (at..self.i)
                    .find(|&at| self.tokens[at].span.end == span.end)
                    .map_or(at + 1, |at| at + 1);
                self.model
                    .type_event_occurrences
                    .push((self.model.symbol_type_events.len() - 1, at..end));
                self.model.written_declarations.push(
                    crate::engine::language::model::WrittenDeclaration {
                        statement_id: self.model.statements.len(),
                        written_kind: "external_function".to_string(),
                        token_range: at..end,
                        declaration: Decl {
                            parse_order: at + 1,
                            symbol_type_context: self.model.symbol_context(),
                            name,
                            span,
                            long_name: None,
                            tex_name: None,
                            log_transform: false,
                            heterogeneity: None,
                        },
                    },
                );
            }
        }
        self.model.external_functions.push(stmt);
    }

    fn parse_external_function_option(&mut self) -> Option<TopOption> {
        if !self.at(TokenKind::Ident) {
            return None;
        }
        let ident = self.lexeme(&self.tokens[self.i]).to_string();
        let token_index = self.i;
        let span = self.tokens[self.i].span;
        let mut eq = false;
        if self.peek_kind(1) == Some(TokenKind::Eq) {
            eq = true;
        } else if self.peek_kind(1) != Some(TokenKind::Comma)
            && self.peek_kind(1) != Some(TokenKind::RParen)
        {
            return None;
        }
        self.bump();
        let mut value_lex = String::new();
        let mut value_span = span;
        if eq {
            self.bump();
            if self.at(TokenKind::String) || self.at(TokenKind::Ident) || self.at(TokenKind::Number)
            {
                let tok = self.bump();
                value_lex = self.lexeme(&tok).to_string();
                value_span = tok.span;
                if tok.kind == TokenKind::Ident
                    && matches!(
                        ident.to_ascii_lowercase().as_str(),
                        "name" | "first_deriv_provided" | "second_deriv_provided"
                    )
                {
                    while self.at(TokenKind::Dot) && self.peek_kind(1) == Some(TokenKind::Ident) {
                        self.bump();
                        let part = self.bump();
                        value_lex.push('.');
                        value_lex.push_str(self.lexeme(&part));
                        value_span.end = part.span.end;
                    }
                }
            }
        }
        Some(TopOption {
            token_index,
            active_tokens: token_index..self.i,
            ident,
            span,
            eq,
            value_lex,
            value_span,
        })
    }

    fn deriv_spec(&mut self, opt_span: Span, value: Option<(String, Span)>) -> DerivSpec {
        match value {
            // Their driver declares a named derivative as an externalFunction
            // symbol too (`ParsingDriver::external_function`), so the name lands
            // in the same unsupported-slot set as `name=`.
            Some((lex, span)) => {
                let id = self.intern.intern(&unquote_string(&lex));
                self.push_external_function_name(id);
                DerivSpec::Named(id, span)
            }
            None => DerivSpec::Bare(opt_span),
        }
    }

    fn push_external_function_name(&mut self, id: Name) {
        let info = self.supplemental_names.entry(id).or_default();
        if !info.external {
            info.external = true;
            self.model.external_function_names.push(id);
        }
    }

    fn external_name(&self, name: Name) -> bool {
        self.supplemental_names
            .get(&name)
            .is_some_and(|n| n.external)
    }

    fn implicit_call(&self, name: Name) -> bool {
        self.supplemental_names
            .get(&name)
            .is_some_and(|n| n.implicit_call)
    }

    /// `init2shocks(name=group); endo exo; ? end;`
    fn parse_init2shocks_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("init2shocks", opener_span, body_i, body_end_i);
        let (group, group_span) = self.group_name_from_opener(opener_span);
        let span = Span {
            start: opener_span.start,
            end: self.block_end_after_consume(),
        };
        let mut rows = Vec::new();
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) || self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(row) = self.parse_pair_symbols(body_end_i) {
                rows.push(row);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        self.model.init2shocks_blocks.push(Init2ShocksBlock {
            group,
            group_span,
            rows,
            span,
        });
    }

    /// Two symbols through `;`: `a b;` or `a, b;`.
    fn parse_pair_symbols(&mut self, end_i: usize) -> Option<Init2ShocksRow> {
        if !self.at(TokenKind::Ident) {
            return None;
        }
        let row_from = self.i;
        let first = self.bump();
        let first_lex = self.lexeme(&first).to_string();
        self.eat(TokenKind::Comma);
        if !self.at(TokenKind::Ident) {
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        let second = self.bump();
        let second_lex = self.lexeme(&second).to_string();
        let end = self.finish_shock_stmt(end_i);
        self.retain_fact_receipt(
            "init2shocks_callback",
            self.i,
            std::iter::once(row_from..self.i).collect(),
        );
        Some(Init2ShocksRow {
            symbol_type_context: self.model.symbol_context(),
            endo: self.intern.intern(&first_lex),
            endo_span: first.span,
            exo: self.intern.intern(&second_lex),
            exo_span: second.span,
            span: Span {
                start: first.span.start,
                end,
            },
        })
    }

    /// `homotopy_setup[(from_initval_to_endval)]; name, expr[, expr]; ? end;`
    fn parse_homotopy_setup_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("homotopy_setup", opener_span, body_i, body_end_i);
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) || self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(row) = self.parse_homotopy_row(body_end_i) {
                if self.i > before && self.tokens[self.i - 1].kind == TokenKind::Semi {
                    self.model.format_rows.push(before..self.i);
                }
                self.model.homotopy_rows.push(row);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    fn parse_homotopy_row(&mut self, end_i: usize) -> Option<HomotopyRow> {
        if !self.at(TokenKind::Ident) {
            return None;
        }
        let row_from = self.i;
        let name_tok = self.bump();
        let lex = self.lexeme(&name_tok).to_string();
        if !self.at(TokenKind::Comma) {
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        while self.i < end_i && !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let before = self.i;
            self.parse_expr();
            if self.i <= before {
                self.bump();
            }
        }
        let end = self.finish_shock_stmt(end_i);
        self.retain_fact_receipt(
            "homotopy_callback",
            self.i,
            std::iter::once(row_from..self.i).collect(),
        );
        Some(HomotopyRow {
            symbol_type_context: self.model.symbol_context(),
            name: self.intern.intern(&lex),
            span: Span {
                start: name_tok.span.start,
                end,
            },
        })
    }

    /// `shock_groups[(name=group)]; symbol = name_list; ? end;`
    fn parse_shock_groups_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("shock_groups", opener_span, body_i, body_end_i);
        let (group, group_span) = self.group_name_from_opener(opener_span);
        let span = Span {
            start: opener_span.start,
            end: self.block_end_after_consume(),
        };
        let saved = self.i;
        self.i = body_i;
        let row_start = self.model.shock_groups.len();
        self.model.shock_group_block_starts.push(row_start);
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) || self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(group) = self.parse_shock_group(body_end_i) {
                self.model.shock_groups.push(group);
                self.retain_fact_receipt(
                    "shock_instruction",
                    before,
                    std::iter::once(before..self.i).collect(),
                );
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        self.model.shock_group_blocks.push(ShockGroupBlock {
            group,
            group_span,
            row_start,
            row_end: self.model.shock_groups.len(),
            span,
        });
    }

    fn parse_shock_group(&mut self, end_i: usize) -> Option<ShockGroup> {
        if !self.at(TokenKind::Ident) && !self.at(TokenKind::String) {
            return None;
        }
        // The label token: `g1 = …` or `'g1' = …`. Their grammar takes both
        // (`symbol` / `QUOTED_STRING`), and the reuse warning compares the
        // unquoted text, so quotes are stripped here.
        let label_tok = self.bump();
        let label = unquote_string(self.lexeme(&label_tok));
        let label_span = label_tok.span;
        if !self.at(TokenKind::Eq) {
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        self.bump();
        let mut members = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                self.retain_fact_receipt("shock_group_member_callback", self.i, Vec::new());
                members.push((self.intern.intern(&lex), tok.span));
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        Some(ShockGroup {
            symbol_type_context: self.model.symbol_context(),
            label,
            label_span,
            members,
            span: Span {
                start: label_tok.span.start,
                end,
            },
        })
    }

    /// `method_of_moments[(?)];` — a `;` statement, not a block. Its `(…)` list is
    /// recorded as `FamilyOption` rows and keeps the option side-effects the skip
    /// path used to run, so **W160** / **E271** do not move.
    fn parse_mom_statement(&mut self) {
        let keyword = self.bump().span;
        let mut options = Vec::new();
        let mut has_option_list = false;
        if self.at(TokenKind::LParen) {
            has_option_list = true;
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            let close_i = self.i;
            self.record_deprecated_options_in_range(from, close_i);
            self.record_skip_command_options("method_of_moments", from, close_i);
            self.record_option_twice(from, close_i);
            self.record_pinned_option_membership("method_of_moments", from, close_i);
            options = self.read_family_options(from, close_i);
        }
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        // The clash check reads the keyword's own span, not the statement's.
        if self.model.method_of_moments_span.is_none() {
            self.model.method_of_moments_span = Some(keyword);
        }
        self.retain_fact_receipt("mom_statement_callback", self.i, Vec::new());
        self.model.mom_statements.push(MomStatement {
            span: Span {
                start: keyword.start,
                end,
            },
            has_option_list,
            options,
        });
    }

    /// `matched_moments;` one model expression per `;`, `end;`.
    fn parse_matched_moments_block(&mut self) {
        // A row is one expression. A declared opener spelling (`shocks;`) is that
        // expression, which 7.1 accepts; it is not the next block.
        self.in_equation_body = true;
        let (opener_span, _, body_i, body_end_i) = self.bump_block_opener("matched_moments");
        let end = self.block_end_after_consume();
        self.model.matched_moments_blocks.push(Span {
            start: opener_span.start,
            end,
        });
        let first_row = self.model.matched_moments.len();
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            if let Some(row) = self.read_matched_moment(body_end_i) {
                self.model.matched_moments.push(row);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        let walk_context = self.model.symbol_context();
        for row in &mut self.model.matched_moments[first_row..] {
            row.walk_context = walk_context;
        }
        self.model.moment_block_callbacks.push(
            crate::engine::language::model::MomentBlockCallback {
                rows: first_row..self.model.matched_moments.len(),
                order: (saved > body_end_i
                    && self
                        .tokens
                        .get(saved - 1)
                        .is_some_and(|token| token.kind == TokenKind::Semi))
                .then_some(saved),
            },
        );
        self.in_equation_body = false;
        self.i = saved;
    }

    /// One `model_expression ';'` row. An empty row is skipped, not stored.
    /// A token the grammar cannot reduce (`y = 3`, `foo.bar`) records the
    /// sentence 7.1 prints and stores nothing.
    fn read_matched_moment(&mut self, end_i: usize) -> Option<MatchedMoment> {
        if self.at(TokenKind::Semi) {
            self.bump();
            return None;
        }
        if self.looks_like_dotted_name() {
            return self.read_dotted_moment(end_i);
        }
        let start = self.current_start();
        let expr_from = self.i;
        let use_from = self.model.model_expression_uses.len();
        let expr = self.check_row_power(Self::parse_expr)?;
        if !self.at(TokenKind::Semi) {
            // `y = 3` stops on EQUAL and names nothing it expected.
            let expecting = if self.at(TokenKind::Eq) {
                None
            } else {
                Some("';'")
            };
            self.record_syntax_at(self.i, expecting);
            self.skip_until_semi();
            self.eat(TokenKind::Semi);
            return None;
        }
        let text = join_lexemes(self.src, &self.tokens[expr_from..self.i]);
        let end = self.finish_row(end_i);
        Some(MatchedMoment {
            active_tokens: expr_from..self.i,
            text,
            span: Span { start, end },
            expr,
            expression_uses: use_from..self.model.model_expression_uses.len(),
            walk_context: self.model.symbol_context(),
        })
    }

    /// `matched_irfs[(overwrite)];` one `var`/`varexo` pair per `;`, `end;`.
    fn parse_matched_irfs_block(&mut self) {
        let parse_order = self.i;
        let (opener_span, word, body_i, body_end_i) = self.bump_block_opener("matched_irfs");
        let end = self.block_end_after_consume();
        let rows = self.read_matched_irfs_rows(body_i, body_end_i);
        self.model.matched_irfs.push(MatchedIrfsBlock {
            parse_order,
            opener_tokens: parse_order..body_i,
            span: Span {
                start: opener_span.start,
                end,
            },
            overwrite: is_flag_word(&word, "overwrite"),
            rows,
        });
    }

    fn read_matched_irfs_rows(&mut self, body_i: usize, body_end_i: usize) -> Vec<MatchedIrfsRow> {
        let saved = self.i;
        self.i = body_i;
        let mut rows = Vec::new();
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            if let Some(row) = self.read_matched_irfs_row(body_end_i, rows.is_empty()) {
                rows.push(row);
            }
            if self.i <= before {
                self.skip_until_semi();
                self.eat(TokenKind::Semi);
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        rows
    }

    /// One `var ENDO; varexo EXO; periods …; values …; [weights …;]` row, in either
    /// `var`/`varexo` order and either `values`/`weights` order.
    ///
    /// A token the grammar cannot reduce records 7.1's sentence and abandons the
    /// rest of the block: their parser stops at the first of these.
    fn read_matched_irfs_row(&mut self, end_i: usize, block_empty: bool) -> Option<MatchedIrfsRow> {
        let row_i = self.i;
        let start = self.current_start();
        if !self.at_ident_ci("var") && !self.at_ident_ci("varexo") {
            let expecting = if block_empty {
                "VAR or VAREXO"
            } else {
                "END or VAR or VAREXO"
            };
            self.record_syntax_at(self.i, Some(expecting));
            return None;
        }
        let mut endogenous = None;
        let mut exogenous = None;
        let mut represented_tokens = Vec::new();
        while self.at_ident_ci("var") || self.at_ident_ci("varexo") {
            let field_i = self.i;
            let is_var = self.at_ident_ci("var");
            self.bump();
            let (name, span) = self.read_symbol()?;
            if !self.at(TokenKind::Semi) {
                // `var y(1)` — the name slot is a symbol, then `;`.
                self.record_syntax_at(self.i, Some("';'"));
                self.i = end_i;
                return None;
            }
            self.eat(TokenKind::Semi);
            if is_var {
                if endogenous.is_none() {
                    represented_tokens.push(field_i..self.i);
                }
                endogenous.get_or_insert((name, span));
            } else {
                if exogenous.is_none() {
                    represented_tokens.push(field_i..self.i);
                }
                exogenous.get_or_insert((name, span));
            }
        }
        let (endogenous, endogenous_span) = endogenous?;
        let (exogenous, exogenous_span) = exogenous?;
        self.record_moment_names(
            "matched_irfs",
            vec![(endogenous, endogenous_span)],
            Some((exogenous, exogenous_span)),
        );
        if !self.at_ident_ci("periods") {
            self.record_syntax_at(self.i, Some("PERIODS"));
            self.i = end_i;
            return None;
        }
        let periods_i = self.i;
        let periods = match self.read_irf_period_list(end_i) {
            Some(periods) => periods,
            None => {
                self.i = end_i;
                return None;
            }
        };
        represented_tokens.push(periods_i..self.i);
        let value_weights = match self.read_irf_value_weights(end_i) {
            Some(lists) => lists,
            None => {
                self.i = end_i;
                return None;
            }
        };
        let end = self.finish_row(end_i);
        represented_tokens.extend(value_weights.represented_tokens);
        Some(MatchedIrfsRow {
            active_tokens: row_i..self.i,
            period_tokens: periods.tokens,
            value_tokens: value_weights.value_tokens,
            weight_tokens: value_weights.weight_tokens,
            represented_tokens,
            endogenous,
            endogenous_span,
            exogenous,
            exogenous_span,
            periods: periods.spans,
            values: value_weights.values,
            value_exprs: value_weights.value_exprs,
            weights: value_weights.weights,
            weight_exprs: value_weights.weight_exprs,
            span: Span { start, end },
        })
    }

    /// `matched_irfs_weights[(overwrite)];` one four-name tuple per `;`, `end;`.
    fn parse_matched_irfs_weights_block(&mut self) {
        let parse_order = self.i;
        let (opener_span, word, body_i, body_end_i) =
            self.bump_block_opener("matched_irfs_weights");
        let end = self.block_end_after_consume();
        let saved = self.i;
        self.i = body_i;
        let mut rows = Vec::new();
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            if let Some(row) = self.read_matched_irfs_weight_row(body_end_i) {
                rows.push(row);
            }
            if self.i <= before {
                self.skip_until_semi();
                self.eat(TokenKind::Semi);
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        self.model
            .matched_irfs_weight_rows
            .extend(rows.iter().cloned());
        self.model
            .matched_irfs_weights
            .push(MatchedIrfsWeightsBlock {
                parse_order,
                opener_tokens: parse_order..body_i,
                span: Span {
                    start: opener_span.start,
                    end,
                },
                overwrite: is_flag_word(&word, "overwrite"),
                rows,
            });
    }

    /// One `name(periods), exo, name(periods), exo, expression;` row.
    fn read_matched_irfs_weight_row(&mut self, end_i: usize) -> Option<MatchedIrfsWeight> {
        let row_i = self.i;
        let start = self.current_start();
        let (left_endo, left_endo_span, left_periods, left_periods_span) =
            self.read_weighted_symbol()?;
        self.eat(TokenKind::Comma);
        let (left_exo, left_exo_span) = self.read_symbol()?;
        self.record_moment_names(
            "matched_irfs_weights",
            vec![(left_endo, left_endo_span)],
            Some((left_exo, left_exo_span)),
        );
        self.eat(TokenKind::Comma);
        let (right_endo, right_endo_span, right_periods, right_periods_span) =
            self.read_weighted_symbol()?;
        self.eat(TokenKind::Comma);
        let (right_exo, right_exo_span) = self.read_symbol()?;
        self.record_moment_names(
            "matched_irfs_weights",
            vec![(right_endo, right_endo_span)],
            Some((right_exo, right_exo_span)),
        );
        self.eat(TokenKind::Comma);
        let (weight_text, weight_span, weight_expr) = self.read_expression_text();
        let end = self.finish_row(end_i);
        Some(MatchedIrfsWeight {
            active_tokens: row_i..self.i,
            left_endo,
            left_endo_span,
            left_periods,
            left_periods_span,
            left_exo,
            left_exo_span,
            right_endo,
            right_endo_span,
            right_periods,
            right_periods_span,
            right_exo,
            right_exo_span,
            weight_text,
            weight_span,
            weight_expr,
            span: Span { start, end },
        })
    }

    /// `name` then the required `(integer_or_range)`. `1` and `1:2` are each one
    /// period entry. A missing `(` is their syntax error on the next token.
    fn read_weighted_symbol(&mut self) -> Option<(Name, Span, String, Span)> {
        let (name, span) = self.read_symbol()?;
        if !self.at(TokenKind::LParen) {
            self.record_syntax_at(self.i, Some("'('"));
            return None;
        }
        self.read_checked_paren(false)
            .map(|(text, group_span)| (name, span, text, group_span))
    }

    /// `moment_calibration;` one `name, name[(lags)], range;` row, `end;`.
    fn parse_moment_calibration_block(&mut self) {
        let parse_order = self.i;
        let (opener_span, _, body_i, body_end_i) = self.bump_block_opener("moment_calibration");
        let end = self.block_end_after_consume();
        let saved = self.i;
        self.i = body_i;
        let mut rows = Vec::new();
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            let uses_before = self.model.outside_expression_uses.len();
            if let Some(row) = self.read_moment_calibration_row(body_end_i) {
                rows.push(row);
            } else {
                self.model.outside_expression_uses.truncate(uses_before);
            }
            if self.i <= before {
                self.skip_until_semi();
                self.eat(TokenKind::Semi);
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        self.model.moment_calibration.push(MomentCalibrationBlock {
            parse_order,
            opener_tokens: parse_order..body_i,
            span: Span {
                start: opener_span.start,
                end,
            },
            rows,
        });
    }

    fn read_moment_calibration_row(&mut self, end_i: usize) -> Option<MomentCalibrationRow> {
        let row_i = self.i;
        let start = self.current_start();
        let (first, first_span) = self.read_symbol()?;
        if !self.at(TokenKind::Comma) {
            self.record_syntax_at(self.i, Some("COMMA"));
            return None;
        }
        self.eat(TokenKind::Comma);
        let (second, second_span) = self.read_symbol()?;
        let (lags, lags_span) = if self.at(TokenKind::LParen) {
            let (text, span) = self.read_checked_paren(true)?;
            (Some(text), Some(span))
        } else {
            (None, None)
        };
        if !self.at(TokenKind::Comma) {
            self.record_syntax_at(self.i, Some("COMMA"));
            return None;
        }
        self.bump();
        let range = self.read_calibration_range()?;
        if !self.at(TokenKind::Semi) {
            self.record_syntax_at(self.i, Some("';'"));
            self.finish_row(end_i);
            return None;
        }
        let end = self.finish_row(end_i);
        self.record_moment_names(
            "moment_calibration",
            vec![(first, first_span), (second, second_span)],
            None,
        );
        Some(MomentCalibrationRow {
            active_tokens: row_i..self.i,
            first,
            first_span,
            second,
            second_span,
            lags,
            lags_span,
            range,
            span: Span { start, end },
        })
    }

    /// `irf_calibration[(relative_irf)];` one `name[(periods)], exo, range;` row.
    fn parse_irf_calibration_block(&mut self) {
        let parse_order = self.i;
        let (opener_span, word, body_i, body_end_i) = self.bump_block_opener("irf_calibration");
        let end = self.block_end_after_consume();
        let saved = self.i;
        self.i = body_i;
        let mut rows = Vec::new();
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            let uses_before = self.model.outside_expression_uses.len();
            if let Some(row) = self.read_irf_calibration_row(body_end_i) {
                rows.push(row);
            } else {
                self.model.outside_expression_uses.truncate(uses_before);
            }
            if self.i <= before {
                self.skip_until_semi();
                self.eat(TokenKind::Semi);
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        self.model.irf_calibration.push(IrfCalibrationBlock {
            parse_order,
            opener_tokens: parse_order..body_i,
            span: Span {
                start: opener_span.start,
                end,
            },
            relative_irf: is_flag_word(&word, "relative_irf"),
            rows,
        });
    }

    fn read_irf_calibration_row(&mut self, end_i: usize) -> Option<IrfCalibrationRow> {
        let row_i = self.i;
        let start = self.current_start();
        let (endogenous, endogenous_span) = self.read_symbol()?;
        let (periods, periods_span) = if self.at(TokenKind::LParen) {
            let (text, span) = self.read_checked_paren(false)?;
            (Some(text), Some(span))
        } else {
            (None, None)
        };
        if !self.at(TokenKind::Comma) {
            self.record_syntax_at(self.i, Some("COMMA or '('"));
            return None;
        }
        self.eat(TokenKind::Comma);
        let (exogenous, exogenous_span) = self.read_symbol()?;
        if !self.at(TokenKind::Comma) {
            self.record_syntax_at(self.i, Some("COMMA"));
            return None;
        }
        self.bump();
        let range = self.read_calibration_range()?;
        if !self.at(TokenKind::Semi) {
            self.record_syntax_at(self.i, Some("';'"));
            self.finish_row(end_i);
            return None;
        }
        let end = self.finish_row(end_i);
        self.record_moment_names(
            "irf_calibration",
            vec![(endogenous, endogenous_span)],
            Some((exogenous, exogenous_span)),
        );
        Some(IrfCalibrationRow {
            active_tokens: row_i..self.i,
            endogenous,
            endogenous_span,
            periods,
            periods_span,
            exogenous,
            exogenous_span,
            range,
            span: Span { start, end },
        })
    }

    /// `[expr, expr]` / `+` / `-`: a calibration row's third column.
    fn read_calibration_range(&mut self) -> Option<CalibrationRange> {
        let issues_before = self.model.parse_issues.len();
        let syntax_before = self.model.mom_syntax.len();
        if self.at(TokenKind::LBrack) {
            let start = self.bump().span.start;
            let lower = self.read_range_side();
            if !self.at(TokenKind::Comma) {
                self.record_syntax_at(self.i, Some("COMMA"));
                return None;
            }
            self.bump();
            let upper = self.read_range_side();
            let end = if self.at(TokenKind::RBrack) {
                self.bump().span.end
            } else {
                self.record_syntax_at(self.i, Some("']'"));
                return None;
            };
            if self.model.parse_issues.len() != issues_before
                || self.model.mom_syntax.len() != syntax_before
            {
                return None;
            }
            return Some(CalibrationRange::Bracket {
                lower,
                upper,
                span: Span { start, end },
            });
        }
        if self.at(TokenKind::Plus) {
            return Some(CalibrationRange::Plus {
                span: self.bump().span,
            });
        }
        if self.at(TokenKind::Minus) {
            return Some(CalibrationRange::Minus {
                span: self.bump().span,
            });
        }
        self.record_syntax_at(self.i, Some("'[' or PLUS or MINUS"));
        None
    }

    /// One side of a `[…]` range, as written.
    fn read_range_side(&mut self) -> String {
        let from = self.i;
        if self
            .parse_expr()
            .is_none_or(|id| self.pac_expr_has_error(id))
        {
            self.record_syntax_at(self.i, Some("an expression"));
        }
        join_lexemes(self.src, &self.tokens[from..self.i.min(self.tokens.len())])
    }

    /// One expression's text, span, and tree, read at the cursor.
    fn read_expression_text(&mut self) -> (String, Span, Option<ExprId>) {
        let start = self.current_start();
        let from = self.i;
        let before = self.i;
        let expr = self.parse_expr();
        if self.i <= before {
            self.bump();
        }
        let end = (from..self.i.min(self.tokens.len()))
            .rev()
            .find(|&k| self.tokens[k].kind != TokenKind::Eof)
            .map(|k| self.tokens[k].span.end)
            .unwrap_or(start);
        let text = self
            .src
            .get(start as usize..end as usize)
            .unwrap_or("")
            .trim()
            .to_string();
        (text, Span { start, end }, expr)
    }

    /// A symbol token, or `None` when the cursor is not on one.
    fn read_symbol(&mut self) -> Option<(Name, Span)> {
        if !self.at(TokenKind::Ident) {
            return None;
        }
        let tok = self.bump();
        let lex = self.lexeme(&tok).to_string();
        Some((self.intern.intern(&lex), tok.span))
    }

    fn record_mom_syntax(&mut self, span: Span, message: impl Into<String>) {
        self.model.mom_syntax.push(MomSyntax {
            parse_order: self.i,
            span,
            message: message.into(),
        });
    }

    /// 7.1's `syntax error, unexpected …` on the token at `index`.
    fn record_syntax_at(&mut self, index: usize, expecting: Option<&str>) {
        let span = self.tokens.get(index).map(|tok| tok.span).unwrap_or(Span {
            start: self.current_start(),
            end: self.current_start(),
        });
        let unexpected = self.bison_token_name(index);
        let message = match expecting {
            Some(expected) => {
                format!("syntax error, unexpected {unexpected}, expecting {expected}")
            }
            None => format!("syntax error, unexpected {unexpected}"),
        };
        self.record_mom_syntax(span, message);
        self.model.mom_syntax.last_mut().unwrap().parse_order = index;
    }

    fn record_moment_names(
        &mut self,
        block: &'static str,
        endogenous: Vec<(Name, Span)>,
        exogenous: Option<(Name, Span)>,
    ) {
        self.model
            .moment_name_callbacks
            .push(crate::engine::language::model::MomentNameCallback {
                order: self.i,
                context: self.model.symbol_context(),
                block,
                endogenous,
                exogenous,
            });
    }

    fn bison_token_name(&self, index: usize) -> String {
        let Some(tok) = self.tokens.get(index) else {
            return "end of file".to_string();
        };
        match tok.kind {
            TokenKind::Semi => "';'".to_string(),
            TokenKind::LParen => "'('".to_string(),
            TokenKind::RParen => "')'".to_string(),
            TokenKind::Comma => "COMMA".to_string(),
            TokenKind::Plus => "PLUS".to_string(),
            TokenKind::Minus => "MINUS".to_string(),
            TokenKind::Eq => "EQUAL".to_string(),
            TokenKind::Number => {
                if is_integer_lexeme(self.lexeme(tok)) {
                    "INT_NUMBER".to_string()
                } else {
                    "FLOAT_NUMBER".to_string()
                }
            }
            TokenKind::Ident => {
                let lex = self.lexeme(tok);
                if crate::engine::language::model::dynare_date(lex) {
                    "DATE".to_string()
                } else if let Some(keyword) = block_keyword_token(lex) {
                    keyword.to_string()
                } else {
                    "IDENTIFIER".to_string()
                }
            }
            _ => "IDENTIFIER".to_string(),
        }
    }

    /// The `(` on a moment-block opener. One flag is legal; anything else is the
    /// syntax error on the token 7.1 stops on.
    fn note_mom_opener(&mut self, keyword: &str, open_i: usize, close_i: usize) {
        let rparen_i = close_i.saturating_sub(1);
        let flag = match keyword {
            "matched_irfs" | "matched_irfs_weights" => "OVERWRITE",
            "irf_calibration" => "RELATIVE_IRF",
            "matched_moments" | "moment_calibration" => {
                self.record_syntax_at(open_i, Some("';'"));
                return;
            }
            _ => return,
        };
        if open_i + 1 >= rparen_i {
            self.record_syntax_at(rparen_i, Some(flag));
            return;
        }
        let word = match flag {
            "OVERWRITE" => "overwrite",
            _ => "relative_irf",
        };
        let first = &self.tokens[open_i + 1];
        let ok = first.kind == TokenKind::Ident && self.lexeme(first).eq_ignore_ascii_case(word);
        if !ok {
            self.record_syntax_at(open_i + 1, Some(flag));
            return;
        }
        if open_i + 2 < rparen_i {
            self.record_syntax_at(open_i + 2, Some("')'"));
        }
    }

    fn looks_like_dotted_name(&self) -> bool {
        self.at(TokenKind::Ident)
            && self.peek_kind(1) == Some(TokenKind::Dot)
            && self.peek_kind(2) == Some(TokenKind::Ident)
    }

    /// `foo.bar` and `foo.bar(y)` in a matched-moment row. A bare dotted name
    /// stops on `;`. A call is an external function: undeclared, their declare
    /// sentence; declared, the walk's unsupported expression.
    fn read_dotted_moment(&mut self, end_i: usize) -> Option<MatchedMoment> {
        let row_i = self.i;
        let start = self.current_start();
        let mut parts = Vec::new();
        parts.push(self.lexeme(&self.tokens[self.i]).to_string());
        self.bump();
        while self.at(TokenKind::Dot) && self.peek_kind(1) == Some(TokenKind::Ident) {
            self.bump();
            parts.push(self.lexeme(&self.tokens[self.i]).to_string());
            self.bump();
        }
        let name = parts.join(".");
        if self.at(TokenKind::LParen) {
            let call = self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            let known = self
                .intern
                .lookup(&name)
                .is_some_and(|id| self.external_name(id));
            if known {
                let span = Span {
                    start,
                    end: call.end,
                };
                let expr = self.alloc(ExprKind::Error, span);
                let end = self.finish_row(end_i);
                return Some(MatchedMoment {
                    active_tokens: row_i..self.i,
                    text: self
                        .src
                        .get(start as usize..end as usize)
                        .unwrap_or("")
                        .trim()
                        .trim_end_matches(';')
                        .trim()
                        .to_string(),
                    span: Span { start, end },
                    expr: Some(expr),
                    expression_uses: self.model.model_expression_uses.len()
                        ..self.model.model_expression_uses.len(),
                    walk_context: self.model.symbol_context(),
                });
            }
            self.record_mom_syntax(
                Span {
                    start,
                    end: call.end,
                },
                format!(
                    "To use an external function ({name}) within the model block, you must first declare it via the external_function() statement."
                ),
            );
            self.skip_until_semi();
            self.eat(TokenKind::Semi);
            return None;
        }
        if self.at(TokenKind::Semi) {
            self.record_syntax_at(self.i, Some("'(' or '.'"));
            self.bump();
            return None;
        }
        self.record_syntax_at(self.i, Some("'(' or '.'"));
        self.skip_until_semi();
        self.eat(TokenKind::Semi);
        None
    }

    /// `periods` then a `period_list`. `None` after recording the syntax error.
    fn read_irf_period_list(&mut self, end_i: usize) -> Option<IrfPeriodList> {
        self.bump();
        if self.i >= end_i || self.at(TokenKind::Semi) {
            self.record_syntax_at(self.i, Some("DATE or INT_NUMBER"));
            self.eat(TokenKind::Semi);
            return None;
        }
        let mut entries = Vec::new();
        let mut tokens = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let (span, receipt) = self.take_irf_period()?;
            entries.push(span);
            tokens.push(receipt);
        }
        self.eat(TokenKind::Semi);
        Some(IrfPeriodList {
            spans: entries,
            tokens,
        })
    }

    /// One `period_range`. A date is `2000Q1`: our lexer splits the suffix off the
    /// number, and 7.1 keeps them as one `DATE`. A second `:` in `1:2:3` is the
    /// syntax error.
    fn take_irf_period(
        &mut self,
    ) -> Option<(Span, crate::engine::language::model::IrfPeriodTokens)> {
        let first_i = self.i;
        let Some(first) = self.peek_period_atom() else {
            self.record_syntax_at(self.i, Some("DATE or INT_NUMBER"));
            return None;
        };
        self.i += first.tokens;
        let first_tokens = first_i..self.i;
        let left_last = self.i - 1;
        if self.colon_between_tokens(left_last, self.i).is_none() {
            return Some((
                first.span,
                crate::engine::language::model::IrfPeriodTokens {
                    first: first_tokens,
                    last: None,
                },
            ));
        }
        let Some(second) = self.peek_period_atom() else {
            let expecting = if first.is_date { "DATE" } else { "INT_NUMBER" };
            self.record_syntax_at(self.i, Some(expecting));
            return None;
        };
        if first.is_date != second.is_date {
            let unexpected = if second.is_date { "DATE" } else { "INT_NUMBER" };
            let expecting = if first.is_date { "DATE" } else { "INT_NUMBER" };
            self.record_mom_syntax(
                second.span,
                format!("syntax error, unexpected {unexpected}, expecting {expecting}"),
            );
            return None;
        }
        let second_i = self.i;
        self.i += second.tokens;
        if let Some(extra) = self.colon_between_tokens(self.i - 1, self.i) {
            self.record_mom_syntax(
                extra,
                "syntax error, unexpected ':', expecting COMMA or DATE or INT_NUMBER or ';'",
            );
            return None;
        }
        Some((
            Span {
                start: first.span.start,
                end: second.span.end,
            },
            crate::engine::language::model::IrfPeriodTokens {
                first: first_tokens,
                last: Some(second_i..self.i),
            },
        ))
    }

    /// An integer, or a `DATE` written as a number plus its unit (`2000` `Q1`).
    fn peek_period_atom(&self) -> Option<PeriodAtom> {
        if let Some(span) = self.glued_date_span(self.i) {
            return Some(PeriodAtom {
                is_date: true,
                span,
                tokens: 2,
            });
        }
        match self.period_kind(self.i) {
            PeriodKind::Int => Some(PeriodAtom {
                is_date: false,
                span: self.tokens[self.i].span,
                tokens: 1,
            }),
            PeriodKind::Date => Some(PeriodAtom {
                is_date: true,
                span: self.tokens[self.i].span,
                tokens: 1,
            }),
            _ => None,
        }
    }

    /// `2000Q1` when the lexer stored `2000` and `Q1` as two adjacent tokens.
    fn glued_date_span(&self, index: usize) -> Option<Span> {
        let number = self.tokens.get(index)?;
        let suffix = self.tokens.get(index + 1)?;
        if number.kind != TokenKind::Number || suffix.kind != TokenKind::Ident {
            return None;
        }
        if !is_integer_lexeme(self.lexeme(number)) || number.span.end != suffix.span.start {
            return None;
        }
        let text = &self.src[number.span.start as usize..suffix.span.end as usize];
        if !crate::engine::language::model::dynare_date(text) {
            return None;
        }
        Some(Span {
            start: number.span.start,
            end: suffix.span.end,
        })
    }

    fn period_kind(&self, index: usize) -> PeriodKind {
        let Some(tok) = self.tokens.get(index) else {
            return PeriodKind::Other;
        };
        match tok.kind {
            TokenKind::Minus => PeriodKind::Minus,
            TokenKind::Number => {
                if is_integer_lexeme(self.lexeme(tok)) {
                    PeriodKind::Int
                } else {
                    PeriodKind::Float
                }
            }
            TokenKind::Ident if crate::engine::language::model::dynare_date(self.lexeme(tok)) => {
                PeriodKind::Date
            }
            _ => PeriodKind::Other,
        }
    }

    fn colon_between_tokens(&self, left: usize, right: usize) -> Option<Span> {
        let left = self.tokens.get(left)?;
        let right = self.tokens.get(right)?;
        if left.span.end > right.span.start {
            return None;
        }
        let between = &self.src[left.span.end as usize..right.span.start as usize];
        if between.trim() != ":" {
            return None;
        }
        let rel = between.find(':')? as u32;
        let start = left.span.end + rel;
        Some(Span {
            start,
            end: start + 1,
        })
    }

    /// `values` / `weights` after `periods`. Missing both, or a repeated `values`,
    /// is the syntax error. `None` once that error is recorded.
    fn read_irf_value_weights(&mut self, end_i: usize) -> Option<IrfValueWeights> {
        let mut saw_values = false;
        let mut saw_weights = false;
        let mut values = Vec::new();
        let mut value_exprs = Vec::new();
        let mut weights = Vec::new();
        let mut weight_exprs = Vec::new();
        let mut value_tokens = Vec::new();
        let mut weight_tokens = Vec::new();
        let mut represented_tokens = Vec::new();
        loop {
            if self.i >= end_i {
                break;
            }
            if self.at_ident_ci("values") {
                if saw_values {
                    self.record_syntax_at(self.i, Some("END or VAR or VAREXO"));
                    return None;
                }
                saw_values = true;
                let from = self.i;
                let list = self.read_value_list(end_i);
                values = list.spans;
                value_exprs = list.exprs;
                value_tokens = list.tokens;
                represented_tokens.push(from..self.i);
                if !list.ok {
                    return None;
                }
                continue;
            }
            if self.at_ident_ci("weights") {
                if saw_weights {
                    self.record_syntax_at(self.i, Some("END or VAR or VAREXO"));
                    return None;
                }
                saw_weights = true;
                let from = self.i;
                let list = self.read_value_list(end_i);
                weights = list.spans;
                weight_exprs = list.exprs;
                weight_tokens = list.tokens;
                represented_tokens.push(from..self.i);
                if !list.ok {
                    return None;
                }
                continue;
            }
            break;
        }
        if !saw_values {
            let expecting = if saw_weights {
                "VALUES"
            } else {
                "VALUES or WEIGHTS"
            };
            self.record_syntax_at(self.i, Some(expecting));
            return None;
        }
        Some(IrfValueWeights {
            value_tokens,
            weight_tokens,
            represented_tokens,
            values,
            value_exprs,
            weights,
            weight_exprs,
        })
    }

    /// One `value_list`. A bare signed number is an entry. A `(expression)` is an
    /// entry and an expression. Anything else is `unexpected IDENTIFIER` with no
    /// expecting list — their set there is too large to print.
    fn read_value_list(&mut self, end_i: usize) -> IrfValueList {
        self.bump();
        let mut spans = Vec::new();
        let mut exprs = Vec::new();
        let mut tokens = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::LParen) {
                let item_i = self.i;
                let start = self.current_start();
                self.bump();
                let before = self.i;
                if let Some(id) = self.parse_expr() {
                    exprs.push(id);
                }
                if self.i <= before {
                    self.bump();
                }
                let end = if self.at(TokenKind::RParen) {
                    self.bump().span.end
                } else {
                    self.current_start()
                };
                spans.push(Span { start, end });
                tokens.push(item_i..self.i);
                continue;
            }
            if self.at_signed_number() {
                let item_i = self.i;
                let start = self.current_start();
                if self.at(TokenKind::Plus) || self.at(TokenKind::Minus) {
                    self.bump();
                }
                let end = self.bump().span.end;
                spans.push(Span { start, end });
                tokens.push(item_i..self.i);
                continue;
            }
            self.record_syntax_at(self.i, None);
            self.skip_until_semi();
            self.eat(TokenKind::Semi);
            return IrfValueList {
                spans,
                exprs,
                tokens,
                ok: false,
            };
        }
        self.eat(TokenKind::Semi);
        IrfValueList {
            spans,
            exprs,
            tokens,
            ok: true,
        }
    }

    fn at_signed_number(&self) -> bool {
        if self.at(TokenKind::Number) {
            return true;
        }
        (self.at(TokenKind::Plus) || self.at(TokenKind::Minus))
            && self.peek_kind(1) == Some(TokenKind::Number)
    }

    /// The `(…)` of a lag or an IRF period. `signed` allows `+`/`-` and `-(a:b)`.
    /// A bad token is recorded; the group is still consumed.
    fn read_checked_paren(&mut self, signed: bool) -> Option<(String, Span)> {
        if !self.at(TokenKind::LParen) {
            return None;
        }
        let open = self.bump().span;
        let inner_from = open.end;
        if self.at(TokenKind::RParen) {
            let expecting = if signed {
                "INT_NUMBER or PLUS or MINUS"
            } else {
                "INT_NUMBER"
            };
            self.record_syntax_at(self.i, Some(expecting));
            let end = self.bump().span.end;
            return Some((
                String::new(),
                Span {
                    start: open.start,
                    end,
                },
            ));
        }
        if signed && self.at(TokenKind::Minus) && self.peek_kind(1) == Some(TokenKind::LParen) {
            self.bump();
            self.bump();
            if !self.take_int_atom(true) {
                return Some(self.finish_open_paren(open.start, inner_from));
            }
            if self
                .colon_between_tokens(self.i.wrapping_sub(1), self.i)
                .is_none()
            {
                self.record_syntax_at(self.i, Some("':'"));
                return Some(self.finish_open_paren(open.start, inner_from));
            }
            if !self.take_int_atom(true) {
                return Some(self.finish_open_paren(open.start, inner_from));
            }
            if !self.at(TokenKind::RParen) {
                self.record_syntax_at(self.i, Some("')'"));
                return Some(self.finish_open_paren(open.start, inner_from));
            }
            self.bump();
        } else if !self.take_paren_range(signed) {
            return Some(self.finish_open_paren(open.start, inner_from));
        }
        if !self.at(TokenKind::RParen) {
            if let Some(extra) = self.colon_between_tokens(self.i.wrapping_sub(1), self.i) {
                self.record_mom_syntax(extra, "syntax error, unexpected ':', expecting ')'");
            } else {
                self.record_syntax_at(self.i, Some("')'"));
            }
            return Some(self.finish_open_paren(open.start, inner_from));
        }
        let close = self.bump().span;
        let text = self
            .src
            .get(inner_from as usize..close.start as usize)
            .unwrap_or("")
            .trim()
            .to_string();
        Some((
            text,
            Span {
                start: open.start,
                end: close.end,
            },
        ))
    }

    /// One integer, or `int:int`, inside a paren. `false` records the error.
    fn take_paren_range(&mut self, signed: bool) -> bool {
        if !self.take_int_atom(signed) {
            return false;
        }
        let first_end = self.i.wrapping_sub(1);
        if self.colon_between_tokens(first_end, self.i).is_none() {
            return true;
        }
        if !self.take_int_atom(signed) {
            return false;
        }
        let second_end = self.i.wrapping_sub(1);
        if let Some(extra) = self.colon_between_tokens(second_end, self.i) {
            self.record_mom_syntax(extra, "syntax error, unexpected ':', expecting ')'");
            return false;
        }
        true
    }

    /// One `signed_integer` or bare `INT_NUMBER`. The bad token is consumed only
    /// when it is not the `)` that closes the group.
    fn take_int_atom(&mut self, signed: bool) -> bool {
        let expecting = if signed {
            "INT_NUMBER or PLUS or MINUS"
        } else {
            "INT_NUMBER"
        };
        if signed && (self.at(TokenKind::Plus) || self.at(TokenKind::Minus)) {
            self.bump();
            if self.at(TokenKind::Number) && is_integer_lexeme(self.lexeme(&self.tokens[self.i])) {
                self.bump();
                return true;
            }
            self.record_syntax_at(self.i, Some(expecting));
            if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                self.bump();
            }
            return false;
        }
        if self.at(TokenKind::Number) && is_integer_lexeme(self.lexeme(&self.tokens[self.i])) {
            if let Some(date) = self.glued_date_span(self.i) {
                self.record_mom_syntax(
                    date,
                    format!("syntax error, unexpected DATE, expecting {expecting}"),
                );
                self.i += 2;
                return false;
            }
            self.bump();
            return true;
        }
        self.record_syntax_at(self.i, Some(expecting));
        if !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            self.bump();
        }
        false
    }

    /// Consume the rest of a `(` group already opened, through its `)`.
    fn finish_open_paren(&mut self, open_start: u32, inner_from: u32) -> (String, Span) {
        let mut inner_end = self
            .tokens
            .get(self.i.wrapping_sub(1))
            .map(|tok| tok.span.end)
            .unwrap_or(inner_from);
        // Parens already consumed, including a nested `-(…)` , still have to close.
        let mut depth = 0i32;
        for tok in self.tokens.iter().take(self.i) {
            if tok.span.start < open_start {
                continue;
            }
            match tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                _ => {}
            }
        }
        if depth < 1 {
            depth = 1;
        }
        while !self.at(TokenKind::Eof) {
            if self.at(TokenKind::LParen) {
                depth += 1;
                inner_end = self.bump().span.end;
                continue;
            }
            if self.at(TokenKind::RParen) {
                depth -= 1;
                let end = self.bump().span.end;
                if depth == 0 {
                    let text = self
                        .src
                        .get(inner_from as usize..inner_end as usize)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    return (
                        text,
                        Span {
                            start: open_start,
                            end,
                        },
                    );
                }
                inner_end = end;
                continue;
            }
            inner_end = self.tokens[self.i].span.end;
            self.bump();
        }
        (
            String::new(),
            Span {
                start: open_start,
                end: inner_end,
            },
        )
    }

    /// The block opener's keyword through its `(…)` and `;`, the single bare word
    /// its list holds (`None` when the list is absent or holds something else), and
    /// the body's token bounds.
    ///
    /// The `(…)` is one fixed token in the grammar (`OVERWRITE` or `RELATIVE_IRF`),
    /// not an option list. Any other word, and any `(…)` on `matched_moments` or
    /// `moment_calibration`, is the syntax error 7.1 prints on that token.
    fn bump_block_opener(&mut self, keyword: &str) -> (Span, Option<String>, usize, usize) {
        let start = self.bump().span.start;
        let mut word = None;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            let close_i = self.i;
            self.note_mom_opener(keyword, from, close_i);
            let inner = (from + 1)..close_i.saturating_sub(1);
            if inner.len() == 1 && self.tokens[inner.start].kind == TokenKind::Ident {
                word = Some(self.lexeme(&self.tokens[inner.start]).to_string());
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let opener_span = Span { start, end };
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed(keyword, opener_span, body_i, body_end_i);
        (opener_span, word, body_i, body_end_i)
    }

    /// A row's own `;`. If that `;` was already eaten (a `matched_irfs` keyword
    /// list), stay put so the next pair is still a row. Leftover tokens on this
    /// row still skip to that `;`.
    fn finish_row(&mut self, end_i: usize) -> u32 {
        if self.at(TokenKind::Semi) {
            return self.bump().span.end;
        }
        if let Some(prev) = self.i.checked_sub(1)
            && self
                .tokens
                .get(prev)
                .is_some_and(|t| t.kind == TokenKind::Semi)
        {
            return self.tokens[prev].span.end;
        }
        self.finish_shock_stmt(end_i)
    }

    /// Sims `bvar_density N;` / `bvar_forecast N;` / `bvar_irf(N, 'name');`
    fn parse_bvar_statement(&mut self) {
        if !self.model.bvar_present {
            self.record_setting_receipt("bvar_present", self.i..self.i + 1, None);
        }
        self.model.bvar_present = true;
        self.skip_until_semi();
    }

    /// Command name for the `;` statements of the MS-SBVAR family, or `None`.
    ///
    /// The dotted statements are not here: their head is a symbol, not a command.
    /// A name followed by `=`, a bare name, or a name before another word is not a
    /// statement here ? 7.1 refuses those shapes, and they keep their existing paths.
    fn ms_family_command(&self, head: &str) -> Option<&'static str> {
        const COMMANDS: &[&str] = &[
            "ms_estimation",
            "ms_simulation",
            "ms_compute_mdd",
            "ms_compute_probabilities",
            "ms_irf",
            "ms_forecast",
            "ms_variance_decomposition",
            "markov_switching",
            "svar",
            "sbvar",
            "svar_global_identification_check",
            "conditional_forecast",
            "plot_conditional_forecast",
        ];
        let command = COMMANDS.iter().copied().find(|cmd| *cmd == head)?;
        match self.peek_kind(1) {
            Some(TokenKind::LParen) | Some(TokenKind::Semi) => Some(command),
            // `ms_irf y, c;` and `plot_conditional_forecast y;` take a symbol list.
            Some(TokenKind::Ident) if is_trailing_symbol_command(command) => Some(command),
            _ => None,
        }
    }

    /// One family `;` statement: its span, its option rows, and ? for `ms_irf` and
    /// `plot_conditional_forecast` ? the trailing symbol list.
    fn parse_ms_statement(&mut self, command: &str) {
        let parse_order = self.token_origins.order(self.i);
        let command = command.to_owned();
        let start = self.current_start();
        self.bump();
        let mut options = Vec::new();
        let mut option_span = None;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            let close_i = self.i;
            self.record_deprecated_options_in_range(from, close_i);
            self.record_skip_command_options(&command, from, close_i);
            options = self.read_family_options(from, close_i);
            self.record_parsed_option_twice(&options);
            self.record_option_shape_refuse(&command, &options, from);
            option_span = Some(from);
        }
        // The grammar's own shape for this command: the list it requires, the one
        // it forbids, and the trailing symbol list `plot_conditional_forecast`
        // needs. Each refusal points at the token 7.1's parser stops on.
        if option_span.is_some() && command.eq_ignore_ascii_case("svar_global_identification_check")
        {
            let tok = self.tokens[self.i - 1].span;
            self.record_shape_refusal(
                ShapeRefuse::new(tok, &command, "no option list")
                    .with_parse_order(self.token_origins.order(self.i - 1)),
            );
        }
        if option_span.is_none() && requires_option_list(&command) {
            let tok = self.tokens[self.i].span;
            self.record_shape_refusal(
                ShapeRefuse::new(tok, &command, "an option list")
                    .with_parse_order(self.token_origins.order(self.i)),
            );
        }
        self.model.ms_statements.push(MsStatement {
            symbol_type_context: self.model.symbol_context(),
            parse_order,
            command: command.clone(),
            span: Span {
                start,
                end: self.current_start(),
            },
            options,
        });
        if is_trailing_symbol_command(&command) {
            self.collect_trailing_symbols(&command);
        }
        // `plot_conditional_forecast` needs a trailing symbol list: `(periods=N)`
        // alone is a syntax error, and so is a bare `;`. `ms_irf` parses in all
        // four forms, so it has no such rule.
        if requires_symbol_list(&command)
            && !self
                .model
                .command_symbols
                .iter()
                .any(|sym| sym.list_id == self.symbol_list_id)
        {
            let tok = self.tokens[self.i].span;
            self.record_shape_refusal(
                ShapeRefuse::new(tok, &command, "a list of endogenous names")
                    .with_parse_order(self.token_origins.order(self.i)),
            );
        }
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        if let Some(stmt) = self.model.ms_statements.last_mut() {
            stmt.span.end = end;
            stmt.parse_order = self.token_origins.order(self.i.saturating_sub(1));
        }
    }

    /// One `data(file=?);` statement. The 0.5.2 presence-only record becomes this
    /// one: the estimation gate reads `has_file_or_series` off the parsed rows.
    fn parse_data_statement(&mut self) {
        let start = self.current_start();
        self.bump();
        let mut options = Vec::new();
        let mut has_list = false;
        if self.at(TokenKind::LParen) {
            has_list = true;
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            let close_i = self.i;
            self.record_deprecated_options_in_range(from, close_i);
            self.record_skip_command_options("data", from, close_i);
            options = self.read_family_options(from, close_i);
            self.record_parsed_option_twice(&options);
            self.record_option_shape_refuse("data", &options, from);
        }
        // `data;` — the grammar's `DATA '(' data_options_list ')' ';'` requires the
        // list, and `data()` needs at least one option in it.
        if !has_list {
            let tok = self.tokens[self.i].span;
            self.record_shape_refusal(
                ShapeRefuse::new(tok, "data", "an option list")
                    .with_parse_order(self.token_origins.order(self.i)),
            );
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        self.model.data_statements.push(DataStatement {
            span: Span { start, end },
            options,
        });
    }

    /// The dotted statement at the cursor, when every name in its head is declared.
    /// `zzz.prior(?)` on an undeclared head is a native MATLAB line at the pin
    /// (7.1 accepts it), so its span must not be claimed here.
    fn at_dotted_statement(&mut self) -> Option<(DottedKind, usize)> {
        let (_, body_at) = self.dotted_head_at()?;
        let kind = if self.at_ident_ci_at(body_at, "prior") {
            DottedKind::Prior
        } else if self.at_ident_ci_at(body_at, "options") {
            DottedKind::Options
        } else if self.at_ident_ci_at(body_at, "subsamples") {
            DottedKind::Subsamples
        } else {
            return None;
        };
        Some((kind, body_at))
    }

    fn at_ident_ci_at(&self, ahead: usize, name: &str) -> bool {
        self.tokens.get(self.i + ahead).is_some_and(|t| {
            t.kind == TokenKind::Ident && t.text(self.src).eq_ignore_ascii_case(name)
        })
    }

    fn kind_at(&self, ahead: usize) -> Option<TokenKind> {
        self.tokens.get(self.i + ahead).map(|t| t.kind)
    }

    /// The token after a keyword is one a statement may begin with: `(` or `;`.
    /// `data = 0.5;` is not a `data` statement — 7.1 reads `data` as a name there.
    fn at_command_shape(&self, ahead: usize) -> bool {
        matches!(
            self.kind_at(ahead),
            Some(TokenKind::LParen) | Some(TokenKind::Semi)
        )
    }

    /// A dotted head at the cursor plus the offset of the identifier after it.
    /// The leading plain name must be declared to enter the statement grammar.
    /// A later name can be a subsample label rather than a declared symbol.
    fn dotted_head_at(&mut self) -> Option<(DottedHead, usize)> {
        self.dotted_head_at_with_gate(true)
    }

    /// A copy's right-hand head is already inside the grammar. Its plain first
    /// name may be unknown, in which case the driver's type check refuses it.
    fn dotted_copy_head_at(&mut self, index: usize) -> Option<(DottedHead, usize)> {
        let saved = self.i;
        self.i = index;
        let head = self
            .dotted_head_at_with_gate(false)
            .map(|(head, body)| (head, index + body + 1));
        self.i = saved;
        head
    }

    fn retain_subsample_use(&mut self, head: &DottedHead, start: usize, checked: bool) {
        let slot = match head {
            DottedHead::Param {
                second: Some(name), ..
            } => Some((*name, start + 2)),
            DottedHead::Std {
                second: Some(name), ..
            } => Some((*name, start + 5)),
            DottedHead::Corr {
                third: Some(name), ..
            } => Some((*name, start + 7)),
            _ => None,
        };
        if let Some((name, order)) = slot {
            self.model.subsample_uses.push(SubsampleUse {
                statement: self.model.dotted_statements.len(),
                head: head.clone(),
                name,
                span: self.tokens[order].span,
                order,
                checked,
            });
        }
    }

    fn dotted_head_at_with_gate(
        &mut self,
        require_declared_plain: bool,
    ) -> Option<(DottedHead, usize)> {
        if self.kind_at(0) == Some(TokenKind::LBrack) {
            let (names, after) = self.vector_head_names()?;
            return Some((DottedHead::Vec { names }, after));
        }
        if self.at_ident_ci_at(0, "std") && self.kind_at(1) == Some(TokenKind::LParen) {
            // `std` is a lexer keyword, so the statement is entered whatever the
            // name inside the parentheses is: an undeclared one is checked by the
            // grammar's own `symbol` production, not by the head rule.
            let (first, first_span) = self.ident_at_name(2)?;
            if self.kind_at(3) != Some(TokenKind::RParen) || self.kind_at(4) != Some(TokenKind::Dot)
            {
                return None;
            }
            if self.kind_at(5) == Some(TokenKind::Ident) && self.kind_at(6) == Some(TokenKind::Dot)
            {
                let (second, _) = self.ident_at_name(5)?;
                return Some((
                    DottedHead::Std {
                        first,
                        first_span,
                        second: Some(second),
                    },
                    7,
                ));
            }
            return Some((
                DottedHead::Std {
                    first,
                    first_span,
                    second: None,
                },
                5,
            ));
        }
        if self.at_ident_ci_at(0, "corr") && self.kind_at(1) == Some(TokenKind::LParen) {
            let (first, first_span) = self.ident_at_name(2)?;
            if self.kind_at(3) != Some(TokenKind::Comma) {
                return None;
            }
            let (second, second_span) = self.ident_at_name(4)?;
            if self.kind_at(5) != Some(TokenKind::RParen) || self.kind_at(6) != Some(TokenKind::Dot)
            {
                return None;
            }
            if self.kind_at(7) == Some(TokenKind::Ident) && self.kind_at(8) == Some(TokenKind::Dot)
            {
                let (third, _) = self.ident_at_name(7)?;
                return Some((
                    DottedHead::Corr {
                        first,
                        first_span,
                        second,
                        second_span,
                        third: Some(third),
                    },
                    9,
                ));
            }
            return Some((
                DottedHead::Corr {
                    first,
                    first_span,
                    second,
                    second_span,
                    third: None,
                },
                7,
            ));
        }
        let (first, _) = if require_declared_plain {
            self.declared_ident_at(0)?
        } else {
            self.ident_at_name(0)?
        };
        if self.kind_at(1) != Some(TokenKind::Dot) {
            return None;
        }
        if let Some((second, _)) = self.ident_at_name(2)
            && self.kind_at(3) == Some(TokenKind::Dot)
        {
            return Some((
                DottedHead::Param {
                    first,
                    second: Some(second),
                },
                4,
            ));
        }
        Some((
            DottedHead::Param {
                first,
                second: None,
            },
            2,
        ))
    }

    /// An `[a, b]` head whose names are all declared, plus the offset after it.
    fn vector_head_names(&self) -> Option<(Vec<(Name, Span)>, usize)> {
        let mut names = Vec::new();
        let mut k = 1;
        loop {
            let (name, span) = self.declared_ident_at(k)?;
            names.push((name, span));
            k += 1;
            match self.kind_at(k) {
                // The pin's lexer spells `[a]` and `[a, b]` with the same rule, so a
                // one-name bracket is a `SYMBOL_VEC` too; the joint prior's own check
                // pass then refuses the count (`you must pass at least two ?`).
                Some(TokenKind::RBrack) if !names.is_empty() => {
                    if self.kind_at(k + 1) == Some(TokenKind::Dot) {
                        return Some((names, k + 2));
                    }
                    return None;
                }
                Some(TokenKind::Comma) => k += 1,
                _ => return None,
            }
        }
    }

    /// The symbol at a token offset when the pin's lexer would read it as a
    /// statement head, or `None`.
    ///
    /// The pinned symbol test includes `#` and `model_local_variable` names.
    /// Mod-file locals and external functions send the line to native MATLAB.
    fn declared_ident_at(&self, offset: usize) -> Option<(Name, Span)> {
        let tok = self.tokens.get(self.i + offset)?;
        if tok.kind != TokenKind::Ident {
            return None;
        }
        // During parsing the interner lives on the parser, not on the model.
        let name = self.intern.lookup(tok.text(self.src))?;
        if !self.is_statement_head_symbol(name) {
            return None;
        }
        Some((name, tok.span))
    }

    /// An identifier at a token offset with its span, whether or not it is
    /// declared. The `std` / `corr` heads carry their names through the grammar's
    /// own `symbol` production, so those names are read here and checked later.
    fn ident_at_name(&mut self, offset: usize) -> Option<(Name, Span)> {
        let tok = self.tokens.get(self.i + offset)?;
        if tok.kind != TokenKind::Ident {
            return None;
        }
        let name = self.intern.intern(tok.text(self.src));
        Some((name, tok.span))
    }

    /// The text between two token offsets, when it is exactly `s`.
    fn gap_is(&self, left: usize, right: usize, s: &str) -> bool {
        let (Some(a), Some(b)) = (self.tokens.get(left), self.tokens.get(right)) else {
            return false;
        };
        if let (Some(a), Some(b)) = (&a.emitted, &b.emitted)
            && std::sync::Arc::ptr_eq(&a.source, &b.source)
        {
            return a
                .source
                .text
                .get(a.span.end as usize..b.span.start as usize)
                .is_some_and(|gap| gap == s);
        }
        self.src
            .get(a.span.end as usize..b.span.start as usize)
            .is_some_and(|gap| gap == s)
    }

    /// Macro output is not scanned again. Generated macro markers and unknown
    /// identifier heads stay native through the emitted `NATIVE` boundary.
    fn skip_generated_native_line(&mut self) -> bool {
        let head = &self.tokens[self.i];
        if !generated_native_candidate(head, self.src) {
            return false;
        }
        if head.kind == TokenKind::Ident
            && self
                .intern
                .lookup(head.text(self.src))
                .is_some_and(|name| self.is_statement_head_symbol(name))
        {
            return false;
        }
        let Some(emitted) = head.emitted.clone() else {
            return false;
        };
        let written_head = head.span;
        let end = crate::engine::language::native_line::native_region_end(
            &emitted.source.text,
            emitted.span.start as usize,
        );
        let from = self.i;
        while !self.at(TokenKind::Eof)
            && self.tokens[self.i].emitted.as_ref().is_some_and(|token| {
                std::sync::Arc::ptr_eq(&token.source, &emitted.source)
                    && (token.span.start as usize) < end
            })
        {
            self.i += 1;
        }
        self.native_ranges.push(from..self.i);
        self.model.ms_unparsed_spans.push(Span {
            start: written_head.start,
            end: emitted.source.written_end(end).max(written_head.end),
        });
        self.model
            .native_tint_spans
            .push(Span::new(emitted.span.start as usize, end));
        true
    }

    /// Consume every non-assignment NATIVE entry before a keyword can claim it.
    /// The source cursor sees characters that tokenization omits, such as `{`.
    fn skip_initial_native_region(&mut self, leave_assignment: bool) -> bool {
        let head = self.tokens[self.i].clone();
        let emitted = head.emitted.clone();
        let source = emitted
            .as_ref()
            .map_or(self.src, |t| t.source.text.as_str());
        let start = crate::engine::language::native_line::initial_content_start(
            source,
            self.initial_source_cursor,
        );
        if start >= source.len() {
            return false;
        }
        let token_start = emitted.as_ref().map_or(head.span.start, |t| t.span.start) as usize;
        // Only a token at the first source character can enter DYNARE_STATEMENT.
        let statement = start == token_start && self.initial_token_starts_statement(source, start);
        if statement {
            return false;
        }
        // Slice 19 retains a native assignment for guidance and skips its RHS.
        if leave_assignment
            && start == token_start
            && head.kind == TokenKind::Ident
            && self.kind_at(1) == Some(TokenKind::Eq)
        {
            return false;
        }
        let end = crate::engine::language::native_line::native_region_end(source, start);
        let from = self.i;
        while !self.at(TokenKind::Eof)
            && (self.tokens[self.i]
                .emitted
                .as_ref()
                .map_or(self.tokens[self.i].span.start, |t| t.span.start) as usize)
                < end
        {
            self.i += 1;
        }
        self.initial_source_cursor = end;
        self.native_ranges.push(from..self.i);
        self.initial_source_cursor = end;
        let written = emitted.as_ref().map_or(Span::new(start, end), |t| Span {
            start: t.source.written_start(start),
            end: t.source.written_end(end),
        });
        self.model.ms_unparsed_spans.push(written);
        self.model.native_tint_spans.push(Span::new(start, end));
        if from < self.i {
            self.model.opaque_tokens.insert(
                self.model.execution_steps.len(),
                self.tokens[from..self.i].to_vec(),
            );
            self.model
                .execution_steps
                .push(crate::engine::language::model::ExecutionStep::Opaque(
                    written,
                ));
        }
        true
    }

    fn initial_token_starts_statement(&self, source: &str, start: usize) -> bool {
        let head = &self.tokens[self.i];
        match head.kind {
            TokenKind::Semi => true,
            TokenKind::Ident => {
                let spelling = head.text(self.src);
                if spelling.eq_ignore_ascii_case("verbatim") {
                    if crate::engine::language::native_line::verbatim_opener(source, start) {
                        return true;
                    }
                } else if crate::engine::language::command_skip::is_pin_statement_keyword(spelling)
                {
                    return true;
                }
                self.intern.lookup(spelling).is_some_and(|name| {
                    self.is_statement_head_symbol(name)
                        || self.generated_policy_discount == Some(name)
                })
            }
            TokenKind::LBrack => self.initial_symbol_vector(source, start),
            TokenKind::MacroReplay => true,
            _ => false,
        }
    }

    /// The SYMBOL_VEC source rule accepts commas and whitespace, never comments.
    fn initial_symbol_vector(&self, source: &str, start: usize) -> bool {
        let bytes = source.as_bytes();
        let mut cursor = start + 1;
        loop {
            while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
                cursor += 1;
            }
            if !bytes
                .get(cursor)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                return false;
            }
            cursor += 1;
            while bytes
                .get(cursor)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                cursor += 1;
            }
            while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
                cursor += 1;
            }
            match bytes.get(cursor) {
                Some(b']') => {
                    // Flex strips literal spaces only before consulting symbols.
                    // A tab/newline remains part of a name and fails that test.
                    return source[start + 1..cursor]
                        .replace(' ', "")
                        .split(',')
                        .all(|spelling| {
                            self.intern
                                .lookup(spelling)
                                .is_some_and(|name| self.is_statement_head_symbol(name))
                        });
                }
                Some(b',') => cursor += 1,
                _ => return false,
            }
        }
    }

    fn advance_initial_source_cursor(&mut self) {
        if self.i > 0 {
            let last = &self.tokens[self.i - 1];
            let end = last.emitted.as_ref().map_or(last.span.end, |t| t.span.end) as usize;
            self.initial_source_cursor = self.initial_source_cursor.max(end);
        }
    }

    /// Refuse the row before expressions can add uses, writes, or values.
    /// Strings and comments have already been identified by the source lexer.
    fn refuse_active_row(&mut self, block: bool) -> bool {
        self.refuse_active_row_with_embedded_end(block, false)
    }

    fn refuse_active_row_with_embedded_end(
        &mut self,
        block: bool,
        allow_embedded_end: bool,
    ) -> bool {
        self.refuse_active_row_with_limit(block, allow_embedded_end, None, None)
    }

    fn refuse_active_row_with_limit(
        &mut self,
        block: bool,
        allow_embedded_end: bool,
        scan_limit: Option<usize>,
        power_row: Option<PowerRow>,
    ) -> bool {
        #[cfg(test)]
        if !block
            && self.tokens[self.i].kind == TokenKind::Ident
            && self.peek_kind(1) == Some(TokenKind::Eq)
        {
            ASSIGNMENT_ROW_CHECKS.update(|n| n + 1);
        }
        let from = self.i;
        let mut failure = None;
        let mut end = None;
        let mut i = from;
        while i < self.tokens.len() {
            #[cfg(test)]
            ACTIVE_TOKEN_VISITS.update(|n| n + 1);
            if i > from && (i - from).is_multiple_of(256) && self.cancelled() {
                return false;
            }
            // A joined string can swallow a semicolon or split its last
            // token. Locate the delimiter in the resulting stream.
            if self.tokens[i].kind == TokenKind::String {
                self.coalesce_dynare_string(i);
            }
            let token = &self.tokens[i];
            let delimiter = matches!(token.kind, TokenKind::Semi | TokenKind::Eof);
            // An embedded END can finish the row before the string
            // lookahead, which still extends to the first semicolon.
            if end.is_none() {
                let closes_block = block
                    && !allow_embedded_end
                    && token.kind == TokenKind::Ident
                    && token.text(self.src).eq_ignore_ascii_case("end");
                if delimiter || closes_block {
                    end = Some(i);
                }
                if failure.is_none() && scan_limit.is_none_or(|limit| i <= limit) {
                    failure = self.active_row_issue(
                        i,
                        block,
                        end.is_some() || scan_limit == Some(i),
                        closes_block && scan_limit.is_none(),
                    );
                }
            }
            if delimiter {
                break;
            }
            i += 1;
        }
        let end = end.unwrap_or(i);
        let Some((span, message)) = failure else {
            return false;
        };
        if message == "syntax error, unexpected END"
            && let Some(row) = power_row
            && let Some(caret) = row.earlier_power(&self.tokens[from..end], self.src)
        {
            self.i = from + caret;
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected POWER".into(),
            );
        } else {
            self.push_bison(span, message.to_string());
        }
        self.i = end;
        // Keep END for the enclosing block reader. Consuming it here would
        // turn one rejected row into an additional missing-END refusal.
        if block && self.at_ident_ci("end") {
            return true;
        }
        self.eat(TokenKind::Semi);
        true
    }

    /// Include the delimiter's preceding gap. A final dropped brace is
    /// inside the row even when no expression token follows it.
    fn active_row_issue(
        &mut self,
        i: usize,
        block: bool,
        terminal: bool,
        check_end: bool,
    ) -> Option<(Span, &'static str)> {
        let token = &self.tokens[i];
        let emitted = token.emitted.as_ref();
        let source = emitted.map_or(self.src, |t| t.source.text.as_str());
        let token_start = emitted.map_or(token.span.start, |t| t.span.start) as usize;
        let previous_end = i.checked_sub(1).map_or(0, |prev| {
            self.tokens[prev]
                .emitted
                .as_ref()
                .map_or(self.tokens[prev].span.end, |t| t.span.end) as usize
        });
        let mut cursor = previous_end;
        if i == self.i && !block {
            cursor = cursor.max(self.initial_source_cursor);
        }
        while cursor < token_start {
            cursor = crate::engine::language::native_line::initial_content_start(source, cursor);
            if cursor >= token_start {
                break;
            }
            if matches!(source.as_bytes()[cursor], b'{' | b'}') {
                let span = emitted.map_or(Span::new(cursor, cursor + 1), |t| Span {
                    start: t.source.written_start(cursor),
                    end: t.source.written_end(cursor + 1),
                });
                return Some((span, "character unrecognized by lexer"));
            }
            cursor += source[cursor..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
        }
        if terminal {
            if check_end
                && i > self.i
                && !(matches!(
                    self.tokens[i - 1].kind,
                    TokenKind::Ident | TokenKind::Number | TokenKind::RParen
                ) && source
                    .get(previous_end..token_start)
                    .is_some_and(|gap| gap.contains('\n')))
            {
                if self.in_equation_body {
                    self.deferred_end_refusals.insert(i);
                } else {
                    return Some((token.span, "syntax error, unexpected END"));
                }
            }
            return None;
        }
        if block && token.kind == TokenKind::String && token.text(self.src) == "'" {
            return Some((token.span, "character unrecognized by lexer"));
        }
        if token.kind == TokenKind::Dot
            && self
                .tokens
                .get(i + 1)
                .is_some_and(|next| next.kind == TokenKind::Dot)
        {
            return Some((token.span, "syntax error, unexpected '.'"));
        }
        None
    }

    /// Match the pinned single-quoted source rule in Dynare syntax. Tokens on
    /// a native line remain newline-bounded and never use this operation.
    pub(super) fn coalesce_dynare_string(&mut self, at: usize) {
        let head = &self.tokens[at];
        if head.kind != TokenKind::String || !head.text(self.src).starts_with('\'') {
            return;
        }
        let emitted = &head.emitted;
        let source = emitted
            .as_ref()
            .map_or(self.src, |t| t.source.text.as_str());
        let start = emitted.as_ref().map_or(head.span.start, |t| t.span.start) as usize;
        let Some(close) = source.get(start + 1..).and_then(|s| s.find('\'')) else {
            return;
        };
        let close_end = start + close + 2;
        let head_end = emitted.as_ref().map_or(head.span.end, |t| t.span.end) as usize;
        if close_end <= head_end {
            return;
        }
        let mut after = at + 1;
        while after < self.tokens.len() && self.tokens[after].kind != TokenKind::Eof {
            let token_start = self.tokens[after]
                .emitted
                .as_ref()
                .map_or(self.tokens[after].span.start, |t| t.span.start)
                as usize;
            if token_start >= close_end {
                break;
            }
            after += 1;
        }
        let last = &self.tokens[after - 1];
        let replacement_end = last.emitted.as_ref().map_or(last.span.end, |t| t.span.end) as usize;
        #[cfg(test)]
        STRING_TOKEN_COPIES.update(|n| n + 1);
        let mut merged = head.clone();
        merged.lexeme = Some(source[start..close_end].to_string());
        if let Some(token) = &mut merged.emitted {
            token.span.end = close_end as u32;
            merged.span.end = token.source.written_end(close_end).max(merged.span.start);
        } else {
            merged.span.end = close_end as u32;
        }
        let mut replacement = vec![merged];
        if replacement_end > close_end {
            for mut token in tokenize(&source[close_end..replacement_end])
                .into_iter()
                .filter(|t| t.kind != TokenKind::Eof)
            {
                let start = close_end + token.span.start as usize;
                let end = close_end + token.span.end as usize;
                token.lexeme = Some(source[start..end].to_string());
                if let Some(origin) = emitted {
                    token.emitted = Some(crate::engine::language::native_line::EmittedToken {
                        source: origin.source.clone(),
                        span: Span::new(start, end),
                    });
                    token.span = Span {
                        start: origin.source.written_start(start),
                        end: origin.source.written_end(end),
                    };
                } else {
                    token.span = Span::new(start, end);
                }
                replacement.push(token);
            }
        }
        let suffix_origin = self.token_origins.range(after - 1);
        let whole_origin = self.token_origins.order(at)..suffix_origin.end;
        let mut origins = vec![whole_origin];
        origins.extend((1..replacement.len()).map(|_| suffix_origin.clone()));
        self.tokens.splice(at..after, replacement);
        self.token_origins.splice(at..after, origins);
    }

    /// END has returned the source lexer to INITIAL; only an INITIAL semicolon
    /// completes the enclosing block. Semicolons inside native lines do not.
    pub(super) fn finish_block_separator(&mut self) -> u32 {
        let end_token = self.i.saturating_sub(1);
        self.completed_block_separator = None;
        loop {
            if self.skip_initial_native_region(false) {
                continue;
            }
            if self.at(TokenKind::Semi) {
                let end = self.bump().span.end;
                self.completed_block_separator = Some((end_token, self.i));
                return end;
            }
            let token = &self.tokens[self.i];
            let span = token.span;
            let unexpected = if token.kind == TokenKind::Eof {
                "end of file".to_string()
            } else if token.kind == TokenKind::Ident {
                if crate::engine::language::command_skip::is_pin_statement_keyword(
                    token.text(self.src),
                ) {
                    token.text(self.src).to_ascii_uppercase()
                } else {
                    "IDENTIFIER".to_string()
                }
            } else {
                self.bison_token_name(self.i)
            };
            self.push_bison(
                span,
                format!("syntax error, unexpected {unexpected}, expecting ';'"),
            );
            self.i = self.tokens.len().saturating_sub(1);
            return span.end;
        }
    }

    /// Whether the cursor is where 7.1's lexer would be in `INITIAL`, i.e. at the
    /// start of a statement rather than inside one.
    ///
    /// The pin's lexer enters a statement only from `INITIAL`, and it returns to
    /// `INITIAL` in exactly two ways: `<DYNARE_STATEMENT>;` after a statement's own
    /// `;`, and the `\n` that ends a `NATIVE` block. Everything else on a line that
    /// began as native MATLAB text is still native — so `zz = 1; data(nobs=1);` is
    /// one native line to 7.1 and never starts a `data` statement, while
    /// `data(file='x.csv'); data(nobs=1);` does.
    ///
    /// Reading a mid-line keyword as a statement is what put an Error on files 7.1
    /// accepts (`w = 1./xx.data(2,3);`, whose `data` fires only in `INITIAL`).
    fn at_statement_boundary(&self) -> bool {
        // The final line of a multiline Dynare command can begin with a
        // value or '='. Its accepted terminator still restores INITIAL.
        // A native line can contain semicolons without ending MATLAB text.
        if self.model.statements.last().is_some_and(|previous| {
            previous.token_range.end == self.i
                && previous.complete
                && !previous.native
                && previous.name != "verbatim"
        }) {
            return true;
        }
        let line_start = self.line_first_token(self.i);
        if line_start == self.i {
            return true;
        }
        // Mid-line: only a `;` that closed a Dynare *statement* returns to `INITIAL`.
        self.tokens[self.i - 1].kind == TokenKind::Semi && self.line_began_a_statement(line_start)
    }

    /// The index of the first token on the line that contains token `at`.
    fn line_first_token(&self, at: usize) -> usize {
        let mut k = at;
        while k > 0 {
            let prev = &self.tokens[k - 1];
            let gap = self
                .src
                .get(prev.span.end as usize..self.tokens[k].span.start as usize)
                .unwrap_or("");
            if gap.contains('\n') {
                break;
            }
            k -= 1;
        }
        k
    }

    /// Whether the line that starts at token `head` began a Dynare statement or
    /// block, so every `;` after it returns the lexer to `INITIAL`. A line that
    /// began as native MATLAB text never does: the whole line stays native.
    fn line_began_a_statement(&self, head: usize) -> bool {
        let Some(tok) = self.tokens.get(head) else {
            return false;
        };
        if tok.kind != TokenKind::Ident {
            return false;
        }
        let lex = tok.text(self.src);
        if lex.eq_ignore_ascii_case("end")
            || crate::engine::language::command_skip::is_pin_statement_keyword(lex)
            || self.at_policy_command_name(lex)
        {
            return true;
        }
        // A declared head: the dotted statements and a top-level assignment.
        self.intern
            .lookup(lex)
            .is_some_and(|name| self.is_statement_head_symbol(name))
    }

    fn at_policy_command_name(&self, lex: &str) -> bool {
        [
            "ramsey_model",
            "ramsey_policy",
            "discretionary_policy",
            "osr",
        ]
        .iter()
        .any(|c| lex.eq_ignore_ascii_case(c))
    }

    /// Claim the span of a handed-over shape and record its refuse. The statement
    /// is 7.1-refused, so nothing reads it further; the span is claimed all the
    /// same so the text-level passes leave its contents alone.
    fn parse_handed_over_statement(&mut self) {
        let start = self.tokens[self.i].span.start;
        if let Some(refuse) = self.handed_over_refusal() {
            self.record_shape_refusal(refuse);
        }
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        self.model.ms_unparsed_spans.push(Span { start, end });
    }

    /// A statement whose head is one of the pin's own keywords but whose shape the
    /// grammar has no production for, or a declared head with a body the grammar
    /// cannot put on it.
    ///
    /// These are parse syntax errors in 7.1, not native lines: the pin's lexer
    /// enters the statement on the keyword (`dsample`, `rplot`,
    /// `smoother2histval`, `var_remove`, `database`) or on the declared head (a
    /// name before `(` or `;`, a dotted head whose tail word is not `prior` /
    /// `options` / `subsamples`), and the grammar then refuses what it reads.
    ///
    /// A statement whose *legal* shape is untouched matches nothing here: `rplot y;`,
    /// `var_remove alpha;`, `dsample 10 20;`, `smoother2histval;` and
    /// `database myfile;` are all legal, and a command whose option list repeats a
    /// name keeps its own **E271** rather than gaining this refuse.
    fn at_handed_over_statement(&self) -> bool {
        self.handed_over_refusal().is_some()
    }

    /// The refuse one of those heads earns, or `None` when the shape is one the
    /// grammar does accept.
    fn handed_over_refusal(&self) -> Option<ShapeRefuse> {
        self.handed_over_refusal_at().map(|mut refuse| {
            // This reader owns one executed statement. Its head proves that
            // previous statements precede the refusal even when interpolation
            // gives every token the same written span.
            if refuse.parse_order.is_none() {
                refuse.parse_order = Some(self.token_origins.order(self.i));
            }
            refuse
        })
    }

    fn handed_over_refusal_at(&self) -> Option<ShapeRefuse> {
        let head = &self.tokens[self.i];
        let lex = head.text(self.src);
        if lex.eq_ignore_ascii_case("dsample") {
            let legal = self.kind_at(1) == Some(TokenKind::Number)
                && (self.kind_at(2) == Some(TokenKind::Semi)
                    || (self.kind_at(2) == Some(TokenKind::Number)
                        && self.kind_at(3) == Some(TokenKind::Semi)));
            return (!legal).then(|| ShapeRefuse::new(head.span, lex, "one or two integers"));
        }
        if lex.eq_ignore_ascii_case("rplot") || lex.eq_ignore_ascii_case("var_remove") {
            if self.kind_at(1) == Some(TokenKind::Ident) && !self.at_repeated_option_list() {
                return None;
            }
            // `rplot(periods=10, periods=20);` keeps its **E271**; every other
            // non-list shape is the grammar refusing a missing symbol list.
            if self.at_repeated_option_list() {
                return None;
            }
            return Some(ShapeRefuse::new(head.span, lex, "a list of symbols"));
        }
        if lex.eq_ignore_ascii_case("squeeze_shock_decomposition") {
            return (self.kind_at(1) == Some(TokenKind::LParen)).then(|| {
                ShapeRefuse::official(
                    self.tokens[self.i + 1].span,
                    lex,
                    "syntax error, unexpected '('",
                )
            });
        }
        if lex.eq_ignore_ascii_case("dynasave") || lex.eq_ignore_ascii_case("dynatype") {
            if self.kind_at(1) != Some(TokenKind::LParen) {
                let next = self
                    .tokens
                    .get(self.i + 1)
                    .map(|tok| tok.span)
                    .unwrap_or(head.span);
                return Some(ShapeRefuse::official(
                    next,
                    lex,
                    "syntax error, unexpected IDENTIFIER, expecting '('",
                ));
            }
            let value = self.kind_at(2);
            if !matches!(value, Some(TokenKind::String | TokenKind::Ident)) {
                return Some(ShapeRefuse::new(
                    self.tokens[self.i + 2].span,
                    lex,
                    "a filename",
                ));
            }
            if self.kind_at(3) != Some(TokenKind::RParen) {
                let token = &self.tokens[self.i + 3];
                return Some(if token.kind == TokenKind::Comma {
                    ShapeRefuse::official(
                        token.span,
                        lex,
                        "syntax error, unexpected COMMA, expecting ')'",
                    )
                } else {
                    ShapeRefuse::new(token.span, lex, "one filename")
                });
            }
            return None;
        }
        if lex.eq_ignore_ascii_case("smoother2histval") {
            if self.kind_at(1) == Some(TokenKind::Semi) || self.at_repeated_option_list() {
                return None;
            }
            if self.kind_at(1) != Some(TokenKind::LParen) {
                return Some(ShapeRefuse::new(
                    head.span,
                    lex,
                    "invars, outvars, outfile or period options",
                ));
            }
            return self.option_list_refusal_at(1, lex);
        }
        if lex.eq_ignore_ascii_case("database") {
            if self.kind_at(1) == Some(TokenKind::Ident) {
                return None;
            }
            return Some(ShapeRefuse::new(head.span, lex, "a list of symbols"));
        }
        if !self.declared_spelling(lex) {
            return None;
        }
        // A block opener keeps the block reading at the head of a statement: the
        // pin's opener rules are `<INITIAL>`-scoped, so flex never considers them
        // inside a body and the symbol table never gets a say in `INITIAL`.
        // `priors;` is the `priors` block even when the file also declares a
        // variable `priors`.
        if BLOCK_OPENERS.iter().any(|kw| lex.eq_ignore_ascii_case(kw)) {
            return None;
        }
        self.declared_head_refusal(head.span, lex)
    }

    /// The option-list refuse for the list that opens `open` tokens ahead of the
    /// cursor, or `None` when every option is one the named command's production
    /// carries. An empty list has no production either.
    fn option_list_refusal_at(&self, open: usize, subject: &str) -> Option<ShapeRefuse> {
        let close = skip_balanced_tokens(
            &self.tokens,
            self.i + open,
            TokenKind::LParen,
            TokenKind::RParen,
        );
        let options = self.read_family_options(self.i + open, close);
        if options.is_empty() {
            return Some(
                ShapeRefuse::new(
                    self.tokens[self.i + open].span,
                    subject,
                    "at least one option",
                )
                .with_parse_order(self.token_origins.order(self.i + open)),
            );
        }
        let table = crate::engine::language::shape_gate::command_options(subject)?;
        crate::engine::language::shape_gate::option_refusal(self.src, subject, &options, table)
    }

    /// Whether the `(…)` at the cursor holds an option name twice. Such a list is
    /// **E271**'s, not this sweep's, so it must be left alone here.
    fn at_repeated_option_list(&self) -> bool {
        if self.kind_at(1) != Some(TokenKind::LParen) {
            return false;
        }
        let close = skip_balanced_tokens(
            &self.tokens,
            self.i + 1,
            TokenKind::LParen,
            TokenKind::RParen,
        );
        let options = self.read_family_options(self.i + 1, close);
        let mut seen: HashMap<String, ()> = HashMap::new();
        options
            .iter()
            .any(|opt| seen.insert(opt.name.to_ascii_lowercase(), ()).is_some())
    }

    /// A declared name the pin's lexer sends to a Dynare statement. The lexer
    /// decides as it reads, so the declaration must start before this line.
    fn declared_spelling(&self, spelling: &str) -> bool {
        self.intern
            .lookup(spelling)
            .is_some_and(|name| self.is_statement_head_symbol(name))
    }

    /// `alpha;`, `y(1) = 2;`, `alpha.foo(…)`, `alpha.foo.bar(…)`, `alpha.foo = 1;`:
    /// a declared head followed by a token whose production the grammar has no
    /// rule for.
    fn declared_head_refusal(&self, head_span: Span, first: &str) -> Option<ShapeRefuse> {
        match self.kind_at(1) {
            // `alpha;` — the grammar wants `EQUAL` or a `.`-tail.
            Some(TokenKind::Semi) => Some(
                ShapeRefuse::new(head_span, first, "EQUAL or a dotted tail")
                    .with_parse_order(self.token_origins.order(self.i + 1)),
            ),
            // `y(1) = 2;` — the grammar's top-level `symbol` takes no arguments.
            Some(TokenKind::LParen) => {
                let model_local = self.intern.lookup(first).is_some_and(|name| {
                    self.model.final_symbol_kind(name) == Some("model_local_variable")
                });
                Some(
                    (if model_local {
                        ShapeRefuse::official(
                            self.tokens[self.i + 1].span,
                            first,
                            "syntax error, unexpected '(', expecting EQUAL or '.'",
                        )
                    } else {
                        ShapeRefuse::new(head_span, first, "EQUAL or '.'")
                    })
                    .with_parse_order(self.token_origins.order(self.i + 1)),
                )
            }
            Some(TokenKind::Dot) => self.dotted_tail_refusal(head_span, first),
            _ => None,
        }
    }

    /// `alpha.foo(…)`, `alpha.foo.bar(…)`, `alpha.foo = 1;`, `alpha.foo;`. The
    /// grammar's dotted productions are keyed on `prior` / `options` /
    /// `subsamples` only, and a two-level head takes `prior` / `options` after the
    /// middle word.
    fn dotted_tail_refusal(&self, head_span: Span, first: &str) -> Option<ShapeRefuse> {
        if self.kind_at(2) != Some(TokenKind::Ident) {
            return None;
        }
        let tail = self.tokens[self.i + 2].text(self.src);
        if !is_dotted_body_word(tail) {
            // `alpha.foo = 1;` names the second word; `alpha.foo(…)` and
            // `alpha.foo;` are the dot's own token.
            let index = self.i
                + if self.kind_at(3) == Some(TokenKind::Eq) {
                    2
                } else {
                    1
                };
            return Some(
                (if self.kind_at(3) == Some(TokenKind::Eq) {
                    ShapeRefuse::new(self.tokens[self.i + 2].span, first, "'.'")
                } else {
                    ShapeRefuse::new(self.tokens[self.i + 1].span, first, "'.'")
                })
                .with_parse_order(self.token_origins.order(index)),
            );
        }
        if self.kind_at(3) != Some(TokenKind::Dot) {
            // `alpha.prior;`, `alpha.prior = beta.prior;` — the copy form needs a
            // right-hand head, and a bare `;` has none. `at_dotted_statement` has
            // already claimed the legal body forms.
            return Some(
                ShapeRefuse::new(head_span, first, "EQUAL or '.'")
                    .with_parse_order(self.token_origins.order(self.i + 3)),
            );
        }
        if self.kind_at(4) != Some(TokenKind::Ident) {
            return None;
        }
        let inner = self.tokens[self.i + 4].text(self.src);
        if !is_dotted_body_word(inner) {
            return Some(
                ShapeRefuse::new(self.tokens[self.i + 4].span, first, "OPTIONS or PRIOR")
                    .with_parse_order(self.token_origins.order(self.i + 4)),
            );
        }
        None
    }

    /// Written-position fallback for partially declared or retyped names.
    /// Live parsing uses the execution history instead.
    fn declaration_of(&self, name: Name) -> Option<&Decl> {
        self.model
            .endogenous
            .iter()
            .chain(&self.model.exogenous)
            .chain(&self.model.deterministic_exogenous)
            .chain(&self.model.parameters)
            .chain(&self.model.predetermined)
            .chain(&self.model.retyped_trend_decls)
            .chain(&self.model.model_local_variables)
            .find(|d| {
                #[cfg(test)]
                DECLARATION_VISITS.set(DECLARATION_VISITS.get() + 1);
                d.name == name
            })
    }

    /// Read the symbol kind at the current parser execution point.
    fn is_statement_head_symbol(&self, name: Name) -> bool {
        self.is_statement_head_at(name, None)
    }

    /// The same question read **as of** a byte position: the head is declared by a
    /// declaration that starts before `at`.
    ///
    /// The pin's lexer decides as it reads, not off the finished symbol table, so
    /// `gg = 1` followed by `parameters gg hh;` is native text to 7.1 even though
    /// `gg` ends up declared.
    ///
    /// Post-parse source readers need this form. Parser readers use the current
    /// symbol history, before later declarations or type changes can affect it.
    fn declared_before(&self, at: u32, spelling: &str) -> bool {
        let Some(name) = self.intern.lookup(spelling) else {
            return false;
        };
        self.is_statement_head_at(name, Some(at))
    }

    fn is_statement_head_at(&self, name: Name, before: Option<u32>) -> bool {
        let kind = match before {
            Some(at) => self.model.symbol_kind_before(name, at),
            None => self.model.final_symbol_kind(name),
        };
        if let Some(kind) = kind {
            return !matches!(kind, "mod_file_local" | "external_function");
        }
        let predetermined = self
            .supplemental_names
            .get(&name)
            .is_some_and(|n| n.predetermined);
        match before {
            None => predetermined,
            Some(at) => {
                (predetermined || self.model.final_symbol_kind(name).is_some())
                    && self.declaration_of(name).is_some_and(|d| d.span.start < at)
            }
        }
    }

    /// One dotted statement. A `prior` body is read; an `options` / `subsamples`
    /// body is claimed but not read, so its contents never reach a check.
    fn parse_dotted_statement(&mut self) {
        let from = self.i;
        let refuses_before = self.model.shape_refuses.len();
        let issues_before = self.model.parse_issues.len();
        let mut callback_completed = false;
        let mut copy_after = None;
        let (kind, body_at) = self
            .at_dotted_statement()
            .expect("caller checked the dotted head");
        let (head, _) = self
            .dotted_head_at()
            .expect("caller checked the dotted head");
        let start = self.tokens[self.i].span.start;
        let keyword_span = self.tokens[self.i + body_at].span;
        let open = body_at + 1;
        let has_body = self.kind_at(open) == Some(TokenKind::LParen);
        let copy_source = if self.kind_at(open) == Some(TokenKind::Eq) {
            let start = self.i + open + 1;
            self.dotted_copy_head_at(start).map(|(head, after)| {
                copy_after = Some(after);
                head
            })
        } else {
            None
        };
        let mut k = body_at;
        let mut options = Vec::new();
        if self.kind_at(open) == Some(TokenKind::LParen) {
            let close = skip_balanced_tokens(
                &self.tokens,
                self.i + open,
                TokenKind::LParen,
                TokenKind::RParen,
            );
            self.record_deprecated_options_in_range(self.i + open, close);
            if kind == DottedKind::Prior {
                options = self.read_family_options(self.i + open, close);
                self.record_parsed_option_twice(&options);
                if options.is_empty() {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            self.tokens[close.saturating_sub(1)].span,
                            "prior",
                            "syntax error, unexpected ')'",
                        )
                        .with_parse_order(self.token_origins.order(close.saturating_sub(1))),
                    );
                }
                let joint = matches!(head, DottedHead::Vec { .. });
                let table = crate::engine::language::shape_gate::prior_options(joint);
                let subject = if joint { "[…].prior" } else { "prior" };
                if let Some(refuse) = crate::engine::language::shape_gate::option_refusal(
                    self.src, subject, &options, table,
                ) {
                    self.record_shape_refusal(refuse);
                }
            } else if kind == DottedKind::Options {
                options = self.read_family_options(self.i + open, close);
                self.record_parsed_option_twice(&options);
                if options.is_empty() {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            self.tokens[close.saturating_sub(1)].span,
                            "options",
                            "syntax error, unexpected ')'",
                        )
                        .with_parse_order(self.token_origins.order(close.saturating_sub(1))),
                    );
                }
                if let Some(refuse) = crate::engine::language::shape_gate::option_refusal(
                    self.src,
                    "options",
                    &options,
                    crate::engine::language::shape_gate::dotted_options(),
                ) {
                    if let Some(opt) = options
                        .iter()
                        .find(|opt| opt.name.eq_ignore_ascii_case("overwrite"))
                    {
                        self.record_shape_refusal(ShapeRefuse::official(
                            opt.span,
                            "options",
                            "syntax error, unexpected IDENTIFIER, expecting BOUNDS or JSCALE or INIT",
                        ).with_parse_order(opt.parse_order));
                    } else {
                        self.record_shape_refusal(refuse);
                    }
                }
            }
            callback_completed = self
                .tokens
                .get(close.saturating_sub(1))
                .is_some_and(|token| token.kind == TokenKind::RParen)
                && self
                    .tokens
                    .get(close)
                    .is_some_and(|token| token.kind == TokenKind::Semi);
            k = close - self.i;
        }
        while matches!(
            self.kind_at(k),
            Some(kind) if kind != TokenKind::Semi && kind != TokenKind::Eof
        ) {
            k += 1;
            if self.i + k >= self.tokens.len() {
                break;
            }
        }
        let end = if self.kind_at(k) == Some(TokenKind::Semi) {
            let end = self.tokens[self.i + k].span.end;
            k += 1;
            end
        } else {
            self.tokens
                .get(self.i + k.saturating_sub(1))
                .map(|t| t.span.end)
                .unwrap_or_else(|| self.src.len() as u32)
        };
        if !has_body {
            callback_completed = copy_after.is_some_and(|after| {
                self.tokens
                    .get(after)
                    .is_some_and(|token| token.kind == TokenKind::Semi)
                    && self.tokens[after - 1]
                        .text(self.src)
                        .eq_ignore_ascii_case(match kind {
                            DottedKind::Prior => "prior",
                            DottedKind::Options => "options",
                            DottedKind::Subsamples => "subsamples",
                        })
            });
        }
        if kind == DottedKind::Subsamples {
            callback_completed &=
                self.collect_subsample_statement(self.i, (self.i + k).min(self.tokens.len()));
        }
        callback_completed &= self.model.shape_refuses.len() == refuses_before
            && self.model.parse_issues.len() == issues_before;
        if callback_completed {
            self.retain_subsample_use(&head, from, has_body);
            if let Some(source) = &copy_source {
                self.retain_subsample_use(source, from + open + 1, false);
            }
        }
        let parse_order = self.token_origins.order((self.i + k).saturating_sub(1));
        self.i = (self.i + k).min(self.tokens.len().saturating_sub(1));
        self.model.dotted_statements.push(DottedStatement {
            active_tokens: from..self.i,
            callback_completed,
            symbol_type_context: self.model.symbol_context(),
            parse_order,
            kind,
            keyword_span,
            head,
            span: Span { start, end },
            has_body,
            copy_source,
            options,
        });
    }

    /// Every option row of one `(?)` list, with each value's shape.
    fn read_family_options(&self, open_i: usize, close_i: usize) -> Vec<FamilyOption> {
        self.read_options_in_range(open_i + 1, close_i.saturating_sub(1))
    }

    fn read_options_in_range(&self, from: usize, to: usize) -> Vec<FamilyOption> {
        let end = to.min(self.tokens.len());
        let mut out = Vec::new();
        let mut i = from;
        let mut depth: i32 = 0;
        while i < end {
            match self.tokens[i].kind {
                TokenKind::LParen | TokenKind::LBrack => {
                    depth += 1;
                    i += 1;
                }
                TokenKind::RParen | TokenKind::RBrack => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                TokenKind::Ident if depth == 0 => {
                    let option_i = i;
                    let name = self.tokens[i].text(self.src).to_string();
                    let span = self.tokens[i].span;
                    let parse_order = self.token_origins.order(i);
                    i += 1;
                    let mut opt = FamilyOption {
                        active_tokens: option_i..i,
                        parse_order,
                        value_parse_order: parse_order,
                        name,
                        span,
                        has_value: false,
                        value_kind: FamilyValueKind::Flag,
                        value_span: span,
                        value_text: String::new(),
                        names: Vec::new(),
                    };
                    if i < end && self.tokens[i].kind == TokenKind::Eq {
                        opt.has_value = true;
                        i += 1;
                        if i < end {
                            opt.value_parse_order = self.token_origins.order(i);
                        }
                        let value = self.read_family_value(i, end, span);
                        opt.value_kind = value.kind;
                        opt.value_span = value.span;
                        opt.value_text = value.text;
                        opt.names = value.names;
                        i = value.next;
                    }
                    opt.active_tokens.end = i;
                    out.push(opt);
                }
                _ => i += 1,
            }
        }
        out
    }

    /// One option value, from the token just after `=`. `name_span` is the option
    /// name's span, used when the `=` has no value at all.
    fn read_family_value(&self, from: usize, end: usize, name_span: Span) -> FamilyValue {
        if from >= end {
            return FamilyValue::empty(name_span, from);
        }
        let first = &self.tokens[from];
        if let Some((date, next)) = self.date_at(from) {
            return FamilyValue {
                kind: FamilyValueKind::Date,
                span: date.span,
                text: date.text,
                names: Vec::new(),
                next,
            };
        }
        // `A1:B10`: 7.1's `range` production reads the two halves as one value, so
        // the tail is part of this option, not a second option row. The lexer drops
        // the `:`, leaving two adjacent identifiers.
        if first.kind == TokenKind::Ident
            && self.tokens.get(from + 1).map(|t| t.kind) == Some(TokenKind::Ident)
            && self.gap_is(from, from + 1, ":")
        {
            let tail = &self.tokens[from + 1];
            let span = Span {
                start: first.span.start,
                end: tail.span.end,
            };
            return FamilyValue {
                kind: FamilyValueKind::Range,
                span,
                text: self.src[span.start as usize..span.end as usize].to_string(),
                names: Vec::new(),
                next: from + 2,
            };
        }
        if first.kind == TokenKind::LBrack || first.kind == TokenKind::LParen {
            let (open, close) = if first.kind == TokenKind::LBrack {
                (TokenKind::LBrack, TokenKind::RBrack)
            } else {
                (TokenKind::LParen, TokenKind::RParen)
            };
            let stop = skip_balanced_tokens(&self.tokens, from, open, close).min(end);
            let inner = (from + 1, stop.saturating_sub(1));
            let kind = self.bracket_value_kind(inner.0, inner.1);
            let (text, names) = if kind == FamilyValueKind::NameList {
                self.name_list_value(inner.0, inner.1)
            } else {
                (join_lexemes(self.src, &self.tokens[from..stop]), Vec::new())
            };
            let span = Span {
                start: first.span.start,
                end: self.tokens[stop.saturating_sub(1)].span.end,
            };
            return FamilyValue {
                kind,
                span,
                text,
                names,
                next: stop,
            };
        }
        if first.kind == TokenKind::Number {
            if let Some(suffix) = self
                .tokens
                .get(from + 1)
                .filter(|t| t.kind == TokenKind::Ident && t.span.start == first.span.end)
            {
                // `1959Q1` and friends: the lexer splits the number from its suffix.
                let span = Span {
                    start: first.span.start,
                    end: suffix.span.end,
                };
                let text = self.src[span.start as usize..span.end as usize].to_string();
                return FamilyValue {
                    kind: FamilyValueKind::Date,
                    span,
                    text,
                    names: Vec::new(),
                    next: from + 2,
                };
            }
            return FamilyValue {
                kind: FamilyValueKind::Scalar,
                span: first.span,
                text: first.text(self.src).to_string(),
                names: Vec::new(),
                next: from + 1,
            };
        }
        if first.kind == TokenKind::Minus || first.kind == TokenKind::Plus {
            let mut stop = from + 1;
            while stop < end
                && matches!(
                    self.tokens[stop].kind,
                    TokenKind::Number | TokenKind::Minus | TokenKind::Plus
                )
            {
                stop += 1;
            }
            let span = Span {
                start: first.span.start,
                end: self.tokens[stop - 1].span.end,
            };
            return FamilyValue {
                kind: FamilyValueKind::Scalar,
                span,
                text: join_lexemes(self.src, &self.tokens[from..stop]),
                names: Vec::new(),
                next: stop,
            };
        }
        FamilyValue {
            kind: FamilyValueKind::Scalar,
            span: first.span,
            text: first.text(self.src).to_string(),
            names: Vec::new(),
            next: from + 1,
        }
    }

    /// `NameList` when every top-level element of a bracketed value is an
    /// identifier, `Matrix` when a bracket sits inside it, `Vector` otherwise.
    fn bracket_value_kind(&self, from: usize, to: usize) -> FamilyValueKind {
        let mut depth: i32 = 0;
        let mut saw_inner_bracket = false;
        let mut saw_element = false;
        let mut all_idents = true;
        for k in from..to.min(self.tokens.len()) {
            match self.tokens[k].kind {
                TokenKind::LBrack => {
                    saw_inner_bracket = true;
                    depth += 1;
                }
                TokenKind::LParen => depth += 1,
                TokenKind::RParen | TokenKind::RBrack => depth -= 1,
                TokenKind::Comma => {}
                TokenKind::Ident if depth == 0 => saw_element = true,
                _ if depth == 0 => all_idents = false,
                _ => {}
            }
        }
        if saw_inner_bracket {
            FamilyValueKind::Matrix
        } else if saw_element && all_idents {
            FamilyValueKind::NameList
        } else {
            FamilyValueKind::Vector
        }
    }

    fn name_list_value(&self, from: usize, to: usize) -> (String, Vec<(Name, Span)>) {
        let mut names = Vec::new();
        let mut text = String::new();
        for k in from..to.min(self.tokens.len()) {
            let tok = &self.tokens[k];
            if tok.kind != TokenKind::Ident {
                continue;
            }
            let lex = tok.text(self.src);
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(lex);
            if let Some(name) = self.intern.lookup(lex) {
                names.push((name, tok.span));
            }
        }
        (text, names)
    }

    /// `svar_identification;` ? `end;`. The body keeps structured rows, mirroring
    /// the pin's `SvarIdentificationStatement`.
    fn parse_svar_identification_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let body_i = self.i;
        let refused_rows_before = self.refused_row_ends.len();
        let body_end_i = self.consume_until_end();
        let body_rows_refused = self.refused_row_ends.len() > refused_rows_before;
        self.record_missing_end_if_unclosed("svar_identification", opener_span, body_i, body_end_i);
        let end = self.block_end_after_consume();
        let saved = self.i;
        self.i = body_i;
        let mut elements = Vec::new();
        let mut element_parse_orders = Vec::new();
        let mut refused_while_reading: Vec<ShapeRefuse> = Vec::new();
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            let elements_before = elements.len();
            self.read_svar_identification_element(&mut elements, &mut refused_while_reading);
            if elements.len() > elements_before {
                element_parse_orders.push(
                    (self.i > before && self.tokens[self.i - 1].kind == TokenKind::Semi)
                        .then(|| self.token_origins.order(self.i - 1)),
                );
            } else if let Some(SvarIdentificationElement::ExclusionLag { equations, .. }) =
                elements.last()
                && let Some(row) = equations.last()
            {
                *element_parse_orders
                    .last_mut()
                    .expect("recorded exclusion element") = row.parse_order;
            }
            if self.i <= before {
                self.bump();
            }
        }
        self.i = saved;
        // The grammar's own shape: the body is a list of elements, each
        // `exclusion lag N;` must be followed by at least one `equation` row, and an
        // `equation` row belongs to the lag above it. A body with no elements at all
        // is refused at the `end;` that closes it. A lag this body closed without an
        // `equation` row is a syntax error too.
        let mut shape_refuses = refused_while_reading;
        if elements.is_empty() && !body_rows_refused {
            let end_tok = self.tokens[body_end_i.min(self.tokens.len() - 1)].span;
            shape_refuses.push(
                ShapeRefuse::new(
                    end_tok,
                    "svar_identification",
                    "an exclusion, cholesky or restriction row",
                )
                .with_parse_order(
                    self.token_origins
                        .order(body_end_i.min(self.tokens.len() - 1)),
                ),
            );
        }
        for (element_index, element) in elements.iter().enumerate() {
            if let SvarIdentificationElement::ExclusionLag {
                lag: Some(_),
                span,
                equations,
            } = element
                && equations.is_empty()
            {
                let after = element_parse_orders[element_index]
                    .and_then(|order| self.token_origins.parser_index(order))
                    .map(|index| (index + 1).min(self.token_origins.len() - 1))
                    .unwrap_or(body_end_i);
                shape_refuses.push(
                    ShapeRefuse::new(*span, "exclusion lag", "an equation row")
                        .with_parse_order(self.token_origins.order(after)),
                );
            }
        }
        self.model.svar_identifications.push(SvarIdentification {
            element_parse_orders,
            span: Span {
                start: opener_span.start,
                end,
            },
            elements,
            shape_refuses,
        });
    }

    /// One element of an `svar_identification` body, appended to `out`.
    fn read_svar_identification_element(
        &mut self,
        out: &mut Vec<SvarIdentificationElement>,
        refuses: &mut Vec<ShapeRefuse>,
    ) {
        let start = self.current_start();
        if self.at_ident_ci("exclusion") {
            self.bump();
            if self.at_ident_ci("lag") {
                self.bump();
                // `exclusion lag N;` — the lag is an unsigned integer, and the
                // grammar needs at least one `equation` row before the element is
                // combined.
                let lag_span = self.tokens[self.i].span;
                let lag_order = self.token_origins.order(self.i);
                let lag = self.take_int();
                if lag.is_none() && !self.at_ident_ci("lag") {
                    refuses.push(
                        ShapeRefuse::new(lag_span, "exclusion lag", "a non-negative integer")
                            .with_parse_order(lag_order),
                    );
                }
                let span = self.finish_family_element(start);
                out.push(SvarIdentificationElement::ExclusionLag {
                    lag,
                    span,
                    equations: Vec::new(),
                });
            } else {
                self.bump_until_semi();
                let span = self.finish_family_element(start);
                out.push(SvarIdentificationElement::ExclusionConstants { span });
            }
            return;
        }
        if self.at_ident_ci("upper_cholesky") || self.at_ident_ci("lower_cholesky") {
            let upper = self.at_ident_ci("upper_cholesky");
            self.bump();
            let span = self.finish_family_element(start);
            out.push(if upper {
                SvarIdentificationElement::UpperCholesky { span }
            } else {
                SvarIdentificationElement::LowerCholesky { span }
            });
            return;
        }
        if self.at_ident_ci("equation") {
            let row_order = self.token_origins.order(self.i);
            let row = self.read_svar_equation();
            match out.last_mut() {
                Some(SvarIdentificationElement::ExclusionLag { equations, .. }) => {
                    equations.push(row)
                }
                _ => {
                    // `equation N, …;` with no `exclusion lag` above it: the
                    // grammar's list has no production for a leading row.
                    refuses.push(
                        ShapeRefuse::new(
                            row.span,
                            "svar_identification",
                            "a row of the block's own list",
                        )
                        .with_parse_order(row_order),
                    );
                    out.push(SvarIdentificationElement::ExclusionLag {
                        lag: None,
                        span: row.span,
                        equations: vec![row],
                    });
                }
            }
            return;
        }
        if self.at_ident_ci("restriction") {
            self.bump();
            if self.at_ident_ci("equation") {
                self.bump();
            }
            let number = self.take_int();
            if self.at(TokenKind::Comma) {
                self.bump();
            }
            let expr_start = self.current_start();
            let mut expr_end = expr_start;
            while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) && !self.at(TokenKind::Eq) {
                if self.at(TokenKind::LParen) {
                    expr_end = self.skip_balanced(TokenKind::LParen, TokenKind::RParen).end;
                    continue;
                }
                expr_end = self.bump().span.end;
            }
            let expr_span = Span {
                start: expr_start,
                end: expr_end,
            };
            self.bump_until_semi();
            let span = self.finish_family_element(start);
            out.push(SvarIdentificationElement::Restriction {
                number,
                span,
                expr_span,
            });
            return;
        }
        self.bump();
    }

    /// One `equation N, name?;` row.
    fn read_svar_equation(&mut self) -> SvarEquation {
        let start = self.current_start();
        self.bump();
        let number = self.take_int();
        if self.at(TokenKind::Comma) {
            self.bump();
        }
        let mut names = Vec::new();
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                names.push((self.intern.intern(&lex), tok.span));
                continue;
            }
            self.bump();
        }
        let end = self.block_end_after_consume();
        let parse_order = self
            .at(TokenKind::Semi)
            .then(|| self.token_origins.order(self.i));
        self.eat(TokenKind::Semi);
        SvarEquation {
            parse_order,
            number,
            names,
            span: Span { start, end },
        }
    }

    /// An optional non-negative integer at the cursor.
    fn take_int(&mut self) -> Option<i32> {
        if !self.at(TokenKind::Number) {
            return None;
        }
        let tok = self.bump();
        parse_int_lexeme(self.lexeme(&tok))
    }

    fn bump_until_semi(&mut self) {
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            self.bump();
        }
    }

    /// One element's span: its start through its `;`.
    fn finish_family_element(&mut self, start: u32) -> Span {
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        Span { start, end }
    }

    /// `conditional_forecast_paths;` ? `end;`: repeated `var name; periods ?; values ?;`.
    fn parse_conditional_forecast_paths_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let body_i = self.i;
        let refused_rows_before = self.refused_row_ends.len();
        let body_end_i = self.consume_until_end();
        let body_rows_refused = self.refused_row_ends.len() > refused_rows_before;
        self.record_missing_end_if_unclosed(
            "conditional_forecast_paths",
            opener_span,
            body_i,
            body_end_i,
        );
        let end = self.block_end_after_consume();
        let saved = self.i;
        self.i = body_i;
        let mut rows = Vec::new();
        // A row that opens with a key the production does not take: the pin's
        // lexer knows `exogenize` / `endogenize`, and the grammar has no rule for
        // them inside this block.
        let mut stray_keywords: Vec<ShapeRefuse> = Vec::new();
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            let before = self.i;
            if let Some(row) = self.read_conditional_forecast_path() {
                rows.push(row);
            } else if self.i == before && self.at(TokenKind::Ident) {
                let tok = self.tokens[self.i].clone();
                let lex = self.lexeme(&tok).to_string();
                stray_keywords.push(
                    ShapeRefuse::new(tok.span, "conditional_forecast_paths", "a var row")
                        .with_parse_order(self.token_origins.order(self.i)),
                );
                let _ = lex;
                self.bump_until_semi();
                self.eat(TokenKind::Semi);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
        // The grammar's own shape: the body is a non-empty list of
        // `VAR symbol ';' PERIODS period_list ';' VALUES value_list ';'` rows. A row
        // that opens with a keyword the production does not take, one that stops
        // before its `values`, and an empty `periods` / `values` list are each a
        // syntax error; an empty body is refused at the `end;` that closes it.
        let mut shape_refuses = stray_keywords;
        if rows.is_empty() && shape_refuses.is_empty() && !body_rows_refused {
            let end_tok = self.tokens[body_end_i.min(self.tokens.len() - 1)].span;
            shape_refuses.push(
                ShapeRefuse::new(end_tok, "conditional_forecast_paths", "a var row")
                    .with_parse_order(
                        self.token_origins
                            .order(body_end_i.min(self.tokens.len() - 1)),
                    ),
            );
        }
        for row in &rows {
            if !row.has_periods {
                shape_refuses.push(
                    ShapeRefuse::new(row.span, "conditional_forecast_paths", "a periods row")
                        .with_parse_order(row.shape_parse_order),
                );
            } else if row.periods.is_empty() {
                shape_refuses.push(
                    ShapeRefuse::new(row.periods_span, "periods", "a date or an integer")
                        .with_parse_order(row.shape_parse_order),
                );
            } else if !row.has_values {
                shape_refuses.push(
                    ShapeRefuse::new(row.span, "conditional_forecast_paths", "a values row")
                        .with_parse_order(row.shape_parse_order),
                );
            } else if row.values.is_empty() {
                shape_refuses.push(
                    ShapeRefuse::new(row.values_span, "values", "a value")
                        .with_parse_order(row.shape_parse_order),
                );
            }
        }
        self.model
            .conditional_forecast_paths
            .push(ConditionalForecastPaths {
                parse_order: self
                    .completed_block_separator
                    .filter(|(end, after)| body_i <= *end && *end < *after && *after == saved)
                    .map(|_| self.token_origins.order(saved.saturating_sub(1))),
                span: Span {
                    start: opener_span.start,
                    end,
                },
                rows,
                shape_refuses,
            });
    }

    /// One `var name; periods ?; values ?;` row.
    fn read_conditional_forecast_path(&mut self) -> Option<ConditionalForecastPath> {
        if !self.at_ident_ci("var") {
            return None;
        }
        let row_start = self.i;
        let start = self.current_start();
        let shape_parse_order = self.token_origins.order(self.i);
        let parse_issues_before = self.model.parse_issues.len();
        let path_errors_before = self.model.path_parse_errors.len();
        self.bump();
        let Some(name_tok) = self
            .tokens
            .get(self.i)
            .filter(|t| t.kind == TokenKind::Ident)
            .cloned()
        else {
            self.bump_until_semi();
            self.eat(TokenKind::Semi);
            return None;
        };
        self.bump();
        let name = self.intern.intern(name_tok.text(self.src));
        self.eat(TokenKind::Semi);
        let var_end = self.i;
        if self.eat_refused_collected_row_end() {
            return None;
        }
        let mut periods = Vec::new();
        let mut periods_span = Span {
            start: name_tok.span.end,
            end: name_tok.span.end,
        };
        let mut has_periods = false;
        let mut has_date_period = false;
        if self.at_ident_ci("periods") {
            has_periods = true;
            let from = self.i + 1;
            // `periods;` with nothing between the keyword and its `;`: the
            // grammar's `period_list` needs at least one `period_range`.
            if self
                .tokens
                .get(from)
                .is_some_and(|t| t.kind == TokenKind::Semi)
            {
                periods_span = Span {
                    start: self.tokens[self.i].span.start,
                    end: self.tokens[from].span.end,
                };
            }
            self.bump();
            let ranges = self.read_ordinary_periods_until_semi();
            has_date_period = ranges.iter().any(|range| {
                matches!(
                    range.first,
                    crate::engine::language::model::PeriodPoint::Date(_)
                )
            });
            periods = ranges.into_iter().map(|range| range.span).collect();
            if self.model.parse_issues.len() != parse_issues_before
                || self.model.path_parse_errors.len() != path_errors_before
            {
                return None;
            }
            if !periods.is_empty() {
                periods_span = Span {
                    start: periods[0].start,
                    end: periods.last().unwrap().end,
                };
            }
        }
        if self.eat_refused_collected_row_end() {
            return None;
        }
        let periods_end = self.i;
        let mut values = Vec::new();
        let mut values_span = Span {
            start: periods_span.end,
            end: periods_span.end,
        };
        let mut has_values = false;
        let mut parse_order = None;
        let mut value_expressions = Vec::new();
        if self.at_ident_ci("values") {
            has_values = true;
            let from = self.i + 1;
            if self
                .tokens
                .get(from)
                .is_some_and(|t| t.kind == TokenKind::Semi)
            {
                values_span = Span {
                    start: self.tokens[self.i].span.start,
                    end: self.tokens[from].span.end,
                };
            }
            self.bump_until_semi();
            value_expressions = self.read_ordinary_values(from, self.i);
            values = value_expressions.iter().map(|value| value.span).collect();
            if !values.is_empty() {
                values_span = self.entry_list_span(from, self.i);
            }
            parse_order = (self.at(TokenKind::Semi)
                && self.model.parse_issues.len() == parse_issues_before
                && value_expressions.iter().all(|value| value.completed))
            .then(|| self.token_origins.order(self.i));
            self.eat(TokenKind::Semi);
        }
        if parse_order.is_some()
            && has_periods
            && !periods.is_empty()
            && has_values
            && !values.is_empty()
            && var_end > row_start
            && self.tokens[var_end - 1].kind == TokenKind::Semi
            && periods_end > var_end
            && self.tokens[periods_end - 1].kind == TokenKind::Semi
            && self.i > periods_end
            && self.tokens[self.i - 1].kind == TokenKind::Semi
        {
            self.model.format_rows.extend([
                row_start..var_end,
                var_end..periods_end,
                periods_end..self.i,
            ]);
        }
        Some(ConditionalForecastPath {
            parse_order,
            shape_parse_order,
            name,
            name_span: name_tok.span,
            periods,
            has_date_period,
            periods_span,
            values,
            value_expressions,
            values_span,
            span: Span {
                start,
                end: self.current_start(),
            },
            has_periods,
            has_values,
        })
    }

    fn entry_list_span(&self, from: usize, to: usize) -> Span {
        let end = to.min(self.tokens.len());
        if from >= end {
            let at = self
                .tokens
                .get(from)
                .map(|t| t.span.start)
                .unwrap_or_else(|| self.current_start());
            return Span { start: at, end: at };
        }
        Span {
            start: self.tokens[from].span.start,
            end: self.tokens[end - 1].span.end,
        }
    }

    /// `change_type(type) name_list;`
    fn parse_change_type(&mut self, inputs: &mut TypeChangeInputs) {
        let parse_order = self.i;
        let start = self.current_start();
        self.bump();
        let mut new_type = None;
        if self.at(TokenKind::LParen) {
            self.bump();
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                new_type = change_type_kind(&lex);
            }
            while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) {
                self.bump();
            }
            self.eat(TokenKind::RParen);
        }
        let mut names = Vec::new();
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                names.push((self.intern.intern(&lex), tok.span));
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        if let Some(new_type) = new_type {
            let role = match new_type {
                ChangeTypeKind::Parameters => EstimatedNameRole::Parameter,
                ChangeTypeKind::Var => EstimatedNameRole::Endogenous,
                ChangeTypeKind::Varexo => EstimatedNameRole::Exogenous,
                ChangeTypeKind::VarexoDet => EstimatedNameRole::Other,
            };
            let statement = Span { start, end };
            // Capture every role before applying this list. A repeated name
            // has the same answer at each of its positions in this command.
            inputs.used.resize(self.intern.len(), false);
            inputs.nodes = self
                .constructors
                .visit_type_change_reads(inputs.nodes, |name| {
                    #[cfg(test)]
                    TYPE_CHANGE_READS.update(|count| count + 1);
                    inputs.used[name.index()] = true;
                });
            for exit in &self.model.surgery_exits[inputs.exits..] {
                inputs.used[exit.name.index()] = true;
            }
            inputs.exits = self.model.surgery_exits.len();
            let mut restored = Vec::new();
            let mut used_names = Vec::new();
            let mut known_names = Vec::new();
            for &(name, _) in &names {
                let used = inputs.used[name.index()]
                    || self
                        .constructor_locals
                        .contains_key(&(DataTreeScope::Dynamic, name));
                if used {
                    used_names.push(name);
                }
                if self.symbol_is_declared(name) {
                    known_names.push(name);
                    if !used {
                        restored.push(name);
                    }
                }
            }

            // Consecutive type flips can move a declaration between lists
            // without removing its name. Recheck membership after other work.
            if inputs.end != Some(parse_order) {
                inputs.listed.clear();
            }
            inputs.end = Some(self.i);
            if !restored.is_empty() && inputs.listed.is_empty() {
                inputs.listed.resize(self.intern.len(), false);
                for decl in self
                    .model
                    .endogenous
                    .iter()
                    .chain(&self.model.exogenous)
                    .chain(&self.model.deterministic_exogenous)
                    .chain(&self.model.parameters)
                    .chain(&self.model.retyped_trend_decls)
                {
                    inputs.listed[decl.name.index()] = true;
                }
            }
            let kind = change_type_event_kind(new_type);
            for name in restored {
                if !inputs.listed[name.index()]
                    && let Some(declaration) = self.model.retyped_declaration(name)
                {
                    inputs.listed[name.index()] = true;
                    self.model.retyped_trend_decls.push(declaration);
                }
                self.symbol_roles.insert(name, role);
                // `var_remove` leaves the declaration on its original list.
                // Only that stale list has to move. A written `var` that
                // `change_type` retypes without a removal stays where it was
                // declared, so the equation-count warning still sees it.
                let was_excluded = self.model.final_symbol_kind(name) == Some("excluded");
                self.record_symbol_change(name, statement, kind);
                if was_excluded {
                    self.rehome_symbol(name, new_type);
                }
            }
            self.model.change_type_statements.push(ChangeTypeStmt {
                parse_order,
                known_names,
                used_names,
                new_type,
                names,
                span: statement,
            });
        }
    }

    fn symbol_is_declared(&self, name: Name) -> bool {
        // This table contains only symbols encountered so far in parser
        // execution, including functions and implicit locals. Written offsets
        // cannot establish that order across repeated macro expansions.
        self.generated_policy_discount == Some(name) || self.model.final_symbol_kind(name).is_some()
    }

    /// Move one declaration onto the list its new type belongs to.
    ///
    /// Called only after `var_remove` left the name on its old list. A
    /// `change_type` that does not follow an exclusion does not call this.
    fn rehome_symbol(&mut self, name: Name, new_type: ChangeTypeKind) {
        let mut kept = None;
        take_named_decl(&mut self.model.endogenous, name, &mut kept);
        take_named_decl(&mut self.model.exogenous, name, &mut kept);
        take_named_decl(&mut self.model.deterministic_exogenous, name, &mut kept);
        take_named_decl(&mut self.model.parameters, name, &mut kept);
        let Some(decl) = kept else {
            return;
        };
        match new_type {
            ChangeTypeKind::Var => self.model.endogenous.push(decl),
            ChangeTypeKind::Varexo => self.model.exogenous.push(decl),
            ChangeTypeKind::VarexoDet => self.model.deterministic_exogenous.push(decl),
            ChangeTypeKind::Parameters => self.model.parameters.push(decl),
        }
    }

    /// `optim_weights;` rows `symbol expr;` / `symbol, symbol expr;` `end;`
    fn parse_optim_weights_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        if self.model.optim_weights_span.is_none() {
            self.model.optim_weights_span = Some(opener_span);
        }
        let body_i = self.i;
        let body_end_i = self.consume_block_end(Some(PowerRow::Weight));
        self.record_missing_end_if_unclosed("optim_weights", opener_span, body_i, body_end_i);
        self.model
            .optim_weights_block_starts
            .push(self.model.optim_weights.len());
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) || self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let before = self.i;
            if let Some(row) = self.parse_optim_weight_row(body_end_i) {
                self.model.optim_weights.push(row);
            }
            if self.i <= before {
                self.bump();
            }
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    fn parse_optim_weight_row(&mut self, end_i: usize) -> Option<OptimWeight> {
        if !self.at(TokenKind::Ident) {
            return None;
        }
        let row_i = self.i;
        let first_tok = self.bump();
        let first_lex = self.lexeme(&first_tok).to_string();
        let mut second = None;
        if self.at(TokenKind::Comma) {
            self.bump();
            if self.at(TokenKind::Ident) {
                let second_tok = self.bump();
                let lex = self.lexeme(&second_tok).to_string();
                second = Some((self.intern.intern(&lex), second_tok.span));
            }
        }
        let expr = self.check_row_power(Self::parse_expr)?;
        let end = self.finish_shock_stmt(end_i);
        Some(OptimWeight {
            active_tokens: row_i..self.i,
            first: self.intern.intern(&first_lex),
            first_span: first_tok.span,
            second: second.map(|(id, _)| id),
            second_span: second.map(|(_, span)| span),
            first_kind: self
                .intern
                .lookup(&first_lex)
                .filter(|name| self.is_known_symbol(*name))
                .and_then(|name| self.policy_symbol_kind(name)),
            second_kind: second.and_then(|(name, _)| {
                self.is_known_symbol(name)
                    .then(|| self.policy_symbol_kind(name))
                    .flatten()
            }),
            expr,
            span: Span {
                start: first_tok.span.start,
                end,
            },
        })
    }

    /// `ramsey_constraints;` one expression per `;`, `end;`
    fn parse_ramsey_constraints_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_block_end(Some(PowerRow::Constraint));
        self.record_missing_end_if_unclosed("ramsey_constraints", opener_span, body_i, body_end_i);
        let end = self.block_end_after_consume();
        if self.model.ramsey_constraints_span.is_none() {
            self.model.ramsey_constraints_span = Some(Span { start, end });
        }
        let saved = self.i;
        self.i = body_i;
        while self.i < body_end_i && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            let before = self.i;
            let stmt_start = self.current_start();
            let Some(expr) = self.check_row_power(Self::parse_expr) else {
                continue;
            };
            let stmt_end = self.finish_shock_stmt(body_end_i);
            if expr.is_none() && self.i <= before {
                self.bump();
                continue;
            }
            self.model.ramsey_constraints.push(RamseyConstraint {
                active_tokens: before..self.i,
                callback_order: (saved > body_end_i
                    && self
                        .tokens
                        .get(saved - 1)
                        .is_some_and(|t| t.kind == TokenKind::Semi))
                .then_some(saved),
                parse_match: expr.map(|id| {
                    let context = self.model.symbol_context();
                    self.constructors.complementarity(
                        self.constructed[&id],
                        |name| {
                            self.model.symbol_kind_in_context(name, context) == Some("var")
                                && !self.model.heterogeneous_in_context(name, context)
                        },
                        |bound| {
                            self.constructors
                                .variables(bound, |name| {
                                    self.constructor_locals
                                        .get(&(DataTreeScope::Dynamic, name))
                                        .copied()
                                })
                                .into_iter()
                                .any(|name| {
                                    !self.model.heterogeneous_in_context(name, context)
                                        && matches!(
                                            self.model.symbol_kind_in_context(name, context),
                                            Some("var" | "varexo" | "varexo_det")
                                        )
                                })
                        },
                    )
                }),
                expr,
                span: Span {
                    start: stmt_start,
                    end: stmt_end,
                },
            });
            if self.i > body_end_i {
                self.i = body_end_i;
                break;
            }
        }
        self.i = saved;
    }

    /// `name=value` option of a block opener, as the group name.
    fn group_name_from_opener(&self, opener_span: Span) -> (String, Option<Span>) {
        let value = self
            .tokens
            .iter()
            .filter(|token| {
                token.span.start >= opener_span.start && token.span.end <= opener_span.end
            })
            .skip_while(|token| token.kind != TokenKind::Eq)
            .nth(1)
            .filter(|token| token.kind == TokenKind::Ident);
        match value {
            Some(token) => (token.text(self.src).to_string(), Some(token.span)),
            None => ("default".to_string(), None),
        }
    }

    fn parse_occbin_constraints_block(&mut self) {
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen) {
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
        }
        let opener_end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let opener_span = Span {
            start,
            end: opener_end,
        };
        let body_i = self.i;
        while !self.at(TokenKind::Eof) && !self.at_block_stop() {
            if self.refuse_active_row(true) {
                continue;
            }
            if self.at_ident_ci("name") {
                self.parse_occbin_regime();
            } else {
                self.skip_until_semi();
            }
        }
        if self.at_block_end() {
            self.record_missing_final("occbin_constraints", body_i, self.i);
        }
        let end = self.finish_block_named("occbin_constraints", opener_span, body_i);
        self.model
            .occbin_constraints_blocks
            .push(Span { start, end });
    }

    fn parse_occbin_regime(&mut self) {
        let parse_order = self.i;
        let name_tok = self.bump();
        if !self.at(TokenKind::String) {
            self.skip_until_semi();
            return;
        }
        let str_tok = self.bump();
        let name = unquote_string(self.lexeme(&str_tok));
        let name_span = str_tok.span;
        let mut end = if self.at(TokenKind::Semi) {
            self.tokens[self.i].span.end
        } else {
            str_tok.span.end
        };
        self.eat(TokenKind::Semi);
        let mut bind = None;
        let name_tokens = parse_order..self.i;
        let mut relax = None;
        let mut error_bind = None;
        let mut error_relax = None;
        let mut clauses = Vec::new();
        let mut rejected = false;
        while !self.at(TokenKind::Eof) && !self.at_block_stop() {
            let clause = if self.at_ident_ci("error_bind") {
                Some("error_bind")
            } else if self.at_ident_ci("error_relax") {
                Some("error_relax")
            } else if self.at_ident_ci("bind") {
                Some("bind")
            } else if self.at_ident_ci("relax") {
                Some("relax")
            } else {
                None
            };
            let Some(clause) = clause else {
                break;
            };
            if self.refuse_active_row(true) {
                rejected = true;
                continue;
            }
            let clause_i = self.i;
            self.bump();
            let expr_i = self.i;
            let expr_start = self.current_start();
            let expr = self.parse_expr();
            let expr_end_i = self.i;
            let expr_end = self.current_start();
            let text = join_lexemes(self.src, &self.tokens[expr_i..expr_end_i]);
            let occ = OccbinExpr {
                constructed_binary: expr.and_then(|id| self.constructed.get(&id)).and_then(
                    |&node| {
                        if let crate::engine::language::constructor::Node::Binary(op, _, _) =
                            self.constructors.node(node)
                        {
                            Some(
                                [BinOp::Lt, BinOp::Gt, BinOp::Le, BinOp::Ge]
                                    .iter()
                                    .any(|kind| *op == *kind as u8),
                            )
                        } else {
                            None
                        }
                    },
                ),
                text,
                span: Span {
                    start: expr_start,
                    end: expr_end,
                },
                expr,
                active_tokens: clause_i..expr_end_i + usize::from(self.at(TokenKind::Semi)),
            };
            clauses.push((clause, occ.clone()));
            match clause {
                "bind" => bind = Some(occ),
                "relax" => relax = Some(occ),
                "error_bind" => error_bind = Some(occ),
                "error_relax" => error_relax = Some(occ),
                _ => {}
            }
            end = if self.at(TokenKind::Semi) {
                self.tokens[self.i].span.end
            } else {
                expr_end
            };
            self.eat(TokenKind::Semi);
        }
        if rejected {
            return;
        }
        if name_tokens.end > name_tokens.start
            && self.tokens[name_tokens.end - 1].kind == TokenKind::Semi
            && !clauses.is_empty()
            && clauses.iter().all(|(_, clause)| {
                clause.expr.is_some()
                    && clause.active_tokens.end > clause.active_tokens.start
                    && self.tokens[clause.active_tokens.end - 1].kind == TokenKind::Semi
            })
        {
            self.model.format_rows.push(name_tokens.clone());
            self.model.format_rows.extend(
                clauses
                    .iter()
                    .map(|(_, clause)| clause.active_tokens.clone()),
            );
        }
        self.model.occbin_constraints.push(OccbinConstraint {
            parse_order,
            name_tokens,
            callback_order: self.i,
            symbol_type_context: self.model.symbol_context(),
            clauses,
            name,
            name_span,
            bind,
            relax,
            error_bind,
            error_relax,
            span: Span {
                start: name_tok.span.start,
                end,
            },
        });
    }

    fn parse_shocks_block(&mut self, record_stmts: bool) {
        let issues_before = self.model.parse_issues.len();
        let refuses_before = self.model.shape_refuses.len();
        let is_shocks = self.at_ident_ci("shocks");
        let opener_i = self.i;
        let keyword = self.tokens[opener_i].text(self.src).to_ascii_lowercase();
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen) {
            let option_start = self.i;
            if is_shocks {
                let mut k = self.i + 1;
                let mut depth = 1;
                while k < self.tokens.len() && depth > 0 {
                    match self.tokens[k].kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => depth -= 1,
                        TokenKind::Ident
                            if self.tokens[k]
                                .text(self.src)
                                .eq_ignore_ascii_case("surprise") =>
                        {
                            self.model.shocks_surprise = true;
                            if self.model.shocks_surprise_span.is_none() {
                                self.model.shocks_surprise_span = Some(self.tokens[k].span);
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
            }
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            if self.tokens[opener_i]
                .text(self.src)
                .eq_ignore_ascii_case("mshocks")
            {
                self.record_option_twice(option_start, self.i);
            }
        }
        let opener_end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let opener_span = Span {
            start,
            end: opener_end,
        };
        let body_i = self.i;
        let body_end_i = self.consume_block_end(record_stmts.then_some(PowerRow::Shock));
        let end = self.block_end_after_consume();
        if is_shocks || keyword == "mshocks" {
            self.model.shocks_block = Some(Span { start, end });
        }
        let block_kind = self.shock_block_kind(opener_i, body_i);
        let regular = block_kind == crate::engine::language::model::ShockBlockKind::Regular;
        if record_stmts && regular {
            self.model
                .shock_stmt_block_starts
                .push(self.model.shock_stmts.len());
            self.collect_shock_stmts(body_i, body_end_i);
        } else if block_kind != crate::engine::language::model::ShockBlockKind::Heterogeneous {
            self.collect_shock_vars(body_i, body_end_i, regular);
        }
        self.collect_shock_block(opener_i, body_i, body_end_i, end, block_kind);
        if self.i > body_end_i {
            self.record_missing_shocks_semis(body_i, body_end_i);
        }
        self.record_shock_shape_refuses(opener_i, body_i, body_end_i, block_kind);
        // The dimension is looked up by end_heterogeneous_shocks, after the
        // complete body and END ';', rather than while scanning its opener.
        if block_kind == crate::engine::language::model::ShockBlockKind::Heterogeneous
            && self.model.parse_issues.len() == issues_before
            && self.model.shape_refuses.len() == refuses_before
            && self
                .tokens
                .get(body_i.saturating_sub(1))
                .is_some_and(|token| token.kind == TokenKind::Semi)
            && self
                .tokens
                .get(body_end_i)
                .is_some_and(|token| token.text(self.src).eq_ignore_ascii_case("end"))
            && self
                .tokens
                .get(body_end_i + 1)
                .is_some_and(|token| token.kind == TokenKind::Semi)
            && let Some(block) = self.model.shock_blocks.last()
            && !block.stochastic.is_empty()
            && let Some((name, span)) = block.options.heterogeneity
            && let Some(order) = (opener_i..body_i).find(|&order| self.tokens[order].span == span)
        {
            self.record_named_slot(
                NamedSlotKind::Dimension,
                name,
                span,
                order,
                false,
                NamedSlotOwner::HeterogeneousShock(self.model.shock_blocks.len() - 1),
            );
        }
        let incomplete_regular_row = matches!(
            block_kind,
            crate::engine::language::model::ShockBlockKind::Regular
        ) && (body_i..body_end_i)
            .any(|i| self.incomplete_regular_shock_var(i, body_end_i));
        if !incomplete_regular_row {
            self.record_missing_end_if_unclosed(&keyword, opener_span, body_i, body_end_i);
        }
    }

    fn parse_varobs(&mut self) {
        let start = self.current_start();
        self.bump();
        self.model.varobs_statement_count += 1;
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Comma) || self.at(TokenKind::Latex) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let name = self.lexeme(&tok).to_string();
                let id = self.intern.intern(&name);
                self.model.varobs.push(ObservedVar {
                    symbol_type_context: self.model.symbol_context(),
                    name: id,
                    span: tok.span,
                });
                self.retain_fact_receipt(
                    "varobs",
                    self.i - 1,
                    std::iter::once(self.i - 1..self.i).collect(),
                );
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.tokens[self.i].span.end
        } else {
            self.current_start()
        };
        self.eat(TokenKind::Semi);
        let span = Span { start, end };
        if self.model.varobs_span.is_none() {
            self.model.varobs_span = Some(span);
        }
        if self.model.varobs_statement_count == 2 {
            self.model.varobs_second_span = Some(span);
        }
    }

    fn parse_varexobs(&mut self) {
        let start = self.current_start();
        self.bump();
        self.retain_fact_receipt("varexobs_header_callback", self.i, Vec::new());
        self.model.varexobs_statement_count += 1;
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Comma) || self.at(TokenKind::Latex) {
                self.bump();
                continue;
            }
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let name = self.lexeme(&tok).to_string();
                let id = self.intern.intern(&name);
                self.model.varexobs.push(ObservedVar {
                    symbol_type_context: self.model.symbol_context(),
                    name: id,
                    span: tok.span,
                });
                self.retain_fact_receipt(
                    "varexobs",
                    self.i - 1,
                    std::iter::once(self.i - 1..self.i).collect(),
                );
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.tokens[self.i].span.end
        } else {
            self.current_start()
        };
        self.eat(TokenKind::Semi);
        let span = Span { start, end };
        if self.model.varexobs_span.is_none() {
            self.model.varexobs_span = Some(span);
        }
        if self.model.varexobs_statement_count == 2 {
            self.model.varexobs_second_span = Some(span);
        }
    }

    fn parse_estimated_params_block(&mut self) {
        let opener_i = self.i;
        let opener_span = self.bump_plain_opener();
        self.retain_estimated_block(opener_i, EstimatedParamsTarget::Params);
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("estimated_params", opener_span, body_i, body_end_i);
        let end = self.current_start();
        self.model.estimated_params_span = Some(Span { start, end });
        self.model
            .estimated_params_block_starts
            .push(self.model.estimated_params.len());
        self.collect_estimated_params(
            body_i,
            body_end_i,
            opener_span.end,
            EstimatedParamsTarget::Params,
        );
    }

    fn parse_estimated_params_init_block(&mut self) {
        let opener_i = self.i;
        let opener_span = self.bump_estimated_params_init_opener();
        self.retain_estimated_block(opener_i, EstimatedParamsTarget::Init);
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed(
            "estimated_params_init",
            opener_span,
            body_i,
            body_end_i,
        );
        let end = self.current_start();
        self.model.estimated_params_init_span = Some(Span { start, end });
        self.model
            .estimated_params_init_block_starts
            .push(self.model.estimated_params_init.len());
        self.collect_estimated_params(
            body_i,
            body_end_i,
            opener_span.end,
            EstimatedParamsTarget::Init,
        );
    }

    fn parse_estimated_params_bounds_block(&mut self) {
        let opener_i = self.i;
        let opener_span = self.bump_plain_opener();
        self.retain_estimated_block(opener_i, EstimatedParamsTarget::Bounds);
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed(
            "estimated_params_bounds",
            opener_span,
            body_i,
            body_end_i,
        );
        let end = self.current_start();
        self.model.estimated_params_bounds_span = Some(Span { start, end });
        self.model
            .estimated_params_bounds_block_starts
            .push(self.model.estimated_params_bounds.len());
        self.collect_estimated_params(
            body_i,
            body_end_i,
            opener_span.end,
            EstimatedParamsTarget::Bounds,
        );
    }

    fn parse_estimated_params_remove_block(&mut self) {
        let opener_i = self.i;
        let start = self.bump().span.start;
        let mut bad_opener = false;
        if !self.at(TokenKind::Semi) {
            bad_opener = true;
            let token = if self.at(TokenKind::LParen) {
                "'('"
            } else {
                "IDENTIFIER"
            };
            self.record_shape_refusal(ShapeRefuse::official(
                self.tokens[self.i].span,
                "estimated_params_remove",
                format!("syntax error, unexpected {token}, expecting ';'"),
            ));
            while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
                self.bump();
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let opener_span = Span { start, end };
        self.retain_estimated_block(opener_i, EstimatedParamsTarget::Remove);
        let body_i = self.i;
        // A reserved opener spelling such as `model` can be a legal parameter
        // name in this body. Only `end;` closes the removal list.
        let body_end_i = self.consume_estimated_remove_until_end();
        self.record_missing_end_if_unclosed(
            "estimated_params_remove",
            opener_span,
            body_i,
            body_end_i,
        );
        if body_i == body_end_i && !bad_opener {
            self.record_shape_refusal(
                ShapeRefuse::new(
                    self.tokens[body_end_i].span,
                    "estimated_params_remove",
                    "at least one removal row",
                )
                .with_parse_order(self.token_origins.order(body_end_i)),
            );
        }
        self.model.estimated_params_remove_span = Some(Span {
            start: opener_span.start,
            end: self.current_start(),
        });
        self.model
            .estimated_params_remove_block_starts
            .push(self.model.estimated_params_remove.len());
        self.collect_estimated_params(
            body_i,
            body_end_i,
            opener_span.end,
            EstimatedParamsTarget::Remove,
        );
    }

    fn consume_estimated_remove_until_end(&mut self) -> usize {
        let mut row_head = true;
        loop {
            if row_head && self.discard_refused_block_row(false, None) {
                row_head = false;
                continue;
            }
            if self.at(TokenKind::Eof) {
                return self.i;
            }
            if self.at_ident("end") {
                let at = self.i;
                self.bump();
                self.advance_initial_source_cursor();
                self.finish_block_separator();
                return at;
            }
            row_head = self.bump().kind == TokenKind::Semi;
        }
    }

    fn parse_observation_trends_block(&mut self) {
        let opener_span = self.bump_plain_opener();
        let start = opener_span.start;
        let body_i = self.i;
        let body_end_i = self.consume_until_end();
        self.record_missing_end_if_unclosed("observation_trends", opener_span, body_i, body_end_i);
        let end = self.current_start();
        self.model.observation_trends_span = Some(Span { start, end });
        self.collect_observation_trends(body_i, body_end_i);
    }

    fn at_policy_command(&self) -> Option<PolicyCommand> {
        if self.at_ident_ci("ramsey_model") {
            Some(PolicyCommand::RamseyModel)
        } else if self.at_ident_ci("ramsey_policy") {
            Some(PolicyCommand::RamseyPolicy)
        } else if self.at_ident_ci("discretionary_policy") {
            Some(PolicyCommand::DiscretionaryPolicy)
        } else if self.at_ident_ci("osr") {
            Some(PolicyCommand::Osr)
        } else {
            None
        }
    }

    fn parse_policy_command(&mut self, command: PolicyCommand) {
        let opener_token = self.i;
        let tok = self.bump();
        let first_instrument = self.model.instrument_uses.len();
        self.model.policy_commands.push(command);
        if self.model.policy_command_span.is_none() {
            self.model.policy_command_span = Some(tok.span);
        }
        if command == PolicyCommand::RamseyPolicy && self.model.ramsey_policy_span.is_none() {
            self.model.ramsey_policy_span = Some(tok.span);
        }
        if command == PolicyCommand::DiscretionaryPolicy
            && self.model.discretionary_policy_span.is_none()
        {
            self.model.discretionary_policy_span = Some(tok.span);
        }
        let option_from = self.i;
        let (saw_instruments, planner_discount, owned_option_words, option_tokens) =
            if self.at(TokenKind::LParen) {
                let (saw, discount, words) = self.parse_policy_options(command, tok.span);
                (saw, discount, words, Some(option_from..self.i))
            } else {
                (false, None, Vec::new(), None)
            };
        let discount_name = self.intern.intern("optimal_policy_discount_factor");
        let discount_symbol_existed = self.is_known_symbol(discount_name);
        if self.policy_symbol_kind(discount_name) == Some("parameters")
            && !self.is_known_symbol(discount_name)
        {
            self.generated_policy_discount = Some(discount_name);
            self.record_symbol_declaration(
                discount_name,
                tok.span,
                crate::engine::language::model::SymbolKind::Parameters,
            );
            self.retain_last_symbol_occurrence(opener_token);
            self.symbol_roles
                .insert(discount_name, EstimatedNameRole::Parameter);
        }
        // Option expressions may introduce mod-file locals before official validation.
        for i in first_instrument..self.model.instrument_uses.len() {
            let name = self.model.instrument_uses[i].name;
            self.model.instrument_uses[i].kind = self.policy_symbol_kind(name);
        }
        let discount_parameter_valid = if command == PolicyCommand::DiscretionaryPolicy {
            let name = self.intern.intern("optimal_policy_discount_factor");
            self.policy_symbol_kind(name) == Some("parameters")
        } else {
            true
        };
        if command == PolicyCommand::DiscretionaryPolicy {
            self.model.discretionary_has_instruments_option |= saw_instruments;
        }
        if matches!(
            command,
            PolicyCommand::RamseyPolicy | PolicyCommand::DiscretionaryPolicy | PolicyCommand::Osr
        ) {
            self.collect_trailing_symbols(command.as_str());
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        self.model
            .policy_command_statements
            .push(PolicyCommandStatement {
                parse_order: opener_token,
                option_tokens,
                owned_option_words,
                command,
                discount_parameter_valid,
                discount_symbol_existed,
                span: Span {
                    start: tok.span.start,
                    end,
                },
                planner_discount: if matches!(
                    command,
                    PolicyCommand::RamseyModel | PolicyCommand::RamseyPolicy
                ) {
                    planner_discount
                } else {
                    None
                },
            });
    }

    fn parse_policy_options(
        &mut self,
        command: PolicyCommand,
        command_span: Span,
    ) -> (bool, Option<Span>, Vec<std::ops::Range<usize>>) {
        let from = self.i;
        self.bump();
        let mut saw_instruments = false;
        let mut planner_discount = None;
        let mut owned_option_words = Vec::new();
        while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) && !self.at(TokenKind::Semi) {
            if self.at_ident_ci("instruments") && self.peek_kind(1) == Some(TokenKind::Eq) {
                owned_option_words.push(self.i..self.i + 1);
                if command == PolicyCommand::DiscretionaryPolicy
                    && !self.model.discretionary_has_instruments_option
                    && !self
                        .model
                        .setting_receipts
                        .contains_key("discretionary_has_instruments_option")
                {
                    self.record_setting_receipt(
                        "discretionary_has_instruments_option",
                        self.i..self.i + 1,
                        None,
                    );
                }
                saw_instruments = true;
                self.bump();
                self.bump();
                self.collect_instruments(command, command_span);
            } else if self.at_ident_ci("planner_discount")
                && self.peek_kind(1) == Some(TokenKind::Eq)
            {
                let option_i = self.i;
                let opt_span = self.tokens[self.i].span;
                self.bump();
                self.bump();
                if planner_discount.is_none() {
                    planner_discount = Some(opt_span);
                    owned_option_words.push(option_i..option_i + 1);
                }
                let expr = self.parse_expr();
                if let Some(id) = expr {
                    if self.model.planner_discount_expr.is_none() {
                        self.model.planner_discount_expr = Some(id);
                        self.record_setting_receipt(
                            "planner_discount_expression",
                            option_i..self.i,
                            None,
                        );
                    }
                    if self.model.planner_discount.is_none() {
                        self.fold_known_params();
                        if let Some(v) = self.fold_expr(id).filter(|v| v.is_finite()) {
                            self.model.planner_discount = Some(v);
                            self.record_setting_receipt(
                                "planner_discount_value",
                                option_i..self.i,
                                None,
                            );
                        }
                    }
                }
            } else if self.at(TokenKind::LParen) {
                let nested = self.i;
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                self.record_deprecated_options_in_range(nested, self.i);
            } else {
                if self.at(TokenKind::Ident) {
                    let tok = self.tokens[self.i].clone();
                    let lex = self.lexeme(&tok).to_string();
                    if command != PolicyCommand::RamseyModel
                        && lex.eq_ignore_ascii_case("partial_information")
                    {
                        if !self.model.partial_information {
                            self.record_setting_receipt(
                                "partial_information",
                                self.i..self.i + 1,
                                None,
                            );
                        }
                        self.model.partial_information = true;
                    }
                    self.record_deprecated_option_ident(&lex, tok.span);
                }
                self.bump();
            }
        }
        self.eat(TokenKind::RParen);
        self.record_policy_option_flags(command, from, self.i);
        for name in [
            "planner_discount_expression",
            "planner_discount_value",
            "partial_information",
        ] {
            if let Some(receipt) = self.model.setting_receipts.get_mut(name)
                && from <= receipt.tokens.start
                && receipt.tokens.end < self.i
            {
                receipt.option_list = Some(from..self.i);
            }
        }
        self.record_option_twice(from, self.i);
        self.record_pinned_option_membership(command.as_str(), from, self.i);
        self.record_option_commas(command.as_str(), from, self.i);
        (saw_instruments, planner_discount, owned_option_words)
    }

    fn collect_instruments(&mut self, command: PolicyCommand, command_span: Span) {
        if self.at(TokenKind::LParen) {
            self.bump();
            while !self.at(TokenKind::Eof) && !self.at(TokenKind::RParen) {
                if self.at(TokenKind::Ident) {
                    self.push_instrument(command, command_span);
                } else {
                    self.bump();
                }
            }
            self.eat(TokenKind::RParen);
            return;
        }
        while !self.at(TokenKind::Eof)
            && !self.at(TokenKind::Comma)
            && !self.at(TokenKind::RParen)
            && !self.at(TokenKind::Semi)
        {
            if self.at(TokenKind::Ident) {
                self.push_instrument(command, command_span);
            } else {
                self.bump();
            }
        }
    }

    /// Type visible to a policy command, including its implicit discount parameter.
    fn policy_symbol_kind(&self, id: Name) -> Option<&'static str> {
        let kind = self.model.final_symbol_kind(id).or_else(|| {
            let model_local = self.model.equations.iter()
                .chain(self.model.heterogeneous_models.iter().flat_map(|block| &block.equations))
                .any(|eq| {
                eq.is_local && eq.lhs_expr.is_some_and(|expr| {
                    matches!(self.model.exprs.get(expr).kind, ExprKind::Ident { name, .. } if name == id)
                })
            });
            if model_local || self.model.mod_file_locals.contains(&id)
                || !matches!(self.removal_role(id), EstimatedNameRole::Unknown) {
                Some("other")
            } else if self.intern.get(id) == "optimal_policy_discount_factor" {
                // The official command creates this parameter before validating instruments.
                Some("parameters")
            } else {
                None
            }
        });
        let heterogeneous = self
            .model
            .endogenous
            .iter()
            .chain(self.model.exogenous.iter())
            .chain(self.model.parameters.iter())
            .any(|decl| decl.name == id && self.model.final_heterogeneity(decl).is_some());
        if heterogeneous {
            kind.map(|_| "heterogeneous")
        } else {
            kind
        }
    }

    fn push_instrument(&mut self, command: PolicyCommand, command_span: Span) {
        let parse_order = self.i;
        let tok = self.bump();
        let name = self.lexeme(&tok).to_string();
        let id = self.intern.intern(&name);
        if !self.model.instruments.contains(&id) {
            self.model.instruments.push(id);
        }
        if matches!(
            command,
            PolicyCommand::RamseyModel
                | PolicyCommand::RamseyPolicy
                | PolicyCommand::DiscretionaryPolicy
        ) {
            let kind = self.policy_symbol_kind(id);
            self.model.instrument_uses.push(PolicyInstrumentUse {
                parse_order,
                name: id,
                span: tok.span,
                command_span,
                kind,
                command_index: self.model.policy_command_statements.len(),
            });
        }
    }

    fn parse_planner_objective(&mut self) -> bool {
        let start = self.current_start();
        self.bump();
        let expr_i = self.i;
        let Some(expr) = self.check_row_power(Self::parse_expr) else {
            self.eat(TokenKind::Semi);
            return false;
        };
        let expr_end_i = self.i;
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.tokens[self.i].span.end
        } else {
            self.current_start()
        };
        self.eat(TokenKind::Semi);
        let span = Span { start, end };
        self.model.planner_objective_spans.push(span);
        if self.model.planner_objective_span.is_none() {
            self.model.planner_objective_span = Some(span);
        }
        if self.model.planner_objective_expr.is_none() {
            self.model.planner_objective_expr = expr;
            if expr.is_some() {
                self.model.planner_objective_tokens = Some(expr_i..expr_end_i);
            }
        }
        true
    }

    fn parse_osr_params(&mut self) {
        self.symbol_list_id += 1;
        let list_id = self.symbol_list_id;
        let start = self.current_start();
        self.bump();
        self.model.osr_params_statement_count += 1;
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Ident) {
                let parse_order = self.i;
                let tok = self.tokens[self.i].clone();
                let lex = self.lexeme(&tok).to_string();
                let span = tok.span;
                self.bump();
                let id = self.intern.intern(&lex);
                self.model.osr_params.push(id);
                self.model.command_symbols.push(CommandSymbol {
                    command: "osr_params".to_string(),
                    name: id,
                    span,
                    parse_order,
                    list_id,
                });
            } else {
                self.bump();
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.tokens[self.i].span.end
        } else {
            self.current_start()
        };
        self.eat(TokenKind::Semi);
        if self.model.osr_params_span.is_none() {
            self.model.osr_params_span = Some(Span { start, end });
        } else if self.model.osr_params_second_span.is_none() {
            self.model.osr_params_second_span = Some(Span { start, end });
        }
    }

    // Top-level assignments are append-only. An assignment reads exactly
    // the prefix before it, including a previous value of its own target.
    fn fold_known_params(&mut self) {
        self.model.parameter_input_count = self.model.param_assignments.len();
        for a in &self.model.param_assignments[self.folded_assignments..] {
            if self.folded_assignments.is_multiple_of(256) && self.cancelled() {
                return;
            }
            #[cfg(test)]
            PARAMETER_FOLDS.set(PARAMETER_FOLDS.get() + 1);
            let value = a
                .expr
                .and_then(|id| self.fold_expr(id))
                .filter(|v| v.is_finite());
            match value {
                Some(v) => {
                    self.known_params.insert(a.name, v);
                }
                None => {
                    self.known_params.remove(&a.name);
                }
            }
            self.folded_assignments += 1;
        }
    }

    fn fold_expr(&self, id: ExprId) -> Option<f64> {
        if let Some(v) = self.model.exprs.get(id).interned {
            return Some(v);
        }
        match &self.model.exprs.get(id).kind {
            ExprKind::Number => {
                let span = self.model.exprs.get(id).span;
                let raw = self.src.get(span.start as usize..span.end as usize)?;
                crate::engine::language::lexer::parse_numeric_literal(raw)
            }
            ExprKind::Ident { name, timing, .. } => {
                if *timing != 0 {
                    return None;
                }
                self.known_params.get(name).copied()
            }
            ExprKind::Unary { op, arg } => {
                let v = self.fold_expr(*arg)?;
                Some(match op {
                    UnOp::Pos => v,
                    UnOp::Neg => -v,
                })
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let l = self.fold_expr(*lhs)?;
                let r = self.fold_expr(*rhs)?;
                match op {
                    BinOp::Add => Some(l + r),
                    BinOp::Sub => Some(l - r),
                    BinOp::Mul => Some(l * r),
                    BinOp::Div => Some(l / r),
                    BinOp::Pow => Some(l.powf(r)),
                    BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge | BinOp::EqEq | BinOp::Ne => None,
                }
            }
            ExprKind::Call { .. }
            | ExprKind::String
            | ExprKind::Error
            | ExprKind::SteadyState { .. }
            | ExprKind::Expectation { .. }
            | ExprKind::PathNamespace { .. } => None,
        }
    }

    fn retain_estimated_block(&mut self, opener_i: usize, target: EstimatedParamsTarget) {
        use crate::engine::language::model::{EstimatedParamBlock, EstimatedParamBlockKind};
        let options = top_options(&self.tokens, self.src, opener_i + 1, self.i);
        let flag = |name: &str| {
            options
                .iter()
                .any(|option| option.ident.eq_ignore_ascii_case(name) && !option.eq)
        };
        self.model.estimated_param_blocks.push(EstimatedParamBlock {
            statement_id: self.model.statements.len(),
            kind: match target {
                EstimatedParamsTarget::Params => EstimatedParamBlockKind::Parameters,
                EstimatedParamsTarget::Init => EstimatedParamBlockKind::Initialization,
                EstimatedParamsTarget::Bounds => EstimatedParamBlockKind::Bounds,
                EstimatedParamsTarget::Remove => EstimatedParamBlockKind::Removal,
            },
            overwrite: flag("overwrite"),
            use_calibration: flag("use_calibration"),
        });
    }

    /// Retain the slots the existing reader passed over. This does not parse an
    /// expression or add any diagnostic input. Commas inside expression children
    /// are not positional separators. Unrecognized layouts retain their row
    /// tokens but do not receive guessed field names.
    fn retain_estimated_slots(
        &mut self,
        start_i: usize,
        end_i: usize,
        value_start: usize,
        target: EstimatedParamsTarget,
        parsed: &[(usize, usize, ExprId)],
    ) -> crate::engine::language::model::EstimatedParamRetention {
        use crate::engine::language::model::{EstimatedParamRetention, EstimatedParamSlot};
        let mut ranges = Vec::new();
        let mut complete = value_start == end_i;
        if value_start < end_i && self.tokens[value_start].kind == TokenKind::Comma {
            let value_from = value_start + 1;
            let mut from = value_from;
            let mut depth = 0_i32;
            for at in value_from..end_i {
                match self.tokens[at].kind {
                    TokenKind::LParen | TokenKind::LBrack => depth += 1,
                    TokenKind::RParen | TokenKind::RBrack => depth -= 1,
                    TokenKind::Comma if depth == 0 => {
                        ranges.push(from..at);
                        from = at + 1;
                    }
                    _ => {}
                }
            }
            ranges.push(from..end_i);
            complete = depth == 0;
        }
        let shape = ranges.iter().position(|range| {
            range.len() == 1
                && self.tokens[range.start].kind == TokenKind::Ident
                && PRIOR_SHAPES.iter().any(|shape| {
                    self.tokens[range.start]
                        .text(self.src)
                        .eq_ignore_ascii_case(shape)
                })
        });
        let mut slots = [None; 8];
        let mapping: Vec<(usize, usize)> = match (target, shape) {
            (EstimatedParamsTarget::Params, Some(at))
                if matches!(at, 0 | 1 | 3)
                    && (2..=5).contains(&(ranges.len() - at - 1))
                    && (ranges.len() - at - 1 != 5 || !ranges.last().unwrap().is_empty()) =>
            {
                (0..at)
                    .map(|position| (position, position))
                    .chain(
                        (at + 1..ranges.len())
                            .enumerate()
                            .map(|(position, range)| (position + 3, range)),
                    )
                    .collect()
            }
            (EstimatedParamsTarget::Params, None)
                if matches!(ranges.len(), 0 | 3)
                    || (ranges.len() == 1 && !ranges[0].is_empty()) =>
            {
                (0..ranges.len())
                    .map(|position| (position, position))
                    .collect()
            }
            (EstimatedParamsTarget::Init, None) if ranges.len() == 1 && !ranges[0].is_empty() => {
                vec![(0, 0)]
            }
            (EstimatedParamsTarget::Bounds, None)
                if ranges.len() == 2 && ranges.iter().all(|range| !range.is_empty()) =>
            {
                vec![(1, 0), (2, 1)]
            }
            (EstimatedParamsTarget::Remove, None) if ranges.is_empty() => Vec::new(),
            _ => {
                complete = false;
                Vec::new()
            }
        };
        let distribution = shape.map(|at| {
            self.intern.intern(
                &self.tokens[ranges[at].start]
                    .text(self.src)
                    .to_ascii_lowercase(),
            )
        });
        complete &= self.tokens[start_i].kind == TokenKind::Ident;
        if complete {
            for (slot, at) in mapping {
                let range = &ranges[at];
                let expr = parsed.iter().find_map(|&(from, to, id)| {
                    (range.start == from && range.end == to && from < to).then_some(id)
                });
                // These ranges index the retained parser token stream, after
                // active string and native-region token repairs. Original
                // lexer origins have a different index unit.
                let token_start = range.start;
                let token_end = range.end;
                slots[slot] = Some(EstimatedParamSlot {
                    token_start,
                    token_end,
                    expr,
                    known_value: expr
                        .and_then(|id| self.fold_expr(id))
                        .filter(|value| value.is_finite()),
                });
            }
        }
        EstimatedParamRetention {
            statement_id: self.model.statements.len(),
            parse_order: end_i,
            token_start: start_i,
            token_end: end_i + 1,
            distribution,
            slots,
            positions_complete: complete,
        }
    }

    fn collect_estimated_params(
        &mut self,
        start_i: usize,
        end_i: usize,
        body_start: u32,
        target: EstimatedParamsTarget,
    ) {
        let mut i = start_i;
        let mut entry_start = body_start;
        while i < end_i {
            if self.tokens[i].kind == TokenKind::Semi {
                if matches!(target, EstimatedParamsTarget::Remove) {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            self.tokens[i].span,
                            "estimated_params_remove",
                            "syntax error, unexpected ';'",
                        )
                        .with_parse_order(self.token_origins.order(i)),
                    );
                }
                entry_start = self.tokens[i].span.end;
                i += 1;
                continue;
            }
            let stmt_start = i;
            while i < end_i && self.tokens[i].kind != TokenKind::Semi {
                i += 1;
            }
            let has_semi = i < end_i && self.tokens[i].kind == TokenKind::Semi;
            if !has_semi {
                if matches!(target, EstimatedParamsTarget::Remove) {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            self.tokens[end_i].span,
                            "estimated_params_remove",
                            "syntax error, unexpected END, expecting ';'",
                        )
                        .with_parse_order(self.token_origins.order(end_i)),
                    );
                }
                break;
            }
            let entry_end = self.tokens[i].span.end;
            if matches!(target, EstimatedParamsTarget::Remove)
                && !self.estimated_remove_row_spelled(stmt_start, i)
            {
                self.record_shape_refusal(
                    ShapeRefuse::new(
                        self.tokens[stmt_start].span,
                        "estimated_params_remove",
                        "a parameter, stderr, skew, or corr row",
                    )
                    .with_parse_order(self.token_origins.order(stmt_start)),
                );
                entry_start = entry_end;
                i += 1;
                continue;
            }
            if let Some(mut entry) = self.parse_estimated_param_entry(stmt_start, i, target) {
                self.model.format_rows.push(stmt_start..i + 1);
                entry.span = Span {
                    start: entry_start,
                    end: entry_end,
                };
                if matches!(target, EstimatedParamsTarget::Remove) {
                    entry.name_role_at_remove = self.removal_role(entry.name);
                    entry.corr_role_at_remove = entry
                        .corr_with
                        .map(|name| self.removal_role(name))
                        .unwrap_or(EstimatedNameRole::Unknown);
                }
                match target {
                    EstimatedParamsTarget::Params => self.model.estimated_params.push(entry),
                    EstimatedParamsTarget::Init => self.model.estimated_params_init.push(entry),
                    EstimatedParamsTarget::Bounds => self.model.estimated_params_bounds.push(entry),
                    EstimatedParamsTarget::Remove => self.model.estimated_params_remove.push(entry),
                }
            }
            entry_start = entry_end;
            i += 1;
        }
    }

    fn parse_estimated_param_entry(
        &mut self,
        start_i: usize,
        end_i: usize,
        target: EstimatedParamsTarget,
    ) -> Option<EstimatedParam> {
        let mut i = start_i;
        while i < end_i && self.tokens[i].kind == TokenKind::Comma {
            i += 1;
        }
        if i >= end_i || self.tokens[i].kind != TokenKind::Ident {
            return None;
        }
        let first = self.tokens[i].text(self.src).to_string();
        let first_span = self.tokens[i].span;
        i += 1;
        let (kind, name, corr_with, name_span, corr_with_span) =
            if first.eq_ignore_ascii_case("stderr") {
                let (name, next) = next_ident(&self.tokens, self.src, i, end_i)?;
                let name_span = self.tokens[next - 1].span;
                i = next;
                (EstimatedParamKind::Stderr, name, None, name_span, None)
            } else if first.eq_ignore_ascii_case("skew") {
                let (name, next) = next_ident(&self.tokens, self.src, i, end_i)?;
                let name_span = self.tokens[next - 1].span;
                i = next;
                (EstimatedParamKind::Skew, name, None, name_span, None)
            } else if first.eq_ignore_ascii_case("corr") {
                let (name, next) = next_ident(&self.tokens, self.src, i, end_i)?;
                let name_span = self.tokens[next - 1].span;
                i = next;
                while i < end_i && self.tokens[i].kind == TokenKind::Comma {
                    i += 1;
                }
                let (other, next) = next_ident(&self.tokens, self.src, i, end_i)?;
                let other_span = self.tokens[next - 1].span;
                i = next;
                (
                    EstimatedParamKind::Corr,
                    name,
                    Some(other),
                    name_span,
                    Some(other_span),
                )
            } else {
                (EstimatedParamKind::Param, first, None, first_span, None)
            };
        let name = self.intern.intern(&name);
        let corr_with = corr_with.map(|n| self.intern.intern(&n));

        let saved = self.i;
        self.i = i;
        let value_start = i;
        let mut parsed_slots = Vec::new();
        let mut value_exprs = Vec::new();
        loop {
            while self.i < end_i && self.at(TokenKind::Comma) {
                self.bump();
            }
            if self.i >= end_i || self.at(TokenKind::Semi) {
                break;
            }
            if self.at(TokenKind::Ident) {
                let ident = self.lexeme(&self.tokens[self.i]).to_string();
                if PRIOR_SHAPES.iter().any(|s| ident.eq_ignore_ascii_case(s)) {
                    break;
                }
            }
            let expr_start = self.i;
            match self.parse_expr() {
                Some(id) => {
                    parsed_slots.push((expr_start, self.i, id));
                    value_exprs.push(id);
                }
                None => break,
            }
        }
        let mut prior_beta = false;
        let mut mean_expr = None;
        let mut std_expr = None;
        if self.i < end_i && self.at(TokenKind::Ident) {
            let ident = self.lexeme(&self.tokens[self.i]).to_string();
            if PRIOR_SHAPES.iter().any(|s| ident.eq_ignore_ascii_case(s)) {
                prior_beta = ident.eq_ignore_ascii_case("beta_pdf");
                self.bump();
                while self.i < end_i && self.at(TokenKind::Comma) {
                    self.bump();
                }
                let expr_start = self.i;
                mean_expr = self.parse_expr();
                if let Some(id) = mean_expr {
                    parsed_slots.push((expr_start, self.i, id));
                }
                while self.i < end_i && self.at(TokenKind::Comma) {
                    self.bump();
                }
                let expr_start = self.i;
                std_expr = self.parse_expr();
                if let Some(id) = std_expr {
                    parsed_slots.push((expr_start, self.i, id));
                }
            }
        }
        self.i = saved;

        self.fold_known_params();
        let init_expr = value_exprs.first().copied();
        let lower_expr = value_exprs.get(1).copied();
        let upper_expr = value_exprs.get(2).copied();
        let retained =
            self.retain_estimated_slots(start_i, end_i, value_start, target, &parsed_slots);
        let fold = |id: Option<ExprId>| id.and_then(|e| self.fold_expr(e));
        Some(EstimatedParam {
            symbol_type_context: self.model.symbol_context(),
            name,
            name_span,
            name_role_at_remove: EstimatedNameRole::Unknown,
            kind,
            corr_with,
            corr_with_span,
            corr_role_at_remove: EstimatedNameRole::Unknown,
            init: fold(init_expr),
            lower: fold(lower_expr),
            upper: fold(upper_expr),
            init_expr,
            lower_expr,
            upper_expr,
            mean_expr,
            std_expr,
            prior_beta,
            retained,
            span: Span { start: 0, end: 0 },
        })
    }

    fn collect_observation_trends(&mut self, start_i: usize, end_i: usize) {
        let saved = self.i;
        self.i = start_i;
        let mut seen = std::collections::HashSet::new();
        if start_i == end_i {
            self.record_syntax_at(self.i, Some("a trend row"));
        }
        while self.i < end_i {
            let row_i = self.i;
            let issues_before = self.model.parse_issues.len();
            let syntax_before = self.model.mom_syntax.len();
            let uses_before = self.model.outside_expression_uses.len();
            let name = self.read_symbol();
            if !self.at(TokenKind::LParen) {
                self.record_syntax_at(self.i, Some("'('"));
            }
            self.eat(TokenKind::LParen);
            let (text, span, expr) = self.read_expression_text();
            if expr.is_none_or(|id| self.pac_expr_has_error(id)) {
                self.record_syntax_at(self.i, Some("an expression"));
            }
            if !self.at(TokenKind::RParen) {
                self.record_syntax_at(self.i, Some("')'"));
            }
            self.eat(TokenKind::RParen);
            if !self.at(TokenKind::Semi) {
                self.record_syntax_at(self.i, Some("';'"));
            }
            let end = self.finish_row(end_i);
            if let Some((name, name_span)) = name
                && expr.is_some()
                && self.model.parse_issues.len() == issues_before
                && self.model.mom_syntax.len() == syntax_before
            {
                if seen.insert(name) {
                    self.model.observation_trends.push((name, name_span));
                } else {
                    self.model.observation_trends_dups.push((name, name_span));
                }
                self.model.observation_trend_rows.push(ObservationTrendRow {
                    name,
                    name_span,
                    expression: WrittenExpression {
                        symbol_type_context: self.model.symbol_context(),
                        text,
                        span,
                        expr,
                    },
                    span: Span {
                        start: name_span.start,
                        end,
                    },
                });
                self.retain_fact_receipt(
                    "observation_trends",
                    row_i,
                    std::iter::once(row_i..self.i).collect(),
                );
            } else {
                self.model.outside_expression_uses.truncate(uses_before);
            }
        }
        self.i = saved;
    }

    fn bump_plain_opener(&mut self) -> Span {
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            self.record_option_twice(from, self.i);
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        Span { start, end }
    }

    fn bump_estimated_params_init_opener(&mut self) -> Span {
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            self.record_option_twice(from, self.i);
            let opts = top_options(&self.tokens, self.src, from, self.i);
            for opt in opts {
                if opt.ident.eq_ignore_ascii_case("use_calibration")
                    && self.model.estimated_params_init_use_calibration.is_none()
                {
                    self.model.estimated_params_init_use_calibration = Some(opt.span);
                }
            }
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        Span { start, end }
    }

    fn bump_init_end_opener(&mut self, is_initval: bool) -> Span {
        let start = self.bump().span.start;
        if self.at(TokenKind::LParen) {
            let from = self.i;
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            if self.option_ident_in_range(from, self.i, "all_values_required") {
                if is_initval {
                    if !self.model.initval_all_values_required {
                        self.record_bare_setting(
                            "initval_all_values_required",
                            "all_values_required",
                            from,
                            self.i,
                        );
                    }
                    self.model.initval_all_values_required = true;
                } else {
                    if !self.model.endval_all_values_required {
                        self.record_bare_setting(
                            "endval_all_values_required",
                            "all_values_required",
                            from,
                            self.i,
                        );
                    }
                    self.model.endval_all_values_required = true;
                }
            }
            self.record_option_twice(from, self.i);
        }
        let end = if self.at(TokenKind::Semi) {
            self.bump().span.end
        } else {
            self.current_start()
        };
        let span = Span { start, end };
        if is_initval && self.model.endval_block.is_some() {
            self.model.initval_after_endval_span.get_or_insert(span);
        }
        span
    }

    fn collect_shock_vars(&mut self, start_i: usize, end_i: usize, regular: bool) {
        let mut i = start_i;
        while i < end_i {
            let failed_continuation = self
                .tokens
                .get(i + 3)
                .is_some_and(|t| t.kind == TokenKind::Semi);
            let unfinished_schedule = self.tokens[i].kind == TokenKind::Ident
                && self.tokens[i].text(self.src).eq_ignore_ascii_case("var")
                && self.shock_var_is_scheduled(i, end_i)
                && !self.scheduled_shock_has_value_row(i, end_i);
            if ((regular || failed_continuation) && self.incomplete_regular_shock_var(i, end_i))
                || unfinished_schedule
            {
                i += 3;
                continue;
            }
            let is_var_or_corr = self.tokens[i].kind == TokenKind::Ident && {
                let kw = self.tokens[i].text(self.src);
                kw.eq_ignore_ascii_case("var") || kw.eq_ignore_ascii_case("corr")
            };
            if is_var_or_corr {
                i += 1;
                while i < end_i {
                    let kind = self.tokens[i].kind;
                    if kind == TokenKind::Eq || kind == TokenKind::Semi {
                        break;
                    }
                    if kind == TokenKind::Ident {
                        let name = self.tokens[i].text(self.src).to_string();
                        if !name.eq_ignore_ascii_case("stderr") {
                            let id = self.intern.intern(&name);
                            if !self.model.shocks_vars.contains(&id) {
                                self.model.shocks_vars.push(id);
                            }
                        }
                    }
                    i += 1;
                }
                continue;
            }
            i += 1;
        }
    }

    fn collect_shock_stmts(&mut self, start_i: usize, end_i: usize) {
        let saved = self.i;
        let mut names_from = start_i;
        self.i = start_i;
        while self.i < end_i {
            if self.at(TokenKind::Semi) {
                self.bump();
                continue;
            }
            if self.at_ident_ci("var") {
                // `var x; periods ...; values ...;` is deterministic and must
                // never enter the stochastic variance checks.
                if self.incomplete_regular_shock_var(self.i, end_i) {
                    self.i += 3;
                } else if self.shock_var_is_scheduled(self.i, end_i) {
                    self.skip_scheduled_shock(end_i);
                } else {
                    let start = self.i;
                    if let Some(stmt) = self.parse_shock_var_stmt(end_i) {
                        self.model.shock_stmts.push(stmt);
                    } else {
                        // Exclude the complete rejected var / stderr pair from
                        // the name inventory. Other occurrences still count.
                        self.collect_shock_vars(names_from, start, true);
                        names_from = self.i;
                    }
                }
            } else if self.at_ident_ci("corr") {
                if let Some(stmt) = self.parse_shock_corr_stmt(end_i) {
                    self.model.shock_stmts.push(stmt);
                }
            } else if self.at_ident_ci("skew") {
                if let Some(stmt) = self.parse_shock_skew_stmt(end_i) {
                    self.model.shock_stmts.push(stmt);
                }
            } else {
                while self.i < end_i && !self.at(TokenKind::Semi) {
                    self.bump();
                }
                if self.at(TokenKind::Semi) {
                    self.bump();
                }
            }
        }
        self.collect_shock_vars(names_from, end_i, true);
        self.i = saved;
    }

    pub(super) fn parse_shock_var_stmt(&mut self, end_i: usize) -> Option<ShockStmt> {
        let row_i = self.i;
        let parse_order = self.token_origins.order(self.i);
        let start = self.current_start();
        self.bump();
        let mut names = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Eq) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                if !lex.eq_ignore_ascii_case("stderr") {
                    names.push(self.intern.intern(&lex));
                }
            } else {
                self.bump();
            }
        }
        let single = names.len() == 1 && self.i == row_i + 2;
        let covariance = names.len() == 2
            && self.i == row_i + 4
            && self.tokens[row_i + 2].kind == TokenKind::Comma;
        let has_eq = self.at(TokenKind::Eq);
        let (mut rhs_expr, rhs) = if has_eq {
            self.bump();
            self.parse_folded_rhs()
        } else {
            (None, None)
        };
        let simple_rhs_complete = self.at(TokenKind::Semi) && self.i < end_i && rhs_expr.is_some();
        let name_complete = !has_eq && single && self.at(TokenKind::Semi) && self.i < end_i;
        let mut end = self.finish_shock_stmt(end_i);
        let mut is_stderr = false;
        if rhs_expr.is_none() && names.len() == 1 && self.i < end_i && self.at_ident_ci("stderr") {
            let stderr_i = self.i;
            self.bump();
            // Stderr keeps the expression for analysis, never a folded RHS.
            rhs_expr = self.check_row_power(Self::parse_expr)?;
            if name_complete && self.at(TokenKind::Semi) && self.i < end_i && rhs_expr.is_some() {
                self.model
                    .format_rows
                    .extend([row_i..stderr_i, stderr_i..self.i + 1]);
            }
            end = self.finish_shock_stmt(end_i);
            is_stderr = true;
        } else if has_eq && (single || covariance) && simple_rhs_complete {
            self.model.format_rows.push(row_i..self.i);
        }
        if names.is_empty() {
            return None;
        }
        let kind = if is_stderr {
            ShockKind::Stderr(names[0])
        } else if names.len() == 1 {
            ShockKind::Var(names[0])
        } else {
            ShockKind::Cov(names)
        };
        self.retain_fact_receipt(
            "shock_instruction",
            row_i,
            std::iter::once(row_i..self.i).collect(),
        );
        Some(ShockStmt {
            symbol_type_context: self.model.symbol_context(),
            parse_order,
            kind,
            rhs,
            rhs_expr,
            span: Span { start, end },
        })
    }

    pub(super) fn parse_shock_corr_stmt(&mut self, end_i: usize) -> Option<ShockStmt> {
        let row_i = self.i;
        let parse_order = self.token_origins.order(self.i);
        let start = self.current_start();
        self.bump();
        let mut names = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Eq) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                names.push(self.intern.intern(&lex));
            } else {
                self.bump();
            }
        }
        let pair = names.len() == 2
            && self.i == row_i + 4
            && self.tokens[row_i + 2].kind == TokenKind::Comma;
        let has_eq = self.at(TokenKind::Eq);
        let (rhs_expr, rhs) = if has_eq {
            self.bump();
            self.parse_folded_rhs()
        } else {
            (None, None)
        };
        if has_eq && pair && self.at(TokenKind::Semi) && self.i < end_i && rhs_expr.is_some() {
            self.model.format_rows.push(row_i..self.i + 1);
        }
        let end = self.finish_shock_stmt(end_i);
        if names.len() < 2 || !has_eq {
            return None;
        }
        self.retain_fact_receipt(
            "shock_instruction",
            row_i,
            std::iter::once(row_i..self.i).collect(),
        );
        Some(ShockStmt {
            symbol_type_context: self.model.symbol_context(),
            parse_order,
            kind: ShockKind::Corr {
                a: names[0],
                b: names[1],
            },
            rhs,
            rhs_expr,
            span: Span { start, end },
        })
    }

    pub(super) fn parse_shock_skew_stmt(&mut self, end_i: usize) -> Option<ShockStmt> {
        let row_i = self.i;
        let parse_order = self.token_origins.order(self.i);
        let start = self.current_start();
        self.bump();
        let mut names = Vec::new();
        while self.i < end_i && !self.at(TokenKind::Eq) && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let lex = self.lexeme(&tok).to_string();
                names.push(self.intern.intern(&lex));
            } else {
                self.bump();
            }
        }
        let has_eq = self.at(TokenKind::Eq);
        let (rhs_expr, rhs) = if has_eq {
            self.bump();
            self.parse_folded_rhs()
        } else {
            (None, None)
        };
        let end = self.finish_shock_stmt(end_i);
        if names.is_empty() || !has_eq {
            return None;
        }
        self.retain_fact_receipt(
            "shock_instruction",
            row_i,
            std::iter::once(row_i..self.i).collect(),
        );
        Some(ShockStmt {
            symbol_type_context: self.model.symbol_context(),
            parse_order,
            kind: ShockKind::Skew(names),
            rhs,
            rhs_expr,
            span: Span { start, end },
        })
    }

    fn parse_folded_rhs(&mut self) -> (Option<ExprId>, Option<f64>) {
        let Some(id) = self.parse_expr() else {
            return (None, None);
        };
        self.fold_known_params();
        let folded = self.fold_expr(id).filter(|v| v.is_finite());
        (Some(id), folded)
    }

    fn finish_shock_stmt(&mut self, end_i: usize) -> u32 {
        while self.i < end_i && !self.at(TokenKind::Semi) {
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            self.bump();
        }
        let end = if self.at(TokenKind::Semi) {
            self.tokens[self.i].span.end
        } else {
            self.current_start()
        };
        if self.at(TokenKind::Semi) {
            self.bump();
        }
        end
    }

    fn skip_block(&mut self) {
        let opener = self.lexeme(&self.tokens[self.i]).to_ascii_lowercase();
        if opener == "verbatim" {
            self.skip_verbatim_block();
            return;
        }
        self.bump();
        if self.at(TokenKind::LParen) {
            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
        }
        self.eat(TokenKind::Semi);
        self.consume_until_end();
    }

    /// VERBATIM_BLOCK reads emitted bytes, not Dynare tokens. A bare END and
    /// Dynare-looking text remain raw until `end[[:space:]]*;` or accepted EOF.
    fn skip_verbatim_block(&mut self) {
        let from = self.i;
        let head = self.tokens[from].clone();
        let emitted = head.emitted.clone();
        let source = emitted
            .as_ref()
            .map_or(self.src, |t| t.source.text.as_str());
        self.bump();
        self.eat(TokenKind::Semi);
        let body = &self.tokens[self.i - 1];
        let start = body.emitted.as_ref().map_or(body.span.end, |t| t.span.end) as usize;
        let (end, close) = crate::engine::language::native_line::verbatim_bounds(source, start);
        if let Some(close) = close.filter(|&close| start < close) {
            self.model.native_tint_spans.push(Span::new(start, close));
        }
        while !self.at(TokenKind::Eof)
            && (self.tokens[self.i]
                .emitted
                .as_ref()
                .map_or(self.tokens[self.i].span.start, |t| t.span.start) as usize)
                < end
        {
            self.i += 1;
        }
        if let Some(last) = self.i.checked_sub(1).and_then(|i| self.tokens.get_mut(i)) {
            let span = last.emitted.as_ref().map_or(last.span, |t| t.span);
            if span.end as usize > end {
                last.lexeme = Some(source[span.start as usize..end].to_string());
                if let Some(token) = &mut last.emitted {
                    token.span.end = end as u32;
                    last.span.end = token.source.written_end(end).max(last.span.start);
                } else {
                    last.span.end = end as u32;
                }
            }
        }
        // Quotes and comments in the raw body can hide the terminator from the
        // ordinary lexer. Resume at that byte and stop at the first agreement.
        if end < source.len() {
            if emitted.is_none() && self.raw_comment_checkpoints.is_none() {
                self.raw_comment_checkpoints =
                    Some(crate::engine::language::lexer::comment_checkpoints(source));
            }
            let at = self.i;
            let mut after = at;
            let mut replacement = Vec::new();
            let checkpoints = emitted
                .as_ref()
                .map(|token| token.source.comment_checkpoints())
                .or(self.raw_comment_checkpoints.as_deref());
            for mut token in crate::engine::language::lexer::tokenize_from(source, end, checkpoints)
            {
                while after < self.tokens.len() {
                    let old = &self.tokens[after];
                    let span = old.emitted.as_ref().map_or(old.span, |t| t.span);
                    if span.start >= token.span.start || old.kind == TokenKind::Eof {
                        break;
                    }
                    after += 1;
                }
                if let Some(old) = self.tokens.get(after) {
                    let span = old.emitted.as_ref().map_or(old.span, |t| t.span);
                    if old.kind == token.kind && span == token.span {
                        break;
                    }
                }
                if token.kind == TokenKind::Eof {
                    break;
                }
                let span = token.span;
                token.lexeme = Some(source[span.start as usize..span.end as usize].to_string());
                if let Some(origin) = &emitted {
                    token.emitted = Some(crate::engine::language::native_line::EmittedToken {
                        source: origin.source.clone(),
                        span,
                    });
                    let start = origin.source.written_start(span.start as usize);
                    token.span = Span {
                        start,
                        end: origin.source.written_end(span.end as usize).max(start),
                    };
                }
                replacement.push(token);
            }
            let origin = self.token_origins.order(at.saturating_sub(1))
                ..self
                    .token_origins
                    .range(after.min(self.token_origins.len() - 1))
                    .end;
            let origins = (0..replacement.len()).map(|_| origin.clone());
            self.tokens.splice(at..after, replacement);
            self.token_origins.splice(at..after, origins);
        }
        self.verbatim_ranges.push(from..self.i);
        self.initial_source_cursor = end;
    }

    /// Dynare `NATIVE` is an unknown name, a mod-file local, or an external
    /// function. A `#` local and `model_local_variable` stay Dynare expressions.
    fn assignment_head_is_native(&self, name: Name) -> bool {
        self.generated_policy_discount != Some(name) && !self.is_statement_head_symbol(name)
    }

    fn parse_top_assignment(&mut self, checked: Option<Name>) {
        let name =
            checked.unwrap_or_else(|| self.intern.intern(self.tokens[self.i].text(self.src)));
        self.in_native_assignment = checked.is_none() && self.assignment_head_is_native(name);
        let assignment = if self.in_native_assignment {
            self.parse_native_line_assignment()
        } else {
            self.parse_named_assignment(checked)
        };
        self.in_native_assignment = false;
        let Some(assignment) = assignment else {
            return;
        };
        if !assignment.native && self.removal_role(assignment.name) == EstimatedNameRole::Parameter
        {
            self.model.param_assignments.push(assignment);
        } else {
            self.model.helper_assignments.push(assignment);
        }
    }

    /// `end` inside a block is the closer. `end = 0;` is not a row. 7.1's
    /// sentence on the initval shape is `syntax error, unexpected IDENTIFIER,
    /// expecting ';'`. The span is the token after `end` (the `=`).
    fn refuse_end_word(&mut self, body_end_i: usize) -> bool {
        if !self.at_ident("end") {
            return false;
        }
        let span = self
            .tokens
            .get(self.i + 1)
            .map(|t| t.span)
            .unwrap_or(self.tokens[self.i].span);
        self.record_issue(ParseIssue {
            kind: ParseIssueKind::UnexpectedEndAssign,
            span,
        });
        while self.i < body_end_i && !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            self.bump();
        }
        self.eat(TokenKind::Semi);
        true
    }

    /// A true native assignment. The right-hand side is MATLAB text through
    /// the pinned `NATIVE` end, so it is not a Dynare expression.
    fn parse_native_line_assignment(&mut self) -> Option<Assignment> {
        if !self.looks_like_assignment_start() {
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        let target_token = self.i;
        let tok = self.bump();
        let name = self.lexeme(&tok).to_string();
        let emitted = tok.emitted.clone();
        let (native_src, start) = emitted
            .as_ref()
            .map_or((self.src, tok.span.start as usize), |token| {
                (token.source.text.as_str(), token.span.start as usize)
            });
        let region_end = crate::engine::language::native_line::native_region_end(native_src, start);
        self.model
            .native_tint_spans
            .push(Span::new(start, region_end));
        self.initial_source_cursor = region_end;
        let expr_i = self.i;
        while !self.at(TokenKind::Eof)
            && self.tokens[self.i]
                .emitted
                .as_ref()
                .map_or(self.tokens[self.i].span.start, |token| token.span.start)
                < region_end as u32
        {
            self.bump();
        }
        let expr_end_i = self.i;
        let eq_end = if expr_end_i > expr_i && self.tokens[expr_i].kind == TokenKind::Eq {
            self.tokens[expr_i]
                .emitted
                .as_ref()
                .map_or(self.tokens[expr_i].span.end, |token| token.span.end)
        } else {
            start as u32
        };
        // The native scanner stops at LF. Neither byte of the final CRLF is
        // part of the assignment's written range, including copied macro text.
        let written_end = if native_src
            .as_bytes()
            .get(region_end.saturating_sub(1)..=region_end)
            == Some(b"\r\n")
        {
            region_end - 1
        } else {
            region_end
        };
        let stmt_end = emitted.as_ref().map_or(written_end as u32, |token| {
            token.source.written_end(written_end).max(tok.span.end)
        });
        let expression = native_src
            .get(eq_end as usize..region_end)
            .unwrap_or("")
            .trim()
            .to_string();
        let id = self.intern.intern(&name);
        self.record_write(id, target_token);
        Some(Assignment {
            symbol_type_context: self.model.symbol_context(),
            name: id,
            expression,
            span: Span {
                start: tok.span.start,
                end: stmt_end,
            },
            expr: None,
            native: true,
            active_tokens: target_token..expr_end_i,
        })
    }

    fn parse_named_assignment(&mut self, checked: Option<Name>) -> Option<Assignment> {
        if checked.is_none() && self.refuse_active_row(self.in_dynare_block) {
            return None;
        }
        if !self.looks_like_assignment_start() {
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        let target_token = self.i;
        let target_span = self.bump_span();
        let rhs_start = self.tokens[self.i].span.end;
        self.eat(TokenKind::Eq);
        let expr_i = self.i;
        let power_refusals_before = self.ungrouped_power_refusals;
        let expr = self.parse_expr_with_nonassociative_power();
        if self.ungrouped_power_refusals != power_refusals_before {
            self.eat(TokenKind::Semi);
            return None;
        }
        let parsed_end_i = self.i;
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            // A declared assignment keeps a following `name =` in the same
            // statement so a missing `;` is visible. Native MATLAB text stays
            // a separate statement; 7.2 accepts `aaaa = 1` then `bbbb = 2`.
            // A name after `.` is a field (`xx.data(...)`), not a statement.
            let after_dot = self.i > 0 && self.tokens[self.i - 1].kind == TokenKind::Dot;
            if (self.in_native_assignment && self.looks_like_assignment_start())
                || (self.at_follower_keyword() && !after_dot)
                || self.at_block_stop()
            {
                break;
            }
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                continue;
            }
            self.bump();
        }
        let expr_end_i = self.i;
        if let Some(expr) = expr {
            let rhs_end = self.current_start();
            let written = self
                .src
                .get(rhs_start as usize..rhs_end as usize)
                .unwrap_or("");
            let mut depth = 0i32;
            let balanced = self.tokens[expr_i..expr_end_i].iter().all(|token| {
                match token.kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => depth -= 1,
                    _ => {}
                }
                depth >= 0
            }) && depth == 0;
            let last_ok = self
                .tokens
                .get(expr_end_i.saturating_sub(1))
                .is_some_and(|token| {
                    matches!(
                        token.kind,
                        TokenKind::Number
                            | TokenKind::Ident
                            | TokenKind::RParen
                            | TokenKind::String
                    )
                });
            let mut cursor = rhs_start;
            let mut gaps_ok = true;
            for token in &self.tokens[expr_i..expr_end_i] {
                if cursor < token.span.start {
                    gaps_ok &= arithmetic_gap(
                        self.src
                            .get(cursor as usize..token.span.start as usize)
                            .unwrap_or("?"),
                    );
                }
                cursor = cursor.max(token.span.end);
            }
            if cursor < rhs_end {
                gaps_ok &= arithmetic_gap(&self.src[cursor as usize..rhs_end as usize]);
            }
            self.model.assignment_syntax.insert(
                expr,
                crate::engine::language::model::AssignmentSyntax {
                    full_rhs: parsed_end_i == expr_end_i && balanced && last_ok && gaps_ok,
                    written_plain_number: written_plain_number(
                        written,
                        &self.tokens[expr_i..expr_end_i],
                        self.src,
                    ),
                },
            );
        }
        let saw_semi = self.at(TokenKind::Semi);
        let stmt_end = if saw_semi {
            self.tokens[self.i].span.end
        } else {
            self.current_start()
        };
        // The line scan stops on `@#endif`, so an active assignment whose next
        // expanded token is `model`, another block, or EOF never reaches it.
        // Dynare still refuses that file (`unexpected IDENTIFIER` / end of file).
        if !saw_semi
            && !self.in_native_assignment
            && (self.at(TokenKind::Eof) || self.at_follower_keyword() || self.at_block_stop())
        {
            let issue_end = self
                .tokens
                .get(self.i.saturating_sub(1))
                .filter(|token| token.kind != TokenKind::Eof && token.span.end >= target_span.start)
                .map(|token| token.span.end)
                .unwrap_or(stmt_end);
            self.record_issue(ParseIssue {
                kind: ParseIssueKind::MissingAssignSemi {
                    name: self.tokens[target_token].text(self.src).to_owned(),
                },
                span: Span {
                    start: target_span.start,
                    end: issue_end,
                },
            });
        }
        self.eat(TokenKind::Semi);
        let expression = join_lexemes(self.src, &self.tokens[expr_i..expr_end_i]);
        let id =
            checked.unwrap_or_else(|| self.intern.intern(self.tokens[target_token].text(self.src)));
        self.record_write(id, target_token);
        Some(Assignment {
            symbol_type_context: self.model.symbol_context(),
            name: id,
            expression,
            span: Span {
                start: target_span.start,
                end: stmt_end,
            },
            expr,
            native: self.in_native_assignment,
            active_tokens: target_token..expr_end_i,
        })
    }

    fn consume_until_end(&mut self) -> usize {
        self.consume_block_end(None)
    }

    fn consume_block_end(&mut self, power_row: Option<PowerRow>) -> usize {
        let mut row_head = true;
        loop {
            if row_head && self.discard_refused_block_row(false, power_row) {
                row_head = false;
                continue;
            }
            if self.at(TokenKind::Eof) || self.at_block_opener() {
                return self.i;
            }
            if self.at_ident("end") {
                let idx = self.i;
                self.bump();
                self.advance_initial_source_cursor();
                self.finish_block_separator();
                return idx;
            }
            row_head = self.bump().kind == TokenKind::Semi;
        }
    }

    /// Collected blocks read their rows after locating END. Remove only a
    /// refused row, retaining its semicolon and all completed earlier rows.
    fn discard_refused_block_row(
        &mut self,
        allow_embedded_end: bool,
        power_row: Option<PowerRow>,
    ) -> bool {
        let from = self.i;
        if !self.refuse_active_row_with_limit(true, allow_embedded_end, None, power_row) {
            return false;
        }
        let mut after = self.i;
        if after > from && self.tokens[after - 1].kind == TokenKind::Semi {
            after -= 1;
        }
        self.refused_row_ends
            .insert(self.token_origins.order(after));
        self.tokens.drain(from..after);
        self.token_origins.splice(from..after, []);
        self.i = from;
        true
    }

    fn eat_refused_collected_row_end(&mut self) -> bool {
        if self
            .refused_row_ends
            .contains(&self.token_origins.order(self.i))
        {
            self.eat(TokenKind::Semi);
            true
        } else {
            false
        }
    }

    fn statements_in(&self, start_i: usize, end_i: usize) -> Vec<(String, Span, Range<usize>)> {
        let mut out = Vec::new();
        let mut stmt_start = start_i;
        for i in start_i..end_i {
            let tok = &self.tokens[i];
            if tok.kind == TokenKind::Eof {
                continue;
            }
            if tok.kind == TokenKind::Semi {
                if stmt_start < i {
                    let raw = join_lexemes(self.src, &self.tokens[stmt_start..i]);
                    out.push((
                        raw,
                        Span {
                            start: self.tokens[stmt_start].span.start,
                            end: tok.span.end,
                        },
                        stmt_start..i,
                    ));
                }
                stmt_start = i + 1;
            }
        }
        if stmt_start < end_i {
            let last = &self.tokens[end_i - 1];
            out.push((
                join_lexemes(self.src, &self.tokens[stmt_start..end_i]),
                Span {
                    start: self.tokens[stmt_start].span.start,
                    end: last.span.end,
                },
                stmt_start..end_i,
            ));
        }
        out
    }

    fn block_end_after_consume(&self) -> u32 {
        if self.i > 0 {
            self.tokens[self.i - 1].span.end
        } else {
            self.current_start()
        }
    }

    fn assignment_from(&mut self, raw: &str, span: Span) -> Option<Assignment> {
        let text = collapse_ws(raw);
        let (lhs, rhs) = split_eq(&text)?;
        if !is_ident(lhs) {
            return None;
        }
        let name = self.intern.intern(lhs);
        Some(Assignment {
            symbol_type_context: self.model.symbol_context(),
            name,
            expression: rhs.to_string(),
            span,
            expr: None,
            native: false,
            active_tokens: 0..0,
        })
    }

    fn parse_equation_statement(&mut self) -> Option<Equation> {
        if self.at(TokenKind::Semi) {
            self.bump();
            return None;
        }
        if self.at(TokenKind::Eof) || self.at_block_stop() {
            return None;
        }
        if self.refuse_active_row(true) {
            return None;
        }

        if self.at(TokenKind::Hash) {
            return self.parse_model_local_definition();
        }

        let issues_before = self.model.parse_issues.len();
        let power_refusals_before = self.ungrouped_power_refusals;
        let mut endogenous_tag = None;
        let stmt_i = self.i;
        let stmt_start = self.current_start();
        let mut static_tag = false;
        let mut dynamic_tag = false;
        let mut tags = Vec::new();
        let mut tag_map = BTreeMap::new();
        let mut tag_twice = Vec::new();
        while self.at(TokenKind::LBrack) {
            let tag = self.parse_tag();
            endogenous_tag = tag.endogenous.or(endogenous_tag);
            static_tag |= tag.static_tag;
            dynamic_tag |= tag.dynamic_tag;
            tags.extend(tag.flags);
            tag_twice.extend(tag.twice);
            tag_map.extend(tag.map);
        }
        if self.at(TokenKind::Hash) {
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected '#'".to_string(),
            );
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        let is_local = false;

        let previous_target = self.in_constructor_target;
        self.in_constructor_target |= is_local;
        let (lhs_expr, lhs_ok, lhs_refused) = self.parse_expr_side(ExprStop::EqOrSemi);
        self.in_constructor_target = previous_target;
        let saw_eq = self.at(TokenKind::Eq);
        let (rhs_expr, rhs_ok, rhs_refused) = if saw_eq {
            self.bump();
            if self.at(TokenKind::Semi)
                || self.at(TokenKind::Eof)
                || self.at(TokenKind::Perpendicular)
                || self.at_block_stop()
            {
                self.hetero_bison_refuse(self.i, None);
                self.eat(TokenKind::Semi);
                return None;
            }
            self.parse_expr_side(ExprStop::Semi)
        } else {
            (None, true, false)
        };

        let eq_end_i = self.i;
        let mut complementarity = None;
        if self.at(TokenKind::Perpendicular) {
            self.bump();
            let comp_i = self.i;
            let comp_start = self.current_start();
            let comp_expr = self.parse_expr_with_nonassociative_power();
            let comp_end_i = self.i;
            let comp_end = self.current_start();
            let text = join_lexemes(self.src, &self.tokens[comp_i..comp_end_i]);
            let matched = comp_expr.and_then(|id| self.constructed_complementarity(id));
            complementarity = Some(Complementarity {
                text,
                span: Span {
                    start: comp_start,
                    end: comp_end,
                },
                matched,
            });
        }

        if !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) && !self.at_block_stop() {
            self.skip_to_stmt_end();
        }
        if self.deferred_end_refusals.remove(&self.i) {
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected END".into(),
            );
            return None;
        }
        let stmt_end_i = self.i;
        let stmt_end = self.current_start();
        let completed = self.at(TokenKind::Semi);
        self.eat(TokenKind::Semi);

        if lhs_refused || rhs_refused || self.ungrouped_power_refusals != power_refusals_before {
            return None;
        }

        let raw = join_lexemes(self.src, &self.tokens[stmt_i..eq_end_i]);
        let mut eq = equation_from_statement(
            raw,
            Span {
                start: stmt_start,
                end: stmt_end,
            },
            stmt_i,
        )?;
        eq.is_local = is_local;
        eq.model_local = is_local;
        eq.static_tag = static_tag;
        eq.dynamic_tag = dynamic_tag;
        eq.tags = tags;
        eq.tag_map = tag_map;
        eq.tag_twice = tag_twice;
        eq.complementarity = complementarity;
        eq.active_tokens = stmt_i..stmt_end_i;
        eq.lhs_expr = Some(if lhs_ok {
            lhs_expr.unwrap_or_else(|| self.alloc_error(eq.span))
        } else {
            self.alloc_error(eq.span)
        });
        if saw_eq {
            eq.rhs_expr = Some(if rhs_ok {
                rhs_expr.unwrap_or_else(|| self.alloc_error(eq.span))
            } else {
                self.alloc_error(eq.span)
            });
        }
        if completed
            && lhs_ok
            && rhs_ok
            && eq.tag_twice.is_empty()
            && self.model.parse_issues.len() == issues_before
        {
            if (!eq.name.is_empty() || eq.tag_map.contains_key("name"))
                && let Some(lhs) = lhs_expr
                && let Some(&id) = self.constructed.get(&lhs)
                && let Some(facts) = self.constructors.var_lhs(id)
            {
                self.model.var_lhs.insert(lhs, facts);
            }
            if let Some((name, span, token)) = endogenous_tag {
                self.apply_endogenous_tag(name, span, token, stmt_i);
            }
            self.apply_occbin_parameters(&eq);
        }
        Some(eq)
    }

    fn apply_endogenous_tag(&mut self, name: Name, span: Span, token: usize, equation: usize) {
        use crate::engine::language::model::SymbolKind;
        let context = self.model.symbol_context();
        let events_before = self.model.symbol_type_events.len();
        match self.model.symbol_kind_in_context(name, context) {
            Some("var") if !self.model.heterogeneous_in_context(name, context) => {}
            Some(_) => {
                self.record_symbol_change(name, span, SymbolKind::Var);
                self.retain_last_symbol_occurrence(token);
                self.rehome_symbol(name, ChangeTypeKind::Var);
                if let Some(decl) = self
                    .model
                    .endogenous
                    .iter_mut()
                    .find(|decl| decl.name == name)
                {
                    decl.heterogeneity = None;
                }
            }
            None => {
                self.record_symbol_declaration(name, span, SymbolKind::Var);
                self.retain_last_symbol_occurrence(token);
                self.model.endogenous.push(Decl {
                    name,
                    span,
                    parse_order: self.i,
                    symbol_type_context: self.model.symbol_context(),
                    long_name: None,
                    tex_name: None,
                    log_transform: false,
                    heterogeneity: None,
                });
            }
        }
        if self.model.symbol_type_events.len() > events_before {
            let index = self.model.symbol_type_events.len() - 1;
            self.model.type_event_callback_orders.insert(index, self.i);
            self.model.early_type_event_actions.insert(index);
        }
        self.symbol_roles
            .insert(name, EstimatedNameRole::Endogenous);
        self.model.endogenous_tag_actions.insert(equation);
    }

    fn apply_occbin_parameters(&mut self, eq: &Equation) {
        use crate::engine::language::model::SymbolKind;
        if eq.static_tag
            || !eq.tag_map.contains_key("name")
            || !crate::engine::diagnostics::check_occbin::before_occbin_parameters(
                &self.model,
                eq,
                self.model.symbol_context(),
                matches!(self.constructor_scope(), DataTreeScope::Heterogeneous(_)),
                &self.intern,
            )
        {
            return;
        }
        for key in ["bind", "relax"] {
            for constraint in eq
                .tag_map
                .get(key)
                .into_iter()
                .flat_map(|value| value.split(','))
            {
                if constraint.is_empty() {
                    continue;
                }
                if !crate::engine::diagnostics::check_occbin::is_occbin_ident(constraint) {
                    return;
                }
                let name = self.intern.intern(&format!("occbin_{constraint}_bind"));
                match self.model.final_symbol_kind(name) {
                    Some("parameters")
                        if !self
                            .model
                            .heterogeneous_in_context(name, self.model.symbol_context()) =>
                    {
                        continue;
                    }
                    Some(_) => return,
                    None => {}
                }
                self.record_symbol_declaration(name, eq.span, SymbolKind::Parameters);
                let index = self.model.symbol_type_events.len() - 1;
                self.model.type_event_callback_orders.insert(index, self.i);
                self.model.early_type_event_actions.insert(index);
                self.model
                    .type_event_occurrences
                    .push((index, eq.active_tokens.end..self.i));
                self.symbol_roles.insert(name, EstimatedNameRole::Parameter);
            }
        }
    }

    /// Exact `# symbol = model_expression ;` production. A refused row creates
    /// no equation, local definition, or target write. Recovery stops at `end`.
    fn parse_model_local_definition(&mut self) -> Option<Equation> {
        let from = self.i;
        let start = self.bump().span.start;
        if !self.at_local_symbol(true) {
            self.refuse_local_symbol(true);
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        let target = self.bump();
        let name = self.intern.intern(target.text(self.src));
        if !self.at(TokenKind::Eq) {
            self.hetero_bison_refuse(self.i, Some("EQUAL"));
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        self.bump();
        if self.at(TokenKind::Semi) || self.at(TokenKind::Eof) || self.at_block_stop() {
            self.hetero_bison_refuse(self.i, None);
            self.eat(TokenKind::Semi);
            return None;
        }
        let previous_target = self.in_constructor_target;
        self.in_constructor_target = true;
        let lhs = self.alloc(
            ExprKind::Ident {
                name,
                timing: 0,
                ident_span: target.span,
                timing_span: None,
            },
            target.span,
        );
        self.in_constructor_target = previous_target;
        let issues_before = self.model.parse_issues.len();
        let previous_args = self.in_model_call_args;
        self.in_model_call_args = true;
        let rhs = self.parse_expr_with_nonassociative_power();
        self.in_model_call_args = previous_args;
        if self.model.parse_issues.len() > issues_before {
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        if rhs.is_none() || !self.at(TokenKind::Semi) {
            self.hetero_bison_refuse(self.i, None);
            self.skip_to_stmt_end();
            self.eat(TokenKind::Semi);
            return None;
        }
        let to = self.i;
        let end = self.current_start();
        self.bump();
        let raw = join_lexemes(self.src, &self.tokens[from..to]);
        let mut equation = equation_from_statement(raw, Span { start, end }, from)?;
        equation.is_local = true;
        equation.model_local = true;
        equation.active_tokens = from..to;
        equation.lhs_expr = Some(lhs);
        equation.rhs_expr = rhs;
        Some(equation)
    }

    fn parse_expr_side(&mut self, stop: ExprStop) -> (Option<ExprId>, bool, bool) {
        let id = self.parse_expr_with_nonassociative_power();
        let clean = match stop {
            ExprStop::EqOrSemi => {
                self.at(TokenKind::Eq)
                    || self.at(TokenKind::Semi)
                    || self.at(TokenKind::Perpendicular)
                    || self.at(TokenKind::Eof)
                    || self.at_block_stop()
            }
            ExprStop::Semi => {
                self.at(TokenKind::Semi)
                    || self.at(TokenKind::Perpendicular)
                    || self.at(TokenKind::Eof)
                    || self.at_block_stop()
            }
        };
        if !clean {
            // The merged-equation check owns a missing separator before a
            // second '=' and supplies its existing proved semicolon edit.
            let merged = matches!(stop, ExprStop::Semi)
                && self.tokens[self.i..]
                    .iter()
                    .take_while(|token| {
                        !matches!(token.kind, TokenKind::Semi | TokenKind::Eof)
                            && !(token.kind == TokenKind::Ident
                                && self.lexeme(token).eq_ignore_ascii_case("end"))
                    })
                    .any(|token| token.kind == TokenKind::Eq);
            let refused =
                self.in_equation_body && id.is_some() && self.at(TokenKind::Ident) && !merged;
            if refused {
                self.hetero_bison_refuse(self.i, None);
            }
            self.skip_to_stmt_end();
            return (id, false, refused);
        }
        (id, id.is_some() || self.at_side_empty(stop), false)
    }

    fn at_side_empty(&self, stop: ExprStop) -> bool {
        match stop {
            ExprStop::EqOrSemi => {
                self.at(TokenKind::Eq)
                    || self.at(TokenKind::Semi)
                    || self.at(TokenKind::Perpendicular)
                    || self.at_block_stop()
            }
            ExprStop::Semi => {
                self.at(TokenKind::Semi)
                    || self.at(TokenKind::Perpendicular)
                    || self.at_block_stop()
            }
        }
    }

    fn parse_tag(&mut self) -> ParsedTag {
        self.bump();
        let mut endogenous = None;
        let mut static_tag = false;
        let mut dynamic_tag = false;
        let mut flags = Vec::new();
        let mut map = BTreeMap::new();
        let mut twice = Vec::new();
        while !self.at(TokenKind::Eof)
            && !self.at(TokenKind::RBrack)
            && !self.at(TokenKind::Semi)
            && !self.at_block_stop()
        {
            if self.at(TokenKind::Ident) {
                let tok = self.bump();
                let key = self.lexeme(&tok).to_ascii_lowercase();
                let mut value = String::new();
                if self.at(TokenKind::Eq) {
                    self.bump();
                    if self.at(TokenKind::String) {
                        let token = self.i;
                        let v = self.bump();
                        value = unquote_string(self.lexeme(&v));
                        if key == "endogenous" {
                            let span = if v.lexeme.is_none() {
                                Span {
                                    start: v.span.start + 1,
                                    end: v.span.end.saturating_sub(1),
                                }
                            } else {
                                v.span
                            };
                            endogenous = Some((self.intern.intern(&value), span, token));
                        }
                    } else if self.at(TokenKind::Ident) || self.at(TokenKind::Number) {
                        let v = self.bump();
                        value = self.lexeme(&v).to_string();
                    }
                }
                if key == "static" {
                    static_tag = true;
                    flags.push("static".to_string());
                }
                if key == "dynamic" {
                    dynamic_tag = true;
                    flags.push("dynamic".to_string());
                }
                if map.contains_key(&key) {
                    twice.push((key.clone(), tok.span));
                    self.model
                        .equation_tag_duplicates
                        .push((key.clone(), tok.span, self.i));
                }
                map.insert(key, value);
            } else {
                self.bump();
            }
        }
        self.eat(TokenKind::RBrack);
        ParsedTag {
            endogenous,
            static_tag,
            dynamic_tag,
            flags,
            map,
            twice,
        }
    }

    fn skip_to_stmt_end(&mut self) {
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) && !self.at_block_stop() {
            if self.at(TokenKind::LParen) {
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
            } else if self.at(TokenKind::LBrack) {
                self.skip_balanced(TokenKind::LBrack, TokenKind::RBrack);
            } else {
                self.bump();
            }
        }
    }

    fn finish_block_named(&mut self, keyword: &str, opener_span: Span, body_i: usize) -> u32 {
        if self.at_ident("end") {
            self.bump();
            self.advance_initial_source_cursor();
            return self.finish_block_separator();
        }
        self.record_missing_end(keyword, opener_span, body_i);
        self.current_start()
    }

    fn at_block_end(&self) -> bool {
        self.at_ident("end")
    }

    fn at_block_stop(&self) -> bool {
        self.at_block_end() || self.at_block_opener()
    }

    /// A `BLOCK_OPENERS` word the enclosing body never terminated. Their lexer gives
    /// the word the opener reading in exactly one state, `INITIAL`, and it reaches
    /// that state three ways: the file's first token, the `;` that closes a statement
    /// (`DynareFlex.ll:209`), and the word `end` — whose rule returns to `INITIAL`
    /// **before** it returns `token::END`, so no `;` is needed (`:255-260`).
    /// Everywhere else the word falls through to the identifier rule (`:1138`) and
    /// the symbol table decides: `var y shocks;` declares two endogenous and
    /// `+ shocks` is that variable.
    ///
    /// Inside a `model`, `model_replace`, `steady_state_model`, or
    /// `matched_moments` body two readings are rows of that body
    /// rather than a new block, and 7.1 takes both: a declared spelling is the
    /// variable (`model; shocks; end;` is accepted), and a word whose `;` is directly
    /// followed by `end;` closes the body, because their `model_equation` is an
    /// expression and 7.1 refuses an empty block (`unexpected END, expecting …`).
    ///
    /// Neither applies after a bare `end`: the lexer is back in `INITIAL`, where the
    /// opener rules outrank the symbol table, which is why 7.1 refuses `end` (no `;`)
    /// followed by `shocks;` with `unexpected SHOCKS, expecting ';'`.
    fn at_block_opener(&self) -> bool {
        if !self.at(TokenKind::Ident) {
            return false;
        }
        // Only a statement head or the word after a bare end can start
        // a new block. Macro directives leave that lexer state unchanged.
        let previous = self.tokens[..self.i]
            .iter()
            .rev()
            .find(|token| token.kind != TokenKind::MacroDir);
        let after_bare_end = match previous {
            None => false,
            Some(token) if token.kind == TokenKind::Semi => false,
            Some(token)
                if token.kind == TokenKind::Ident
                    && token.text(self.src).eq_ignore_ascii_case("end") =>
            {
                true
            }
            _ => return false,
        };
        #[cfg(test)]
        OPENER_QUERIES.update(|n| n + 1);
        let word = self.tokens[self.i].text(self.src);
        let Some(keyword) = BLOCK_OPENERS
            .iter()
            .find(|kw| word.eq_ignore_ascii_case(kw))
        else {
            return false;
        };
        if !after_bare_end
            && self.in_equation_body
            && self
                .intern
                .lookup(keyword)
                .is_some_and(|name| self.is_statement_head_symbol(name))
        {
            return false;
        }
        let mut k = 1;
        if self.peek_kind(k) == Some(TokenKind::LParen) {
            let mut depth = 1;
            k += 1;
            while let Some(kind) = self.peek_kind(k) {
                match kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            k += 1;
                            break;
                        }
                    }
                    TokenKind::Eof => return false,
                    _ => {}
                }
                k += 1;
            }
        }
        if self.peek_kind(k) != Some(TokenKind::Semi) {
            return false;
        }
        after_bare_end || !(self.in_equation_body && self.peek_ident_is(k + 1, "end"))
    }

    /// The word `ahead` tokens on is the spelling given, case-insensitively.
    fn peek_ident_is(&self, ahead: usize, spelling: &str) -> bool {
        self.peek_tok(ahead).is_some_and(|t| {
            t.kind == TokenKind::Ident && t.text(self.src).eq_ignore_ascii_case(spelling)
        })
    }

    /// The declaration scan's break list: a `var` list is a `DYNARE_STATEMENT`, and
    /// each word here carries a rule scoped to that state too, so each lexes to its
    /// own token and ends the list. The five declarations are `DynareFlex.ll:111-117`
    /// with `:667-671`, `varobs` `:124` with `:1084`, `epilogue` `:226` with `:738`,
    /// `init2shocks` `:222` with `:458`. Every other block opener carries an
    /// `<INITIAL>` rule only, so it falls through to the statement identifier rule and
    /// is an ordinary name there: `var y shocks;` declares two endogenous.
    fn at_decl_or_block_keyword(&self) -> bool {
        const KS: &[&str] = &[
            "varexo_det",
            "var",
            "varexo",
            "parameters",
            "predetermined_variables",
            "varobs",
            "epilogue",
            "init2shocks",
        ];
        KS.iter().any(|kw| self.at_ident_ci(kw))
    }

    fn looks_like_assignment_start(&self) -> bool {
        self.at(TokenKind::Ident) && self.peek_kind(1) == Some(TokenKind::Eq)
    }

    fn at_follower_keyword(&self) -> bool {
        const KS: &[&str] = &[
            "model",
            "model_remove",
            "model_replace",
            "var",
            "var_remove",
            "varexo",
            "varexo_det",
            "parameters",
            "predetermined_variables",
            "initval",
            "endval",
            "shocks",
            "occbin_constraints",
            "steady_state_model",
            "steady",
            "check",
            "resid",
            "stoch_simul",
            "simul",
            "estimation",
            "osr",
            "calib_smoother",
            "forecast",
            "identification",
            "dynasave",
            "dynatype",
            "model_diagnostics",
            "model_info",
            "perfect_foresight_setup",
            "perfect_foresight_solver",
        ];
        if KS.iter().any(|kw| self.at_ident_ci(kw)) {
            return true;
        }
        let Some(tok) = self.tokens.get(self.i) else {
            return false;
        };
        if tok.kind != TokenKind::Ident
            || !crate::engine::language::command_skip::is_parse_skip_command(tok.text(self.src))
        {
            return false;
        }
        matches!(
            self.peek_kind(1),
            Some(TokenKind::LParen) | Some(TokenKind::Semi)
        )
    }

    fn record_issue(&mut self, issue: ParseIssue) {
        self.record_issue_at(self.i, issue);
    }

    fn record_issue_at(&mut self, at: usize, issue: ParseIssue) {
        if let Some(origin) = self.token_origins.get(at) {
            self.model
                .parse_issue_orders
                .push((issue.span, origin.start));
        }
        self.model.parse_issue_callbacks.push((issue.clone(), at));
        self.model.parse_issues.push(issue);
    }

    fn in_native_line_assignment(&self, token: usize) -> bool {
        // Helper rows are appended in parse order, including macro copies.
        let next = self
            .model
            .helper_assignments
            .partition_point(|assignment| assignment.active_tokens.end <= token);
        self.model
            .helper_assignments
            .get(next)
            .is_some_and(|assignment| {
                assignment.native
                    && assignment.expr.is_none()
                    && assignment.active_tokens.contains(&token)
            })
    }

    fn in_verbatim_range(&self, token: usize) -> bool {
        // Recovery and later string splices occur at or after the current
        // cursor. Completed raw ranges therefore keep increasing endpoints.
        let next = self
            .verbatim_ranges
            .partition_point(|range| range.end <= token);
        self.verbatim_ranges
            .get(next)
            .is_some_and(|range| range.contains(&token))
    }

    /// 7.1's lexer accepts only single-quoted strings, so a double-quoted one is lexer
    /// junk wherever the grammar reads a string. `verbatim` bodies pass raw text through.
    fn record_double_quoted_strings(&mut self) {
        let mut issues = Vec::new();
        for (i, tok) in self.tokens.iter().enumerate() {
            if self.cancelled() {
                return;
            }
            if tok.kind != TokenKind::String || !self.lexeme(tok).starts_with('"') {
                continue;
            }
            if self.in_verbatim_range(i) {
                continue;
            }
            if self.native_ranges.iter().any(|range| range.contains(&i)) {
                if self.lexeme(tok).len() > 1 && self.lexeme(tok).ends_with('"') {
                    continue;
                }
                issues.push((
                    i,
                    ParseIssue {
                        kind: ParseIssueKind::BisonSyntax(
                            "character unrecognized by lexer".to_string(),
                        ),
                        span: Span {
                            start: tok.span.start,
                            end: tok.span.start + 1,
                        },
                    },
                ));
                continue;
            }
            if self.in_native_line_assignment(i)
                && self.lexeme(tok).len() > 1
                && self.lexeme(tok).ends_with('"')
            {
                continue;
            }
            issues.push((
                i,
                ParseIssue {
                    kind: ParseIssueKind::DoubleQuotedString,
                    span: tok.span,
                },
            ));
        }
        if !issues.is_empty() {
            for (at, issue) in issues {
                self.record_issue_at(at, issue);
            }
            self.model
                .parse_issues
                .sort_by_key(|issue| issue.span.start);
        }
    }

    fn record_missing_end(&mut self, keyword: &str, opener_span: Span, body_i: usize) {
        let boundary = self.missing_end_boundary(keyword, body_i);
        let last_stmt_semi = boundary.map(|at| self.tokens[at - 1].span.start);
        let next = boundary
            .and_then(|at| self.tokens.get(at))
            .filter(|token| token.kind == TokenKind::Ident);
        let insert_offset = next.map_or(self.src.len() as u32, |token| token.span.start);
        let next_block_label = next.map(|token| token.text(self.src).to_owned());
        self.record_issue(ParseIssue {
            kind: ParseIssueKind::MissingEnd {
                keyword: keyword.to_string(),
                last_stmt_semi,
                next_block_label,
                insert_offset,
            },
            span: opener_span,
        });
    }

    fn record_missing_end_if_unclosed(
        &mut self,
        keyword: &str,
        opener_span: Span,
        body_i: usize,
        body_end_i: usize,
    ) {
        let closed = self.i > body_end_i;
        if !closed {
            self.record_missing_end(keyword, opener_span, body_i);
        }
    }

    fn record_missing_final(&mut self, keyword: &str, body_i: usize, body_end_i: usize) {
        if body_i >= body_end_i {
            return;
        }
        let last = (body_i..body_end_i)
            .rev()
            .find(|&i| self.tokens[i].kind != TokenKind::Eof);
        let Some(last) = last else {
            return;
        };
        if self.tokens[last].kind == TokenKind::Semi {
            return;
        }
        let body_start = self.tokens[body_i].span.start;
        let body_end = self.tokens[body_end_i].span.start;
        if body_start >= body_end {
            return;
        }
        let body = &self.src[body_start as usize..body_end as usize];
        let body_code = body.trim_end();
        if body_code.is_empty() || body_code.ends_with(';') {
            return;
        }
        let body_code_end = body_start + body_code.len() as u32;
        let mut stmt_rel = body_code.rfind(';').map(|p| p + 1).unwrap_or(0);
        while stmt_rel < body_code.len() && body_code.as_bytes()[stmt_rel].is_ascii_whitespace() {
            stmt_rel += 1;
        }
        let stmt_start = body_start + stmt_rel as u32;
        if self.model.parse_issues.iter().any(|issue| {
            matches!(issue.kind, ParseIssueKind::BisonSyntax(_))
                && issue.span.start >= stmt_start
                && issue.span.start <= body_end
        }) {
            return;
        }
        self.record_issue(ParseIssue {
            kind: ParseIssueKind::MissingFinalSemi {
                keyword: keyword.to_string(),
                body_code_end,
            },
            span: Span {
                start: stmt_start,
                end: body_code_end,
            },
        });
    }

    /// Only a suffix of commands can follow the missing closer. A declared
    /// command spelling in a model can instead be a homogeneous equation.
    fn missing_end_boundary(&self, keyword: &str, body_i: usize) -> Option<usize> {
        let body = self.tokens.get(body_i..self.i)?;
        if body.last()?.kind != TokenKind::Semi {
            return None;
        }
        let mut at = self.i;
        let mut start = body_i;
        let mut previous_end = 0;
        let mut depth = 0usize;
        for (offset, token) in body.iter().enumerate() {
            // One written insertion must execute once. A macro loop can
            // revisit even a verbatim semicolon or command name.
            if token.span.start < previous_end || self.cancelled() {
                return None;
            }
            previous_end = token.span.end;
            match token.kind {
                TokenKind::LParen => {
                    depth += 1;
                    continue;
                }
                TokenKind::RParen => {
                    depth = depth.checked_sub(1)?;
                    continue;
                }
                TokenKind::Semi => {}
                _ => continue,
            }
            let end = body_i + offset;
            if start == end || depth != 0 {
                return None;
            }
            let head = &self.tokens[start];
            let second = self.tokens[start + 1].kind;
            let command_shape = second == TokenKind::Semi
                || (second == TokenKind::LParen && self.tokens[end - 1].kind == TokenKind::RParen);
            let command = head.kind == TokenKind::Ident
                && (keyword == "model"
                    || command_shape
                    || is_trailing_symbol_command(head.text(self.src)))
                && second != TokenKind::Eq
                && !self.declared_spelling(head.text(self.src))
                && crate::engine::language::command_skip::is_parse_skip_command(
                    head.text(self.src),
                );
            if command {
                if !command_shape || start == body_i || head.lexeme.is_some() {
                    return None;
                }
                at = at.min(start);
            } else if at != self.i {
                return None;
            }
            start = end + 1;
        }
        let semi = &self.tokens[at - 1];
        let next = self.tokens.get(at)?;
        // The next opener may be outside the inspected body, in a loop.
        // Never move a closer across a written macro boundary.
        let gap = self
            .src
            .get(semi.span.end as usize..next.span.start as usize)?;
        if gap.contains("@#") || next.lexeme.is_some() {
            return None;
        }
        if keyword == "model"
            && !matches!(
                self.tokens[at - 2].kind,
                TokenKind::Ident | TokenKind::Number | TokenKind::RParen
            )
        {
            return None;
        }
        (semi.lexeme.is_none()
            && self
                .src
                .get(semi.span.start as usize..semi.span.end as usize)
                == Some(";"))
        .then_some(at)
    }

    fn in_complete_block(&self, blocks: &std::cell::OnceCell<SpanCoverage>, byte: u32) -> bool {
        blocks
            .get_or_init(|| SpanCoverage::new(complete_block_ranges(&self.tokens, self.src)))
            .contains(byte)
    }

    fn record_keyword_typos(&mut self, blocks: &std::cell::OnceCell<SpanCoverage>) {
        let mut check = Vec::new();
        if self.model.equations.is_empty() {
            check.push("model");
        }
        if self.model.endogenous.is_empty() {
            check.push("var");
        }
        if self.model.parameters.is_empty() {
            check.push("parameters");
        }
        if self.model.exogenous.is_empty() {
            check.push("varexo");
        }
        if self.model.shocks_block.is_none() && !self.model.exogenous.is_empty() {
            check.push("shocks");
        }
        if check.is_empty() {
            return;
        }
        for (i, tok) in self.tokens.iter().enumerate() {
            if self.cancelled() {
                return;
            }
            if tok.kind != TokenKind::Ident {
                continue;
            }
            let word = tok.text(self.src);
            if word.len() < 3 || word.len() > 12 {
                continue;
            }
            if !at_line_start_ident(self.src, tok.span) {
                continue;
            }
            let Some((_, correct)) = KEYWORD_TYPO_MAP
                .iter()
                .find(|(t, _)| word.eq_ignore_ascii_case(t))
            else {
                continue;
            };
            if !check.contains(correct)
                || self.in_native_line_assignment(i)
                || self.in_verbatim_range(i)
                || self.in_complete_block(blocks, tok.span.start)
            {
                continue;
            }
            self.model.parse_issues.push(ParseIssue {
                kind: ParseIssueKind::KeywordTypo {
                    found: word.to_string(),
                    correct: (*correct).to_string(),
                },
                span: tok.span,
            });
        }
    }

    fn record_missing_assign_semis(&mut self, blocks: &std::cell::OnceCell<SpanCoverage>) {
        let src = self.src;
        use crate::engine::language::command_skip::AssignmentContext;
        let context = std::cell::OnceCell::new();
        let family_spans = std::cell::OnceCell::new();
        let reported = std::cell::OnceCell::new();
        let mut lines = src.split('\n');
        let mut next_start = 0usize;
        while let Some(line) = lines.next() {
            if self.cancelled() {
                return;
            }
            // Count both CRLF bytes exactly once for the next line, but
            // keep the separator out of this assignment's diagnostic.
            let line_start = next_start as u32;
            next_start += line.len() + 1;
            let line = line.strip_suffix('\r').unwrap_or(line);
            let rest = line.trim_start();
            let Some(name) = leading_ident(rest) else {
                continue;
            };
            let after_name = &rest[name.len()..];
            let after_ws = after_name.trim_start();
            if !after_ws.starts_with('=') || after_ws.starts_with("==") {
                continue;
            }
            let rhs_raw = after_ws[1..].trim_start();
            let rhs_code = strip_line_comment(rhs_raw).trim_end();
            if rhs_code.ends_with(';') {
                continue;
            }
            // Only a head declared before the line enters Dynare's
            // assignment grammar. MATLAB, mod-file locals and external
            // function names do not. A multi-line command or family
            // statement also owns the option lines inside it.
            if !self.declared_before(line_start, name)
                || ASSIGN_BLOCK_LIKE
                    .iter()
                    .any(|k| name.eq_ignore_ascii_case(k))
                || looks_like_matlab(rhs_raw)
                || inside_span(
                    line_start,
                    self.model.macro_discarded.as_deref().unwrap_or(&[]),
                )
                || family_spans
                    .get_or_init(|| SpanCoverage::new(self.model.statement_spans()))
                    .contains(line_start)
            {
                continue;
            }
            let next = lines
                .clone()
                .take_while(|_| !self.cancelled())
                .map(str::trim)
                .find(|line| !line.is_empty());
            let Some(next) = next else {
                break;
            };
            let next_code = strip_line_comment(next).trim();
            let follower = leading_ident(next_code).is_some_and(|id| {
                let after = next_code[id.len()..].trim_start();
                (after.starts_with('=') && !after.starts_with("=="))
                    || ASSIGN_FOLLOWERS.iter().any(|f| id.eq_ignore_ascii_case(f))
                    || ((after.starts_with('(') || after.starts_with(';'))
                        && crate::engine::language::command_skip::is_parse_skip_command(id))
            });
            if !follower || self.in_complete_block(blocks, line_start) {
                continue;
            }
            let boundaries = context.get_or_init(|| AssignmentContext::new(&self.tokens, src));
            if boundaries
                .terminal
                .is_some_and(|offset| line_start > offset)
            {
                break;
            }
            if boundaries.commands.contains(line_start) {
                continue;
            }
            let span = Span {
                start: line_start,
                end: line_start + line.len() as u32,
            };
            // Only earlier parser issues can overlap. Each issue added
            // here ends before the following line starts.
            let earlier = reported.get_or_init(|| {
                SpanCoverage::new(
                    self.model
                        .parse_issues
                        .iter()
                        .take_while(|_| !self.cancelled())
                        .filter_map(|issue| {
                            #[cfg(test)]
                            CHECKED_SEPARATORS.update(|n| n + 1);
                            matches!(issue.kind, ParseIssueKind::MissingAssignSemi { .. })
                                .then_some(issue.span)
                        })
                        .collect(),
                )
            });
            if !earlier.touches(span) {
                self.model.parse_issues.push(ParseIssue {
                    kind: ParseIssueKind::MissingAssignSemi {
                        name: name.to_string(),
                    },
                    span,
                });
            }
        }
        self.model.history.assignment_context = context.into_inner();
    }

    fn record_missing_shocks_semis(&mut self, from: usize, to: usize) {
        let src = self.src;
        let mut i = from;
        while i < to {
            let tok = &self.tokens[i];
            if tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case("var") {
                let var_tok = tok.clone();
                let Some(name_tok) = self
                    .tokens
                    .get(i + 1)
                    .filter(|t| t.kind == TokenKind::Ident)
                    .cloned()
                else {
                    i += 1;
                    continue;
                };
                let after_i = i + 2;
                if after_i >= to {
                    i += 1;
                    continue;
                }
                let next = &self.tokens[after_i];
                if next.kind == TokenKind::Eq || next.kind == TokenKind::Comma {
                    i += 1;
                    continue;
                }
                if next.kind == TokenKind::Semi {
                    i += 1;
                    continue;
                }
                if next.kind == TokenKind::Ident
                    && ["var", "stderr", "corr"]
                        .iter()
                        .any(|k| next.text(src).eq_ignore_ascii_case(k))
                {
                    let keyword = next.text(src).to_string();
                    let next_start = next.span.start;
                    let mut fix_start = next_start;
                    while fix_start > var_tok.span.start {
                        let b = src.as_bytes()[(fix_start - 1) as usize];
                        if b == b' ' || b == b'\t' {
                            fix_start -= 1;
                        } else {
                            break;
                        }
                    }
                    self.record_issue(ParseIssue {
                        kind: ParseIssueKind::MissingShocksSemi {
                            family: ShocksSemiFamily::BeforeKeyword,
                            label: keyword,
                            fix_start,
                            fix_end: next_start,
                        },
                        span: Span {
                            start: var_tok.span.start,
                            end: next_start,
                        },
                    });
                } else {
                    let name = name_tok.text(src).to_string();
                    self.record_issue(ParseIssue {
                        kind: ParseIssueKind::MissingShocksSemi {
                            family: ShocksSemiFamily::AfterVar,
                            label: name,
                            fix_start: name_tok.span.end,
                            fix_end: name_tok.span.end,
                        },
                        span: Span {
                            start: var_tok.span.start,
                            end: name_tok.span.end,
                        },
                    });
                }
                i += 1;
                continue;
            }
            if tok.kind == TokenKind::Ident
                && ["stderr", "corr"]
                    .iter()
                    .any(|k| tok.text(src).eq_ignore_ascii_case(k))
            {
                let stmt = tok.text(src).to_string();
                let stmt_start = tok.span.start;
                let mut k = i + 1;
                let mut semi_same_line = false;
                while k < to {
                    if self.tokens[k].kind == TokenKind::Semi {
                        let nl = src[tok.span.end as usize..self.tokens[k].span.start as usize]
                            .contains('\n');
                        if !nl {
                            semi_same_line = true;
                        }
                        break;
                    }
                    if self.tokens[k].kind == TokenKind::Ident
                        && ["var", "stderr", "corr"]
                            .iter()
                            .any(|n| self.tokens[k].text(src).eq_ignore_ascii_case(n))
                    {
                        break;
                    }
                    k += 1;
                }
                if !semi_same_line {
                    let line = line_of(src, stmt_start).1;
                    let code = strip_line_comment(line);
                    let line_start = src[..stmt_start as usize]
                        .rfind('\n')
                        .map(|p| p + 1)
                        .unwrap_or(0);
                    let abs_end = line_start as u32 + code.len() as u32;
                    self.record_issue(ParseIssue {
                        kind: ParseIssueKind::MissingShocksSemi {
                            family: ShocksSemiFamily::EndOfStmt,
                            label: stmt,
                            fix_start: abs_end,
                            fix_end: abs_end,
                        },
                        span: Span {
                            start: stmt_start,
                            end: abs_end,
                        },
                    });
                }
            }
            i += 1;
        }
    }

    fn parse_expr(&mut self) -> Option<ExprId> {
        self.parse_bp(0)
    }

    fn parse_expr_with_nonassociative_power(&mut self) -> Option<ExprId> {
        let previous = self.nonassociative_power;
        self.nonassociative_power = !self.in_native_assignment;
        let expression = self.parse_expr();
        self.nonassociative_power = previous;
        expression
    }

    /// A power refusal can be nested in an otherwise complete expression.
    /// Leave the delimiter to the caller and skip committing this row only.
    fn check_row_power<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> Option<T> {
        let before = self.ungrouped_power_refusals;
        let model_uses = self.model.model_expression_uses.len();
        let ordinary_uses = self.model.outside_expression_uses.len();
        let events = self.model.symbol_type_events.len();
        let locals = self.model.mod_file_locals.len();
        let externals = self.model.external_function_names.len();
        let previous = self.nonassociative_power;
        self.nonassociative_power = true;
        let row = read(self);
        self.nonassociative_power = previous;
        if before == self.ungrouped_power_refusals {
            return Some(row);
        }
        // Preserve earlier diagnostic callbacks, but do not let these reads
        // borrow the next accepted statement's identity.
        self.model.model_expression_uses.truncate(model_uses);
        self.model.outside_expression_uses.truncate(ordinary_uses);
        self.model.discard_implicit_declarations(events);
        self.model.mod_file_locals.truncate(locals);
        for id in self.model.external_function_names.drain(externals..) {
            if let Some(info) = self.supplemental_names.get_mut(&id) {
                info.external = false;
                info.implicit_call = false;
            }
        }
        if let Some(reads) = &mut self.model.history.local_reads {
            reads.truncate(reads.partition_point(|&i| i < model_uses));
        }
        None
    }

    fn parse_bp(&mut self, min_bp: u8) -> Option<ExprId> {
        let mut lhs = self.parse_prefix()?;
        while !self
            .path_context
            .as_ref()
            .is_some_and(|context| context.failed)
        {
            let Some((l_bp, r_bp, op)) = self.infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.advance();
            let rhs = match self.parse_bp(r_bp) {
                Some(id) => id,
                None => {
                    self.refuse_model_argument_syntax();
                    self.alloc_error(self.expr_span(lhs))
                }
            };
            // The power's right binding power leaves a second caret at this
            // level. Dynare refuses it before constructing the first power.
            if op == BinOp::Pow && self.nonassociative_power && self.at(TokenKind::Caret) {
                let span = self.tokens[self.i].span;
                self.push_bison(span, "syntax error, unexpected POWER".into());
                self.ungrouped_power_refusals += 1;
                // An unmatched group in the refused operand must not consume
                // the following row or the block closer.
                while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) && !self.at_block_stop()
                {
                    self.advance();
                }
                return Some(self.alloc_error(span));
            }
            let span = Span {
                start: self.expr_span(lhs).start,
                end: self.expr_span(rhs).end,
            };
            lhs = self.alloc(ExprKind::Binary { op, lhs, rhs }, span);
        }
        Some(lhs)
    }

    fn parse_prefix(&mut self) -> Option<ExprId> {
        if self.at_expr_stop() {
            return None;
        }
        if self.at(TokenKind::Plus) || self.at(TokenKind::Minus) {
            let op = if self.at(TokenKind::Plus) {
                UnOp::Pos
            } else {
                UnOp::Neg
            };
            let span = self.bump_span();
            let arg = match self.parse_bp(UNARY_BP) {
                Some(id) => id,
                None => {
                    self.refuse_model_argument_syntax();
                    self.alloc_error(span)
                }
            };
            let span = Span {
                start: span.start,
                end: self.expr_span(arg).end,
            };
            return Some(self.alloc(ExprKind::Unary { op, arg }, span));
        }
        if self.at(TokenKind::LParen) {
            let open = self.bump_span();
            let parse_issues_before = self.model.parse_issues.len();
            let inner = self.parse_bp(0);
            if (inner.is_none() || !self.at(TokenKind::RParen))
                && self.model.parse_issues.len() == parse_issues_before
            {
                self.refuse_model_argument_syntax();
            }
            let end = if self.at(TokenKind::RParen) {
                self.bump_span().end
            } else {
                inner
                    .map(|id| self.constructor_span(id).end)
                    .unwrap_or(open.end)
            };
            if let Some(id) = inner {
                self.constructor_spans.insert(
                    id,
                    Span {
                        start: open.start,
                        end,
                    },
                );
            }
            return inner;
        }
        if self.at(TokenKind::Number) {
            let index = self.advance();
            return Some(self.alloc_number(index));
        }
        if self.at(TokenKind::String) {
            self.refuse_model_argument_syntax();
            let span = self.bump_span();
            return Some(self.alloc(ExprKind::String, span));
        }
        if self.at(TokenKind::Ident) {
            return Some(self.parse_ident_expr());
        }
        None
    }

    /// The cursor is just past an `end` word. It is the bare closer when it
    /// heads the statement and the next token is not `=` or an operator.
    fn end_is_bare_closer(&self) -> bool {
        let end_i = self.i.saturating_sub(1);
        let boundary = end_i == 0
            || matches!(
                self.tokens[end_i - 1].kind,
                TokenKind::Semi | TokenKind::MacroDir
            );
        if !boundary {
            return false;
        }
        matches!(
            self.tokens.get(self.i).map(|t| t.kind),
            None | Some(TokenKind::Eof | TokenKind::Ident | TokenKind::Semi)
        )
    }

    fn is_expression_builtin(&self, name: &str) -> bool {
        FunctionWord::classify(name).builtin(self.in_steady_state_rhs)
    }

    fn parse_ident_expr(&mut self) -> ExprId {
        if self.path_context.is_some() {
            return self.parse_path_ident_expr();
        }
        let ident_order = self.advance();
        let ident_span = self.tokens[ident_order].span;
        // Inside a block the word `end` is the closer, never a name. `+ end + 0`
        // and `end = 0.1*y` are `syntax error, unexpected END`. `end;` is the
        // closer and never reaches here.
        // A bare `end` with no `;` is the closer that returns the lexer to
        // `INITIAL`. That shape keeps the missing-`end` diagnostic. `end` after
        // an operator, or `end = …`, is the END token inside the equation.
        if self.in_equation_body
            && self.tokens[ident_order]
                .text(self.src)
                .eq_ignore_ascii_case("end")
            && !self.end_is_bare_closer()
        {
            self.record_issue(ParseIssue {
                kind: ParseIssueKind::UnexpectedEnd,
                span: ident_span,
            });
        }
        let lexeme = self.tokens[ident_order].text(self.src);
        let name = self.intern.intern(lexeme);
        if lexeme.eq_ignore_ascii_case("nan") || lexeme.eq_ignore_ascii_case("inf") {
            if self.in_steady_state_rhs || !self.model_function_context {
                return self.alloc_number(ident_order);
            }
            let token = if lexeme.eq_ignore_ascii_case("nan") {
                "NAN_CONSTANT"
            } else {
                "INF_CONSTANT"
            };
            self.push_bison(ident_span, format!("syntax error, unexpected {token}"));
            return self.alloc(ExprKind::Error, ident_span);
        }
        if self.in_dynare_block && lexeme == "dsge_prior_weight" {
            self.model.reserved_block_symbol_uses.push(ident_span);
        }
        let word = FunctionWord::classify(lexeme);
        if self.in_steady_state_rhs
            && let Some(token) = self.ss_block_word_token(ident_order)
            && !Self::ss_symbol_token(token)
            && word != FunctionWord::Ordinary
        {
            self.push_bison(ident_span, format!("syntax error, unexpected {token}"));
            return self.alloc(ExprKind::Error, ident_span);
        }
        if (self.in_steady_state_rhs || self.model_function_context)
            && word == FunctionWord::Ordinary
            && !self.at(TokenKind::LParen)
        {
            let (span, unexpected) = self.ss_unexpected_token(self.i);
            self.push_bison(
                span,
                format!("syntax error, unexpected {unexpected}, expecting '('"),
            );
            return self.alloc(ExprKind::Error, ident_span);
        }
        if self.at(TokenKind::Dot)
            && (self.in_steady_state_rhs
                || self.model_function_context
                || self.peek_kind(1) == Some(TokenKind::Ident))
        {
            if self.in_steady_state_rhs || self.model_function_context {
                let mut qualified = lexeme.to_owned();
                let mut span = ident_span;
                while self.at(TokenKind::Dot) {
                    self.advance();
                    if !self.at(TokenKind::Ident)
                        || self
                            .ss_block_word_token(self.i)
                            .is_some_and(|token| !Self::ss_symbol_token(token))
                    {
                        let (bad_span, unexpected) = self.ss_unexpected_token(self.i);
                        self.push_bison(bad_span, format!("syntax error, unexpected {unexpected}"));
                        return self.alloc(ExprKind::Error, span);
                    }
                    let next = self.advance();
                    qualified.push('.');
                    qualified.push_str(self.tokens[next].text(self.src));
                    span.end = self.tokens[next].span.end;
                }
                if self.at(TokenKind::LParen) {
                    let callee = self.intern.intern(&qualified);
                    return self.parse_call(callee, span, ident_order);
                }
                if self.model_function_context {
                    let (bad_span, unexpected) = self.ss_unexpected_token(self.i);
                    self.push_bison(
                        bad_span,
                        format!("syntax error, unexpected {unexpected}, expecting '(' or '.'"),
                    );
                    return self.alloc(ExprKind::Error, span);
                }
                self.retain_fact_receipt("namespace_callback", self.i, Vec::new());
                self.model.namespace_qualified.push((qualified, span));
                let expr = self.alloc(ExprKind::Error, span);
                self.model.namespace_qualified_exprs.insert(expr);
                return expr;
            }
            self.advance();
            let rhs = self.advance();
            let span = Span {
                start: ident_span.start,
                end: self.tokens[rhs].span.end,
            };
            self.retain_fact_receipt("namespace_callback", self.i, Vec::new());
            self.model.namespace_qualified.push((
                format!(
                    "{}.{}",
                    self.intern.get(name),
                    self.tokens[rhs].text(self.src)
                ),
                span,
            ));
            let expr = self.alloc(ExprKind::Error, span);
            self.model.namespace_qualified_exprs.insert(expr);
            return expr;
        }
        let parens = self.at(TokenKind::LParen);
        let timing = parens && self.looks_like_timing();
        let mut kind = if parens && !timing {
            None
        } else {
            self.model.final_symbol_kind(name)
        };
        let becoming_call = parens
            && (!timing
                || kind == Some("external_function")
                || (!self.model_function_context
                    && !self.in_native_assignment
                    && !self.known_with_kind(name, kind)));
        if !self.model_function_context
            && !self.in_native_assignment
            && !becoming_call
            && !self.in_epilogue
            && !word.builtin(self.in_steady_state_rhs)
            && !self.known_with_kind(name, kind)
        {
            let local = crate::engine::language::model::SymbolKind::ModFileLocal;
            self.model.mod_file_locals.push(name);
            self.record_symbol_declaration(name, ident_span, local);
            kind = Some(local.as_str());
        }
        if !parens {
            return self.alloc_read(name, ident_order, None, kind);
        }
        let lexeme = self.intern.get(name);
        if lexeme.eq_ignore_ascii_case("expectation") && self.looks_like_expectation() {
            return self.parse_expectation(ident_span, ident_order);
        }
        if lexeme.eq_ignore_ascii_case("steady_state") {
            return self.parse_steady_state(ident_span, ident_order);
        }
        if let Some(kind) = pac_parser::named_operator_kind(lexeme) {
            return self.parse_named_model_operator(ident_span, name, kind);
        }
        if !becoming_call && !word.builtin(self.in_steady_state_rhs) {
            let suffix = self.parse_signed_int_in_parens();
            self.refuse_ss_variable_call(
                name,
                Span {
                    start: ident_span.start,
                    end: suffix.1.end,
                },
            );
            return self.alloc_read(name, ident_order, Some(suffix), kind);
        }
        self.parse_call(name, ident_span, ident_order)
    }

    fn parse_expectation(&mut self, kw: Span, order: usize) -> ExprId {
        let issues = self.model.parse_issues.len();
        let (shift, _) = self.parse_signed_int_in_parens();
        self.eat(TokenKind::LParen);
        let arg = match self.parse_expr() {
            Some(id) => id,
            None => self.alloc_error(kw),
        };
        let completed = self.at(TokenKind::RParen) && !self.pac_expr_has_error(arg);
        let end = if self.at(TokenKind::RParen) {
            self.bump_span().end
        } else {
            self.expr_span(arg).end
        };
        let id = self.alloc(
            ExprKind::Expectation { shift, arg },
            Span {
                start: kw.start,
                end,
            },
        );
        if completed
            && self.model.parse_issues.len() == issues
            && !self.refused_constructors.contains(&id)
            && !self.in_native_assignment
        {
            self.model.function_calls.push(FunctionCall {
                expr: id,
                callback_order: self.i,
                span: kw,
                order,
            });
        }
        id
    }

    fn parse_steady_state(&mut self, kw: Span, order: usize) -> ExprId {
        let issues = self.model.parse_issues.len();
        self.eat(TokenKind::LParen);
        let arg = match self.parse_expr() {
            Some(id) => id,
            None => self.alloc_error(kw),
        };
        let completed = self.at(TokenKind::RParen) && !self.pac_expr_has_error(arg);
        let end = if self.at(TokenKind::RParen) {
            self.bump_span().end
        } else {
            self.expr_span(arg).end
        };
        let id = self.alloc(
            ExprKind::SteadyState { arg },
            Span {
                start: kw.start,
                end,
            },
        );
        if completed && self.model_function_context && self.model.parse_issues.len() == issues {
            let scope = self.constructor_scope();
            let mut exogenous = self
                .constructors
                .variables(self.constructed[&arg], |name| {
                    self.constructor_locals.get(&(scope, name)).copied()
                })
                .into_iter()
                .filter(|name| {
                    matches!(
                        self.model.final_symbol_kind(*name),
                        Some("varexo" | "varexo_det")
                    ) && !self
                        .model
                        .heterogeneous_in_context(*name, self.model.symbol_context())
                })
                .collect::<Vec<_>>();
            exogenous.sort_by(|left, right| self.intern.get(*left).cmp(self.intern.get(*right)));
            if !exogenous.is_empty() {
                self.refused_constructors.insert(id);
                self.model
                    .constructor_refused_statements
                    .insert(self.model.statements.len());
            }
            self.model.steady_state_actions.push(
                crate::engine::language::model::SteadyStateAction {
                    order: self.i,
                    span: Span {
                        start: kw.start,
                        end,
                    },
                    exogenous,
                },
            );
        }
        if completed
            && self.model.parse_issues.len() == issues
            && !self.refused_constructors.contains(&id)
            && !self.in_native_assignment
        {
            self.model.function_calls.push(FunctionCall {
                expr: id,
                callback_order: self.i,
                span: kw,
                order,
            });
        }
        id
    }

    fn parse_call(&mut self, callee: Name, kw: Span, callee_order: usize) -> ExprId {
        let callee_token = self.i - 1;
        let parse_issues_before = self.model.parse_issues.len();
        let power_refusals_before = self.ungrouped_power_refusals;
        if self.model_function_context
            && self.intern.get(callee).eq_ignore_ascii_case("EXPECTATION")
        {
            self.record_syntax_at(self.i, Some("an integer shift followed by '(expression)'"));
        }
        self.eat(TokenKind::LParen);
        let mut args = Vec::new();
        let builtin = (!self.in_native_assignment)
            .then(|| self.intern.get(callee))
            .filter(|name| {
                is_dynare_expression_builtin(name)
                    || self.model_function_context
                        && matches!(name.to_ascii_lowercase().as_str(), "diff" | "sum")
            });
        let builtin_arity = builtin.map(|name| match name.to_ascii_lowercase().as_str() {
            "max" | "min" => (2, 2),
            "normcdf" | "normpdf" => (1, 3),
            _ => (1, 1),
        });
        let previous_argument_scope = self.in_model_call_args;
        self.in_model_call_args |= self.model_function_context || self.path_context.is_some();
        if (self.in_steady_state_rhs || self.in_model_call_args) && self.at(TokenKind::RParen) {
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected ')'".to_string(),
            );
        }
        if self.in_model_call_args && self.at_expr_stop() && !self.at(TokenKind::RParen) {
            self.refuse_model_argument_syntax();
        }
        if !self.at(TokenKind::RParen) && !self.at_expr_stop() {
            loop {
                if let Some(id) = self.parse_expr() {
                    args.push(id);
                } else {
                    self.refuse_model_argument_syntax();
                }
                if self
                    .path_context
                    .as_ref()
                    .is_some_and(|context| context.failed)
                {
                    while !self.at(TokenKind::Eof)
                        && !self.at(TokenKind::Semi)
                        && !self.at(TokenKind::RParen)
                    {
                        if self.at(TokenKind::LParen) {
                            self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                        } else {
                            self.advance();
                        }
                    }
                    break;
                }
                if self.at(TokenKind::Comma) {
                    if builtin_arity.is_some_and(|(_, maximum)| args.len() == maximum) {
                        if self.model.parse_issues.len() == parse_issues_before
                            && args
                                .iter()
                                .all(|id| !self.refused_constructors.contains(id))
                        {
                            self.push_bison(
                                self.tokens[self.i].span,
                                "syntax error, unexpected COMMA".into(),
                            );
                        }
                        // The grammar refuses this separator before reading
                        // another argument. Recover without constructing it.
                        self.advance();
                        while !self.at(TokenKind::Eof)
                            && !self.at(TokenKind::Semi)
                            && !self.at_block_stop()
                            && !self.at(TokenKind::RParen)
                        {
                            if self.at(TokenKind::LParen) {
                                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                            } else {
                                self.advance();
                            }
                        }
                        break;
                    }
                    self.advance();
                    continue;
                }
                break;
            }
        }
        if self.at(TokenKind::RParen)
            && self.model.parse_issues.len() == parse_issues_before
            && args
                .iter()
                .all(|id| !self.refused_constructors.contains(id))
            && builtin_arity.is_some_and(|(minimum, maximum)| {
                args.len() < minimum || minimum != maximum && args.len() == 2
            })
        {
            self.push_bison(
                self.tokens[self.i].span,
                "syntax error, unexpected ')'".into(),
            );
        }
        if self.in_model_call_args
            && !self.at(TokenKind::RParen)
            && self.model.parse_issues.len() == parse_issues_before
            && !self
                .path_context
                .as_ref()
                .is_some_and(|context| context.failed)
        {
            let (span, unexpected) = self.ss_unexpected_token(self.i);
            self.push_bison(
                span,
                format!("syntax error, unexpected {unexpected}, expecting COMMA or ')'"),
            );
        }
        self.in_model_call_args = previous_argument_scope;
        if self.ungrouped_power_refusals != power_refusals_before {
            return self.alloc_error(kw);
        }
        let closed = self.at(TokenKind::RParen);
        let end = if closed {
            self.bump_span().end
        } else {
            args.last()
                .map(|id| self.expr_span(*id).end)
                .unwrap_or(kw.end)
        };
        if self.path_context.is_none()
            || args
                .iter()
                .all(|id| !self.refused_constructors.contains(id))
        {
            self.refuse_ss_variable_call(
                callee,
                Span {
                    start: kw.start,
                    end,
                },
            );
        }
        if self.model.parse_issues.len() == parse_issues_before {
            self.refuse_model_call(
                callee,
                kw,
                Span {
                    start: kw.start,
                    end,
                },
                args.len(),
            );
        }
        if self.in_epilogue
            && !is_builtin_function(self.intern.get(callee))
            && !self.is_known_symbol(callee)
        {
            self.retain_fact_receipt("epilogue_unknown_call", self.i, Vec::new());
            self.model.epilogue_undeclared_calls.push((callee, kw));
        }
        if self.model_function_context
            && self.implicit_call(callee)
            && !self
                .model
                .external_functions
                .iter()
                .any(|stmt| stmt.name.is_some_and(|(name, _)| name == callee))
        {
            self.record_shape_refusal(ShapeRefuse::official(kw, "external_function", format!("Before using {}() in the model block, you must first declare it via the external_function() statement", self.intern.get(callee))));
        }
        if !self.model_function_context
            && !self.in_native_assignment
            && !self.is_expression_builtin(self.intern.get(callee))
            && !self.is_known_symbol(callee)
            && (self.path_context.is_none()
                || self.model.parse_issues.len() == parse_issues_before
                    && args
                        .iter()
                        .all(|id| !self.refused_constructors.contains(id)))
        {
            self.push_external_function_name(callee);
            self.supplemental_names
                .entry(callee)
                .or_default()
                .implicit_call = true;
            self.record_symbol_declaration(
                callee,
                kw,
                crate::engine::language::model::SymbolKind::ExternalFunction,
            );
            self.retain_last_symbol_occurrence(callee_token);
        }
        let sum_argument = self
            .intern
            .get(callee)
            .eq_ignore_ascii_case("SUM")
            .then(|| {
                (args.len() == 1)
                    .then(|| self.constructors.variable(self.constructed[&args[0]]))
                    .flatten()
                    .map(|(name, timing)| {
                        (
                            name,
                            timing,
                            self.model
                                .symbol_kind_in_context(name, self.model.symbol_context())
                                == Some("var")
                                && self
                                    .model
                                    .heterogeneous_in_context(name, self.model.symbol_context()),
                        )
                    })
            });
        let id = self.alloc(
            ExprKind::Call { callee, args },
            Span {
                start: kw.start,
                end,
            },
        );
        if !self.in_native_assignment
            && closed
            && self.model.parse_issues.len() == parse_issues_before
            && !self.refused_constructors.contains(&id)
        {
            self.model.function_calls.push(FunctionCall {
                expr: id,
                callback_order: self.i,
                span: kw,
                order: callee_order,
            });
        }
        if self.path_context.is_some() {
            self.path_call_refs.insert(
                id,
                crate::engine::language::model::PathReference {
                    symbol_type_context: self.model.symbol_context(),
                    namespace: None,
                    name: callee,
                    span: kw,
                    ident_span: kw,
                    lag_span: None,
                    constructed_lag: None,
                    lag: None,
                    lag_call: false,
                    learnt_in: None,
                    call: true,
                },
            );
        }
        if let Some(argument) = sum_argument {
            self.model.sum_arguments.insert(id, argument);
        }
        id
    }

    fn refuse_model_argument_syntax(&mut self) {
        if self
            .path_context
            .as_ref()
            .is_some_and(|context| context.failed)
        {
            return;
        }
        if self.in_model_call_args || self.path_context.is_some() {
            let (span, unexpected) = self.ss_unexpected_token(self.i);
            self.push_bison(span, format!("syntax error, unexpected {unexpected}"));
            if let Some(context) = &mut self.path_context {
                context.failed = true;
            }
        }
    }

    /// MODEL_EXPRESSION calls use the symbol/function tables at this
    /// parser position. Later declarations and macro source offsets do not
    /// establish the declaration that the official parser sees here.
    fn refuse_model_call(&mut self, callee: Name, span: Span, full_span: Span, nargs: usize) {
        let name = self.intern.get(callee);
        if !self.model_function_context
            || self.is_expression_builtin(name)
            || name.eq_ignore_ascii_case("SUM")
        {
            return;
        }
        if self.is_known_symbol(callee)
            && self.model.final_symbol_kind(callee) != Some("external_function")
        {
            if nargs > 1 {
                self.push_bison(full_span, format!("Symbol {name} is being treated as if it were a function (it is given several arguments)"));
            }
            return;
        }
        // Qualified calls retain the existing editor callee-range warrant.
        // The unqualified grammar's official range includes the argument list.
        let span = if name.contains('.') { span } else { full_span };
        let declaration = self
            .model
            .external_functions
            .iter()
            .rev()
            .find(|stmt| stmt.name.is_some_and(|(declared, _)| declared == callee));
        let message = if let Some(declaration) = declaration {
            (declaration.nargs.unwrap_or(1) as usize != nargs).then(|| {
                format!("The number of arguments passed to {name}() does not match those of a previous call or declaration of this function.")
            })
        } else if self.implicit_call(callee) || self.in_epilogue && !self.is_known_symbol(callee) {
            // Existing implicit-call and epilogue checks own their distinct
            // official sentences.
            None
        } else if self.external_name(callee) {
            Some(format!(
                "Using a derivative of an external function ({name}) in the model block is currently not allowed."
            ))
        } else {
            Some(format!(
                "To use an external function ({name}) within the model block, you must first declare it via the external_function() statement."
            ))
        };
        if let Some(message) = message {
            self.record_shape_refusal(ShapeRefuse::official(span, "external_function", message));
        }
    }

    fn refuse_ss_variable_call(&mut self, name: Name, span: Span) {
        if (self.in_steady_state_rhs || self.path_context.is_some())
            && !is_dynare_expression_builtin(self.intern.get(name))
            && self.is_known_symbol(name)
            && self.model.final_symbol_kind(name) != Some("external_function")
        {
            self.push_bison(
                span,
                format!(
                    "Using variable {} with a lead or a lag is not allowed in this context",
                    self.intern.get(name)
                ),
            );
        }
    }

    fn parse_signed_int_in_parens(&mut self) -> (i32, Span) {
        let start = self.bump_span().start;
        let mut sign = 1i32;
        if self.at(TokenKind::Plus) {
            self.advance();
        } else if self.at(TokenKind::Minus) {
            self.advance();
            sign = -1;
        }
        let index = self.advance();
        let num = &self.tokens[index];
        let mag: i32 = self.lexeme(num).parse().unwrap_or(0);
        let end = if self.at(TokenKind::RParen) {
            self.bump_span().end
        } else {
            num.span.end
        };
        (sign * mag, Span { start, end })
    }

    fn is_known_symbol(&self, name: Name) -> bool {
        self.known_with_kind(name, self.model.final_symbol_kind(name))
    }

    fn known_with_kind(&self, name: Name, kind: Option<&str>) -> bool {
        self.generated_policy_discount == Some(name)
            || kind.is_some()
            || self
                .supplemental_names
                .get(&name)
                .is_some_and(|n| n.predetermined || n.external || n.untyped_locals != 0)
    }

    fn looks_like_timing(&self) -> bool {
        if !self.at(TokenKind::LParen) {
            return false;
        }
        let mut k = 1;
        if matches!(self.peek_kind(k), Some(TokenKind::Plus | TokenKind::Minus)) {
            k += 1;
        }
        match (self.peek_tok(k), self.peek_kind(k + 1)) {
            (Some(num), Some(TokenKind::RParen)) if num.kind == TokenKind::Number => {
                is_integer_lexeme(self.lexeme(num))
            }
            _ => false,
        }
    }

    fn looks_like_expectation(&self) -> bool {
        if !self.at(TokenKind::LParen) {
            return false;
        }
        let mut k = 1;
        if matches!(self.peek_kind(k), Some(TokenKind::Plus | TokenKind::Minus)) {
            k += 1;
        }
        match (
            self.peek_tok(k),
            self.peek_kind(k + 1),
            self.peek_kind(k + 2),
        ) {
            (Some(num), Some(TokenKind::RParen), Some(TokenKind::LParen))
                if num.kind == TokenKind::Number =>
            {
                is_integer_lexeme(self.lexeme(num))
            }
            _ => false,
        }
    }

    fn infix_op(&self) -> Option<(u8, u8, BinOp)> {
        infix_binding(self.tokens.get(self.i)?.kind, self.nonassociative_power)
    }

    fn at_expr_stop(&self) -> bool {
        matches!(
            self.tokens.get(self.i).map(|t| t.kind),
            Some(
                TokenKind::Eof
                    | TokenKind::Semi
                    | TokenKind::Eq
                    | TokenKind::Comma
                    | TokenKind::RParen
                    | TokenKind::RBrack
                    | TokenKind::Perpendicular
            )
        ) || self.at_block_stop()
    }

    fn alloc_number(&mut self, index: usize) -> ExprId {
        use crate::engine::language::lexer::parse_numeric_literal;
        let token = &self.tokens[index];
        let numeric = token.kind == TokenKind::Number;
        let span = token.span;
        let text: Arc<str> = token.text(self.src).into();
        let value = parse_numeric_literal(&text);
        // The constructor consumes the emitted spelling. Written folding
        // may see a macro site at the same offsets, even for one number.
        let written = self.src.get(span.start as usize..span.end as usize);
        let interned = if written == Some(text.as_ref()) {
            value
        } else {
            written.and_then(parse_numeric_literal)
        };
        let id = self.finish_alloc(
            ExprKind::Number,
            span,
            interned,
            Some(Leaf::Number(text.clone(), value)),
        );
        // NaN and Inf are parsed as constant expressions, not numeric tokens.
        if numeric {
            if let Some(value) = value {
                self.model.numeric_literals.insert(id, value);
            }
            // The constructor already owns this spelling in its data tree.
            // Binding targets have no constructor and keep their own token.
            let spelling = match self
                .constructed
                .get(&id)
                .map(|&n| self.constructors.node(n))
            {
                Some(crate::engine::language::constructor::Node::Number(spelling)) => {
                    spelling.clone()
                }
                _ => text,
            };
            self.model.numeric_literal_texts.insert(id, spelling);
        }
        id
    }

    /// A timed identifier and a bare one both retain the exact token order
    /// and symbol kind used to choose between a variable and a call.
    fn alloc_read(
        &mut self,
        name: Name,
        order: usize,
        suffix: Option<(i32, Span)>,
        kind: Option<&'static str>,
    ) -> ExprId {
        let ident_span = self.tokens[order].span;
        let (timing, timing_span) = suffix.map_or((0, None), |(value, span)| (value, Some(span)));
        let span = Span {
            start: ident_span.start,
            end: timing_span.map_or(ident_span.end, |s| s.end),
        };
        self.finish_alloc(
            ExprKind::Ident {
                name,
                timing,
                ident_span,
                timing_span,
            },
            span,
            None,
            Some(Leaf::Read { order, kind }),
        )
    }

    /// Record the callback and decide whether construction is allowed at
    /// that same event. Binding targets do not reach this point.
    fn refuse_read(
        &mut self,
        id: ExprId,
        order: usize,
        kind: Option<&'static str>,
        scope: DataTreeScope,
    ) -> bool {
        let expr = self.model.exprs.get(id);
        let ExprKind::Ident {
            name,
            ident_span,
            timing,
            ..
        } = expr.kind
        else {
            unreachable!("identifier read without an identifier")
        };
        let context = self.model.symbol_context();
        if self.in_steady_state_rhs {
            self.model
                .steady_state_rhs_uses
                .push((name, ident_span, context));
        }
        if self.model_function_context {
            self.model.model_expression_uses.push(
                crate::engine::language::model::ModelExpressionUse {
                    parse_order: order,
                    statement_id: self.model.statements.len(),
                    name,
                    span: ident_span,
                    full_span: expr.span,
                    timing,
                    context,
                    command: self.model_expression_command,
                    scope,
                },
            );
            match kind {
                Some("excluded") => self
                    .model
                    .var_removed_model_uses
                    .push((name, ident_span, self.i)),
                Some("model_local_variable") => {
                    if let Some(reads) = &mut self.model.history.local_reads {
                        reads.push(self.model.model_expression_uses.len() - 1);
                    }
                }
                _ => {}
            }
        }
        if self.path_context.is_some() {
            return kind != Some("parameters");
        }
        if self.model_function_context {
            return matches!(
                kind,
                Some("external_function" | "mod_file_local" | "excluded")
            ) || kind == Some("epilogue") && !self.in_epilogue
                || self.in_epilogue
                    && (kind.is_none()
                        || matches!(kind, Some("varexo" | "varexo_det"))
                        || self.model.heterogeneous_in_context(name, context))
                || kind == Some("varexo_det") && timing != 0
                || self.model_expression_command == "planner_objective"
                    && (timing != 0
                        || kind == Some("model_local_variable")
                        || self.model.heterogeneous_in_context(name, context));
        }
        if self.in_native_assignment {
            return false;
        }
        self.model.outside_expression_callbacks.push(
            crate::engine::language::model::OutsideExpressionCallback {
                name,
                span: ident_span,
                context,
                order: self.i,
            },
        );
        self.model
            .outside_expression_uses
            .push((name, ident_span, context));
        if matches!(kind, Some("trend_var" | "log_trend_var")) {
            self.retain_fact_receipt("trend_outside_callback", self.i, Vec::new());
            self.model.trend_outside_uses.push((name, ident_span));
        }
        let refused = !self
            .model
            .outside_expression_kind_is_valid(name, context, kind);
        if self.in_steady_state_rhs {
            self.steady_state_read_refused |= refused;
        }
        refused
    }

    fn alloc(&mut self, kind: ExprKind, span: Span) -> ExprId {
        debug_assert!(self.in_constructor_target || !matches!(kind, ExprKind::Ident { .. }));
        let interned = match &kind {
            ExprKind::Unary { op, arg } => self.interned_value(*arg).map(|v| match op {
                UnOp::Pos => v,
                UnOp::Neg => -v,
            }),
            ExprKind::Binary { op, lhs, rhs } => {
                let l = self.interned_value(*lhs);
                let r = self.interned_value(*rhs);
                match (*op, l, r) {
                    (BinOp::Add, Some(a), Some(b)) => Some(a + b),
                    (BinOp::Sub, Some(a), Some(b)) => Some(a - b),
                    (BinOp::Mul, Some(a), Some(b)) => Some(a * b),
                    (BinOp::Div, Some(a), Some(b)) if b != 0.0 => Some(a / b),
                    (BinOp::Pow, Some(a), Some(b)) => Some(a.powf(b)),
                    _ => None,
                }
            }
            _ => None,
        };
        self.finish_alloc(kind, span, interned, None)
    }

    fn finish_alloc(
        &mut self,
        kind: ExprKind,
        span: Span,
        interned: Option<f64>,
        leaf: Option<Leaf>,
    ) -> ExprId {
        let interned = interned.filter(|v| v.is_finite());
        let used = self.model.exprs.len();
        if matches!(used, 128 | 2048) {
            self.reserve_expressions(used);
        }
        let id = self.model.exprs.alloc_interned(kind, span, interned);
        if self.in_constructor_target {
            return id;
        }
        self.construct_expr(id, leaf);
        self.note_const_fold_errors(id);
        if self.refused_constructors.contains(&id)
            && let Some(context) = &mut self.path_context
        {
            context.failed = true;
        }
        id
    }

    fn reserve_expressions(&mut self, used: usize) {
        // The example corpus has roughly one expression per two tokens.
        // Allow for denser model bodies, but never grow more than eightfold
        // on a guess. A long native suffix may add no expressions at all.
        let remaining = self.tokens.len().saturating_sub(self.i);
        let additional = (remaining.saturating_mul(3) / 5).min(7 * used);
        self.model.exprs.reserve(additional);
        self.model
            .constructor_receipts
            .reserve_slots(used + additional);
        self.constructed.reserve_slots(used + additional);
        self.constructor_spans.reserve_slots(used + additional);
        self.constructors.reserve(2 * additional / 3);
        self.model
            .model_expression_uses
            .reserve_exact(additional / 2);
    }

    fn interned_value(&self, id: ExprId) -> Option<f64> {
        self.model.exprs.get(id).interned
    }

    fn construct_expr(&mut self, id: ExprId, leaf: Option<Leaf>) {
        let scope = self.constructor_scope();
        self.model.constructor_receipts.insert(
            id,
            ConstructorReceipt {
                scope,
                order: self.i,
                symbols: self.model.symbol_context(),
            },
        );
        let (literal, name_refused) = match leaf {
            Some(Leaf::Number(text, value)) => (Some((text, value)), false),
            Some(Leaf::Read { order, kind }) => (None, self.refuse_read(id, order, kind, scope)),
            None => (None, false),
        };
        let expr = self.model.exprs.get(id);
        // A new literal can change the ordering of interned operands in
        // a later constructor. Other scopes have independent identities.
        if scope == DataTreeScope::General
            && !matches!(
                expr.kind,
                ExprKind::Ident { .. } | ExprKind::Number | ExprKind::Unary { .. }
            )
        {
            self.model.parameter_input_count = self.model.param_assignments.len();
        }
        let written_span = match &expr.kind {
            ExprKind::Binary { lhs, rhs, .. } => Span {
                start: self.constructor_span(*lhs).start,
                end: self.constructor_span(*rhs).end,
            },
            ExprKind::Unary { arg, .. } => Span {
                start: expr.span.start,
                end: self.constructor_span(*arg).end,
            },
            _ => expr.span,
        };
        self.constructor_spans.insert(id, written_span);
        let call_refused = matches!(expr.kind, ExprKind::Call { .. })
            && (self.model.parse_issues.last().is_some_and(|issue| {
                written_span.start <= issue.span.start && issue.span.end <= written_span.end
            }) || self.model.shape_refuses.last().is_some_and(|issue| {
                written_span.start <= issue.span.start && issue.span.end <= written_span.end
            }));
        let refused_child = match &expr.kind {
            ExprKind::Unary { arg, .. }
            | ExprKind::SteadyState { arg }
            | ExprKind::Expectation { arg, .. } => self.refused_constructors.contains(arg),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.refused_constructors.contains(lhs) || self.refused_constructors.contains(rhs)
            }
            ExprKind::Call { args, .. } => args
                .iter()
                .any(|arg| self.refused_constructors.contains(arg)),
            ExprKind::PathNamespace { lag, .. } => {
                lag.is_some_and(|arg| self.refused_constructors.contains(&arg))
                    || self
                        .path_context
                        .as_ref()
                        .is_some_and(|context| context.failed)
            }
            ExprKind::Error => true,
            _ => false,
        };
        let epilogue_operator_refused = self.in_epilogue
            && match &expr.kind {
                ExprKind::Expectation { .. } | ExprKind::SteadyState { .. } => true,
                ExprKind::Call { callee, .. } => {
                    self.intern.get(*callee).eq_ignore_ascii_case("SUM")
                        || !self.is_expression_builtin(self.intern.get(*callee))
                            && !self.is_known_symbol(*callee)
                }
                _ => false,
            };
        let node = if refused_child || name_refused || call_refused || epilogue_operator_refused {
            self.refused_constructors.insert(id);
            self.constructors.opaque(id)
        } else {
            let ident_value = if let ExprKind::Ident { name, .. } = expr.kind {
                self.model_function_context
                    .then(|| {
                        self.constructor_locals
                            .get(&(scope, name))
                            .and_then(|node| self.constructors.value(*node))
                    })
                    .flatten()
            } else {
                None
            };
            self.constructors.construct(
                id,
                &expr.kind,
                &self.constructed,
                literal,
                ConstructorContext { scope, ident_value },
                |name| self.intern.get(name),
            )
        };
        self.constructed.insert(id, node);
    }

    fn constructor_scope(&self) -> DataTreeScope {
        if self.path_context.is_some() {
            DataTreeScope::ShockPaths
        } else if self.in_steady_state_rhs {
            DataTreeScope::SteadyState
        } else if self.in_epilogue {
            DataTreeScope::Epilogue
        } else if self.model_expression_command == "planner_objective" {
            DataTreeScope::Planner(self.model.planner_objective_spans.len())
        } else if self.model_expression_command == "occbin_constraints" {
            DataTreeScope::Occbin(self.model.occbin_constraints_blocks.len())
        } else if self.model_function_context {
            self.constructor_context
        } else {
            DataTreeScope::General
        }
    }

    fn note_const_fold_errors(&mut self, id: ExprId) {
        if self.in_native_assignment || self.refused_constructors.contains(&id) {
            return;
        }
        let span = self.constructor_span(id);
        // Keep the existing logarithm diagnostic scope. Extending E276/E277
        // to all constructor identities is outside this repair.
        if let ExprKind::Call { callee, args } = &self.model.exprs.get(id).kind {
            if args.len() == 1 && self.interned_value(args[0]) == Some(0.0) {
                let name = self.intern.get(*callee);
                let code = if name.eq_ignore_ascii_case("log") || name.eq_ignore_ascii_case("ln") {
                    Some(("E276", "log(0) not defined!"))
                } else if name.eq_ignore_ascii_case("log10") {
                    Some(("E277", "log10(0) not defined!"))
                } else {
                    None
                };
                if let Some((code, message)) = code {
                    self.retain_fact_receipt("constant_fold_callback", self.i, Vec::new());
                    self.model
                        .const_fold_errors
                        .push((span, code, message.into()));
                    self.model
                        .constructor_refused_statements
                        .insert(self.model.statements.len());
                    self.refused_constructors.insert(id);
                }
            }
            return;
        }
        let node = self.constructed[&id];
        if let Some(numerator) = self.constructors.division_numerator(node) {
            let numerator = self
                .constructors
                .display(numerator, |name| self.intern.get(name));
            self.retain_fact_receipt("constant_fold_callback", self.i, Vec::new());
            self.model.const_fold_errors.push((span, "E278", format!(
                "Division by zero when forming ({numerator})/(0); denominator simplified to 0 (possibly after substituting a variable set to 0)."
            )));
            self.model
                .constructor_refused_statements
                .insert(self.model.statements.len());
            self.refused_constructors.insert(id);
        }
    }

    fn alloc_error(&mut self, span: Span) -> ExprId {
        self.alloc(ExprKind::Error, span)
    }

    fn expr_span(&self, id: ExprId) -> Span {
        self.model.exprs.get(id).span
    }

    fn constructor_span(&self, id: ExprId) -> Span {
        self.constructor_spans
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.expr_span(id))
    }

    fn peek_tok(&self, ahead: usize) -> Option<&Token> {
        self.tokens.get(self.i + ahead)
    }

    fn skip_until_semi(&mut self) {
        self.symbol_list_id += 1;
        let mut saw_ident = false;
        let mut opener: Option<String> = None;
        let mut opener_span = Span::default();
        let mut opener_order = self.i;
        let mut saw_datafile = false;
        let mut estimation_data_options = Vec::new();
        let mut stoch_options = None;
        let mut saw_trailing_symbol = false;
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if !saw_ident && self.at(TokenKind::Ident) {
                saw_ident = true;
                let tok = self.tokens[self.i].clone();
                let lex = self.lexeme(&tok).to_string();
                self.record_top_command(&lex, tok.span);
                opener_span = tok.span;
                opener = Some(lex);
                opener_order = self.i;
                self.bump();
                continue;
            }
            if self.at(TokenKind::LParen) {
                let from = self.i;
                self.skip_balanced(TokenKind::LParen, TokenKind::RParen);
                if saw_trailing_symbol {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            self.tokens[from].span,
                            opener.as_deref().unwrap_or("symbol list"),
                            "syntax error, unexpected '('",
                        )
                        .with_parse_order(self.token_origins.order(from)),
                    );
                    continue;
                }
                self.record_deprecated_options_in_range(from, self.i);
                if let Some(cmd) = opener.as_deref() {
                    if handed_option_command(cmd) {
                        let options = self.read_family_options(from, self.i);
                        if options.is_empty() {
                            self.record_shape_refusal(
                                ShapeRefuse::official(
                                    self.tokens[self.i.saturating_sub(1)].span,
                                    cmd,
                                    "syntax error, unexpected ')'",
                                )
                                .with_parse_order(
                                    self.token_origins.order(self.i.saturating_sub(1)),
                                ),
                            );
                        }
                        if let Some(refuse) =
                            crate::engine::language::shape_gate::handed_option_refusal(
                                self.src, cmd, &options,
                            )
                        {
                            self.record_shape_refusal(refuse);
                        }
                    }
                    if cmd.eq_ignore_ascii_case("stoch_simul") {
                        stoch_options = Some((from, self.i));
                    }
                    if crate::engine::language::command_skip::is_pin_statement_keyword(cmd)
                        && self.i > from + 1
                        && self.tokens[self.i - 1].kind == TokenKind::RParen
                    {
                        self.model.format_options.push(opener_order..self.i);
                    }
                    saw_datafile =
                        self.record_skip_command_options(cmd, from, self.i) || saw_datafile;
                    if cmd.eq_ignore_ascii_case("estimation") {
                        estimation_data_options.extend(
                            self.read_family_options(from, self.i)
                                .into_iter()
                                .filter(|option| {
                                    option.name.eq_ignore_ascii_case("datafile")
                                        || option.name.eq_ignore_ascii_case("first_obs")
                                }),
                        );
                    }
                    self.record_option_twice(from, self.i);
                    if !handed_option_command(cmd) {
                        self.record_pinned_option_membership(cmd, from, self.i);
                    }
                    if cmd.eq_ignore_ascii_case("stoch_simul") {
                        self.record_option_commas(cmd, from, self.i);
                        self.record_simple_option_values(cmd, from, self.i);
                    }
                    if cmd.eq_ignore_ascii_case("stoch_simul")
                        || cmd.eq_ignore_ascii_case("estimation")
                    {
                        self.collect_irf_shocks_option(cmd, from, self.i);
                    }
                    if cmd.eq_ignore_ascii_case("extended_path")
                        && self.option_ident_in_range(from, self.i, "periods")
                    {
                        if !self.model.extended_path_has_periods {
                            self.record_bare_setting(
                                "extended_path_has_periods",
                                "periods",
                                from,
                                self.i,
                            );
                        }
                        self.model.extended_path_has_periods = true;
                    }
                }
                continue;
            }
            if self.at(TokenKind::Ident)
                && opener.as_deref().is_some_and(is_trailing_symbol_command)
            {
                let cmd = opener.as_deref().unwrap().to_string();
                let word = self.lexeme(&self.tokens[self.i]).to_string();
                if let Some(message) = reserved_trailing_option_error(&word) {
                    let span = self.tokens[self.i].span;
                    self.record_shape_refusal(
                        ShapeRefuse::official(span, &cmd, message)
                            .with_parse_order(self.token_origins.order(self.i)),
                    );
                    self.bump();
                    continue;
                }
                self.push_command_symbol(&cmd);
                saw_trailing_symbol = true;
                continue;
            }
            if self.at(TokenKind::Eq) && saw_trailing_symbol {
                self.record_shape_refusal(
                    ShapeRefuse::official(
                        self.tokens[self.i].span,
                        opener.as_deref().unwrap_or("symbol list"),
                        "syntax error, unexpected EQUAL",
                    )
                    .with_parse_order(self.token_origins.order(self.i)),
                );
            }
            self.bump();
        }
        // One row per `estimation` statement: 7.1's data gate is per statement and
        // reads the `data` flag in file order, so the gate needs both.
        if opener.as_deref() == Some("estimation") {
            self.model.estimation_statements.push(EstimationStatement {
                span: opener_span,
                has_datafile: saw_datafile,
                data_options: estimation_data_options,
            });
            self.retain_fact_receipt("estimation_data", opener_order, Vec::new());
        }
        if opener.as_deref() == Some("stoch_simul") {
            let end = self
                .tokens
                .get(self.i)
                .map(|token| token.span.end)
                .unwrap_or(opener_span.end);
            self.collect_stoch_simul_request(
                opener_order,
                Span {
                    start: opener_span.start,
                    end,
                },
                stoch_options,
            );
        }
        self.eat(TokenKind::Semi);
    }

    /// Record the extras one catalogued command's `(?)` list carries. Returns
    /// whether this statement listed `datafile=` (only `estimation` asks).
    fn record_skip_command_options(&mut self, opener: &str, from: usize, to: usize) -> bool {
        let mut saw_datafile = false;
        if opener.eq_ignore_ascii_case("model_options")
            && self.option_ident_in_range(from, to, "differentiate_forward_vars")
        {
            if !self.model.differentiate_forward_vars {
                self.record_bare_setting(
                    "differentiate_forward_vars",
                    "differentiate_forward_vars",
                    from,
                    to,
                );
            }
            self.model.differentiate_forward_vars = true;
        }
        self.collect_date_options(opener, from, to);
        if opener.eq_ignore_ascii_case("prior_function")
            || opener.eq_ignore_ascii_case("posterior_function")
        {
            self.model.prior_function_has_parens = true;
        }
        let opts = top_options(&self.tokens, self.src, from, to);
        for opt in &opts {
            if !opt.eq || !date_option_consumer(opener, &opt.ident) {
                continue;
            }
            let Some(value_at) = (from..to.min(self.tokens.len()))
                .find(|&i| self.tokens[i].span.start == opt.value_span.start)
            else {
                continue;
            };
            let Some((_, next)) = self.date_at(value_at) else {
                continue;
            };
            let minus_message = if opener.eq_ignore_ascii_case("plot_shock_decomposition")
                || opener.eq_ignore_ascii_case("initial_condition_decomposition")
            {
                "syntax error, unexpected MINUS, expecting ')'"
            } else {
                "syntax error, unexpected MINUS, expecting COMMA or ')'"
            };
            if let Some(refuse) = self.date_suffix_refusal_at(next, opener, minus_message) {
                self.record_shape_refusal(refuse);
            }
        }
        if opener.eq_ignore_ascii_case("perfect_foresight_setup")
            || opener.eq_ignore_ascii_case("perfect_foresight_with_expectation_errors_setup")
        {
            for opt in &opts {
                if !matches!(
                    opt.ident.to_ascii_lowercase().as_str(),
                    "first_simulation_period" | "last_simulation_period"
                ) {
                    continue;
                }
                let parsed_date = self.model.date_options.iter().any(|row| {
                    row.command.eq_ignore_ascii_case(opener)
                        && row.name.eq_ignore_ascii_case(&opt.ident)
                        && row.span.start == opt.span.start
                });
                if !parsed_date && opt.eq && opt.value_lex.parse::<i64>().is_ok() {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            opt.value_span,
                            opener,
                            "syntax error, unexpected INT_NUMBER, expecting DATE",
                        )
                        .with_parse_order(self.token_origins.order(opt.token_index + 2)),
                    );
                }
            }
        }
        if opener.eq_ignore_ascii_case("histval_file") {
            for opt in &opts {
                let message = if opt.ident.eq_ignore_ascii_case("nobs") {
                    Some("syntax error, unexpected NOBS")
                } else if opt.ident.eq_ignore_ascii_case("last_simulation_period") {
                    Some("syntax error, unexpected LAST_SIMULATION_PERIOD")
                } else {
                    None
                };
                if let Some(message) = message {
                    self.record_shape_refusal(
                        ShapeRefuse::official(opt.span, opener, message)
                            .with_parse_order(self.token_origins.order(opt.token_index)),
                    );
                }
            }
        }
        if is_decomposition_command(opener)
            && self.model.with_epilogue_span.is_none()
            && let Some(opt) = opts
                .iter()
                .find(|o| o.ident.eq_ignore_ascii_case("with_epilogue"))
        {
            self.model.with_epilogue_span = Some(opt.span);
            self.record_setting_receipt(
                "with_epilogue",
                opt.token_index..opt.token_index + 1,
                Some(from..to),
            );
        }
        let mut stmt_estimated = None;
        let mut stmt_calibrated = None;
        for opt in &opts {
            if (opener.eq_ignore_ascii_case("stoch_simul")
                || opener.eq_ignore_ascii_case("estimation"))
                && opt.ident.eq_ignore_ascii_case("partial_information")
                && !opt.eq
            {
                if !self.model.partial_information {
                    self.record_setting_receipt(
                        "partial_information",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                }
                self.model.partial_information = true;
            }
            if opener.eq_ignore_ascii_case("external_function")
                && opt.ident.eq_ignore_ascii_case("name")
                && opt.eq
                && !opt.value_lex.is_empty()
            {
                let id = self.intern.intern(&opt.value_lex);
                self.push_external_function_name(id);
            }
            if opt.ident.eq_ignore_ascii_case("restriction_fname")
                && self.model.restriction_fname_span.is_none()
            {
                self.model.restriction_fname_span = Some(opt.span);
                self.record_setting_receipt(
                    "restriction_fname",
                    opt.token_index..opt.token_index + 1,
                    Some(from..to),
                );
            }
            if opener.eq_ignore_ascii_case("estimation") {
                if opt.ident.eq_ignore_ascii_case("dsge_var") {
                    if opt.eq {
                        if stmt_calibrated.is_none() {
                            stmt_calibrated = Some(opt.span);
                        }
                    } else if stmt_estimated.is_none() {
                        stmt_estimated = Some(opt.span);
                    }
                } else if opt.ident.eq_ignore_ascii_case("dsge_varlag")
                    && self.model.dsge_varlag_span.is_none()
                {
                    self.model.dsge_varlag_span = Some(opt.span);
                    self.record_setting_receipt(
                        "dsge_varlag",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("bayesian_irf")
                    && self.model.bayesian_irf_span.is_none()
                {
                    self.model.bayesian_irf_span = Some(opt.span);
                    self.record_setting_receipt(
                        "bayesian_irf",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("datafile") && opt.eq {
                    saw_datafile = true;
                    if self.model.estimation_datafile_span.is_none() {
                        self.model.estimation_datafile_span = Some(opt.span);
                        self.record_setting_receipt(
                            "estimation_datafile",
                            opt.token_index..opt.token_index + 1,
                            Some(from..to),
                        );
                    }
                } else if opt.ident.eq_ignore_ascii_case("dataseries")
                    && opt.eq
                    && self.model.estimation_dataseries_span.is_none()
                {
                    self.model.estimation_dataseries_span = Some(opt.span);
                    self.record_setting_receipt(
                        "estimation_dataseries",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("mode_file")
                    && opt.eq
                    && self.model.estimation_mode_file_span.is_none()
                {
                    self.model.estimation_mode_file_span = Some(opt.span);
                    self.record_setting_receipt(
                        "estimation_mode_file",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("mh_tune_jscale")
                    && self.model.mh_tune_jscale_span.is_none()
                {
                    self.model.mh_tune_jscale_span = Some(opt.span);
                    self.record_setting_receipt(
                        "mh_tune_jscale",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("mh_jscale")
                    && opt.eq
                    && self.model.mh_jscale_span.is_none()
                {
                    self.model.mh_jscale_span = Some(opt.span);
                    self.record_setting_receipt(
                        "mh_jscale",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("mh_tune_guess")
                    && opt.eq
                    && self.model.mh_tune_guess_span.is_none()
                {
                    self.model.mh_tune_guess_span = Some(opt.span);
                    self.record_setting_receipt(
                        "mh_tune_guess",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("filter_algorithm")
                    && opt.value_lex.eq_ignore_ascii_case("gmf")
                    && self.model.filter_algorithm_gmf_span.is_none()
                {
                    self.model.filter_algorithm_gmf_span = Some(opt.span);
                    self.record_setting_receipt(
                        "filter_algorithm_gmf",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("proposal_approximation")
                    && opt.value_lex.eq_ignore_ascii_case("montecarlo")
                    && self.model.proposal_approximation_montecarlo_span.is_none()
                {
                    self.model.proposal_approximation_montecarlo_span = Some(opt.span);
                    self.record_setting_receipt(
                        "proposal_approximation_montecarlo",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("distribution_approximation")
                    && opt.value_lex.eq_ignore_ascii_case("montecarlo")
                    && self
                        .model
                        .distribution_approximation_montecarlo_span
                        .is_none()
                {
                    self.model.distribution_approximation_montecarlo_span = Some(opt.span);
                    self.record_setting_receipt(
                        "distribution_approximation_montecarlo",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                }
            } else if opener.eq_ignore_ascii_case("sensitivity") {
                if opt.ident.eq_ignore_ascii_case("identification")
                    && opt.eq
                    && opt.value_lex == "1"
                    && self.model.sensitivity_identification_eq_1.is_none()
                {
                    self.model.sensitivity_identification_eq_1 = Some(opt.span);
                    self.record_setting_receipt(
                        "sensitivity_identification_eq_1",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                }
            } else if opener.eq_ignore_ascii_case("identification") {
                if opt.ident.eq_ignore_ascii_case("order") {
                    if let Some(n) = parse_int_lexeme(&opt.value_lex)
                        && self.model.identification_order.is_none()
                    {
                        self.model.identification_order = Some((n, opt.value_span));
                        self.record_setting_receipt(
                            "identification_order",
                            opt.active_tokens.clone(),
                            Some(from..to),
                        );
                    }
                } else if opt.ident.eq_ignore_ascii_case("max_dim_cova_group")
                    && let Some(n) = parse_int_lexeme(&opt.value_lex)
                {
                    self.model.identification_max_dimensions.push((
                        n,
                        opt.value_span,
                        opt.token_index,
                    ));
                    if self.model.max_dim_cova_group.is_none() {
                        self.model.max_dim_cova_group = Some((n, opt.value_span));
                        self.record_setting_receipt(
                            "max_dim_cova_group",
                            opt.active_tokens.clone(),
                            Some(from..to),
                        );
                    }
                }
            } else if opener.eq_ignore_ascii_case("stoch_simul") {
                if opt.ident.eq_ignore_ascii_case("hp_filter")
                    && self.model.stoch_simul_hp_filter.is_none()
                {
                    self.model.stoch_simul_hp_filter = Some(opt.span);
                    self.record_setting_receipt(
                        "stoch_simul_hp_filter",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("one_sided_hp_filter")
                    && self.model.stoch_simul_one_sided_hp_filter.is_none()
                {
                    self.model.stoch_simul_one_sided_hp_filter = Some(opt.span);
                    self.record_setting_receipt(
                        "stoch_simul_one_sided_hp_filter",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                } else if opt.ident.eq_ignore_ascii_case("bandpass_filter")
                    && self.model.stoch_simul_bandpass_filter.is_none()
                {
                    self.model.stoch_simul_bandpass_filter = Some(opt.span);
                    self.record_setting_receipt(
                        "stoch_simul_bandpass_filter",
                        opt.token_index..opt.token_index + 1,
                        Some(from..to),
                    );
                }
            } else if (opener.eq_ignore_ascii_case("prior_function")
                || opener.eq_ignore_ascii_case("posterior_function"))
                && opt.ident.eq_ignore_ascii_case("function")
                && opt.eq
            {
                self.model.prior_function_has_function = true;
            } else if opener.eq_ignore_ascii_case("estimated_params_init")
                && opt.ident.eq_ignore_ascii_case("use_calibration")
                && self.model.estimated_params_init_use_calibration.is_none()
            {
                self.model.estimated_params_init_use_calibration = Some(opt.span);
            }
        }
        if opener.eq_ignore_ascii_case("estimation")
            && (stmt_estimated.is_some() || stmt_calibrated.is_some())
        {
            if self.model.dsge_var_estimated.is_none() {
                self.model.dsge_var_estimated = stmt_estimated;
            }
            if self.model.dsge_var_calibrated.is_none() {
                self.model.dsge_var_calibrated = stmt_calibrated;
            }
            self.model
                .estimation_dsge_var_stmts
                .push(EstimationDsgeVarStmt {
                    estimated: stmt_estimated,
                    calibrated: stmt_calibrated,
                });
        }
        saw_datafile
    }

    fn record_policy_option_flags(&mut self, command: PolicyCommand, from: usize, to: usize) {
        if command != PolicyCommand::DiscretionaryPolicy || self.model.discretionary_order.is_some()
        {
            return;
        }
        for opt in top_options(&self.tokens, self.src, from, to) {
            if opt.ident.eq_ignore_ascii_case("order")
                && let Some(n) = parse_int_lexeme(&opt.value_lex)
            {
                self.model.discretionary_order = Some((n, opt.value_span));
                self.record_setting_receipt(
                    "discretionary_order",
                    opt.active_tokens.clone(),
                    Some(from..to),
                );
                break;
            }
        }
    }

    fn record_setting_receipt(
        &mut self,
        name: &'static str,
        tokens: std::ops::Range<usize>,
        option_list: Option<std::ops::Range<usize>>,
    ) {
        self.model.setting_receipts.insert(
            name,
            crate::engine::language::model::SettingReceipt {
                tokens,
                option_list,
            },
        );
    }

    fn retain_fact_receipt(
        &mut self,
        role: &'static str,
        parse_order: usize,
        claims: Vec<std::ops::Range<usize>>,
    ) {
        self.model.fact_receipts.entry(role).or_default().push(
            crate::engine::language::model::RetainedFactReceipt {
                parse_order,
                claims,
            },
        );
    }

    fn record_bare_setting(&mut self, field: &'static str, option: &str, from: usize, to: usize) {
        if let Some(index) = (from..to.min(self.tokens.len())).find(|&index| {
            self.tokens[index].kind == TokenKind::Ident
                && self.tokens[index]
                    .text(self.src)
                    .eq_ignore_ascii_case(option)
        }) {
            self.record_setting_receipt(field, index..index + 1, Some(from..to));
        }
    }

    fn collect_trailing_symbols(&mut self, command: &str) {
        self.symbol_list_id += 1;
        while !self.at(TokenKind::Semi) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::Ident) {
                self.push_command_symbol(command);
            } else {
                self.bump();
            }
        }
    }

    fn push_command_symbol(&mut self, command: &str) {
        let parse_order = self.i;
        let tok = self.tokens[self.i].clone();
        let lex = self.lexeme(&tok).to_string();
        let span = tok.span;
        self.bump();
        let name = self.intern.intern(&lex);
        self.model.command_symbols.push(CommandSymbol {
            // 7.1 names the command in its sentence with its own lowercase word:
            // `STOCH_SIMUL z;` prints `stoch_simul: Variable z was not declared.`
            command: command.to_ascii_lowercase(),
            name,
            span,
            parse_order,
            list_id: self.symbol_list_id,
        });
    }

    fn record_deprecated_option_ident(&mut self, lex: &str, span: Span) {
        let option = if lex.eq_ignore_ascii_case("aim_solver") {
            DeprecatedOption::AimSolver
        } else if lex.eq_ignore_ascii_case("bytecode") {
            DeprecatedOption::Bytecode
        } else {
            return;
        };
        self.model.deprecated_option_spans.push((option, span));
    }

    fn record_deprecated_options_in_range(&mut self, from: usize, to: usize) {
        let hits: Vec<(String, Span)> = self.tokens[from..to.min(self.tokens.len())]
            .iter()
            .filter(|t| t.kind == TokenKind::Ident)
            .map(|t| (t.text(self.src).to_string(), t.span))
            .collect();
        for (lex, span) in hits {
            self.record_deprecated_option_ident(&lex, span);
        }
    }

    fn record_option_twice(&mut self, from: usize, to: usize) {
        let opts = top_options(&self.tokens, self.src, from, to);
        let mut seen: HashMap<String, Span> = HashMap::new();
        for opt in opts {
            let key = opt.ident.to_ascii_lowercase();
            if let Entry::Vacant(e) = seen.entry(key) {
                e.insert(opt.span);
            } else {
                self.retain_fact_receipt(
                    "option_duplicate_callback",
                    opt.active_tokens.end,
                    vec![opt.active_tokens.clone()],
                );
                self.model.option_twice.push((opt.ident, opt.span));
            }
        }
    }

    /// Membership comes from the pinned grammar, not the completion catalog.
    /// Dedicated family parsers continue to own their stricter value checks.
    fn record_pinned_option_membership(&mut self, command: &str, from: usize, to: usize) {
        for opt in top_options(&self.tokens, self.src, from, to) {
            if crate::engine::language::pinned_options::allows(command, &opt.ident) != Some(false) {
                continue;
            }
            self.record_shape_refusal(
                ShapeRefuse::official(
                    opt.span,
                    command,
                    format!(
                        "syntax error, unexpected option '{}' in '{command}'",
                        opt.ident
                    ),
                )
                .with_parse_order(self.token_origins.order(opt.token_index)),
            );
        }
    }

    fn record_option_commas(&mut self, command: &str, from: usize, to: usize) {
        let options = top_options(&self.tokens, self.src, from, to);
        if command == "external_function" {
            for index in from..to {
                if self.tokens[index].kind != TokenKind::Comma {
                    continue;
                }
                let previous = self.tokens[index.saturating_sub(1)].kind;
                let next = self.tokens.get(index + 1);
                let refused = if matches!(previous, TokenKind::LParen | TokenKind::Comma) {
                    Some(&self.tokens[index])
                } else {
                    next.filter(|token| matches!(token.kind, TokenKind::Comma | TokenKind::RParen))
                };
                if let Some(token) = refused {
                    let refused_at = if matches!(previous, TokenKind::LParen | TokenKind::Comma) {
                        index
                    } else {
                        index + 1
                    };
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            token.span,
                            command,
                            "syntax error, empty option in 'external_function'",
                        )
                        .with_parse_order(self.token_origins.order(refused_at)),
                    );
                }
            }
        }
        if options.len() < 2 {
            return;
        }
        let mut depth = 0i32;
        let mut brackets = 0i32;
        let mut commas = Vec::new();
        for (index, token) in self.tokens[from..to].iter().enumerate() {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                TokenKind::LBrack => brackets += 1,
                TokenKind::RBrack => brackets -= 1,
                TokenKind::Comma if depth == 1 && brackets == 0 => commas.push(from + index),
                _ => {}
            }
        }
        for pair in options.windows(2) {
            if commas
                .iter()
                .any(|comma| *comma > pair[0].token_index && *comma < pair[1].token_index)
            {
                continue;
            }
            self.record_shape_refusal(
                ShapeRefuse::official(
                    pair[1].span,
                    command,
                    format!(
                        "syntax error, expected ',' before option '{}' in '{command}'",
                        pair[1].ident
                    ),
                )
                .with_parse_order(self.token_origins.order(pair[1].token_index)),
            );
        }
    }

    fn estimated_remove_row_spelled(&self, from: usize, to: usize) -> bool {
        let row = &self.tokens[from..to];
        if row.is_empty() || row[0].kind != TokenKind::Ident {
            return false;
        }
        match row[0].text(self.src).to_ascii_lowercase().as_str() {
            "stderr" | "skew" => row.len() == 2 && row[1].kind == TokenKind::Ident,
            "corr" => {
                row.len() == 4
                    && row[1].kind == TokenKind::Ident
                    && row[2].kind == TokenKind::Comma
                    && row[3].kind == TokenKind::Ident
            }
            _ => row.len() == 1,
        }
    }

    /// Primitive value productions that are unambiguous in the token scan.
    /// Lists, expressions, named words, and options with alternative productions
    /// remain with their dedicated parser or quiet until represented exactly.
    fn record_simple_option_values(&mut self, command: &str, from: usize, to: usize) {
        let options = top_options(&self.tokens, self.src, from, to);
        let value_ends: Vec<usize> = options
            .iter()
            .skip(1)
            .map(|next| next.token_index)
            .chain([to])
            .collect();
        for (opt, value_end) in options.into_iter().zip(value_ends) {
            let name = opt.ident.to_ascii_lowercase();
            let shape = if command.eq_ignore_ascii_case("external_function") {
                match name.as_str() {
                    "nargs" => Some("integer"),
                    "name" => Some("filename"),
                    "first_deriv_provided" | "second_deriv_provided" => Some("filename_or_flag"),
                    _ => None,
                }
            } else if command.eq_ignore_ascii_case("model") {
                match name.as_str() {
                    "block" | "bytecode" | "use_dll" | "no_static" | "linear" => Some("flag"),
                    "mfs" | "static_mfs" => Some("integer"),
                    "cutoff" | "balanced_growth_test_tol" => Some("nonnegative"),
                    _ => None,
                }
            } else {
                match name.as_str() {
                    "aim_solver"
                    | "analytical_girf"
                    | "contemporaneous_correlation"
                    | "diagonal_only"
                    | "emas_girf"
                    | "irf_in_percent"
                    | "k_order_solver"
                    | "loglinear"
                    | "nocorr"
                    | "nodecomposition"
                    | "nodisplay"
                    | "nofunctions"
                    | "nograph"
                    | "nomodelsummary"
                    | "nomoments"
                    | "noprint"
                    | "partial_information"
                    | "print"
                    | "pruning"
                    | "relative_irf"
                    | "spectral_density"
                    | "stderr_multiples"
                    | "tex" => Some("flag"),
                    "ar"
                    | "dr_cycle_reduction_maxiter"
                    | "dr_logarithmic_reduction_maxiter"
                    | "drop"
                    | "emas_drop"
                    | "emas_max_iter"
                    | "filtered_theoretical_moments_grid"
                    | "irf"
                    | "order"
                    | "periods"
                    | "replic"
                    | "simul_replic"
                    | "solve_algo" => Some("integer"),
                    "dr_cycle_reduction_tol"
                    | "dr_display_tol"
                    | "dr_logarithmic_reduction_tol"
                    | "emas_tolf"
                    | "hp_filter"
                    | "irf_plot_threshold"
                    | "one_sided_hp_filter"
                    | "qz_criterium"
                    | "qz_zero_threshold" => Some("nonnegative"),
                    _ => None,
                }
            };
            let value = if opt.eq {
                self.complete_option_value(&opt, value_end)
            } else {
                &[][..]
            };
            let fits = match shape {
                Some("flag") => !opt.eq,
                Some("integer") => {
                    opt.eq
                        && value.len() == 1
                        && value[0].kind == TokenKind::Number
                        && value[0].text(self.src).bytes().all(|b| b.is_ascii_digit())
                }
                Some("nonnegative") => opt.eq && self.pinned_nonnegative_value(value),
                Some("filename") => opt.eq && pinned_filename_value(value),
                Some("filename_or_flag") => !opt.eq || pinned_filename_value(value),
                _ => true,
            };
            if !fits {
                if matches!(shape, Some("integer"))
                    && value
                        .first()
                        .is_some_and(|token| token.kind == TokenKind::Minus)
                {
                    self.record_shape_refusal(
                        ShapeRefuse::official(
                            value[0].span,
                            command,
                            "syntax error, unexpected MINUS, expecting INT_NUMBER",
                        )
                        .with_parse_order(self.token_origins.order(opt.token_index + 2)),
                    );
                    continue;
                }
                self.record_shape_refusal(
                    ShapeRefuse::official(
                        opt.span,
                        command,
                        format!(
                            "syntax error, invalid value for option '{}' in '{command}'",
                            opt.ident
                        ),
                    )
                    .with_parse_order(self.token_origins.order(opt.token_index)),
                );
            }
        }
    }

    /// A primitive production consumes one entire value token. Stop only at
    /// the option-list comma or close, never after the first numeric token.
    fn complete_option_value<'b>(&'b self, opt: &TopOption, to: usize) -> &'b [Token] {
        let start = opt.token_index + 2;
        if start >= to
            || self.tokens.get(opt.token_index + 1).map(|t| t.kind) != Some(TokenKind::Eq)
        {
            return &[];
        }
        let mut parens = 0i32;
        let mut brackets = 0i32;
        let mut end = start;
        while end < to {
            match self.tokens[end].kind {
                TokenKind::LParen => parens += 1,
                TokenKind::LBrack => brackets += 1,
                TokenKind::RBrack => brackets -= 1,
                TokenKind::RParen if parens == 0 => break,
                TokenKind::RParen => parens -= 1,
                TokenKind::Comma if parens == 0 && brackets == 0 => break,
                _ => {}
            }
            end += 1;
        }
        &self.tokens[start..end]
    }

    /// Dynare's `INT_NUMBER | FLOAT_NUMBER` lexer spelling. This is lexical:
    /// `1e400` is accepted even when it exceeds a finite f64. The local lexer
    /// can split `1.`, `1d3`, or `1.2D3`, so join only touching numeric pieces.
    fn pinned_nonnegative_value(&self, tokens: &[Token]) -> bool {
        if tokens.is_empty()
            || tokens.iter().any(|token| {
                !matches!(
                    token.kind,
                    TokenKind::Number
                        | TokenKind::Ident
                        | TokenKind::Dot
                        | TokenKind::Plus
                        | TokenKind::Minus
                )
            })
            || tokens
                .windows(2)
                .any(|pair| pair[0].span.end != pair[1].span.start)
        {
            return false;
        }
        let text = tokens
            .iter()
            .map(|token| token.text(self.src))
            .collect::<String>();
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let before_dot = i;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            let after_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if before_dot == 0 && i == after_start {
                return false;
            }
        } else if before_dot == 0 {
            return false;
        }
        if i < bytes.len() && matches!(bytes[i], b'e' | b'E' | b'd' | b'D') {
            i += 1;
            if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                i += 1;
            }
            let digits_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == digits_start {
                return false;
            }
        }
        i == bytes.len()
    }

    /// The same check on already-parsed rows. 7.1 counts one `name=value` per
    /// option, so a name inside a bracketed value (`parameters=[alpha, alpha]`) is
    /// not a repeat, while two options with the same name are.
    fn record_parsed_option_twice(&mut self, options: &[FamilyOption]) {
        let mut seen: HashMap<String, ()> = HashMap::new();
        for opt in options {
            let key = opt.name.to_ascii_lowercase();
            if seen.insert(key, ()).is_none() {
                continue;
            }
            self.retain_fact_receipt(
                "option_duplicate_callback",
                opt.active_tokens.end,
                vec![opt.active_tokens.clone()],
            );
            self.model.option_twice.push((opt.name.clone(), opt.span));
        }
    }

    /// Record the statement when its option list is outside every production the
    /// grammar gives that command. 7.1's parser stops on the offending token, so
    /// the refuse points at the option's own name (or at the list's own token when
    /// the list is empty or missing).
    fn record_option_shape_refuse(
        &mut self,
        command: &str,
        options: &[FamilyOption],
        open_i: usize,
    ) {
        let Some(table) = crate::engine::language::shape_gate::command_options(command) else {
            return;
        };
        if options.is_empty() {
            // `name()` — the grammar's list needs at least one option.
            let at = self.tokens[open_i].span;
            self.record_shape_refusal(
                ShapeRefuse::new(at, command, "at least one option")
                    .with_parse_order(self.token_origins.order(open_i)),
            );
            return;
        }
        if let Some(refuse) =
            crate::engine::language::shape_gate::option_refusal(self.src, command, options, table)
        {
            self.record_shape_refusal(refuse);
        }
    }

    fn skip_balanced(&mut self, open: TokenKind, close: TokenKind) -> Span {
        let start = self.bump().span.start;
        let mut depth = 1;
        while !self.at(TokenKind::Eof) {
            if self.at(open) {
                depth += 1;
                self.bump();
            } else if self.at(close) {
                depth -= 1;
                let tok = self.bump();
                if depth == 0 {
                    return Span {
                        start,
                        end: tok.span.end,
                    };
                }
            } else {
                self.bump();
            }
        }
        Span {
            start,
            end: self.current_start(),
        }
    }

    fn record_top_command(&mut self, lex: &str, span: Span) {
        if lex.eq_ignore_ascii_case("simul") {
            self.model.simul_spans.push(span);
            return;
        }
        let dest = if lex.eq_ignore_ascii_case("identification") {
            &mut self.model.identification_span
        } else if lex.eq_ignore_ascii_case("perfect_foresight_solver") {
            &mut self.model.perfect_foresight_solver_span
        } else if lex.eq_ignore_ascii_case("perfect_foresight_with_expectation_errors_solver") {
            &mut self.model.pfee_solver_span
        } else if lex.eq_ignore_ascii_case("extended_path") {
            &mut self.model.extended_path_span
        } else if lex.eq_ignore_ascii_case("method_of_moments") {
            &mut self.model.method_of_moments_span
        } else if lex.eq_ignore_ascii_case("sensitivity") {
            &mut self.model.sensitivity_span
        } else if lex.eq_ignore_ascii_case("check") {
            &mut self.model.check_span
        } else if lex.eq_ignore_ascii_case("steady") {
            &mut self.model.steady_span
        } else if lex.eq_ignore_ascii_case("stoch_simul") {
            &mut self.model.stoch_simul_span
        } else if lex.eq_ignore_ascii_case("estimation") {
            &mut self.model.estimation_span
        } else if lex.eq_ignore_ascii_case("calib_smoother") {
            &mut self.model.calib_smoother_span
        } else if lex.eq_ignore_ascii_case("perfect_foresight_setup") {
            &mut self.model.perfect_foresight_setup_span
        } else if lex.eq_ignore_ascii_case("perfect_foresight_with_expectation_errors_setup") {
            &mut self.model.pfee_setup_span
        } else if lex.eq_ignore_ascii_case("write_latex_steady_state_model") {
            &mut self.model.write_latex_steady_state_model_span
        } else if lex.eq_ignore_ascii_case("prior_function") {
            &mut self.model.prior_function_span
        } else if lex.eq_ignore_ascii_case("posterior_function") {
            &mut self.model.posterior_function_span
        } else {
            return;
        };
        if dest.is_none() {
            *dest = Some(span);
        }
    }

    fn record_model_option_flags(&mut self, from: usize, to: usize) {
        let hits: Vec<(usize, String, Span)> = self.tokens[from..to.min(self.tokens.len())]
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == TokenKind::Ident)
            .map(|(index, t)| (from + index, t.text(self.src).to_string(), t.span))
            .collect();
        for (index, lex, span) in hits {
            if lex.eq_ignore_ascii_case("use_dll") && self.model.use_dll_span.is_none() {
                self.model.use_dll_span = Some(span);
                self.record_setting_receipt("use_dll", index..index + 1, Some(from..to));
            } else if lex.eq_ignore_ascii_case("no_static") && self.model.no_static_span.is_none() {
                self.model.no_static_span = Some(span);
                self.record_setting_receipt("no_static", index..index + 1, Some(from..to));
            } else if lex.eq_ignore_ascii_case("block") && self.model.model_block_option.is_none() {
                self.model.model_block_option = Some(span);
                self.record_setting_receipt("model_block_option", index..index + 1, Some(from..to));
            } else if lex.eq_ignore_ascii_case("differentiate_forward_vars") {
                if !self.model.differentiate_forward_vars {
                    self.record_setting_receipt(
                        "differentiate_forward_vars",
                        index..index + 1,
                        Some(from..to),
                    );
                }
                self.model.differentiate_forward_vars = true;
            }
        }
    }

    fn option_ident_in_range(&self, from: usize, to: usize, name: &str) -> bool {
        self.tokens[from..to.min(self.tokens.len())]
            .iter()
            .any(|t| t.kind == TokenKind::Ident && t.text(self.src).eq_ignore_ascii_case(name))
    }

    fn record_skipped_block_opener(&mut self) {
        let tok = self.tokens[self.i].clone();
        let lex = self.lexeme(&tok).to_string();
        if lex.eq_ignore_ascii_case("shock_paths") && self.model.shock_paths_span.is_none() {
            self.model.shock_paths_span = Some(tok.span);
        } else if lex.eq_ignore_ascii_case("perfect_foresight_controlled_paths")
            && self.model.perfect_foresight_controlled_paths_span.is_none()
        {
            self.model.perfect_foresight_controlled_paths_span = Some(tok.span);
        }
    }

    fn at(&self, kind: TokenKind) -> bool {
        if self.cancelled() {
            return kind == TokenKind::Eof;
        }
        self.tokens.get(self.i).is_some_and(|t| t.kind == kind)
    }

    /// Blocks the grammar hands to `… END ';'` and this parser does not read. Every
    /// pin `DYNARE_BLOCK` opener that no other branch parses belongs here, or its
    /// body rows fall through to the top-level statement walk: a `priors;` row is a
    /// bare name, and a declared head before `;` reads as a statement a top-level
    /// recogniser would then refuse on a file 7.1 accepts.
    fn at_skipped_block(&self) -> bool {
        const BLOCKS: &[&str] = &[
            "pac_target_info",
            "priors",
            "deterministic_trends",
            "verbatim",
        ];
        BLOCKS.iter().any(|kw| {
            self.at_ident_ci(kw)
                && (*kw != "verbatim" || {
                    let tok = &self.tokens[self.i];
                    let source = tok
                        .emitted
                        .as_ref()
                        .map_or(self.src, |t| t.source.text.as_str());
                    let start = tok
                        .emitted
                        .as_ref()
                        .map_or(tok.span.start, |t| t.span.start)
                        as usize;
                    crate::engine::language::native_line::verbatim_opener(source, start)
                })
        })
    }

    fn at_ident(&self, name: &str) -> bool {
        self.at(TokenKind::Ident) && self.lexeme(&self.tokens[self.i]).eq_ignore_ascii_case(name)
    }

    fn at_ident_ci(&self, name: &str) -> bool {
        self.at_ident(name)
    }

    fn peek_kind(&self, ahead: usize) -> Option<TokenKind> {
        self.tokens.get(self.i + ahead).map(|t| t.kind)
    }

    fn current_start(&self) -> u32 {
        self.tokens
            .get(self.i)
            .map(|t| t.span.start)
            .unwrap_or(self.src.len() as u32)
    }

    /// Return the consumed index. Expression readers borrow spellings and
    /// copy spans without cloning an emitted string or its source handle.
    fn advance(&mut self) -> usize {
        if self.cancelled() {
            self.i = self.tokens.len().saturating_sub(1);
            return self.i;
        }
        let index = self.i;
        if self.tokens[index].kind != TokenKind::Eof {
            self.i += 1;
        }
        index
    }

    fn bump_span(&mut self) -> Span {
        let index = self.advance();
        self.tokens[index].span
    }

    fn bump(&mut self) -> Token {
        #[cfg(test)]
        COPIED_TOKENS.update(|n| n + 1);
        let index = self.advance();
        self.tokens[index].clone()
    }

    fn eat(&mut self, kind: TokenKind) {
        if self.at(kind) {
            self.advance();
        }
    }

    fn lexeme<'a>(&'a self, tok: &'a Token) -> &'a str {
        tok.text(self.src)
    }

    fn constructed_complementarity(&self, id: ExprId) -> Option<ComplementarityTriple> {
        use crate::engine::language::constructor::ComplementarityMatch;
        let root = self.constructed[&id];
        let context = self.model.symbol_context();
        let scope = self.constructor_scope();
        let result = self.constructors.complementarity(
            root,
            |name| {
                self.model.symbol_kind_in_context(name, context) == Some("var")
                    && match scope {
                        DataTreeScope::Heterogeneous(dimension) => {
                            self.model.heterogeneous_in_context(name, context)
                                && self.model.endogenous.iter().any(|decl| {
                                    decl.name == name
                                        && decl.symbol_type_context.index() <= context.index()
                                        && decl
                                            .heterogeneity
                                            .is_some_and(|(declared, _)| declared == dimension)
                                })
                        }
                        _ => !self.model.heterogeneous_in_context(name, context),
                    }
            },
            |bound| {
                self.constructors
                    .variables(bound, |name| {
                        self.constructor_locals.get(&(scope, name)).copied()
                    })
                    .into_iter()
                    .any(|name| {
                        !self.model.heterogeneous_in_context(name, context)
                            && matches!(
                                self.model.symbol_kind_in_context(name, context),
                                Some("var" | "varexo" | "varexo_det")
                            )
                    })
            },
        );
        let ComplementarityMatch::Triple(name) = result else {
            return None;
        };
        if let Some(written) = self.match_complementarity(id) {
            return Some(written);
        }
        let (lower, upper) = self.constructors.complementarity_bounds(root, name);
        let text = |node| {
            self.constructors
                .display(node, |symbol| self.intern.get(symbol))
        };
        Some(ComplementarityTriple {
            variable: self.intern.get(name).to_string(),
            lower_bound: lower.map(text),
            upper_bound: upper.map(text),
        })
    }

    fn match_complementarity(&self, id: ExprId) -> Option<ComplementarityTriple> {
        let ExprKind::Binary { op, lhs, rhs } = &self.model.exprs.get(id).kind else {
            return None;
        };
        let op = *op;
        let lhs = *lhs;
        let rhs = *rhs;
        if !is_cmp(op) {
            return None;
        }
        if let ExprKind::Binary {
            op: inner_op,
            lhs: inner_l,
            rhs: inner_r,
        } = &self.model.exprs.get(lhs).kind
        {
            let inner_op = *inner_op;
            let inner_l = *inner_l;
            let inner_r = *inner_r;
            if is_cmp(inner_op) {
                if !same_cmp_dir(inner_op, op) {
                    return None;
                }
                if self.is_endo_now(inner_r)
                    && self.is_constant_bound(inner_l)
                    && self.is_constant_bound(rhs)
                {
                    let variable = self.endo_name(inner_r);
                    let (lower, upper) = if is_less(op) {
                        (self.bound_text(inner_l), self.bound_text(rhs))
                    } else {
                        (self.bound_text(rhs), self.bound_text(inner_l))
                    };
                    return Some(ComplementarityTriple {
                        variable,
                        lower_bound: Some(lower),
                        upper_bound: Some(upper),
                    });
                }
                return None;
            }
        }
        if self.is_endo_now(lhs) && self.is_constant_bound(rhs) {
            let bound = self.bound_text(rhs);
            let (lower_bound, upper_bound) = if is_greater(op) {
                (Some(bound), None)
            } else {
                (None, Some(bound))
            };
            return Some(ComplementarityTriple {
                variable: self.endo_name(lhs),
                lower_bound,
                upper_bound,
            });
        }
        if self.is_constant_bound(lhs) && self.is_endo_now(rhs) {
            let bound = self.bound_text(lhs);
            let (lower_bound, upper_bound) = if is_greater(op) {
                (None, Some(bound))
            } else {
                (Some(bound), None)
            };
            return Some(ComplementarityTriple {
                variable: self.endo_name(rhs),
                lower_bound,
                upper_bound,
            });
        }
        None
    }

    fn is_endo_now(&self, id: ExprId) -> bool {
        match &self.model.exprs.get(id).kind {
            ExprKind::Ident { name, timing, .. } if *timing == 0 => {
                self.model.endogenous.iter().any(|d| d.name == *name)
            }
            _ => false,
        }
    }

    fn is_constant_bound(&self, id: ExprId) -> bool {
        !self.model.exprs.walk_idents(id).any(|r| {
            self.model.endogenous.iter().any(|d| d.name == r.name)
                || self.model.exogenous.iter().any(|d| d.name == r.name)
                || self
                    .model
                    .deterministic_exogenous
                    .iter()
                    .any(|d| d.name == r.name)
        })
    }

    fn bound_text(&self, id: ExprId) -> String {
        let span = self.model.exprs.get(id).span;
        let start = span.start as usize;
        let end = (span.end as usize).min(self.src.len());
        if start >= end || start > self.src.len() {
            return String::new();
        }
        collapse_ws(&self.src[start..end]).into_owned()
    }

    fn endo_name(&self, id: ExprId) -> String {
        match &self.model.exprs.get(id).kind {
            ExprKind::Ident { name, .. } => self.intern.get(*name).to_string(),
            _ => String::new(),
        }
    }
}

#[cfg(test)]
mod ordinary_request_cancellation_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn cancellation_exits_an_ordinary_model_body_after_work_starts() {
        // Guards a stop being observed only before macro expansion or after all
        // ordinary equations have already been parsed.
        let text = format!("var y;model;\n{}end;", "y=1;\n".repeat(2000));
        let flag = Arc::new(AtomicBool::new(false));
        crate::engine::control::cancel_after(&flag, 1000);
        let stopped = parse_expanded_controlled(
            &text,
            tokenize(&text),
            Some(flag.clone()),
            Default::default(),
        );
        assert!(flag.load(Ordering::Relaxed));
        assert!(
            !stopped.equations.is_empty(),
            "ordinary parsing must have started"
        );
        assert!(stopped.equations.len() < 2000);
        assert_eq!(parse(&text).equations.len(), 2000);
    }

    #[test]
    fn default_candidate_reparse_inherits_the_active_request_flag() {
        // Guards shared Rename's default expanded-token reparse continuing
        // after its owning MCP worker has been cancelled.
        let text = format!("var y;model;\n{}end;", "y=1;\n".repeat(2000));
        let flag = Arc::new(AtomicBool::new(false));
        crate::engine::control::cancel_after(&flag, 1000);
        let result = crate::engine::control::run(Some(flag.clone()), || {
            let stopped = parse_expanded(&text, tokenize(&text));
            assert!(!stopped.equations.is_empty());
            assert!(stopped.equations.len() < 2000);
        });
        assert_eq!(result, Err(crate::engine::control::Cancelled));
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(parse(&text).equations.len(), 2000);
    }
}

fn skip_balanced_tokens(
    tokens: &[Token],
    mut i: usize,
    open: TokenKind,
    close: TokenKind,
) -> usize {
    if i >= tokens.len() || tokens[i].kind != open {
        return i;
    }
    let mut depth = 1;
    i += 1;
    while i < tokens.len() && depth > 0 {
        if tokens[i].kind == open {
            depth += 1;
        } else if tokens[i].kind == close {
            depth -= 1;
        }
        i += 1;
    }
    i
}

fn next_ident(tokens: &[Token], src: &str, mut i: usize, end_i: usize) -> Option<(String, usize)> {
    while i < end_i && tokens[i].kind == TokenKind::Comma {
        i += 1;
    }
    if i >= end_i || tokens[i].kind != TokenKind::Ident {
        return None;
    }
    Some((tokens[i].text(src).to_string(), i + 1))
}

#[cfg(test)]
thread_local! {
pub(crate) static CHECKED_SEPARATORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
pub(crate) static BLOCK_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn complete_block_ranges(tokens: &[Token], src: &str) -> Vec<Span> {
    #[cfg(test)]
    BLOCK_SCANS.update(|n| n + 1);
    crate::engine::language::command_skip::block_ranges(tokens, src, |_, name, _| {
        BLOCK_OPENERS
            .iter()
            .any(|key| name.eq_ignore_ascii_case(key))
    })
}

fn inside_span(offset: u32, ranges: &[Span]) -> bool {
    ranges.iter().any(|r| offset >= r.start && offset < r.end)
}

fn at_line_start_ident(src: &str, span: Span) -> bool {
    let prefix = src[..span.start as usize].trim_end_matches([' ', '\t']);
    prefix.is_empty() || prefix.ends_with('\n')
}

fn leading_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if i == 0 {
            if !(c.is_ascii_alphabetic() || c == '_') {
                return None;
            }
            end = i + c.len_utf8();
        } else if c.is_ascii_alphanumeric() || c == '_' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 { None } else { Some(&s[..end]) }
}

fn strip_line_comment(line: &str) -> &str {
    if let Some(i) = line.find("//") {
        return line[..i].trim_end();
    }
    if let Some(i) = line.find('%') {
        return line[..i].trim_end();
    }
    line.trim_end()
}

fn looks_like_matlab(rhs: &str) -> bool {
    rhs.contains('\'')
        || rhs.contains('"')
        || rhs.contains('[')
        || rhs.contains(']')
        || rhs.contains('{')
        || rhs.contains('}')
        || rhs
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|w| matches!(w, "M_" | "oo_" | "options_"))
}

fn line_of(src: &str, byte: u32) -> (u32, &str) {
    let byte = byte.min(src.len() as u32) as usize;
    let start = src[..byte].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = src[byte..]
        .find('\n')
        .map(|i| byte + i)
        .unwrap_or(src.len());
    let line_no = src[..start].bytes().filter(|&b| b == b'\n').count() as u32;
    (line_no, &src[start..end])
}

pub(crate) fn join_lexemes(src: &str, tokens: &[Token]) -> String {
    join_lexemes_recorded(src, tokens, |_, _| {})
}

/// Record ranges as text is emitted; source spans cannot locate macro copies.
pub(crate) fn join_lexemes_recorded(
    src: &str,
    tokens: &[Token],
    mut record: impl FnMut(usize, Span),
) -> String {
    let mut out = String::new();
    let mut prev: Option<TokenKind> = None;
    let mut generated_native: Option<(
        std::sync::Arc<crate::engine::language::native_line::EmittedSource>,
        usize,
    )> = None;
    for (index, tok) in tokens.iter().enumerate() {
        if tok.kind == TokenKind::Eof {
            continue;
        }
        let piece = tok.text(src);
        if piece.is_empty() {
            continue;
        }
        if generated_native.as_ref().is_some_and(|(source, end)| {
            tok.emitted.as_ref().is_some_and(|token| {
                std::sync::Arc::ptr_eq(source, &token.source) && (token.span.start as usize) >= *end
            })
        }) {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            prev = None;
            generated_native = None;
        }
        if generated_native.is_none()
            && generated_native_candidate(tok, src)
            && let Some(emitted) = &tok.emitted
        {
            generated_native = Some((
                emitted.source.clone(),
                crate::engine::language::native_line::native_region_end(
                    &emitted.source.text,
                    emitted.span.start as usize,
                ),
            ));
        }
        if let Some(p) = prev
            && !tok.glue_left
            && needs_space(p, tok.kind)
        {
            out.push(' ');
        }
        let start = out.len();
        out.push_str(piece);
        record(index, Span::new(start, out.len()));
        prev = Some(tok.kind);
    }
    out
}

fn generated_native_candidate(token: &Token, src: &str) -> bool {
    token.lexeme.is_some()
        && (matches!(token.kind, TokenKind::MacroDir | TokenKind::MacroInterp)
            || (token.kind == TokenKind::Ident
                && !crate::engine::language::command_skip::is_pin_statement_keyword(
                    token.text(src),
                )))
}

fn tight_right(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::LParen
            | TokenKind::LBrack
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Caret
            | TokenKind::Hash
    )
}

fn tight_left(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::LParen
            | TokenKind::RParen
            | TokenKind::LBrack
            | TokenKind::RBrack
            | TokenKind::Comma
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Caret
    )
}

fn needs_space(prev: TokenKind, next: TokenKind) -> bool {
    !tight_right(prev) && !tight_left(next)
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn equation_display_reuses_joined_text_and_preserves_each_word() {
    // Building the display used to allocate a second body and an array
    // of every word, even for an already normalized expression.
    use crate::retained_memory::{Owner, Scope};
    for n in [1, 17, 257] {
        for (prefix, name) in [
            ("", ""),
            (" [static] [name='a ] b'] ", "a ] b"),
            ("[name = \"λ row\"]\n", "λ row"),
        ] {
            for sep in [" ", "  ", "\t", "\n ", "\r\n", "\u{2003}"] {
                let rhs = vec!["p*y(-1)"; n].join(&format!("{sep}+{sep}"));
                let raw = format!("{prefix}y{sep}={sep}{rhs}");
                let expected = rhs.split_whitespace().collect::<Vec<_>>().join(" ");
                let span = Span::new(0, raw.len());
                let length = raw.len();
                let owner = Owner::new();
                let eq = {
                    let _scope = Scope::enter(owner.clone());
                    equation_from_statement(raw, span, n).unwrap()
                };
                assert_eq!(eq.text, format!("y = {expected}"));
                assert_eq!(eq.name, name);
                assert_eq!(eq.lhs, "y");
                assert_eq!(eq.rhs, expected);
                assert_eq!(eq.span, span);
                if prefix.is_empty() && sep == " " {
                    assert!(
                        owner.peak_bytes() <= length + 512,
                        "{} bytes for a joined {length}-byte equation",
                        owner.peak_bytes()
                    );
                }
            }
        }
    }
}

fn equation_from_statement(raw: String, span: Span, parse_order: usize) -> Option<Equation> {
    let (name, rest) = strip_leading_tags(&raw);
    let text = match collapse_ws(rest) {
        std::borrow::Cow::Borrowed(body) if body.len() == raw.len() => raw,
        body => body.into_owned(),
    };
    if text.is_empty() {
        return None;
    }
    if !text.chars().any(|c| c.is_ascii_alphabetic()) && !looks_like_numeric_equation(&text) {
        return None;
    }
    let (lhs, rhs) = match split_eq(&text) {
        Some((l, r)) => (l.to_string(), r.to_string()),
        None => (String::new(), String::new()),
    };
    Some(Equation {
        parse_order,
        text,
        name,
        span,
        lhs,
        rhs,
        lhs_expr: None,
        rhs_expr: None,
        steady_state_targets: Vec::new(),
        is_local: false,
        model_local: false,
        static_tag: false,
        dynamic_tag: false,
        tags: Vec::new(),
        tag_map: BTreeMap::new(),
        tag_twice: Vec::new(),
        complementarity: None,
        active_tokens: 0..0,
    })
}

fn unquote_string(s: &str) -> String {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'\'' && *bytes.last().unwrap() == b'\'')
            || (bytes[0] == b'"' && *bytes.last().unwrap() == b'"'))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn is_cmp(op: BinOp) -> bool {
    matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
}

fn is_less(op: BinOp) -> bool {
    matches!(op, BinOp::Lt | BinOp::Le)
}

fn is_greater(op: BinOp) -> bool {
    matches!(op, BinOp::Gt | BinOp::Ge)
}

fn same_cmp_dir(a: BinOp, b: BinOp) -> bool {
    (is_less(a) && is_less(b)) || (is_greater(a) && is_greater(b))
}

fn strip_leading_tags(raw: &str) -> (String, &str) {
    let mut s = raw.trim_start();
    let mut name = String::new();
    while s.starts_with('[') {
        let Some(end) = tag_end(s) else {
            break;
        };
        let tag = &s[..end];
        if name.is_empty()
            && let Some(n) = tag_name_attr(tag)
        {
            name = n;
        }
        s = s[end..].trim_start();
    }
    (name, s)
}

fn tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == ']' {
            return Some(i + 1);
        }
    }
    None
}

fn tag_name_attr(tag: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let key = lower.find("name")?;
    let after = &tag[key + 4..];
    let after = after.trim_start();
    let after = after.strip_prefix('=')?.trim_start();
    let quote = after.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &after[quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

fn split_eq(text: &str) -> Option<(&str, &str)> {
    // First `=` also matches `==`/`!=`/`<=`/`>=`; lhs/rhs strings are P-core
    // display slices, not comparison-aware. Do not use this for expr split.
    let idx = text.find('=')?;
    Some((text[..idx].trim(), text[idx + 1..].trim()))
}

/// Token joining normally leaves only single ASCII spaces. Keep that
/// spelling, including non-ASCII words, until the first separator to fix.
fn collapse_ws(s: &str) -> std::borrow::Cow<'_, str> {
    let text = s.trim();
    let mut space = false;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() && (space || ch != ' ') {
            let mut out = text[..i].trim_end().to_owned();
            for word in text[i..].split_whitespace() {
                out.push(' ');
                out.push_str(word);
            }
            return std::borrow::Cow::Owned(out);
        }
        space = ch == ' ';
    }
    std::borrow::Cow::Borrowed(text)
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn looks_like_numeric_equation(text: &str) -> bool {
    let Some((lhs, rhs)) = split_eq(text) else {
        return false;
    };
    fn numericish(s: &str) -> bool {
        s.chars().all(|c| {
            c.is_ascii_digit() || matches!(c, '.' | '+' | '-' | '*' | '/' | '(' | ')' | ' ')
        })
    }
    numericish(lhs) && numericish(rhs)
}

/// Bison's quoted filename or dot-separated symbol spelling.
fn pinned_filename_value(tokens: &[Token]) -> bool {
    (tokens.len() == 1 && tokens[0].kind == TokenKind::String)
        || (!tokens.is_empty()
            && tokens.len() % 2 == 1
            && tokens.iter().enumerate().all(|(index, token)| {
                token.kind
                    == if index % 2 == 0 {
                        TokenKind::Ident
                    } else {
                        TokenKind::Dot
                    }
            }))
}

fn is_integer_lexeme(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// What a `period_list` token is, in 7.1's token names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PeriodKind {
    Int,
    Float,
    Date,
    Minus,
    Other,
}

/// Values and optional weights parsed from one matched IRF row.
struct IrfValueWeights {
    value_tokens: Vec<std::ops::Range<usize>>,
    weight_tokens: Vec<std::ops::Range<usize>>,
    represented_tokens: Vec<std::ops::Range<usize>>,
    values: Vec<Span>,
    value_exprs: Vec<ExprId>,
    weights: Vec<Span>,
    weight_exprs: Vec<ExprId>,
}

struct IrfPeriodList {
    spans: Vec<Span>,
    tokens: Vec<crate::engine::language::model::IrfPeriodTokens>,
}

struct IrfValueList {
    spans: Vec<Span>,
    exprs: Vec<ExprId>,
    tokens: Vec<std::ops::Range<usize>>,
    ok: bool,
}

/// One integer or one date in a period list, before a `:`.
struct PeriodAtom {
    is_date: bool,
    span: Span,
    /// `2000Q1` is two of our tokens and one of theirs.
    tokens: usize,
}

/// A rename name must be a symbol both at a declaration and at a pound target.
pub(crate) fn is_model_local_name(name: &str) -> bool {
    crate::engine::editing::refs::is_legal_ident(name)
        && model_block_keyword_token(name).is_none_or(Parser::ss_symbol_token)
        && statement_keywords::keyword_token(name)
            .is_none_or(|token| Parser::ss_symbol_token(&token))
}

fn model_block_keyword_token(word: &str) -> Option<&'static str> {
    // Complete literal-word rules in the pinned lexer's DYNARE_BLOCK state.
    // Token naming is independent of the Bison symbol production below.
    const WORDS: &[(&str, &str)] = &[
        ("end", "END"),
        ("relative_irf", "RELATIVE_IRF"),
        ("from_initval_to_endval", "FROM_INITVAL_TO_ENDVAL"),
        ("model_name", "MODEL_NAME"),
        ("name", "NAME"),
        ("diff", "DIFF"),
        ("use_calibration", "USE_CALIBRATION"),
        ("growth", "GROWTH"),
        ("var", "VAR"),
        ("varexo", "VAREXO"),
        ("stderr", "STDERR"),
        ("values", "VALUES"),
        ("corr", "CORR"),
        ("skew", "SKEW"),
        ("periods", "PERIODS"),
        ("scales", "SCALES"),
        ("add", "ADD"),
        ("multiply", "MULTIPLY"),
        ("cutoff", "CUTOFF"),
        ("mfs", "MFS"),
        ("static_mfs", "STATIC_MFS"),
        ("balanced_growth_test_tol", "BALANCED_GROWTH_TEST_TOL"),
        ("heterogeneity", "HETEROGENEITY"),
        ("gamma_pdf", "GAMMA_PDF"),
        ("beta_pdf", "BETA_PDF"),
        ("normal_pdf", "NORMAL_PDF"),
        ("inv_gamma_pdf", "INV_GAMMA_PDF"),
        ("inv_gamma1_pdf", "INV_GAMMA1_PDF"),
        ("inv_gamma2_pdf", "INV_GAMMA2_PDF"),
        ("uniform_pdf", "UNIFORM_PDF"),
        ("weibull_pdf", "WEIBULL_PDF"),
        ("dsge_prior_weight", "DSGE_PRIOR_WEIGHT"),
        ("surprise", "SURPRISE"),
        ("bind", "BIND"),
        ("relax", "RELAX"),
        ("error_bind", "ERROR_BIND"),
        ("error_relax", "ERROR_RELAX"),
        ("relative_to_initval", "RELATIVE_TO_INITVAL"),
        ("restriction", "RESTRICTION"),
        ("component", "COMPONENT"),
        ("target", "TARGET"),
        ("auxname", "AUXNAME"),
        (
            "auxname_target_nonstationary",
            "AUXNAME_TARGET_NONSTATIONARY",
        ),
        ("kind", "KIND"),
        ("ll", "LL"),
        ("dl", "DL"),
        ("dd", "DD"),
        ("weights", "WEIGHTS"),
        ("exogenize", "EXOGENIZE"),
        ("endogenize", "ENDOGENIZE"),
        ("stderr_multiples", "STDERR_MULTIPLES"),
        ("diagonal_only", "DIAGONAL_ONLY"),
        ("equation", "EQUATION"),
        ("exclusion", "EXCLUSION"),
        ("lag", "LAG"),
        ("coeff", "COEFF"),
        ("overwrite", "OVERWRITE"),
        ("learnt_in", "LEARNT_IN"),
        ("upper_cholesky", "UPPER_CHOLESKY"),
        ("lower_cholesky", "LOWER_CHOLESKY"),
        ("use_dll", "USE_DLL"),
        ("block", "BLOCK"),
        ("bytecode", "BYTECODE"),
        ("all_values_required", "ALL_VALUES_REQUIRED"),
        ("no_static", "NO_STATIC"),
        ("differentiate_forward_vars", "DIFFERENTIATE_FORWARD_VARS"),
        ("parallel_local_files", "PARALLEL_LOCAL_FILES"),
        ("linear", "LINEAR"),
        ("exp", "EXP"),
        ("log", "LOG"),
        ("log10", "LOG10"),
        ("ln", "LN"),
        ("sin", "SIN"),
        ("cos", "COS"),
        ("tan", "TAN"),
        ("asin", "ASIN"),
        ("acos", "ACOS"),
        ("atan", "ATAN"),
        ("sinh", "SINH"),
        ("cosh", "COSH"),
        ("tanh", "TANH"),
        ("asinh", "ASINH"),
        ("acosh", "ACOSH"),
        ("atanh", "ATANH"),
        ("sqrt", "SQRT"),
        ("cbrt", "CBRT"),
        ("max", "MAX"),
        ("min", "MIN"),
        ("abs", "ABS"),
        ("sign", "SIGN"),
        ("normcdf", "NORMCDF"),
        ("normpdf", "NORMPDF"),
        ("erf", "ERF"),
        ("erfc", "ERFC"),
        ("steady_state", "STEADY_STATE"),
        ("expectation", "EXPECTATION"),
        ("var_expectation", "VAR_EXPECTATION"),
        ("pac_expectation", "PAC_EXPECTATION"),
        ("pac_target_nonstationary", "PAC_TARGET_NONSTATIONARY"),
        ("sum", "SUM"),
        ("varobs", "VAROBS"),
        ("varexobs", "VAREXOBS"),
        ("nan", "NAN_CONSTANT"),
        ("inf", "INF_CONSTANT"),
        ("constants", "CONSTANTS"),
    ];
    WORDS
        .iter()
        .find(|(known, _)| word.eq_ignore_ascii_case(known))
        .map(|(_, token)| *token)
}

/// A `<DYNARE_BLOCK>` keyword, so bison names the token rather than IDENTIFIER.
fn block_keyword_token(lex: &str) -> Option<&'static str> {
    const WORDS: &[(&str, &str)] = &[
        ("var", "VAR"),
        ("varexo", "VAREXO"),
        ("values", "VALUES"),
        ("weights", "WEIGHTS"),
        ("periods", "PERIODS"),
        ("end", "END"),
        ("overwrite", "OVERWRITE"),
        ("relative_irf", "RELATIVE_IRF"),
    ];
    WORDS
        .iter()
        .find(|(name, _)| lex.eq_ignore_ascii_case(name))
        .map(|(_, token)| *token)
}

/// Facts already known when parsing one expression leaf.
enum Leaf {
    Number(Arc<str>, Option<f64>),
    Read {
        order: usize,
        kind: Option<&'static str>,
    },
}

/// Context changes which function spellings take precedence over a timed
/// variable. In particular, `floor` is an ordinary name on a steady-state RHS.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FunctionWord {
    Ordinary,
    Extended,
    Other,
}

impl FunctionWord {
    fn classify(name: &str) -> Self {
        #[cfg(test)]
        EXPRESSION_LOOKUPS.update(|n| n + 1);
        // Only the comparison is case-insensitive. Never replace the symbol
        // spelling, even when the same token also denotes a function.
        let mut buffer = [0u8; b"pac_target_nonstationary".len()];
        let mut word = name.as_bytes();
        if word.len() > buffer.len() {
            return Self::Other;
        }
        if word.iter().any(u8::is_ascii_uppercase) {
            let folded = &mut buffer[..word.len()];
            folded.copy_from_slice(word);
            folded.make_ascii_lowercase();
            word = folded;
        }
        match word {
            b"exp" | b"log" | b"ln" | b"log10" | b"sin" | b"cos" | b"tan" | b"asin" | b"acos"
            | b"atan" | b"sinh" | b"cosh" | b"tanh" | b"asinh" | b"acosh" | b"atanh" | b"sqrt"
            | b"cbrt" | b"abs" | b"sign" | b"max" | b"min" | b"normcdf" | b"normpdf" | b"erf"
            | b"erfc" => Self::Ordinary,
            b"log2"
            | b"floor"
            | b"ceil"
            | b"round"
            | b"norminv"
            | b"logncdf"
            | b"pac_expectation"
            | b"var_expectation"
            | b"pac_target_nonstationary"
            | b"diff"
            | b"adl" => Self::Extended,
            _ => Self::Other,
        }
    }

    fn builtin(self, steady_state_rhs: bool) -> bool {
        self == Self::Ordinary || (!steady_state_rhs && self == Self::Extended)
    }
}

/// Reserved functions in the pinned Bison ordinary `expression` production.
pub(crate) fn is_dynare_expression_builtin(name: &str) -> bool {
    FunctionWord::classify(name) == FunctionWord::Ordinary
}

pub(crate) fn is_builtin_function(name: &str) -> bool {
    FunctionWord::classify(name).builtin(false)
}

/// An assignment-block row whose first word is `end` (`end = 0;`). `endogenous`
/// is a different word.
fn statement_is_end_word(raw: &str) -> bool {
    let t = raw.trim();
    let Some(rest) = t.get(3..) else {
        return false;
    };
    t[..3].eq_ignore_ascii_case("end")
        && !rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    #[test]
    fn nested_block_headers_only_hide_inner_matches_once_they_close() {
        // A parser recovery scan of every suffix costs quadratic time
        // while options are incomplete. Only terminated headers own
        // nested matches, including an inner end followed by a semicolon.
        use crate::engine::control;
        for depth in [1, 7, 127] {
            let opener = "model(;";
            let inner = "initval; a=2; end;";
            for closed in [0, depth / 2, depth] {
                let source = format!(
                    "{}{inner}{};y=1;end;",
                    opener.repeat(depth),
                    ")".repeat(closed)
                );
                let tokens = tokenize(&source);
                let scan = || complete_block_ranges(&tokens, &source);
                let spans = control::within_checks(4 * tokens.len() + 2, scan)
                    .expect("rescanned an unfinished header");
                let start = (depth - closed) * opener.len();
                let end = if closed == 0 {
                    start + inner.len()
                } else {
                    source.len()
                };
                assert_eq!(spans, [Span::new(start, end)], "{source}");
                assert!(
                    control::within_checks(3, scan).is_err(),
                    "ignores cancellation"
                );
            }
        }
    }

    #[test]
    fn removal_matches_tag_lists_without_repeating_the_equation_scan() {
        // A common grouping tag before a selective one must not turn each
        // conjunctive selector into another scan of the entire model.
        for count in [2, 17, 128] {
            let names = (0..count).map(|i| format!("x{i} ")).collect::<String>();
            let body = (0..count)
                .map(|i| format!("[name='n{i}',grp='g'] x{i}=0;\n"))
                .collect::<String>();
            for conjunction in [false, true] {
                let tags = (0..count)
                    .step_by(2)
                    .rev()
                    .map(|i| {
                        if conjunction {
                            format!("[grp='g', name='n{i}']")
                        } else {
                            format!("'n{i}'")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                let source = format!("var {names}; model;\n{body}end;\nmodel_remove({tags});\n");
                TAG_MATCH_ATTEMPTS.set(0);
                let model = parse(&source);
                let attempts = TAG_MATCH_ATTEMPTS.get();
                let gone: Vec<_> = model.equation_surgery[0]
                    .removed
                    .iter()
                    .map(|row| row.number)
                    .collect();
                assert_eq!(gone, (1..=count).step_by(2).collect::<Vec<_>>());
                assert!(
                    attempts <= count * 3,
                    "{count} rows, {attempts} checks, conjunction={conjunction}"
                );
            }
        }
    }

    #[test]
    fn only_raw_recovery_needs_the_shared_comment_index() {
        // Ordinary parses should not rescan for raw boundaries. Multiple
        // hidden terminators must still recover the model with one index.
        use crate::engine::language::lexer::COMMENT_INDEX_BUILDS;
        for count in [0, 1, 8, 64] {
            let mut source = String::from("/* ordinary */ var y;\n");
            source.push_str(&"verbatim;\n/*\nend;\n".repeat(count));
            source.push_str("model; y=1; end;\n");
            COMMENT_INDEX_BUILDS.set(0);
            let model = parse(&source);
            assert_eq!(model.equations.len(), 1, "{source}");
            assert_eq!(COMMENT_INDEX_BUILDS.get(), usize::from(count != 0));
        }
    }

    #[test]
    fn reserving_an_expression_name_does_not_always_claim_the_assignment_head() {
        // Losing an untyped pound target would create a mod-file local on
        // the next read. Treating all known names as typed would send a later
        // MATLAB assignment through Dynare's expression grammar instead.
        for name in ["h", "helper_12"] {
            for (prefix, becomes_local, native) in [
                ("", true, true),
                ("model; #NAME=NAME; end;", false, true),
                ("model; #NAME=1; end;", false, false),
                ("predetermined_variables NAME;", false, false),
                ("external_function(name=NAME);", false, true),
                ("external_function(name=other);", true, true),
            ] {
                let source = format!(
                    "parameters p;\n{}\np={name};\n{name}=1;\n",
                    prefix.replace("NAME", name)
                );
                let model = parse(&source);
                let local = model
                    .mod_file_locals
                    .iter()
                    .any(|&id| model.name(id) == name);
                assert_eq!(local, becomes_local, "{source}");
                let assignment = model
                    .helper_assignments
                    .iter()
                    .find(|a| model.name(a.name) == name)
                    .unwrap_or_else(|| panic!("missing assignment: {source}"));
                assert_eq!(assignment.native, native, "{source}");
            }
        }
    }

    #[test]
    fn unfamiliar_assignment_heads_do_not_walk_prior_declarations() {
        // Each fresh MATLAB name used to search the entire parameter list
        // repeatedly, even when no Dynare type had ever been recorded.
        for n in [1, 19, 257] {
            let mut source = String::from("parameters");
            for i in 0..n {
                source.push_str(&format!(" p{i}"));
            }
            source.push_str(";\n");
            for i in 0..n {
                source.push_str(&format!("helper{i}=p{i};\n"));
            }
            DECLARATION_VISITS.set(0);
            let model = parse(&source);
            assert_eq!(model.helper_assignments.len(), n);
            assert!(model.helper_assignments.iter().all(|a| a.native));
            assert_eq!(DECLARATION_VISITS.get(), 0, "{n} assignments");
        }
    }

    #[test]
    fn implicit_locals_do_not_recheck_every_earlier_expression() {
        for count in [1, 16, 127] {
            let mut source = String::from("var y; model; ");
            for i in 0..count {
                source.push_str(&format!("y=y(-1)+{i}; "));
            }
            LOCAL_NAME_VISITS.set(0);
            let ordinary = parse(&format!("{source}end;"));
            assert_eq!(ordinary.equations.len(), count);
            assert_eq!(LOCAL_NAME_VISITS.get(), 0);
            for i in 0..count {
                source.push_str(&format!("#local{i}=y+{i}; "));
            }
            LOCAL_NAME_VISITS.set(0);
            let model = parse(&format!("{source}end;"));
            assert_eq!(model.valid_model_local_targets.len(), count);
            let visits = LOCAL_NAME_VISITS.get();
            let nodes = model.exprs.iter().count();
            assert!(visits <= nodes, "{visits} lookups for {nodes} nodes");
        }
    }

    #[test]
    fn source_guard_withholds_before_copying_or_scanning() {
        let mut budget = crate::engine::language::macro_expr::MacroBudget::new();
        budget
            .spend_work(crate::engine::language::macro_expr::MACRO_WORK_CAP - 4)
            .unwrap();
        let model = parse_with_budget("@#if 1\nvar y; model; y=0; end;\n", &mut budget);
        assert!(model.source.is_empty());
        assert!(model.macro_directives.is_empty());
        assert!(model.macro_type_errors.is_empty());
        assert_eq!(model.macro_incomplete_span, Some(Span::new(0, 0)));
        assert_eq!(model.incomplete_reasons.len(), 1);
        assert_eq!(model.incomplete_reasons[0].code, "I211");
        assert!(
            model.incomplete_reasons[0]
                .message
                .contains("iteration work")
        );
        assert_eq!(budget.remaining_work(), 4);
        let diagnostics = crate::engine::diagnostics::analyze(&model);
        assert!(diagnostics.iter().any(|row| row.code == "I211"));
        assert!(
            !diagnostics.iter().any(|row| row.code.starts_with('E')),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn loaded_child_parse_uses_the_supplied_root_counter() {
        let mut budget = crate::engine::language::macro_expr::MacroBudget::new();
        let text = "var y; model; y=0; end;\n";
        let model = parse_with_budget(text, &mut budget);
        assert_eq!(model.equations.len(), 1);
        assert!(
            budget.remaining_work()
                < crate::engine::language::macro_expr::MACRO_WORK_CAP - text.len()
        );
        budget.spend_work(budget.remaining_work() - 1).unwrap();
        let next = parse_with_budget(text, &mut budget);
        assert!(next.source.is_empty());
        assert_eq!(next.incomplete_reasons[0].code, "I211");
    }

    fn parse_lhs(src: &str) -> (crate::engine::language::model::Model, ExprId) {
        let model = parse(&format!("model;\n{src};\nend;\n"));
        assert_eq!(
            model.equations.len(),
            1,
            "expected one equation for {src:?}"
        );
        let id = model.equations[0].lhs_expr.expect("lhs_expr");
        (model, id)
    }

    fn kind(model: &crate::engine::language::model::Model, id: ExprId) -> &ExprKind {
        &model.exprs.get(id).kind
    }

    fn name(model: &crate::engine::language::model::Model, n: Name) -> &str {
        model.name(n)
    }

    #[test]
    fn timing_c_plus_one() {
        let (m, id) = parse_lhs("c(+1)");
        match kind(&m, id) {
            ExprKind::Ident {
                name: n, timing, ..
            } => {
                assert_eq!(name(&m, *n), "c");
                assert_eq!(*timing, 1);
            }
            other => panic!("expected Ident, got {other:?}"),
        }
    }

    #[test]
    fn timing_c_one_is_lead() {
        let (m, id) = parse_lhs("c(1)");
        match kind(&m, id) {
            ExprKind::Ident {
                name: n, timing, ..
            } => {
                assert_eq!(name(&m, *n), "c");
                assert_eq!(*timing, 1);
            }
            other => panic!("expected Ident, got {other:?}"),
        }
    }

    #[test]
    fn timing_k_minus_one() {
        let (m, id) = parse_lhs("k(-1)");
        match kind(&m, id) {
            ExprKind::Ident {
                name: n, timing, ..
            } => {
                assert_eq!(name(&m, *n), "k");
                assert_eq!(*timing, -1);
            }
            other => panic!("expected Ident, got {other:?}"),
        }
    }

    #[test]
    fn call_log_y() {
        let (m, id) = parse_lhs("log(y)");
        match kind(&m, id) {
            ExprKind::Call { callee, args } => {
                assert_eq!(name(&m, *callee), "log");
                assert_eq!(args.len(), 1);
                match kind(&m, args[0]) {
                    ExprKind::Ident {
                        name: n, timing, ..
                    } => {
                        assert_eq!(name(&m, *n), "y");
                        assert_eq!(*timing, 0);
                    }
                    other => panic!("expected Ident y, got {other:?}"),
                }
            }
            other => panic!("expected Call, got {other:?}"),
        }
    }

    #[test]
    fn log_one_is_call_not_timed_log() {
        let (m, id) = parse_lhs("log(1)");
        match kind(&m, id) {
            ExprKind::Call { callee, args } => {
                assert_eq!(name(&m, *callee), "log");
                assert_eq!(args.len(), 1);
                assert!(matches!(kind(&m, args[0]), ExprKind::Number));
            }
            other => panic!("expected Call, got {other:?}"),
        }
    }

    #[test]
    fn mul_pow_timing_exp_z_k_lag() {
        let (m, id) = parse_lhs("exp(z)*k(-1)^alppha");
        match kind(&m, id) {
            ExprKind::Binary {
                op: BinOp::Mul,
                lhs,
                rhs,
            } => {
                match kind(&m, *lhs) {
                    ExprKind::Call { callee, args } => {
                        assert_eq!(name(&m, *callee), "exp");
                        assert_eq!(args.len(), 1);
                        match kind(&m, args[0]) {
                            ExprKind::Ident {
                                name: n, timing, ..
                            } => {
                                assert_eq!(name(&m, *n), "z");
                                assert_eq!(*timing, 0);
                            }
                            other => panic!("expected Ident z, got {other:?}"),
                        }
                    }
                    other => panic!("expected Call exp, got {other:?}"),
                }
                match kind(&m, *rhs) {
                    ExprKind::Binary {
                        op: BinOp::Pow,
                        lhs: k,
                        rhs: a,
                    } => {
                        match kind(&m, *k) {
                            ExprKind::Ident {
                                name: n, timing, ..
                            } => {
                                assert_eq!(name(&m, *n), "k");
                                assert_eq!(*timing, -1);
                            }
                            other => panic!("expected Ident k, got {other:?}"),
                        }
                        match kind(&m, *a) {
                            ExprKind::Ident {
                                name: n, timing, ..
                            } => {
                                assert_eq!(name(&m, *n), "alppha");
                                assert_eq!(*timing, 0);
                            }
                            other => panic!("expected Ident alppha, got {other:?}"),
                        }
                    }
                    other => panic!("expected Pow, got {other:?}"),
                }
            }
            other => panic!("expected Mul, got {other:?}"),
        }
    }

    #[test]
    fn steady_state_and_expectation() {
        let (m, id) = parse_lhs("STEADY_STATE(y(+1))");
        match kind(&m, id) {
            ExprKind::SteadyState { arg } => match kind(&m, *arg) {
                ExprKind::Ident {
                    name: n, timing, ..
                } => {
                    assert_eq!(name(&m, *n), "y");
                    assert_eq!(*timing, 1);
                }
                other => panic!("expected Ident y(+1), got {other:?}"),
            },
            other => panic!("expected SteadyState, got {other:?}"),
        }

        let (m, id) = parse_lhs("EXPECTATION(-1)(x(+1))");
        match kind(&m, id) {
            ExprKind::Expectation { shift, arg } => {
                assert_eq!(*shift, -1);
                match kind(&m, *arg) {
                    ExprKind::Ident {
                        name: n, timing, ..
                    } => {
                        assert_eq!(name(&m, *n), "x");
                        assert_eq!(*timing, 1);
                    }
                    other => panic!("expected Ident x(+1), got {other:?}"),
                }
            }
            other => panic!("expected Expectation, got {other:?}"),
        }
    }

    #[test]
    fn comments_and_strings_are_not_ident_nodes() {
        let (m, id) = parse_lhs("a + /* sneaky_ident */ b");
        match kind(&m, id) {
            ExprKind::Binary {
                op: BinOp::Add,
                lhs,
                rhs,
            } => {
                assert!(matches!(kind(&m, *lhs), ExprKind::Ident { .. }));
                assert!(matches!(kind(&m, *rhs), ExprKind::Ident { .. }));
            }
            other => panic!("expected Add, got {other:?}"),
        }
        let refs: Vec<_> = m
            .exprs
            .walk_idents(id)
            .map(|r| m.name(r.name).to_string())
            .collect();
        assert_eq!(refs, vec!["a", "b"]);

        let (m, id) = parse_lhs("a + 'sneaky_ident'");
        match kind(&m, id) {
            ExprKind::Binary {
                op: BinOp::Add,
                lhs,
                rhs,
            } => {
                assert!(matches!(kind(&m, *lhs), ExprKind::Ident { .. }));
                assert!(matches!(kind(&m, *rhs), ExprKind::String));
            }
            other => panic!("expected Add, got {other:?}"),
        }
        let refs: Vec<_> = m
            .exprs
            .walk_idents(id)
            .map(|r| m.name(r.name).to_string())
            .collect();
        assert_eq!(refs, vec!["a"]);
    }

    #[test]
    fn endval_block_fills_entries() {
        let model = parse("endval; x = 1; end;");
        assert_eq!(model.endval.len(), 1);
        assert!(model.endval_block.is_some());
        assert_eq!(model.name(model.endval[0].name), "x");
        assert_eq!(model.endval[0].expression, "1");
    }

    #[test]
    fn static_dynamic_tags_set_and_text_drops_brackets() {
        let model = parse("model; [static] y = 1; [dynamic] y = 1; end;");
        assert_eq!(model.equations.len(), 2);
        assert_eq!(model.equations[0].text, "y = 1");
        assert_eq!(model.equations[0].tags, vec!["static".to_string()]);
        assert!(model.equations[0].static_tag);
        assert!(!model.equations[0].dynamic_tag);
        assert_eq!(model.equations[1].text, "y = 1");
        assert_eq!(model.equations[1].tags, vec!["dynamic".to_string()]);
        assert!(model.equations[1].dynamic_tag);
        assert!(!model.equations[1].static_tag);
    }

    #[test]
    fn model_options_use_dll_bytecode_no_static_linear() {
        let model =
            parse("var y; varexo e; model(use_dll, bytecode, no_static, linear); y = e; end;");
        assert!(model.is_linear);
        assert!(model.use_dll_span.is_some());
        assert!(model.no_static_span.is_some());
        assert!(
            model
                .deprecated_option_spans
                .iter()
                .any(|(o, _)| *o == DeprecatedOption::Bytecode)
        );
    }

    #[test]
    fn extended_path_periods_flag() {
        let without = parse("var y; varexo e; model; y = e; end; extended_path;");
        assert!(without.extended_path_span.is_some());
        assert!(!without.extended_path_has_periods);
        let with = parse("var y; varexo e; model; y = e; end; extended_path(periods=10);");
        assert!(with.extended_path_span.is_some());
        assert!(with.extended_path_has_periods);
    }

    #[test]
    fn initval_all_values_required_and_after_endval() {
        let req =
            parse("var y; varexo e; model; y = e; end; initval(all_values_required); y = 0; end;");
        assert!(req.initval_all_values_required);
        assert!(!req.endval_all_values_required);
        assert!(req.initval_after_endval_span.is_none());
        let order =
            parse("var y; varexo e; model; y = e; end; endval; y = 0; end; initval; y = 0; end;");
        assert!(order.endval_block.is_some());
        assert!(order.initval_block.is_some());
        assert!(order.initval_after_endval_span.is_some());
    }

    #[test]
    fn write_latex_and_run_command_spans() {
        let model = parse(
            "var y; varexo e; model; y = e; end; write_latex_steady_state_model; check; steady; stoch_simul; estimation; calib_smoother; perfect_foresight_setup; perfect_foresight_solver; perfect_foresight_with_expectation_errors_setup; perfect_foresight_with_expectation_errors_solver;",
        );
        assert!(model.write_latex_steady_state_model_span.is_some());
        assert!(model.check_span.is_some());
        assert!(model.steady_span.is_some());
        assert!(model.stoch_simul_span.is_some());
        assert!(model.estimation_span.is_some());
        assert!(model.calib_smoother_span.is_some());
        assert!(model.perfect_foresight_setup_span.is_some());
        assert!(model.perfect_foresight_solver_span.is_some());
        assert!(model.pfee_setup_span.is_some());
        assert!(model.pfee_solver_span.is_some());
    }

    #[test]
    fn ramsey_constraints_body_is_parsed() {
        let model = parse(
            "var y; varexo e; model; y = e; end; ramsey_constraints; y > 0; end; stoch_simul;",
        );
        assert!(model.ramsey_constraints_span.is_some());
        assert_eq!(model.ramsey_constraints.len(), 1);
        assert!(model.ramsey_constraints[0].expr.is_some());
        assert!(model.stoch_simul_span.is_some());
    }

    #[test]
    fn shock_and_estimation_rows_fold_each_prior_parameter_at_most_once() {
        // Rows read the values at their own position. Reassigning a dependency
        // cannot change an earlier result or leave a stale known value.
        for count in [1, 9, 127] {
            let shocks: String = (0..count).map(|i| format!("e{i} ")).collect();
            let rows: String = (0..count).map(|i| format!("var e{i}=q+p;\n")).collect();
            let text = format!(
                "varexo {shocks}; parameters p q u; p=2; q=p+1;
                shocks; {rows} end;
                p=p+2; estimated_params; u,p,q,p*2; end;
                shocks; {rows} end;
                p=u; shocks; {rows} end;
                p=q; ramsey_model(planner_discount=p/4);"
            );
            PARAMETER_FOLDS.set(0);
            let model = parse(&text);
            let expected = [Some(5.), Some(7.), None]
                .into_iter()
                .flat_map(|value| std::iter::repeat_n(value, count))
                .collect::<Vec<_>>();
            assert_eq!(
                model.shock_stmts.iter().map(|s| s.rhs).collect::<Vec<_>>(),
                expected,
                "{text}"
            );
            let init = &model.estimated_params[0];
            assert_eq!(
                (init.init, init.lower, init.upper),
                (Some(4.), Some(3.), Some(8.)),
                "{text}"
            );
            assert_eq!(model.planner_discount, Some(0.75), "{text}");
            assert!(
                PARAMETER_FOLDS.get() <= model.param_assignments.len(),
                "{} folds for {count} rows",
                PARAMETER_FOLDS.get()
            );
        }
    }

    #[test]
    fn shock_stderr_keeps_expr() {
        // An unused standard-error fold used to walk every assignment again.
        PARAMETER_FOLDS.set(0);
        let model = parse(
            "var y; varexo e; parameters rho; rho = 0.5; model; y = e; end; shocks; var e; stderr rho; end;",
        );
        assert_eq!(model.shock_stmts.len(), 1);
        assert!(model.shock_stmts[0].rhs_expr.is_some());
        assert!(model.shock_stmts[0].rhs.is_none());
        assert_eq!(PARAMETER_FOLDS.get(), 0);
        match &model.shock_stmts[0].kind {
            ShockKind::Stderr(n) => assert_eq!(model.name(*n), "e"),
            other => panic!("expected Stderr, got {other:?}"),
        }
    }

    #[test]
    fn discretionary_instruments_option_present_vs_absent() {
        let src = "var y; varexo e; model; y = e; end; planner_objective y; ";
        let absent = parse(&format!("{src}discretionary_policy;"));
        assert!(!absent.discretionary_has_instruments_option);
        let present = parse(&format!("{src}discretionary_policy(instruments=(y));"));
        assert!(present.discretionary_has_instruments_option);
        let empty = parse(&format!("{src}discretionary_policy(instruments=());"));
        assert!(empty.discretionary_has_instruments_option);
        assert!(empty.instruments.is_empty());
    }
}

#[cfg(test)]
thread_local! {
    static TYPE_CHANGE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static EXPRESSION_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ASSIGNMENT_ROW_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static RELEXED_ASSIGNMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STRING_TOKEN_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ACTIVE_TOKEN_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STATEMENT_BLOCK_TESTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static OPENER_QUERIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COPIED_TOKENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod pinned_literal_tests {
    use super::*;

    #[test]
    fn consecutive_type_changes_share_only_the_earlier_expression_reads() {
        // A target is not a read. Rechecking all earlier expressions per
        // target used to get quadratic, but a new RHS must still block a flip.
        for n in [2, 19, 83] {
            let names: Vec<_> = (0..n).map(|i| format!("p{i}")).collect();
            let list = names.join(" ");
            let mut input = format!("parameters r {list}; r=0.8;\n");
            for name in &names {
                input.push_str(&format!("{name}=r;\n"));
            }
            for split in [false, true] {
                let mut text = input.clone();
                if split {
                    for name in &names {
                        text.push_str(&format!("change_type(varexo) {name};\n"));
                    }
                } else {
                    text.push_str(&format!("change_type(varexo) {list};\n"));
                }
                text.push_str("change_type(var) r missing r; r=p0; change_type(parameters) p0;");
                TYPE_CHANGE_READS.set(0);
                let model = parse(&text);
                let r = model.intern.lookup("r").unwrap();
                let p = model.intern.lookup("p0").unwrap();
                let rows = &model.change_type_statements;
                assert_eq!(rows.len(), if split { n + 2 } else { 3 });
                assert_eq!(rows[rows.len() - 2].known_names, [r, r]);
                assert_eq!(rows[rows.len() - 2].used_names, [r, r]);
                assert_eq!(rows.last().unwrap().used_names, [p]);
                for name in &names {
                    assert_eq!(
                        model.final_symbol_kind(model.intern.lookup(name).unwrap()),
                        Some("varexo")
                    );
                }
                let work = TYPE_CHANGE_READS.get();
                assert!(
                    work <= 2 * n + 1,
                    "{work} reads for {n} assignments, split={split}"
                );
            }
        }
    }

    #[test]
    fn removing_initializations_preserves_the_reads_that_were_constructed() {
        // Removal prunes assignment rows. Dynare 7.2 still has their variable
        // nodes when it decides whether the parameter may change type.
        for block in ["initval", "endval"] {
            for value in ["1", "p", "0*p", "p+q", "max(p,q)"] {
                for surgery in ["", "model_remove('drop');"] {
                    let text = format!(
                        "var x y; parameters p q; model; y=q; [name='drop'] x=1; end;
                        {block}; x={value}; end; {surgery} change_type(varexo) p q;"
                    );
                    let model = parse(&text);
                    let p = model.intern.lookup("p").unwrap();
                    let q = model.intern.lookup("q").unwrap();
                    let used = &model.change_type_statements[0].used_names;
                    if value == "1" {
                        assert_eq!(used, &[q], "{text}");
                        assert_eq!(model.final_symbol_kind(p), Some("varexo"));
                    } else {
                        assert_eq!(used, &[p, q], "{text}");
                        assert_eq!(model.final_symbol_kind(p), Some("parameters"));
                    }
                    assert_eq!(model.final_symbol_kind(q), Some("parameters"));
                }
            }
        }
    }

    #[test]
    fn dense_equations_limit_arena_growth_even_with_a_sparse_tail() {
        // Repeated doubling can relocate the whole expression tree more
        // than once. A large non-expression suffix must not size the tree.
        use crate::engine::language::expr::GROWING_PREFIXES;
        for rows in [1, 80, 300, 760, 1490] {
            let text = format!(
                "var y; varexo e; parameters p; p=0.5; model; {} end;",
                "y=p*y(-1)+e;\n".repeat(rows)
            );
            GROWING_PREFIXES.set(0);
            let model = parse(&text);
            let relocated = GROWING_PREFIXES.get();
            let used = model.exprs.len();
            assert_eq!(model.equations.len(), rows);
            assert_eq!(model.model_expression_uses.len(), 4 * rows);
            assert!(
                relocated <= used,
                "{rows} rows, {relocated} moved for {used}"
            );
            let sparse = parse(&format!("{text}var {};", "z ".repeat(4000)));
            assert_eq!(sparse.exprs.len(), used);
            assert!(sparse.exprs.capacity() <= 8 * used);
        }
    }

    #[test]
    fn a_row_checks_the_gap_before_its_delimiter_in_the_string_walk() {
        // A brace in a label or comment is inert. One after a valid RHS
        // refuses that row only, even when the following row is valid.
        for n in [1, 12, 90] {
            for bad in ["", "{", "}"] {
                let text = format!(
                    "var y; model;\n[name='row;{{tag}}'] y={}1 /* }} */ {bad};\ny=2;\nend;",
                    "y(-1)+".repeat(n),
                );
                ACTIVE_TOKEN_VISITS.set(0);
                let model = parse(&text);
                let count = ACTIVE_TOKEN_VISITS.get();
                assert_eq!(model.equations.len(), if bad.is_empty() { 2 } else { 1 });
                assert_eq!(model.equations.last().unwrap().rhs.trim(), "2");
                let hit = model.parse_issues.iter().find(|issue| {
                    matches!(&issue.kind, ParseIssueKind::BisonSyntax(msg) if msg == "character unrecognized by lexer")
                });
                assert_eq!(
                    hit.map(|issue| &text[issue.span.start as usize..issue.span.end as usize]),
                    (!bad.is_empty()).then_some(bad),
                );
                assert!(
                    count <= model.expanded_tokens.len(),
                    "{count} for {} tokens",
                    model.expanded_tokens.len()
                );
            }
        }
    }

    #[test]
    fn timed_variables_reuse_the_call_classification_without_changing_their_spelling() {
        // A timing parenthesis must not force another builtin search or
        // turn a name with a function prefix into a function call.
        for name in [
            "y",
            "LoG1",
            "pi_long",
            "Rate",
            "normcdf_x",
            "pac_target_nonstationary_x",
        ] {
            for shift in [-3, -1, 1, 4] {
                let text = format!("var {name}; model; {name} = {name}({shift}); end;");
                EXPRESSION_LOOKUPS.set(0);
                let model = parse(&text);
                let id = model.equations[0].rhs_expr.unwrap();
                let ExprKind::Ident {
                    name: key, timing, ..
                } = model.exprs.get(id).kind
                else {
                    panic!("lost the timing on {text}");
                };
                assert_eq!(model.name(key), name);
                assert_eq!(timing, shift);
                assert!(
                    EXPRESSION_LOOKUPS.get() <= 2,
                    "{} lookups for two uses in {text}",
                    EXPRESSION_LOOKUPS.get()
                );
            }
        }
    }

    #[test]
    fn top_level_parameters_validate_once_before_recording_their_values() {
        // The second assignment reader must not rescan an accepted row or
        // allow a dropped character to create an accepted value.
        for count in [1, 7, 47] {
            for (raw, invalid) in [("0.5", false), ("0.5{", true), ("/* { */ 0.5", false)] {
                let text = format!(
                    "parameters gain;\n{}gain={raw};\ngain=3;",
                    "gain=1;\n".repeat(count)
                );
                ASSIGNMENT_ROW_CHECKS.set(0);
                let model = parse(&text);
                assert_eq!(
                    model.param_assignments.len(),
                    count + 2 - usize::from(invalid),
                    "{text}"
                );
                assert_eq!(model.param_assignments.last().unwrap().expression, "3");
                assert_eq!(model.parse_issues.iter().any(|issue| matches!(&issue.kind, ParseIssueKind::BisonSyntax(msg) if msg.contains("character unrecognized"))), invalid, "{text}");
                assert_eq!(ASSIGNMENT_ROW_CHECKS.get(), count + 2, "{text}");
            }
        }
    }

    #[test]
    fn plain_calibrations_reuse_numeric_tokens_but_expansions_keep_hints() {
        // Only a directly written number can hide a value hint. A generated
        // number, or a parenthesized expression, is not that proof.
        for value in ["1", ".33", "3.", "4d-2", "2E+3"] {
            for sign in ["", "+", "-"] {
                for gap in ["", " \t", "\r\n  "] {
                    let raw = format!("{gap}{sign}{gap}{value}{gap}");
                    let source = format!("parameters p; p={raw};");
                    RELEXED_ASSIGNMENTS.set(0);
                    let model = parse(&source);
                    let id = model.param_assignments[0].expr.unwrap();
                    let syntax = &model.assignment_syntax[&id];
                    assert!(syntax.written_plain_number && syntax.full_rhs, "{source:?}");
                    assert_eq!(RELEXED_ASSIGNMENTS.get(), 0, "{source:?}");
                }
            }
        }
        for (rhs, plain) in [
            ("@{n}", false),
            ("(-3)", false),
            ("- /* explanation */ 3", true),
            ("+3+0", false),
        ] {
            let model = parse(&format!("@#define n=3\nparameters p; p={rhs};"));
            let id = model.param_assignments[0].expr.unwrap();
            assert_eq!(
                model.assignment_syntax[&id].written_plain_number, plain,
                "{rhs}"
            );
        }
    }

    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn parser_positions_follow_rewrites_without_copying_plain_identity_tables() {
        // Forking a large model used to duplicate two indices per token.
        // A joined label must still locate both its original tokens and the
        // token immediately after it, even after several earlier rewrites.
        use crate::retained_memory::{Owner, Scope};
        for count in [1, 7, 113] {
            for nl in [" ", "\n", "\r\n"] {
                let text: String = (0..count)
                    .map(|i| format!("var y{i}(long_name='a{nl}b');\n"))
                    .collect();
                let model = parse(&text);
                let owner = Owner::new();
                let empty = owner.bytes();
                let origins = {
                    let _scope = Scope::enter(owner.clone());
                    model.expanded_token_origins.clone()
                };
                let raw = tokenize(&text);
                let mut first = vec![None; raw.len()];
                assert_eq!(model.endogenous.len(), count);
                assert_eq!(origins.len(), model.expanded_tokens.len());
                for (i, token) in model.expanded_tokens.iter().enumerate() {
                    // A closing quote and following punctuation can come
                    // from the same original, line-bounded string token.
                    let covered = if token.kind == TokenKind::Eof {
                        raw.len() - 1..raw.len()
                    } else {
                        raw.partition_point(|t| t.span.end <= token.span.start)
                            ..raw.partition_point(|t| t.span.start < token.span.end)
                    };
                    assert_eq!(origins.range(i), covered);
                    for j in covered {
                        first[j].get_or_insert(i);
                    }
                }
                for (order, expected) in first.into_iter().enumerate() {
                    assert!(expected.is_some());
                    assert_eq!(origins.parser_index(order), expected);
                }
                assert_eq!(origins.parser_index(raw.len()), None);
                if nl == " " {
                    assert_eq!(owner.bytes(), empty);
                }
            }
        }
    }

    #[test]
    fn multiline_declaration_labels_copy_only_the_joined_tokens() {
        // Copying every token here also duplicated generated spellings and
        // origin owners even when no string crossed a line.
        for count in [1, 7, 45] {
            for (label, joins) in [("one;label", 0), ("one\n{two;three}", count)] {
                let text = (0..count)
                    .map(|i| format!("var y{i}(long_name='{label}');\n"))
                    .collect::<String>();
                STRING_TOKEN_COPIES.set(0);
                let model = parse(&text);
                assert_eq!(model.endogenous.len(), count);
                for (i, decl) in model.endogenous.iter().enumerate() {
                    assert_eq!(decl.long_name.as_deref(), Some(label));
                    assert_eq!(
                        &text[decl.span.start as usize..decl.span.end as usize],
                        format!("y{i}")
                    );
                }
                assert!(
                    STRING_TOKEN_COPIES.get() <= joins,
                    "{} copies for {joins} multiline strings",
                    STRING_TOKEN_COPIES.get()
                );
            }
        }
    }

    #[test]
    fn statement_heads_share_block_classification_with_assignment_refusals() {
        // A command followed by '=' is still a command, even when adjacent
        // assignments use a case-sensitive name with the same prefix.
        for head in [
            "model",
            "MoDeL",
            "steady",
            "STEADY",
            "initval",
            "sToCh_SiMuL",
        ] {
            for count in [1, 7, 71] {
                let name = format!("{head}_gain");
                let text = format!(
                    "PaRaMeTeRs {name};\n{}{head} = 0.2;\n",
                    format!("{name}=1;\n").repeat(count)
                );
                STATEMENT_BLOCK_TESTS.set(0);
                let model = parse(&text);
                assert_eq!(model.param_assignments.len(), count, "{head}");
                assert!(
                    model
                        .param_assignments
                        .iter()
                        .all(|a| model.name(a.name) == name)
                );
                let issue = model
                    .parse_issues
                    .iter()
                    .find(|issue| matches!(issue.kind, ParseIssueKind::UnexpectedEqual))
                    .unwrap_or_else(|| panic!("{head}: {:?}", model.parse_issues));
                assert_eq!(issue.span.start as usize, text.rfind('=').unwrap());
                assert_eq!(
                    STATEMENT_BLOCK_TESTS.get(),
                    model.statements.len(),
                    "{head}: {count}"
                );
            }
        }
    }

    #[test]
    fn declaration_lists_keep_written_order_without_copying_each_token() {
        // Losing an emitted name or its span confuses both go-to-definition
        // and the MCP source view. Copying every token scales with the list.
        for keyword in [
            "var",
            "varexo",
            "varexo_det",
            "parameters",
            "predetermined_variables",
            "model_local_variable",
        ] {
            for (separator, emitted) in [(" ", false), (", ", false), (", ", true)] {
                let mut copies = None;
                for count in [1, 17, 513] {
                    let names = (0..count).map(|i| format!("p{i}")).collect::<Vec<_>>();
                    let list = names.join(separator);
                    let text = if emitted {
                        format!("@#define names = \"{list}\"\n{keyword} @{{names}};")
                    } else {
                        format!("{keyword} {list};")
                    };
                    COPIED_TOKENS.set(0);
                    let model = parse(&text);
                    assert!(model.parse_issues.is_empty(), "{:?}", model.parse_issues);
                    assert_eq!(model.written_declarations.len(), count);
                    for (i, row) in model.written_declarations.iter().enumerate() {
                        let decl = &row.declaration;
                        assert_eq!(model.name(decl.name), names[i]);
                        assert_eq!(row.written_kind, keyword);
                        let span = decl.span;
                        let written = &text[span.start as usize..span.end as usize];
                        assert_eq!(written, if emitted { "@{names}" } else { &names[i] });
                        let token = 1 + i * if separator == " " { 1 } else { 2 };
                        assert_eq!(row.token_range, token..token + 1);
                    }
                    let work = COPIED_TOKENS.get();
                    assert_eq!(*copies.get_or_insert(work), work, "{keyword} x {count}");
                }
            }
        }
    }

    #[test]
    fn long_expression_reads_each_spelling_without_copying_the_token_stream() {
        // Repeated expression terms need source spans and interned names.
        // Cloning tokens here would also duplicate synthesized macro text.
        for term in ["y(-1)*(-0.25)", "exp(log(y))", "@{piece}"] {
            let mut copies = None;
            for count in [1, 13, 57] {
                let rhs = std::iter::repeat_n(term, count)
                    .collect::<Vec<_>>()
                    .join("+");
                let text = format!("@#define piece = \"y(+1)*0.7\"\nvar y; model; y={rhs}; end;");
                OPENER_QUERIES.set(0);
                COPIED_TOKENS.set(0);
                let model = parse(&text);
                assert!(
                    model.parse_issues.is_empty(),
                    "{term}: {:?}",
                    model.parse_issues
                );
                assert_eq!(model.model_expression_uses.len(), count + 1);
                for usage in &model.model_expression_uses[1..] {
                    let span = usage.span;
                    let written = &text[span.start as usize..span.end as usize];
                    assert_eq!(written, if term == "@{piece}" { term } else { "y" });
                    assert_eq!(model.name(usage.name), "y");
                    assert_eq!(
                        usage.timing,
                        match term {
                            "@{piece}" => 1,
                            "exp(log(y))" => 0,
                            _ => -1,
                        }
                    );
                }
                let work = (COPIED_TOKENS.get(), OPENER_QUERIES.get());
                assert_eq!(*copies.get_or_insert(work), work, "{term} x {count}");
            }
        }
    }

    #[test]
    fn repeated_numbers_retain_one_spelling_per_constructor_identity() {
        // A model with long, repeated coefficients used to copy each spelling
        // twice. Equal f64 values with different source text must stay distinct.
        for raw in ["0", ".50", "1D-3", &format!("0.{}1", "0".repeat(512))] {
            let source = format!("var y; model; y={raw}+{raw}+0.5; end;");
            let model = parse(&source);
            let mut repeated = model
                .numeric_literal_texts
                .values()
                .map(AsRef::as_ref)
                .filter(|&text| text == raw);
            let first = repeated.next().unwrap();
            let second = repeated.next().unwrap();
            assert_eq!(first.as_ptr(), second.as_ptr(), "{source}");
            assert!(
                model
                    .numeric_literal_texts
                    .values()
                    .any(|text| text.as_ref() == "0.5")
            );
        }
    }

    #[test]
    fn a_numeric_token_supplies_its_constructor_and_written_value_once() {
        use crate::engine::language::lexer::NUMERIC_CONVERSIONS;
        // Re-reading the same spelling for folding, the constructor and
        // the numeric index multiplies work on every calibrated parameter.
        for (raw, value) in [
            ("12", 12.0),
            ("2.5000", 2.5),
            (".75E+1", 7.5),
            ("1D-3", 1.0),
        ] {
            for source in [
                format!("parameters p; p={raw};"),
                format!("var y; model; y={raw}; end;"),
                format!("varexo e; shocks; var e; stderr {raw}; end;"),
            ] {
                NUMERIC_CONVERSIONS.set(0);
                let model = parse(&source);
                assert!(model.parse_issues.is_empty(), "{source}");
                assert_eq!(model.numeric_literal_texts.len(), 1, "{source}");
                let (&id, spelling) = model.numeric_literal_texts.iter().next().unwrap();
                assert_eq!(spelling.as_ref(), raw);
                assert_eq!(model.numeric_literals[&id], value);
                assert_eq!(model.exprs.get(id).interned, Some(value));
                assert_eq!(NUMERIC_CONVERSIONS.get(), 1, "{source}");
            }
            // Interpolation has distinct written and emitted bytes. Only
            // the emitted literal can supply the numeric index.
            let model = parse(&format!(
                "@#define v = \"{raw}\"\nvar y; model; y=@{{v}}; end;"
            ));
            let id = model.equations[0].rhs_expr.unwrap();
            assert_eq!(model.numeric_literal_texts[&id].as_ref(), raw);
            assert_eq!(model.numeric_literals[&id], value);
            assert_eq!(model.exprs.get(id).interned, None);
        }
    }

    #[test]
    fn d_exponents_and_ordinary_constants_keep_their_pinned_expression_roles() {
        // Guards token splitting creating a phantom d3 symbol or Inf/NaN local.
        for source in [
            "var y;model;y=1d3;end;",
            "parameters p;p=1D-3;",
            "parameters p;p=Inf;",
            "parameters p;p=NaN;",
        ] {
            let model = parse(source);
            assert!(
                model.parse_issues.is_empty(),
                "{source}: {:?}",
                model.parse_issues
            );
            assert!(
                model
                    .symbol_type_events
                    .iter()
                    .all(|event| !["d3", "D", "Inf", "NaN"].contains(&model.name(event.name)))
            );
            assert!(
                model
                    .equations
                    .first()
                    .and_then(|equation| equation.rhs_expr)
                    .or_else(|| model
                        .param_assignments
                        .first()
                        .and_then(|assignment| assignment.expr))
                    .is_some_and(|id| matches!(model.exprs.get(id).kind, ExprKind::Number))
            );
        }
        // The pin accepts D lexically but its strtod constructor reads the
        // mantissa. 1d3-1 therefore constructs zero and the division refuses.
        let model = parse("parameters p;p=1/(1d3-1);");
        assert!(
            model
                .const_fold_errors
                .iter()
                .any(|(_, code, _)| *code == "E278")
        );
        let model = parse("var y;model;y=Inf;end;");
        assert!(model.parse_issues.iter().any(|issue| matches!(&issue.kind, ParseIssueKind::BisonSyntax(message) if message.contains("INF_CONSTANT"))));
    }
}
