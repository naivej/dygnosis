//! Writer-stage locks: refusals the official preprocessor prints only when it
//! writes the MATLAB files, after check and transform accept (0.5.5).
//!
//! Stage rule: `dev_logs/0.5/0.5.5/probe-writer.md`. The write run itself is the
//! honesty suite's (`tests/honesty.rs`); these locks are the product-side verdicts.

use dygnosis::{Diagnostic, analyze, check_file, parse};

fn fixture(rel: &str) -> String {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn fixture_path(rel: &str) -> String {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
        .to_str()
        .expect("utf-8 fixture path")
        .to_string()
}

fn codes(diags: &[Diagnostic]) -> Vec<&str> {
    diags.iter().map(|d| d.code.as_str()).collect()
}

fn quiet(diags: &[Diagnostic], code: &str) {
    assert!(
        diags.iter().all(|d| d.code != code),
        "expected no {code}, got {:?}",
        codes(diags)
    );
}

fn diags(rel: &str) -> Vec<Diagnostic> {
    analyze(&parse(&fixture(rel)))
}

fn file_diags(rel: &str) -> Vec<Diagnostic> {
    check_file(&fixture(rel), &fixture_path(rel))
}

/// One locked fire: fixture, code, and the exact 7.1 message.
struct Fire {
    code: &'static str,
    fixture: &'static str,
    message: &'static str,
}

/// Library fires: `analyze` sees them, no file beside the `.mod` involved.
const FIRES: &[Fire] = &[
    Fire {
        code: "E381",
        fixture: "d_writer/e381_steady_state_extfun.mod",
        message: "The expression inside a steady_state operator cannot contain external functions",
    },
    Fire {
        code: "W205",
        fixture: "d_writer/w205_shock_groups_label_reused.mod",
        message: "shock group label 'g1' has been reused. Only using the last definition.",
    },
];

/// Workspace-only fires: the load file next to the `.mod` decides.
const WORKSPACE_FIRES: &[Fire] = &[
    Fire {
        code: "E380",
        fixture: "d_writer/e380_load_params_epilogue.mod",
        message: "Unsupported variable type for A in load_params_and_steady_state",
    },
    Fire {
        code: "E380",
        fixture: "d_writer/e380_load_params_used_trend.mod",
        message: "Unsupported variable type for A in load_params_and_steady_state",
    },
];

#[test]
fn d_writer_fires_in_analyze() {
    let mut failures = Vec::new();
    for fire in FIRES {
        let diags = diags(fire.fixture);
        match diags.iter().find(|d| d.code == fire.code) {
            None => failures.push(format!(
                "{}: no {} in {:?}",
                fire.fixture,
                fire.code,
                codes(&diags)
            )),
            Some(d) => {
                if d.message != fire.message {
                    failures.push(format!(
                        "{}: {} message {:?} != {:?}",
                        fire.fixture, fire.code, d.message, fire.message
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn d_writer_workspace_fires_in_check_file() {
    let mut failures = Vec::new();
    for fire in WORKSPACE_FIRES {
        let diags = file_diags(fire.fixture);
        match diags.iter().find(|d| d.code == fire.code) {
            None => failures.push(format!(
                "{}: no {} in {:?}",
                fire.fixture,
                fire.code,
                codes(&diags)
            )),
            Some(d) => {
                if d.message != fire.message {
                    failures.push(format!(
                        "{}: {} message {:?} != {:?}",
                        fire.fixture, fire.code, d.message, fire.message
                    ));
                }
                if d.severity != dygnosis::Severity::Error {
                    failures.push(format!("{}: {} is not an Error", fire.fixture, fire.code));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    // The load file is file-relative: `analyze` never sees E380.
    for fire in WORKSPACE_FIRES {
        quiet(&diags(fire.fixture), fire.code);
    }
}

/// E380 keeps only the genuinely unknown name; the three unsupported kinds
/// (epilogue helper, `external_function` name, unused trend) moved off **W204**.
#[test]
fn e380_leaves_w204_only_the_unknown_name() {
    // A genuinely unknown name still warns W204; it must not error E380.
    let w204 = file_diags("d_open/w204_load_params_unknown.mod");
    assert!(
        w204.iter()
            .any(|d| d.code == "W204" && d.severity == dygnosis::Severity::Warning),
        "w204 fixture must still warn W204, got {:?}",
        codes(&w204)
    );
    quiet(&w204, "E380");

    // The epilogue helper errors E380 instead.
    let e380 = file_diags("d_writer/e380_load_params_epilogue.mod");
    assert!(
        e380.iter()
            .any(|d| d.code == "E380" && d.severity == dygnosis::Severity::Error),
        "e380 fixture must error E380, got {:?}",
        codes(&e380)
    );
    quiet(&e380, "W204");
}

/// The positional rule: the loader's symbol table is filled as parsing reaches
/// the statement, so a name declared only *after* it is still unknown — 7.1
/// warns `Unknown symbol`, and so does **W204**. No **E380**.
#[test]
fn e380_is_positional_and_leaves_w204_after_the_statement() {
    let diags = file_diags("d_writer/e380_load_params_after_unknown.mod");
    quiet(&diags, "E380");
    for name in ["A", "ef"] {
        let needle = format!("Unknown symbol {name} in e380_after_params.txt");
        assert!(
            diags
                .iter()
                .any(|d| d.code == "W204" && d.message == needle),
            "expected W204 {needle:?}, got {:?}",
            diags.iter().map(|d| d.message.as_str()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn quiet_files_stay_quiet() {
    let quiets: &[(&str, &[&str])] = &[
        ("d_writer/quiet_shock_groups.mod", &["W205"]),
        ("d_writer/quiet_shock_groups_two_blocks.mod", &["W205"]),
        ("d_writer/quiet_load_params.mod", &["E380", "W204"]),
    ];
    for (rel, expected_quiet) in quiets {
        let diags = file_diags(rel);
        for code in *expected_quiet {
            quiet(&diags, code);
        }
    }
}

#[test]
fn e381_finds_the_call_anywhere_in_the_operand() {
    // A nested call can be lost by a shallow walk. Conversely, an unrelated
    // call elsewhere in this equation must not contaminate the operand.
    for depth in 0..=4 {
        for side in [true, false] {
            for seed in ["ef(c)", "ef(c)+ef(c)", "c(-1)"] {
                let mut operand = seed.to_owned();
                for _ in 0..depth {
                    operand = if side {
                        format!("({operand}+1)")
                    } else {
                        format!("2*({operand})")
                    };
                }
                for lhs in [false, true] {
                    let inside = format!("steady_state({operand})");
                    let equation = if lhs {
                        format!("{inside}=c+ef(c)")
                    } else {
                        format!("c=ef(c)+{inside}")
                    };
                    let source = format!(
                        "var c; external_function(name='ef', nargs=1); model; {equation}; end;"
                    );
                    let model = parse(&source);
                    let diagnostics = analyze(&model);
                    assert_eq!(model.equations.len(), 1, "{source}");
                    let hits: Vec<_> = diagnostics
                        .iter()
                        .filter(|row| row.code == "E381")
                        .map(|row| row.span)
                        .collect();
                    let expected: Vec<_> = (seed != "c(-1)")
                        .then_some(model.equations[0].span)
                        .into_iter()
                        .collect();
                    assert_eq!(hits, expected, "{source}: {:?}", codes(&diagnostics));
                }
            }
        }
    }
}

/// A `steady_state(…)` operand that names no external function is quiet.
#[test]
fn e381_is_quiet_for_a_plain_operand() {
    let source = "var c; parameters p; p = 0.9; model; c = steady_state(p*c(-1)); end;";
    let diags = analyze(&parse(source));
    quiet(&diags, "E381");
}

#[test]
fn each_reused_shock_group_label_warns_in_written_order_except_its_last_row_per_block() {
    // The writer discards earlier definitions in the same block. A label
    // from another block must never change that decision, even when quoted.
    for mask in 0..32 {
        for split in 1..=5 {
            let mut source = String::from("var y; varexo e; model; y=e; end;\n");
            let mut expected = Vec::new();
            for range in [0..split, split..5] {
                if range.is_empty() {
                    continue;
                }
                source.push_str("shock_groups;\n");
                let mut rows = Vec::new();
                for i in range {
                    let label = if mask & (1 << i) == 0 { "g1" } else { "g2" };
                    let quote = if i % 2 == 0 { "'" } else { "" };
                    rows.push((label, source.len()));
                    source.push_str(&format!("{quote}{label}{quote}=e;\n"));
                }
                source.push_str("end;\n");
                for (i, (name, start)) in rows.iter().enumerate() {
                    if rows[i + 1..].iter().any(|(n, _)| n == name) {
                        expected.push(*start);
                    }
                }
            }
            let actual: Vec<_> = analyze(&parse(&source))
                .into_iter()
                .filter(|d| d.code == "W205")
                .map(|d| d.span.start as usize)
                .collect();
            assert_eq!(actual, expected, "{source}");
        }
    }
}

#[test]
fn a_loaded_name_uses_the_type_visible_at_the_load_statement_once_per_file() {
    // An unsupported slot is an error only when already declared. Neither
    // repeated rows nor a later declaration should alter earlier decisions.
    let root = "/loader/model.mod";
    for (declaration, code) in [
        ("parameters item;", None),
        ("var item;", None),
        ("epilogue; item=1; end;", Some("E380")),
        ("external_function(name=item,nargs=1);", Some("E380")),
        (
            "external_function(name=helper,nargs=1,first_deriv_provided=item);",
            Some("E380"),
        ),
        ("trend_var(growth_factor=1.02) item;", Some("E380")),
    ] {
        for before in [false, true] {
            for repetitions in [1, 4] {
                let load = "load_params_and_steady_state('values.txt');";
                let body = if before {
                    format!("{declaration} {load}")
                } else {
                    format!("{load} {declaration}")
                };
                let text = format!("var y; model; y=1; end;\n{body}");
                let files = std::collections::HashMap::from([
                    (root.to_string(), text.clone()),
                    (
                        "/loader/values.txt".to_string(),
                        "item 1\n".repeat(repetitions),
                    ),
                ]);
                let rows = dygnosis::dynare_diagnose(&text, Some(root), Some(&files));
                let actual: Vec<_> = rows
                    .iter()
                    .map(|d| d.code.as_str())
                    .filter(|c| matches!(*c, "W204" | "E380" | "E306"))
                    .collect();
                let expected = if before { code } else { Some("W204") };
                assert_eq!(
                    actual,
                    expected.into_iter().collect::<Vec<_>>(),
                    "{text}: {rows:?}"
                );
            }
        }
    }
}
