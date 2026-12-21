//! Regression and official reach checks for repaired Dynare statement readers.
use dygnosis::{JsonStage, Severity, analyze, find_preprocessor, parse, run_preprocessor};
use std::time::Duration;

const BASE: &str = "var y;varexo e;parameters a;a=0.5;model;y=a*y(-1)+e;end;";

fn assert_code(source: &str, code: &str, needle: &str) {
    let diagnostics = analyze(&parse(source));
    assert!(
        diagnostics
            .iter()
            .any(|row| row.code == code && row.message.contains(needle)),
        "expected {code}: {needle}; got {diagnostics:?}"
    );
    if let Some(binary) = find_preprocessor(None) {
        let official = run_preprocessor(
            source,
            &binary,
            None,
            Duration::from_secs(30),
            JsonStage::Check,
        );
        assert!(!official.success, "official accepted: {source}");
        assert!(
            format!("{}{}", official.raw_stdout, official.raw_stderr).contains(needle),
            "official message: {}{}",
            official.raw_stdout,
            official.raw_stderr
        );
    }
}

// The alias must execute the prior reader and reach its unknown/type checks.
#[test]
fn priors_alias_retains_rows_and_reaches_generic_prior_checks() {
    for head in ["priors", "estimated_params"] {
        let source = format!("{BASE}{head};a,0.5,,,beta_pdf,0.5,0.1;end;");
        let model = parse(&source);
        assert_eq!(model.estimated_params.len(), 1);
        assert_eq!(model.name(model.estimated_params[0].name), "a");
        assert!(
            !analyze(&model)
                .iter()
                .any(|row| row.severity == Severity::Error),
            "{:?}",
            analyze(&model)
        );
        assert_code(
            &format!("{BASE}{head};ghost,0.5,,,beta_pdf,0.5,0.1;end;"),
            "E093",
            "ghost",
        );
    }
}

// A refused instruction order or missing separator cannot claim completed Parse.
#[test]
fn controlled_paths_require_order_separators_and_complete_values() {
    for tail in [
        "exogenize y;endogenize e;periods 1;values 2;",
        "exogenize y;periods 1;values 2;endogenize e",
        "exogenize y;periods 1;values (a+);endogenize e;",
        "exogenize y;periods 1;values 2,;endogenize e;",
    ] {
        let source = format!("{BASE}perfect_foresight_controlled_paths;{tail}end;");
        let model = parse(&source);
        assert!(
            analyze(&model).iter().any(|row| row.code == "E001"),
            "{tail}"
        );
        if let Some(binary) = find_preprocessor(None) {
            assert!(
                !run_preprocessor(
                    &source,
                    &binary,
                    None,
                    Duration::from_secs(30),
                    JsonStage::Check
                )
                .success,
                "{tail}"
            );
        }
    }
    let source = format!(
        "{BASE}perfect_foresight_controlled_paths;exogenize y;periods 1;values (a);endogenize e;end;"
    );
    let model = parse(&source);
    assert!(
        !analyze(&model)
            .iter()
            .any(|row| row.severity == Severity::Error)
    );
}

// A range must consume its complete production; rejected text creates no row.
#[test]
fn calibration_rows_reject_trailing_and_missing_tokens() {
    for (head, names) in [("moment_calibration", "y,y"), ("irf_calibration", "y,e")] {
        for range in ["-1,1", "[-1,1],2", "[1 2,3]", "[1,2", "[1,]"] {
            let source = format!("{BASE}{head};{names},{range};end;");
            assert_code(&source, "E001", "syntax error");
            let model = parse(&source);
            assert!(
                model
                    .moment_calibration
                    .iter()
                    .all(|block| block.rows.is_empty()),
                "{range}"
            );
            assert!(
                model
                    .irf_calibration
                    .iter()
                    .all(|block| block.rows.is_empty()),
                "{range}"
            );
        }
        let source = format!("{BASE}{head};{names},[-1,1];end;");
        assert!(
            !analyze(&parse(&source))
                .iter()
                .any(|row| row.severity == Severity::Error)
        );
    }
}

// New alias/path reading must reach existing generic diagnostics, without
// inventing a new code or treating a later retype as the earlier type.
#[test]
fn controlled_path_callbacks_reach_name_type_and_count_checks() {
    for (row, code, needle) in [
        (
            "exogenize missing;periods 1;values 2;endogenize e;",
            "E058",
            "Unknown symbol: missing",
        ),
        (
            "exogenize a;periods 1;values 2;endogenize e;",
            "E317",
            "a is not endogenous",
        ),
        (
            "exogenize y;periods 1;values 2;endogenize a;",
            "E387",
            "a is not exogenous",
        ),
        (
            "exogenize y;periods 1 2;values 2;endogenize e;",
            "E406",
            "The number of periods is different from the number of values",
        ),
    ] {
        assert_code(
            &format!("{BASE}perfect_foresight_controlled_paths;{row}end;"),
            code,
            needle,
        );
    }
}

// Alias, calibration and trend readers must reach existing type, duplicate,
// declaration-order and expression gates on their newly retained rows.
#[test]
fn repaired_readers_reach_existing_generic_diagnostics() {
    assert_code(
        &format!("{BASE}priors;a,0.5,,,beta_pdf,0.5,0.1;a,0.5,,,beta_pdf,0.5,0.1;end;"),
        "E244",
        "declared twice",
    );
    assert_code(
        &format!("{BASE}priors;y,0.5,,,beta_pdf,0.5,0.1;end;"),
        "E093",
        "y",
    );
    assert_code(
        "var y;model;y=0;end;priors;a,0.5,,,beta_pdf,0.5,0.1;end;parameters a;",
        "E093",
        "a",
    );
    for (head, row, code, needle) in [
        ("moment_calibration", "missing,y,[0,1]", "E058", "missing"),
        (
            "moment_calibration",
            "a,y,[0,1]",
            "E317",
            "a is not endogenous",
        ),
        ("irf_calibration", "y,a,[0,1]", "E387", "not an exogenous"),
        ("observation_trends", "y(a+)", "E001", "syntax error"),
    ] {
        assert_code(&format!("{BASE}{head};{row};end;"), code, needle);
    }
}

fn path_source(controlled: bool, periods: &str, values: &str) -> String {
    if controlled {
        format!(
            "{BASE}perfect_foresight_controlled_paths;exogenize y;periods {periods};values {values};endogenize e;end;"
        )
    } else {
        format!("{BASE}conditional_forecast_paths;var y;periods {periods};values {values};end;")
    }
}

// Keep one oracle for the syntax, range, and recovery controls across readers.
// Each caller checks the independent facts published by its own reader.
fn refused_power(template: &str) -> dygnosis::Model {
    let chain = if template.contains("matched_moments") {
        "y^2^3"
    } else {
        "a^b^c"
    };
    let source = template.replace('?', chain);
    let model = parse(&source);
    let errors: Vec<_> = analyze(&model)
        .into_iter()
        .filter(|d| d.code == "E001")
        .collect();
    assert_eq!(errors.len(), 1, "{source}: {errors:?}");
    let caret = source.find(chain).unwrap() + 3;
    official_parse(&source, false);
    assert_eq!(errors[0].message, "syntax error, unexpected POWER");
    assert_eq!(errors[0].span.start as usize, caret);
    assert_eq!(errors[0].span.end as usize, caret + 1);
    // A discarded expression must not supply a read to a later accepted row.
    let left = (caret - 3) as u32;
    assert!(
        !model
            .model_expression_uses
            .iter()
            .any(|r| r.span.start == left),
        "{source}"
    );
    assert!(
        !model
            .outside_expression_uses
            .iter()
            .any(|(_, span, _)| span.start == left),
        "{source}"
    );
    model
}

const PARAMS: &str = "parameters a b c; a=2; b=3; c=2;";
const POWER_MODEL: &str = "var y z; varexo u v; model; y=y(-1)+u; z=z(-1)+v; end;";

#[test]
fn rejected_objective_cannot_occupy_the_next_objectives_slot() {
    let prefix = format!("{PARAMS} {POWER_MODEL} planner_objective ?;");
    let alone = refused_power(&prefix);
    assert!(alone.planner_objective_span.is_none());
    assert!(alone.planner_objective_expr.is_none());
    assert!(
        !alone
            .statements
            .iter()
            .any(|s| s.name == "planner_objective")
    );
    let model = refused_power(&format!("{prefix} planner_objective z;"));
    assert_eq!(
        model.planner_objective_spans,
        [model.planner_objective_span.unwrap()]
    );
    assert_eq!(
        model.planner_objective_span.unwrap().start as usize,
        model.source.rfind("planner_objective").unwrap()
    );
}

#[test]
fn power_recovery_keeps_the_next_moment_constraint_or_weight() {
    let prefix = format!("{PARAMS} {POWER_MODEL}");
    let moments = refused_power(&format!("{prefix} matched_moments; ?; z; end;"));
    assert_eq!(moments.matched_moments.len(), 1);
    assert_eq!(moments.matched_moments[0].text, "z");
    let constraints = refused_power(&format!("{prefix} ramsey_constraints; y > ?; z < 3; end;"));
    assert_eq!(constraints.ramsey_constraints.len(), 1);
    assert_eq!(
        constraints.ramsey_constraints[0].span.start as usize,
        constraints.source.find("z <").unwrap()
    );
    let weights = refused_power(&format!("{prefix} optim_weights; y, z ?; z 1; end;"));
    assert_eq!(weights.optim_weights.len(), 1);
    assert_eq!(weights.name(weights.optim_weights[0].first), "z");
}

#[test]
fn power_refusals_leave_no_assignment_write_or_endval_instruction() {
    let prefix = format!("{PARAMS} {POWER_MODEL}");
    let terminal = refused_power(&format!("{prefix} endval; y=?; z=1; end;"));
    assert_eq!(terminal.endval.len(), 1);
    assert_eq!(terminal.name(terminal.endval[0].name), "z");
    let entries = &terminal.endval_instructions[0].entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(terminal.name(entries[0].name), "z");

    let history = refused_power(&format!("{prefix} histval; y(0)=?; z(-1)=1; end;"));
    assert_eq!(history.histval.len(), 1);
    assert_eq!(history.name(history.histval[0].name), "z");
    assert_eq!(history.histval[0].lag, -1);
    for model in [&terminal, &history] {
        let targets: Vec<_> = model
            .write_targets
            .iter()
            .map(|t| model.name(t.name))
            .collect();
        assert!(
            targets.contains(&"z") && !targets.contains(&"y"),
            "{targets:?}"
        );
    }
}

#[test]
fn discarded_powers_cannot_declare_implicit_names() {
    let source = "var y; endval; y=foo(a)^b^c; end; var a foo; model; y=1; a=1; foo=1; end;";
    let model = parse(source);
    assert!(
        analyze(&model)
            .iter()
            .any(|d| d.message.contains("unexpected POWER"))
    );
    assert!(model.mod_file_locals.is_empty());
    assert!(model.external_function_names.is_empty());
    let names: Vec<_> = model
        .symbol_type_events
        .iter()
        .map(|e| model.name(e.name))
        .collect();
    assert_eq!(names, ["y", "a", "foo"]);
    assert_eq!(
        model.final_symbol_kind(model.intern.lookup("a").unwrap()),
        Some("var")
    );
}

#[test]
fn the_second_caret_precedes_a_later_unexpected_block_closer() {
    for row in [
        "histval; y(0)=",
        "endval; y=",
        "optim_weights; y ",
        "ramsey_constraints; y > ",
        "shocks; var u; stderr ",
        "deterministic_trends; y(",
    ] {
        for tail in [" end;", "^exp(\nend;"] {
            let source = format!("{PARAMS} {POWER_MODEL} {row}?{tail} var w;");
            let model = refused_power(&source);
            assert_eq!(model.name(model.endogenous.last().unwrap().name), "w");
        }
    }
}

#[test]
fn refused_stderr_does_not_claim_its_shock_or_swallow_the_next_one() {
    let model = refused_power(&format!(
        "{PARAMS} {POWER_MODEL} shocks; var u; stderr ?; var v; stderr 1; end;"
    ));
    assert_eq!(model.shock_stmts.len(), 1);
    assert_eq!(model.shock_blocks[0].stochastic.len(), 1);
    assert_eq!(
        model
            .shocks_vars
            .iter()
            .map(|&id| model.name(id))
            .collect::<Vec<_>>(),
        ["v"]
    );
}

#[test]
fn refused_trend_does_not_make_the_following_trend_a_duplicate() {
    let model = refused_power(&format!(
        "{PARAMS} {POWER_MODEL} deterministic_trends; y(?); y(1); end;"
    ));
    assert!(model.deterministic_trends_dups.is_empty());
    let rows = &model.deterministic_trends[0].rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].expression.text, "1");
}

#[test]
fn refused_deflator_does_not_declare_names_and_stops_at_the_semicolon() {
    for expression in ["?", "(?)", "?^exp("] {
        let model = refused_power(&format!(
            "{PARAMS} var(deflator={expression}) y q; var z; model; z=0; end;"
        ));
        assert!(model.nonstationary_vars.is_empty());
        let names: Vec<_> = model
            .endogenous
            .iter()
            .map(|d| model.name(d.name))
            .collect();
        assert_eq!(names, ["z"]);
        assert_eq!(
            model.statements.iter().filter(|s| s.name == "var").count(),
            1
        );
        assert_eq!(model.equations[0].lhs, "z");
    }
}

#[test]
fn valid_power_syntax_preserves_moment_restrictions_and_policy_expressions() {
    // Grouping resolves the syntax error but cannot make a power base a variable.
    for (expr, invalid_moment) in [
        ("y^(2^3)", false),
        ("y^2*z^3", false),
        ("(y^2)^3", true),
        ("y^-2^3", true),
    ] {
        let source = format!("{POWER_MODEL} varobs y z; matched_moments; {expr}; end;");
        let errors: Vec<_> = analyze(&parse(&source))
            .into_iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.code)
            .collect();
        assert_eq!(
            errors,
            if invalid_moment { vec!["E386"] } else { vec![] },
            "{source}"
        );
    }
    for expr in ["(a^b)^c", "a^(b^c)", "a^-b^c", "a^b*c^b"] {
        let source = format!("{PARAMS} {POWER_MODEL} planner_objective {expr}; ramsey_model;");
        let model = parse(&source);
        assert!(model.planner_objective_expr.is_some());
        assert!(
            !analyze(&model).iter().any(|d| d.code == "E001"),
            "{source}"
        );
    }
}

fn official_parse(source: &str, accepted: bool) {
    if let Some(binary) = find_preprocessor(None) {
        let result = run_preprocessor(
            source,
            &binary,
            None,
            Duration::from_secs(30),
            JsonStage::Parse,
        );
        assert_eq!(
            result.success, accepted,
            "{source}\n{}{}",
            result.raw_stdout, result.raw_stderr
        );
        if !accepted {
            assert!(format!("{}{}", result.raw_stdout, result.raw_stderr).contains("syntax error"));
        }
    }
}

// Guards non-associative power and recovery of the following equation.
#[test]
fn ungrouped_powers_refuse_the_second_caret() {
    let prefix = "var y z; parameters a b c;\na=2; b=3; c=2;\nmodel;\n";
    for expression in ["a^b^c", "(a^b^c)", "exp(a^b^c)", "a^-b^c^a", "a^b^exp(c"] {
        let source = format!("{prefix}y={expression};\nz=1;\nend;\n");
        let model = parse(&source);
        let diagnostics = analyze(&model);
        let errors: Vec<_> = diagnostics
            .iter()
            .filter(|row| row.severity == Severity::Error)
            .collect();
        let caret = prefix.len() + 2 + expression.rfind('^').unwrap();
        assert_eq!(errors.len(), 1, "{source}: {diagnostics:?}");
        assert_eq!(errors[0].code, "E001", "{source}");
        assert_eq!(errors[0].message, "syntax error, unexpected POWER");
        assert_eq!(errors[0].span.start as usize, caret, "{source}");
        assert_eq!(errors[0].span.end as usize, caret + 1, "{source}");
        assert_eq!(model.equations.len(), 1, "{source}");
        assert_eq!(model.equations[0].text, "z = 1", "{source}");
        official_parse(&source, false);
    }

    for expression in ["(a^b)^c", "a^(b^c)", "a^b*c^b", "a^-b^c", "-a^b"] {
        let source = format!("{prefix}y={expression};\nz=1;\nend;\n");
        let model = parse(&source);
        let diagnostics = analyze(&model);
        assert!(
            diagnostics
                .iter()
                .all(|row| row.severity != Severity::Error),
            "{source}: {diagnostics:?}"
        );
        assert_eq!(model.equations.len(), 2, "{source}");
        official_parse(&source, true);
    }

    let source = "var y z; parameters a b c;\na=2; b=3; c=2;\nmodel; [name='target'] y=0; z=1; end;\nmodel_replace('target'); y=a^b^c; end;\n";
    let parsed = parse(source);
    let diagnostics = analyze(&parsed);
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|row| row.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{diagnostics:?}");
    assert_eq!(errors[0].message, "syntax error, unexpected POWER");
    assert_eq!(parsed.equations.len(), 1);
    assert_eq!(parsed.equations[0].text, "z = 1");
    official_parse(source, false);
}

// The same refusal prevents writes from ordinary and steady-state assignments.
#[test]
fn ungrouped_powers_discard_refused_assignments() {
    let source = "var y; parameters a b c;\na=extern_case(b^c^b); b=3; c=2;\nmodel; y=b; end;\n";
    let parsed = parse(source);
    assert_eq!(parsed.param_assignments.len(), 2);
    assert!(parsed.external_function_names.is_empty());
    assert!(parsed.statements.iter().all(|row| row.name != "a"));
    assert_code(source, "E001", "syntax error, unexpected POWER");

    let source = "var y; parameters a b c;\na=2; b=3; c=2;\nmodel; y=a; end;\nsteady_state_model;\ny=a^b^c;\ny=1;\nend;\n";
    let parsed = parse(source);
    assert_eq!(parsed.steady_state_equations.len(), 1);
    assert_eq!(parsed.steady_state_equations[0].rhs, "1");
    assert_code(source, "E001", "syntax error, unexpected POWER");

    let source = "var y; parameters a b c;\na=2; b=3; c=2;\noutside=a^b^c;\nmodel; y=a; end;\n";
    let parsed = parse(source);
    assert!(parsed.helper_assignments.iter().any(|row| row.native));
    assert_eq!(parsed.equations.len(), 1);
    assert!(
        analyze(&parsed)
            .iter()
            .all(|row| row.severity != Severity::Error)
    );
    official_parse(source, true);
}

// A bare signed number must not consume a Pratt power operand. Full
// expressions are legal only between the value-list parentheses.
#[test]
fn ordinary_path_values_keep_signed_number_and_expression_boundaries() {
    for controlled in [false, true] {
        for values in ["-2^2", "+2^2", "-2*2", "+2/2"] {
            let source = path_source(controlled, "1", values);
            let model = parse(&source);
            assert!(
                analyze(&model).iter().any(|row| row.code == "E001"),
                "{source}"
            );
            official_parse(&source, false);
        }
        for (periods, values) in [
            ("1", "(-2^2)"),
            ("1", "+2"),
            ("1 2", "-2 +2"),
            ("1,2", "-2,(a+2)"),
        ] {
            let source = path_source(controlled, periods, values);
            let model = parse(&source);
            assert!(
                !analyze(&model)
                    .iter()
                    .any(|row| row.severity == Severity::Error),
                "{source}: {:?}",
                analyze(&model)
            );
            official_parse(&source, true);
        }
    }
}

// Both callers must reject a partially consumed period list; no skipped
// comma, identifier or colon can produce a completed row callback.
#[test]
fn ordinary_path_periods_consume_exact_integer_or_date_ranges() {
    for controlled in [false, true] {
        for periods in [
            "1,",
            "1 garbage",
            ":1",
            "1:",
            "1::2",
            ",1",
            "1.5",
            "-1",
            "1:2000Q1",
            "2000Q1:1",
            "2000Q1-1",
            "2000Q1+1.5",
        ] {
            let source = path_source(controlled, periods, "2");
            let model = parse(&source);
            assert!(
                analyze(&model).iter().any(|row| row.code == "E001"),
                "{source}"
            );
            assert!(
                model
                    .controlled_paths
                    .iter()
                    .all(|block| block.stanzas.is_empty()),
                "{source}"
            );
            assert!(
                model
                    .conditional_forecast_paths
                    .iter()
                    .all(|block| block.rows.is_empty()),
                "{source}"
            );
            official_parse(&source, false);
        }
        for (periods, values) in [
            ("1:2", "2"),
            ("1 2,3", "1 2 3"),
            ("2000Q1:2000Q2", "2"),
            ("2000Q1+1:2000Q1+2", "(a)"),
            ("2000Q1,2000Q2", "2,3"),
        ] {
            if !controlled && periods.contains("2000Q") {
                continue;
            }
            let source = path_source(controlled, periods, values);
            let model = parse(&source);
            assert!(
                !analyze(&model)
                    .iter()
                    .any(|row| row.severity == Severity::Error),
                "{source}: {:?}",
                analyze(&model)
            );
            official_parse(&source, true);
        }
    }
}

// The block's DATE refusal runs after row callbacks; an earlier row type or
// count refusal must keep its own cause instead of being replaced by E482.
#[test]
fn conditional_dates_reach_the_pinned_block_callback_after_row_checks() {
    for periods in ["2000Q1", "2000Q1:2000Q2", "2000Q1+1"] {
        let source = path_source(false, periods, "2");
        assert_code(
            &source,
            "E482",
            "conditional_forecast_paths: dates are not allowed in the 'periods' keyword",
        );
        if let Some(binary) = find_preprocessor(None) {
            let result = run_preprocessor(
                &source,
                &binary,
                None,
                Duration::from_secs(30),
                JsonStage::Parse,
            );
            assert!(!result.success);
            assert!(
                format!("{}{}", result.raw_stdout, result.raw_stderr)
                    .contains("conditional_forecast_paths: dates are not allowed")
            );
        }
    }
    let source = path_source(false, "2000Q1,2000Q2", "2");
    assert_code(&source, "E343", "number of periods is different");
    assert!(
        !analyze(&parse(&source))
            .iter()
            .any(|row| row.code == "E482")
    );
    let source = format!("{BASE}conditional_forecast_paths;var a;periods 2000Q1;values 2;end;");
    assert_code(&source, "E317", "a is not endogenous");
    assert!(
        !analyze(&parse(&source))
            .iter()
            .any(|row| row.code == "E482")
    );
}
