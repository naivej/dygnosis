//! Parse skip for Dynare command statements (option lists are not assignments).

use crate::engine::language::lexer::{Token, TokenKind};
use crate::engine::language::span::{Span, SpanCoverage};

const TERMINAL_COMMANDS: &[&str] = &[
    "stoch_simul",
    "estimation",
    "simul",
    "perfect_foresight_solver",
    "ramsey_policy",
    "discretionary_policy",
    "osr",
    "sensitivity",
    "dynare_sensitivity",
    "send_endogenous_variables_to_workspace",
];

/// Recovery needs these boundaries only after a potential merged
/// assignment. The parser and diagnostics see the same execution tokens.
#[derive(Debug, Clone)]
pub(crate) struct AssignmentContext {
    pub(crate) commands: SpanCoverage,
    pub(crate) terminal: Option<u32>,
}

impl AssignmentContext {
    pub(crate) fn new(tokens: &[Token], src: &str) -> Self {
        let commands = SpanCoverage::new(command_stmt_spans(tokens, src));
        let terminal = tokens
            .iter()
            .take_while(|_| !crate::engine::control::cancelled())
            .find(|token| {
                if token.kind != TokenKind::Ident {
                    return false;
                }
                let text = token.text(src);
                TERMINAL_COMMANDS
                    .iter()
                    .any(|name| text.eq_ignore_ascii_case(name))
            })
            .map(|token| token.span.start);
        Self { commands, terminal }
    }
}

/// 0.1 command names that are not in `COMMAND_OPTIONS`.
const PARSE_SKIP_EXTRAS: &[&str] = &["dynasave", "dynatype", "model_diagnostics"];

/// 0.9 P-hank: the heterogeneity family is parsed, not skipped.
const PARSED_FAMILY: &[&str] = &[
    "heterogeneity_compute_steady_state",
    "heterogeneity_dimension",
    "heterogeneity_load_steady_state",
    "heterogeneity_simulate",
    "heterogeneity_solve",
];

/// The pin's `DynareFlex.ll` `INITIAL` keyword set (`9c61fb6e`): every spelling that
/// makes a line enter a Dynare statement on its own. A top-level line whose head is
/// neither one of these nor a declared symbol is native MATLAB text, and 7.1 makes
/// no language claim on it.
const PIN_STATEMENT_KEYWORDS: &[&str] = &[
    "bvar_density",
    "bvar_forecast",
    "bvar_irf",
    "calib_smoother",
    "change_type",
    "check",
    "compilation_setup",
    "conditional_forecast",
    "conditional_forecast_paths",
    "corr",
    "data",
    "database",
    "deterministic_trends",
    "discretionary_policy",
    "dsample",
    "dynasave",
    "dynatype",
    "endval",
    "epilogue",
    "estimated_params",
    "estimated_params_bounds",
    "estimated_params_init",
    "estimated_params_remove",
    "estimation",
    "evaluate_planner_objective",
    "extended_path",
    "external_function",
    "filter_initial_state",
    "forecast",
    "generate_irfs",
    "heterogeneity_compute_steady_state",
    "heterogeneity_dimension",
    "heterogeneity_load_steady_state",
    "heterogeneity_simulate",
    "heterogeneity_solve",
    "heteroskedastic_shocks",
    "histval",
    "histval_file",
    "homotopy_setup",
    "identification",
    "init2shocks",
    "initial_condition_decomposition",
    "initval",
    "initval_file",
    "irf_calibration",
    "load_params_and_steady_state",
    "log_trend_var",
    "markov_switching",
    "matched_irfs",
    "matched_irfs_weights",
    "matched_moments",
    "method_of_moments",
    "model",
    "model_comparison",
    "model_diagnostics",
    "model_info",
    "model_local_variable",
    "model_options",
    "model_remove",
    "model_replace",
    "moment_calibration",
    "ms_compute_mdd",
    "ms_compute_probabilities",
    "ms_estimation",
    "ms_forecast",
    "ms_irf",
    "ms_simulation",
    "ms_variance_decomposition",
    "mshocks",
    "observation_trends",
    "occbin_constraints",
    "occbin_graph",
    "occbin_setup",
    "occbin_solver",
    "occbin_write_regimes",
    "optim_weights",
    "osr",
    "osr_params",
    "osr_params_bounds",
    "pac_model",
    "pac_target_info",
    "parameters",
    "perfect_foresight_controlled_paths",
    "perfect_foresight_setup",
    "perfect_foresight_solver",
    "perfect_foresight_with_expectation_errors_setup",
    "perfect_foresight_with_expectation_errors_solver",
    "planner_objective",
    "plot_conditional_forecast",
    "plot_shock_decomposition",
    "posterior_function",
    "predetermined_variables",
    "prior_function",
    "priors",
    "ramsey_constraints",
    "ramsey_model",
    "ramsey_policy",
    "realtime_shock_decomposition",
    "resid",
    "rplot",
    "save_params_and_steady_state",
    "sbvar",
    "sensitivity",
    "set_time",
    "shock_decomposition",
    "shock_groups",
    "shock_paths",
    "shocks",
    "simul",
    "smoother2histval",
    "squeeze_shock_decomposition",
    "std",
    "steady",
    "steady_state_model",
    "stoch_simul",
    "svar",
    "svar_global_identification_check",
    "svar_identification",
    "trend_component_model",
    "trend_var",
    "var",
    "var_expectation_model",
    "var_model",
    "var_remove",
    "varexo",
    "varexo_det",
    "varexobs",
    "varobs",
    "verbatim",
    "write_latex_dynamic_model",
    "write_latex_original_model",
    "write_latex_static_model",
    "write_latex_steady_state_model",
];

/// Whether `name` is one of the pin's statement keywords.
pub(crate) fn is_pin_statement_keyword(name: &str) -> bool {
    PIN_STATEMENT_KEYWORDS
        .iter()
        .any(|kw| name.eq_ignore_ascii_case(kw))
}

/// Catalog command or 0.1 extra. A command *statement* is this name plus `(` or `;`, not `=`.
pub(crate) fn is_parse_skip_command(name: &str) -> bool {
    if PARSED_FAMILY.iter().any(|c| name.eq_ignore_ascii_case(c)) {
        return false;
    }
    crate::engine::catalog::is_known_command(name)
        || PARSE_SKIP_EXTRAS
            .iter()
            .any(|c| name.eq_ignore_ascii_case(c))
}

/// The parser, recovery checks and companion lookup each choose their
/// own heads. The scanner supplies the matching semicolon, even if the
/// head is inside an unfinished outer call. A completed, accepted outer
/// head owns its contents. The closing parenthesis alone is insufficient.
fn terminated_heads(
    tokens: &[Token],
    mut accepts: impl FnMut(usize, usize) -> bool,
) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut stack = Vec::new();
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate() {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        match token.kind {
            TokenKind::LParen => {
                depth += 1;
                if i > 0 && tokens[i - 1].kind == TokenKind::Ident {
                    stack.push((depth, i - 1, ranges.len()));
                }
            }
            TokenKind::Semi if i > 0 && tokens[i - 1].kind == TokenKind::Ident => {
                if accepts(i - 1, i) {
                    ranges.push(i - 1..i + 1);
                }
            }
            TokenKind::RParen => {
                if let Some(&(level, start, prior)) = stack.last()
                    && level == depth
                {
                    stack.pop();
                    if tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Semi)
                        && accepts(start, i + 1)
                    {
                        ranges.truncate(prior);
                        ranges.push(start..i + 2);
                    }
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    ranges
}

/// Non-overlapping token executions, including the terminating semicolon.
/// Macro iterations can cover identical written spans.
pub(crate) fn command_statements(tokens: &[Token], src: &str) -> Vec<std::ops::Range<usize>> {
    terminated_heads(tokens, |start, _| {
        is_parse_skip_command(tokens[start].text(src))
    })
}

/// A new opener replaces an unterminated one. Only an explicit `end;`
/// closes a block. Callers decide which dialect of header to recognize.
pub(crate) fn block_ranges(
    tokens: &[Token],
    src: &str,
    mut accepts: impl FnMut(usize, &str, usize) -> bool,
) -> Vec<Span> {
    let heads = terminated_heads(tokens, |start, semi| {
        let name = tokens[start].text(src);
        (semi == start + 1 && name.eq_ignore_ascii_case("end")) || accepts(start, name, semi)
    });
    let mut pending = None;
    let mut ranges = Vec::new();
    for head in heads {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        let token = &tokens[head.start];
        if token.text(src).eq_ignore_ascii_case("end") {
            if let Some(start) = pending.take() {
                ranges.push(Span {
                    start,
                    end: tokens[head.end - 1].span.end,
                });
            }
        } else {
            pending = Some(token.span.start);
        }
    }
    ranges
}

#[cfg(test)]
thread_local! { pub(crate) static COMMAND_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub(crate) fn command_stmt_spans(tokens: &[Token], src: &str) -> Vec<Span> {
    #[cfg(test)]
    COMMAND_SCANS.update(|n| n + 1);
    command_statements(tokens, src)
        .into_iter()
        .map(|range| Span {
            start: tokens[range.start].span.start,
            end: tokens[range.end - 1].span.end,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{control, language::lexer::tokenize};

    #[test]
    fn unfinished_command_heads_do_not_rescan_the_rest_of_the_line() {
        // Editing a nest of incomplete option lists used to scan every
        // suffix again. A completed outer statement owns any inner calls.
        for depth in [1, 4, 37, 400] {
            for complete in [false, true] {
                for interior in [
                    "check;",
                    "estimation(datafile=a);",
                    "stoch_simul(order=1); check;",
                ] {
                    let prefix = "estimation(".repeat(depth);
                    let end = if complete {
                        format!("{};", ")".repeat(depth))
                    } else {
                        String::new()
                    };
                    let text = format!("){prefix}{interior}{end} model_diagnostics;");
                    let tokens = tokenize(&text);
                    let commands = control::within_checks(4 * tokens.len() + 2, || {
                        command_stmt_spans(&tokens, &text)
                    })
                    .expect("repeated scans through the unfinished calls");
                    let mut expected = if complete {
                        vec![format!("{prefix}{interior}{end}")]
                    } else {
                        interior
                            .split_ascii_whitespace()
                            .map(str::to_owned)
                            .collect()
                    };
                    expected.push("model_diagnostics;".to_owned());
                    let actual: Vec<_> = commands
                        .iter()
                        .map(|s| &text[s.start as usize..s.end as usize])
                        .collect();
                    assert_eq!(actual, expected, "{text}");
                }
            }
        }
    }
}
