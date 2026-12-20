use std::path::PathBuf;

use dygnosis::span::{LineIndex, Position};
use dygnosis::{analyze, parse};

const FAMILY: &[&str] = &[
    "W054", "W055", "W056", "W057", "W042", "E058", "W051", "W052", "E059", "I050",
];
const OUT: &[&str] = &["E040", "W040", "W041", "I041"];
const I050_MESSAGE: &str = "No initval or steady_state_model block. Add an initval block with initial guesses, or a steady_state_model block with closed-form assignments.";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Diag {
    code: String,
    severity: i32,
    message: String,
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
}

fn copilot_mod(archive_dir: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".agents/skills/use-dynare/references/model-archive")
        .join(archive_dir)
        .join(format!("{archive_dir}.mod"))
}

fn read_mod(archive_dir: &str) -> String {
    let path = copilot_mod(archive_dir);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn check_mod(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn rust_family(text: &str) -> Vec<Diag> {
    let model = parse(text);
    let index = LineIndex::new(&model.source);
    let all = analyze(&model);
    assert!(
        all.iter().all(|d| !OUT.contains(&d.code.as_str())),
        "Rust emitted Out SS codes: {:?}",
        all.iter()
            .filter(|d| OUT.contains(&d.code.as_str()))
            .map(|d| &d.code)
            .collect::<Vec<_>>()
    );
    all.into_iter()
        .filter(|d| FAMILY.contains(&d.code.as_str()))
        .map(|d| {
            let start = index.position(&model.source, d.span.start);
            let end = index.position(&model.source, d.span.end);
            Diag {
                code: d.code,
                severity: d.severity as i32,
                message: d.message,
                start_line: start.line,
                start_char: start.character,
                end_line: end.line,
                end_char: end.character,
            }
        })
        .collect()
}

fn range_of(text: &str, needle: &str) -> (u32, u32, u32, u32) {
    let start = text
        .find(needle)
        .unwrap_or_else(|| panic!("missing {needle:?}"));
    assert_eq!(
        text.matches(needle).count(),
        1,
        "needle {needle:?} must occur once"
    );
    let end = (start + needle.len()) as u32;
    let index = LineIndex::new(text);
    let s = index.position(text, start as u32);
    let e = index.position(text, end);
    (s.line, s.character, e.line, e.character)
}

fn range_in(text: &str, context: &str, inner: &str) -> (u32, u32, u32, u32) {
    let at = text
        .find(context)
        .unwrap_or_else(|| panic!("missing context {context:?}"));
    let rel = text[at..at + context.len()]
        .find(inner)
        .unwrap_or_else(|| panic!("missing {inner:?} in {context:?}"));
    let start = (at + rel) as u32;
    let end = start + inner.len() as u32;
    let index = LineIndex::new(text);
    let s = index.position(text, start);
    let e = index.position(text, end);
    (s.line, s.character, e.line, e.character)
}

fn assert_span(text: &str, d: &Diag, needle: &str) {
    assert_eq!(
        (d.start_line, d.start_char, d.end_line, d.end_char),
        range_of(text, needle),
        "span should be {needle:?}, message={}",
        d.message
    );
}

fn assert_span_in(text: &str, d: &Diag, context: &str, inner: &str) {
    assert_eq!(
        (d.start_line, d.start_char, d.end_line, d.end_char),
        range_in(text, context, inner),
        "span should be {inner:?} in {context:?}, message={}",
        d.message
    );
}

fn underlined(text: &str, d: &Diag) -> String {
    let index = LineIndex::new(text);
    let start = index.offset(
        text,
        Position {
            line: d.start_line,
            character: d.start_char,
        },
    );
    let end = index.offset(
        text,
        Position {
            line: d.end_line,
            character: d.end_char,
        },
    );
    text[start as usize..end as usize].to_string()
}

fn find_code<'a>(got: &'a [Diag], code: &str) -> &'a Diag {
    got.iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("missing {code}, got {got:?}"))
}

fn assert_i050_forbidden(message: &str) {
    for forbidden in [
        "Compute Steady State",
        "code action",
        "Gauss-Seidel",
        "trust-region",
        "homotopy",
        "random restarts",
    ] {
        assert!(
            !message.contains(forbidden),
            "I050 message contains forbidden {forbidden:?}"
        );
    }
}

fn assert_i050_model_keyword(text: &str, d: &Diag) {
    assert_eq!(d.code, "I050");
    assert_eq!(d.severity, 3);
    assert_eq!(d.message, I050_MESSAGE);
    let slice = underlined(text, d);
    assert_eq!(slice, "model", "I050 underline should select the keyword");
}

#[test]
fn shape_clean_trend_rbc_gov_inv() {
    let got = rust_family(&read_mod("trend_rbc_gov_inv"));
    assert!(got.is_empty(), "clean FAMILY should be empty, got {got:?}");
}

#[test]
fn shape_clean_sims_wu_2019() {
    let text = read_mod("sims_wu_2019");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "sims_wu_2019: {got:?}");
    assert_i050_model_keyword(&text, &got[0]);
}

#[test]
fn shape_clean_govt_rbc_irf_matching() {
    let got = rust_family(&read_mod("govt_rbc_irf_matching"));
    assert!(
        got.is_empty(),
        "govt_rbc_irf_matching FAMILY empty (parse-clean), got {got:?}"
    );
}

#[test]
fn shape_clean_lk2024() {
    let text = read_mod("lk2024");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "lk2024: {got:?}");
    assert_i050_model_keyword(&text, &got[0]);
}

#[test]
fn equation_shapes_keep_significant_separators_and_literal_comparisons() {
    // Spaces next to operators must not obscure a duplicate. Distinct
    // static/dynamic variants and different operands must stay separate.
    for pad in ["", " ", "   ", "\t", "\r\n"] {
        let spaced = format!("y{pad}={pad}p{pad}*{pad}y{pad}({pad}-{pad}1{pad})");
        for (left, right, duplicate) in [
            ("", "", true),
            ("[static]", "[dynamic]", false),
            ("[name='one']", "[name='two']", true),
            ("[dynamic]", "[dynamic]", true),
        ] {
            let source =
                format!("var y; parameters p;\nmodel;\n{left} y=p*y(-1);\n{right} {spaced};\nend;");
            let rows: Vec<_> = crate::analyze(&crate::parse(&source))
                .into_iter()
                .filter(|d| d.code == "W054")
                .collect();
            assert_eq!(rows.len(), usize::from(duplicate), "{source:?}: {rows:?}");
            if let Some(row) = rows.first() {
                assert!(row.message.contains("line 3)"));
                assert_eq!(
                    &source[row.span.start as usize..row.span.end as usize],
                    format!("{right} {spaced}").trim_start()
                );
            }
        }
        for (lhs, rhs, hit) in [
            ("1.0", "-1", true),
            ("1", "1.00", false),
            ("y(-1)", "y( -1 )", true),
            ("y(-1)", "y(+1)", false),
        ] {
            let source = format!("var y;\nmodel;\n{lhs}{pad}={pad}{rhs};\nend;");
            let rows: Vec<_> = crate::analyze(&crate::parse(&source))
                .into_iter()
                .filter(|d| d.code == "W055")
                .collect();
            assert_eq!(rows.len(), usize::from(hit), "{source:?}: {rows:?}");
            if let Some(row) = rows.first() {
                assert_eq!(
                    &source[row.span.start as usize..row.span.end as usize],
                    format!("{lhs}{pad}={pad}{rhs}")
                );
            }
        }
    }
}

#[test]
fn shape_e050_duplicate_equation() {
    let text = check_mod("shape/e050_dup.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W054");
    assert_eq!(got[0].severity, 2);
    assert!(
        got[0]
            .message
            .contains("Duplicate equation (same as line 9).")
    );
    assert_span_in(
        &text,
        &got[0],
        "c = betta * c(+1);\ny = rho * y(-1) + e;",
        "y = rho * y(-1) + e",
    );
}

#[test]
fn shape_e051_contradictory() {
    let text = check_mod("shape/e051_false.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W055");
    assert_eq!(got[0].severity, 2);
    assert!(got[0].message.contains("Contradictory equation '0 = 1'"));
    assert_span(&text, &got[0], "0 = 1");
}

#[test]
fn shape_e051_trivially_true() {
    let text = check_mod("shape/e051_true.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W055");
    assert_eq!(got[0].severity, 2);
    assert!(got[0].message.contains("Trivially true equation 'y = y'"));
    assert_span(&text, &got[0], "y = y");
}

#[test]
fn shape_e052_duplicate_param() {
    let text = check_mod("shape/e052_dup_param.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W056");
    assert_eq!(got[0].severity, 2);
    assert!(
        got[0]
            .message
            .contains("Duplicate parameter assignment 'betta = 0.99'")
    );
    assert_span_in(&text, &got[0], "betta = 0.99;\n\nmodel;", "betta = 0.99;");
}

#[test]
fn shape_e053_stray_top_level() {
    let text = check_mod("shape/e053_stray.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W057");
    assert_eq!(got[0].severity, 2);
    assert!(
        got[0]
            .message
            .contains("Stray equation '0 = 1' outside model block")
    );
    assert_span(&text, &got[0], "0 = 1;");
}

#[test]
fn shape_e053_comment_is_not_stray() {
    // The original scanner mistook a commented numeric equality for a
    // top-level equation. Keep a real neighbor on the following line.
    let original = check_mod("shape/e053_stray.mod");
    for eol in ["\n", "\r\n"] {
        for prefix in ["", "  ", "\t", "/* λ */ "] {
            for (open, close) in [("//", ""), ("%", ""), ("/*", "*/"), ("/*\n", "\n*/")] {
                for enabled in [true, false] {
                    let real = if enabled { "\n0 = 2;" } else { "" };
                    let replacement = format!("{prefix}{open} 0 = 1; {close}{real}");
                    let text = original
                        .replacen("0 = 1;", &replacement, 1)
                        .replace('\n', eol);
                    let hits: Vec<_> = rust_family(&text)
                        .into_iter()
                        .filter(|d| d.code == "W057")
                        .collect();
                    assert_eq!(hits.len(), usize::from(enabled), "{text:?}: {hits:?}");
                    if enabled {
                        assert_span(&text, &hits[0], "0 = 2;");
                    }
                }
            }
        }
    }
}

#[test]
fn shape_w042_missing_ss_coverage() {
    let text = check_mod("shape/w042_missing.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W042");
    assert_eq!(got[0].severity, 2);
    assert!(
        got[0]
            .message
            .contains("variable 'c' is not assigned a value")
    );
    assert_span_in(
        &text,
        &got[0],
        "steady_state_model;\ny = 0;\nend;",
        "steady_state_model",
    );
}

#[test]
fn shape_w050_undeclared_initval() {
    let text = check_mod("shape/w050_initval.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 2, "{got:?}");
    let e058 = find_code(&got, "E058");
    assert_eq!(e058.severity, 1);
    assert!(
        e058.message
            .contains("Variable 'undeclared_zzz' in initval is not declared.")
    );
    assert_span(&text, e058, "undeclared_zzz = 1;");
    let w052 = find_code(&got, "W052");
    assert_eq!(w052.severity, 2);
    assert!(
        w052.message
            .contains("2 endogenous variable(s) missing from initval")
    );
    assert!(w052.message.contains("c, y"));
    assert_span_in(&text, w052, "initval; undeclared_zzz = 1; end;", "initval");
}

#[test]
fn shape_w051_varexo_in_initval() {
    let text = check_mod("shape/w051_varexo.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 2, "{got:?}");
    let w051 = find_code(&got, "W051");
    assert_eq!(w051.severity, 2);
    assert!(
        w051.message
            .contains("Exogenous variable 'e' is assigned in initval.")
    );
    assert_span(&text, w051, "e = 0.1;");
    let w052 = find_code(&got, "W052");
    assert_eq!(w052.severity, 2);
    assert!(
        w052.message
            .contains("2 endogenous variable(s) missing from initval")
    );
    assert!(w052.message.contains("c, y"));
    assert_span_in(&text, w052, "initval; e = 0.1; end;", "initval");
}

#[test]
fn perfect_foresight_commands_keep_exogenous_initial_values_without_w051() {
    let base = "var y; varexo e; model; y=e; end; initval; y=1; e=1; end;";
    for command in [
        "simul;",
        "perfect_foresight_setup(periods=10);",
        "perfect_foresight_solver;",
        "perfect_foresight_with_expectation_errors_setup(periods=10);",
        "perfect_foresight_with_expectation_errors_solver;",
        "perfect_foresight_controlled_paths; exogenize y; periods 1; values 1; endogenize e; end;",
    ] {
        let text = format!("{base}\n{command}");
        let model = parse(&text);
        assert!(
            model.parse_issues.is_empty(),
            "{text}: {:?}",
            model.parse_issues
        );
        assert_eq!(model.initval.len(), 2);
        assert_eq!(model.initval[1].expression.trim(), "1");
        assert!(analyze(&model).iter().all(|d| d.code != "W051"), "{text}");
    }
    for tail in [
        "",
        "stoch_simul;",
        "// perfect_foresight_solver;",
        "/* perfect_foresight_setup; */",
        "parameters p(long_name='perfect_foresight_solver');",
        "verbatim;\ndisp('perfect_foresight_solver');\nend;",
        "@#if 0\nperfect_foresight_solver;\n@#endif",
    ] {
        let text = format!("{base}\n{tail}");
        let ours = analyze(&parse(&text));
        let warnings: Vec<_> = ours.iter().filter(|d| d.code == "W051").collect();
        assert_eq!(warnings.len(), 1, "{text}: {ours:?}");
        assert_eq!(
            warnings[0].message,
            "Exogenous variable 'e' is assigned in initval. Check that this initial value is intended for your simulation."
        );
    }
}

#[test]
fn manual_permanent_shock_initval_is_retained_without_w051() {
    let text = include_str!("fixtures/shape/w051_permanent_shock.mod");
    let model = parse(text);
    assert!(model.parse_issues.is_empty(), "{:?}", model.parse_issues);
    let exogenous = model
        .initval
        .iter()
        .find(|a| model.name(a.name) == "x")
        .expect("initial x");
    assert_eq!(exogenous.expression.trim(), "1");
    assert!(analyze(&model).iter().all(|d| d.code != "W051"));
    let pp = std::path::PathBuf::from("C:/dynare/7.2/preprocessor/dynare-preprocessor.exe");
    if pp.is_file() {
        let check = dygnosis::run_preprocessor(
            text,
            &pp,
            None,
            std::time::Duration::from_secs(30),
            dygnosis::JsonStage::Check,
        );
        assert!(check.success, "{}{}", check.raw_stdout, check.raw_stderr);
    } else {
        eprintln!("skipping honesty: Dynare 7.2 is absent");
    }
}

#[test]
fn shape_w052_missing_initval() {
    let text = check_mod("shape/w052_partial.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "W052");
    assert_eq!(got[0].severity, 2);
    assert!(
        got[0]
            .message
            .contains("1 endogenous variable(s) missing from initval")
    );
    assert!(got[0].message.contains(": c"));
    assert_span_in(&text, &got[0], "initval; y = 1; end;", "initval");
}

#[test]
fn shape_w053_param_in_initval() {
    let text = check_mod("shape/w053_initval.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 2, "{got:?}");
    let e059 = find_code(&got, "E059");
    assert_eq!(e059.severity, 1);
    assert!(
        e059.message
            .contains("betta is neither endogenous or exogenous")
    );
    assert_span(&text, e059, "betta = 0.5;");
    let w052 = find_code(&got, "W052");
    assert_eq!(w052.severity, 2);
    assert!(
        w052.message
            .contains("2 endogenous variable(s) missing from initval")
    );
    assert!(w052.message.contains("c, y"));
    assert_span_in(&text, w052, "initval; betta = 0.5; end;", "initval");
}

#[test]
fn shape_i050_missing_ss_recorded_message() {
    let text = check_mod("shape/i050_none.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "I050");
    assert_eq!(got[0].severity, 3);
    assert_eq!(got[0].message, I050_MESSAGE);
    assert_i050_forbidden(&got[0].message);
    assert_span_in(
        &text,
        &got[0],
        "model;\ny = rho * y(-1) + e;\nend;",
        "model",
    );
}

#[test]
fn shape_w050_undeclared_endval() {
    let text = check_mod("shape/w050_endval.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "E058");
    assert_eq!(got[0].severity, 1);
    assert!(
        got[0]
            .message
            .contains("Variable 'undeclared_zzz' in endval is not declared.")
    );
    assert_span(&text, &got[0], "undeclared_zzz = 1;");
}

#[test]
fn shape_w053_param_in_endval() {
    let text = check_mod("shape/w053_endval.mod");
    let got = rust_family(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].code, "E059");
    assert_eq!(got[0].severity, 1);
    assert!(
        got[0]
            .message
            .contains("betta is neither endogenous or exogenous")
    );
    assert_span(&text, &got[0], "betta = 0.5;");
}

#[test]
fn shape_static_vs_dynamic_same_body_not_e050() {
    let got = rust_family(&check_mod("shape/e050_static_dynamic.mod"));
    assert!(
        got.iter().all(|d| d.code != "W054"),
        "static vs dynamic same body must not be W054, got {got:?}"
    );
    assert!(
        got.is_empty(),
        "expected no shape-family codes, got {got:?}"
    );
}

// A return to a previous calibration can be intentional. Give the first
// equal line but never advise deleting a value after a different assignment.
#[test]
fn repeated_values_keep_the_first_equal_line_across_other_calibrations() {
    for (first, later) in [
        ("1", "0.5+0.5"),
        ("-0", "0.0"),
        ("2^3", "8"),
        ("1/0", "2/0"),
    ] {
        for nl in ["\n", "\r\n"] {
            for intervening in ["p=7;", "p=q;", "p=7; p=6;"] {
                let source = [
                    "parameters p q;",
                    "% λ😀",
                    &format!("p={first};"),
                    intervening,
                    &format!("p={later};"),
                    &format!("p={first};"),
                ]
                .join(nl);
                let warnings: Vec<_> = rust_family(&source)
                    .into_iter()
                    .filter(|d| d.code == "W056")
                    .collect();
                assert_eq!(
                    warnings.iter().map(|d| d.start_line).collect::<Vec<_>>(),
                    [4, 5],
                    "{source:?}"
                );
                assert!(
                    warnings.iter().all(|d| d.message.contains("line 3)")),
                    "{warnings:?}"
                );
                assert!(warnings[0].message.contains("restore"), "{warnings:?}");
            }
        }
    }
}

// A previous known value stops being evidence after a non-foldable assignment.
#[test]
fn unknown_assignments_cannot_be_used_as_known_duplicates() {
    for unknown in ["u", "exp(u)", "1+u"] {
        for read in ["p", "p+0", "p*1"] {
            let text = format!("parameters p q u; p=1; p={unknown}; q={read}; q=1;");
            let got = rust_family(&text);
            assert!(!got.iter().any(|d| d.code == "W056"), "{text}: {got:?}");
        }
    }
}
