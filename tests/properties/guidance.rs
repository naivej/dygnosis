//! Exercise the alternatives in the public explanations, including the
//! difference between a Dynare refusal and advice added by the editor.

use super::{HONESTY_FIRE, fixture, read_path};
use dygnosis::explain::{ExplainKind, explain};
use dygnosis::{Severity, check_file, dynare_explain};

fn example(code: &str, source: &str, expected: bool) -> String {
    // Resolve the writer's data file relative to the same directory for
    // the rejected and allowed declarations.
    let path = fixture("d_writer/guidance.mod");
    let diags = check_file(source, path.to_str().unwrap());
    let hits: Vec<_> = diags.iter().filter(|d| d.code == code).collect();
    assert_eq!(!hits.is_empty(), expected, "{code} in {source}: {diags:?}");
    if !expected {
        return String::new();
    }
    let entry = explain(code).unwrap();
    let guidance = dynare_explain(code);
    if code == "W094" {
        assert_eq!(entry.kind, ExplainKind::Added);
        assert!(hits.iter().all(|d| d.severity == Severity::Warning));
        assert!(!guidance.contains("Dynare refuses") && !guidance.contains("Dynare needs"));
    } else {
        assert_eq!(entry.kind, ExplainKind::Shared, "{code}");
        assert!(hits.iter().all(|d| d.severity == Severity::Error));
        let quoted = HONESTY_FIRE.iter().filter(|r| r.code == code).any(|r| {
            guidance.contains(r.their_needle)
                || (code == "E271" && guidance.contains("option {name} declared twice"))
        });
        assert!(quoted, "{code}: missing Dynare message in {guidance}");
    }
    hits[0].message.clone()
}

// A dated parameter is allowed and declaring the local *before* its first
// read permits a later definition. OSR accepts either objective form.
#[test]
fn leads_forward_uses_and_osr_have_the_documented_exceptions() {
    for name in ["tau", "local_2"] {
        for offset in [-2, -1, 0, 1, 3] {
            for declaration in ["parameters", "varexo_det"] {
                let text = format!("var y; {declaration} {name}; model; y={name}({offset}); end;");
                example("E024", &text, declaration == "varexo_det" && offset != 0);
            }
        }
        for declaration in ["", "parameters", "model_local_variable"] {
            let prefix = if declaration.is_empty() {
                String::new()
            } else {
                format!("{declaration} {name};")
            };
            let text = format!("var y; {prefix} model; y={name}; # {name}=1; end;");
            example("E025", &text, declaration != "model_local_variable");
        }
    }
    assert!(dynare_explain("E025").contains("model_local_variable"));
    for params in ["", "osr_params rho;"] {
        for objective in ["", "optim_weights; y 1; end;", "planner_objective y^2;"] {
            let text = format!(
                "var y; parameters rho; rho=.5; model; y=rho*y(-1); end; {objective} {params} osr;"
            );
            example("E103", &text, params.is_empty() || objective.is_empty());
            if !objective.is_empty() {
                assert!(
                    dynare_explain("E103").contains(objective.split([' ', ';']).next().unwrap())
                );
            }
        }
    }
}

// Bounds are inclusive for the starting point. An unknown skew is a
// parse refusal, while the reserved prior weight needs no declaration.
#[test]
fn parameter_advice_distinguishes_type_errors_from_inconsistent_bounds() {
    for lower in [1, 2, 3] {
        for upper in [2, 3] {
            for start in 0..=4 {
                let text =
                    format!("parameters rho; estimated_params; rho,{start},{lower},{upper}; end;");
                example(
                    "W094",
                    &text,
                    lower >= upper || !(lower..=upper).contains(&start),
                );
            }
        }
    }
    for symbol in ["unknown", "skew zzz", "dsge_prior_weight", "rho"] {
        let text = format!("parameters rho; estimated_params; {symbol},0.5; end;");
        example("E093", &text, matches!(symbol, "unknown" | "skew zzz"));
    }
    assert!(dynare_explain("E093").contains("Unknown symbol: zzz."));
}

// Dynare's internal option keys and generic parser errors must not replace
// the option, constraint or declaration the user can actually edit.
#[test]
fn syntax_exceptions_identify_the_written_repair() {
    for (command, option, prefix, values) in [
        (
            "initial_condition_decomposition",
            "type",
            "initial_condition_decomp",
            ["qoq", "yoy"],
        ),
        (
            "plot_shock_decomposition",
            "fig_name",
            "plot_shock_decomp",
            ["'a'", "'b'"],
        ),
    ] {
        let internal = format!("{prefix}.{option}");
        assert!(explain("E271").unwrap().body.contains(&internal));
        assert!(!dynare_explain("E271").contains(&internal));
        for value in values {
            let first = format!("{option}={value}");
            for extra in ["".to_owned(), format!(",{option}={}", values[0])] {
                let text = format!("var y; model; y=0; end; {command}({first}{extra}) y;");
                let message = example("E271", &text, !extra.is_empty());
                if !extra.is_empty() {
                    assert_eq!(message, format!("option {option} declared twice"));
                }
            }
        }
    }
    for operator in ["=", "+", "<", ">"] {
        let text = format!(
            "var y; model; y=0; end; ramsey_model; ramsey_constraints; y {operator} 0; end;"
        );
        example("E319", &text, matches!(operator, "=" | "+"));
    }
    assert!(explain("E319").unwrap().body.contains("unexpected EQUAL"));
    for options in [
        "",
        "name=",
        "typo",
        "nargs=1",
        "name=foo",
        "name=foo,name=bar",
    ] {
        let text = format!("external_function({options});");
        example("E322", &text, !options.starts_with("name=foo"));
        example("E271", &text, false);
    }
    assert!(explain("E322").unwrap().body.contains("syntax error"));
}

// A name in the data file is enough to trigger a writer error for a
// trend or epilogue name, even when an earlier Compute failure masks it.
#[test]
fn loader_advice_keeps_the_writer_and_compute_failures_separate() {
    for (kind, file) in [
        ("epilogue", "e380_params.txt"),
        ("used_trend", "e380_used_trend_params.txt"),
    ] {
        let text = read_path(&fixture(&format!("d_writer/e380_load_params_{kind}.mod")));
        example("E380", &text, true);
        for allowed in ["parameters", "var", "varexo", "varexo_det"] {
            let text =
                format!("parameters rho; {allowed} A; load_params_and_steady_state('{file}');");
            example("E380", &text, false);
        }
    }
    assert!(explain("E380").unwrap().body.contains("cross-partial"));
    assert!(!dynare_explain("E380").contains("cross-partial"));
}
