use std::path::PathBuf;

use dygnosis::expr::ExprKind;
use dygnosis::span::LineIndex;
use dygnosis::{Severity, analyze, check_e030, parse};

const ARCHIVES: &[&str] = &[
    "trend_rbc_gov_inv",
    "sims_wu_2019",
    "govt_rbc_irf_matching",
    "lk2024",
];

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

fn rust_e030(text: &str) -> Vec<Diag> {
    let model = parse(text);
    let index = LineIndex::new(&model.source);
    check_e030(&model)
        .into_iter()
        .filter(|d| d.code == "E030" || d.code == "W031")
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

fn last_ident_in(text: &str, context: &str, ident: &str) -> (u32, u32, u32, u32) {
    let at = text
        .find(context)
        .unwrap_or_else(|| panic!("missing context {context:?}"));
    let rel = context
        .rfind(ident)
        .unwrap_or_else(|| panic!("missing {ident:?} in {context:?}"));
    let start = (at + rel) as u32;
    let end = start + ident.len() as u32;
    let index = LineIndex::new(text);
    let s = index.position(text, start);
    let e = index.position(text, end);
    (s.line, s.character, e.line, e.character)
}

fn assert_span_in(text: &str, d: &Diag, context: &str, inner: &str) {
    assert_eq!(
        (d.start_line, d.start_char, d.end_line, d.end_char),
        range_in(text, context, inner),
        "span should be {inner:?} in {context:?}, message={}",
        d.message
    );
}

fn assert_last_ident(text: &str, d: &Diag, context: &str, ident: &str) {
    assert_eq!(
        (d.start_line, d.start_char, d.end_line, d.end_char),
        last_ident_in(text, context, ident),
        "span should be last {ident:?} in {context:?}, message={}",
        d.message
    );
}

#[test]
fn e030_unmodified_archives() {
    for name in ARCHIVES {
        let got = rust_e030(&read_mod(name));
        assert!(
            got.is_empty(),
            "{name}: expected no E030 or W031, got {got:?}"
        );
    }
}

#[test]
fn shocks_vars_lists_eps_z_and_eps_ig() {
    let model = parse(&read_mod("trend_rbc_gov_inv"));
    let names: Vec<&str> = model.shocks_vars.iter().map(|n| model.name(*n)).collect();
    assert_eq!(names, ["eps_z", "eps_ig"]);
}

#[test]
fn model_local_hash_sets_flag_and_lhs_ident() {
    let model = parse(&check_mod("e030/model_local_dup.mod"));
    let eq = model
        .equations
        .iter()
        .find(|e| e.model_local)
        .expect("model_local equation");
    assert!(eq.is_local);
    assert!(eq.model_local);
    let id = eq.lhs_expr.expect("lhs_expr");
    match &model.exprs.get(id).kind {
        ExprKind::Ident { name, .. } => assert_eq!(model.name(*name), "foo"),
        other => panic!("expected Ident lhs, got {other:?}"),
    }
}

#[test]
fn varexo_det_cloned_into_exogenous() {
    let model = parse(&check_mod("e030/varexo_det_only.mod"));
    let det: Vec<&str> = model
        .deterministic_exogenous
        .iter()
        .map(|d| model.name(d.name))
        .collect();
    assert!(
        det.contains(&"u"),
        "u missing from deterministic_exogenous: {det:?}"
    );
    let exo: Vec<&str> = model.exogenous.iter().map(|d| model.name(d.name)).collect();
    assert!(
        exo.contains(&"u"),
        "u missing from exogenous clone: {exo:?}"
    );
}

#[test]
fn e030_same_kind_var() {
    let text = check_mod("e030/same_kind_var.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "W031");
    assert_eq!(got[0].severity, 2);
    assert!(got[0].message.contains("Symbol y declared twice"));
    assert_span_in(&text, &got[0], "var y c;", "y");
}

// The first declaration owns the comparison, even across native expression
// locals and dimension declarations that have different execution receipts.
#[test]
fn duplicate_properties_follow_the_original_kind_and_execution_site() {
    let kinds = ["var", "varexo", "varexo_det", "parameters"];
    for width in [1, 2, 9, 33] {
        let names = (0..width).map(|i| format!("v{i} ")).collect::<String>();
        for first in kinds {
            for second in kinds {
                let expected = if first == second { "W031" } else { "E030" };
                let prefix = format!(
                    "parameters scale; scale=helper; {first} {names}; heterogeneity_dimension hh; {second} "
                );
                let source = format!("{prefix}{names};");
                let diagnostics = check_e030(&parse(&source));
                assert_eq!(diagnostics.len(), width, "{source}: {diagnostics:?}");
                let mut at = prefix.len();
                for (i, diagnostic) in diagnostics.iter().enumerate() {
                    let name = format!("v{i}");
                    assert_eq!(diagnostic.code, expected, "{source}: {diagnostic:?}");
                    assert_eq!(
                        diagnostic.span,
                        dygnosis::span::Span::new(at, at + name.len()),
                        "{source}"
                    );
                    at += name.len() + 1;
                }
            }
        }
    }
}

#[test]
fn e030_same_kind_var_third_compares_to_first() {
    let text = check_mod("e030/same_kind_var_third.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|d| d.code == "W031" && d.severity == 2));
    assert!(
        got.iter()
            .all(|d| d.message.contains("Symbol y declared twice"))
    );
    assert_last_ident(&text, &got[0], "var y;\nvar y;", "y");
    assert_span_in(&text, &got[1], "var y c;", "y");
}

#[test]
fn e030_same_kind_param() {
    let text = check_mod("e030/same_kind_param.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "W031");
    assert_eq!(got[0].severity, 2);
    assert!(got[0].message.contains("Symbol betta declared twice"));
    assert_span_in(&text, &got[0], "parameters rho betta;", "betta");
}

#[test]
fn analyze_same_kind_named_holes_warn_w031_and_have_no_error() {
    for rel in ["e030/same_kind_var.mod", "e030/same_kind_param.mod"] {
        let diags = analyze(&parse(&check_mod(rel)));
        let errors: Vec<&str> = diags
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.code.as_str())
            .collect();
        assert!(
            errors.is_empty(),
            "{rel} must not emit Error, got {errors:?}"
        );
        assert!(
            diags.iter().any(|d| d.code == "W031"),
            "{rel} must emit W031, got {:?}",
            diags.iter().map(|d| d.code.as_str()).collect::<Vec<_>>()
        );
        assert!(
            diags.iter().all(|d| d.code != "E030"),
            "{rel} must not emit E030, got {:?}",
            diags.iter().map(|d| d.code.as_str()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn e030_var_varexo_timed() {
    let text = check_mod("e030/var_varexo_timed.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "E030");
    assert_eq!(got[0].severity, 1);
    assert!(
        got[0]
            .message
            .contains("Symbol c declared twice with different types")
    );
    assert_span_in(&text, &got[0], "varexo e c;", "c");
}

#[test]
fn e030_var_varexo_lhs() {
    let text = check_mod("e030/var_varexo_lhs.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "E030");
    assert!(
        got[0]
            .message
            .contains("Symbol y declared twice with different types")
    );
    assert_span_in(&text, &got[0], "varexo e y;", "y");
}

#[test]
fn e030_var_varexo_shock() {
    let text = check_mod("e030/var_varexo_shock.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "E030");
    assert!(
        got[0]
            .message
            .contains("Symbol e declared twice with different types")
    );
    assert_last_ident(&text, &got[0], "varexo e;", "e");
}

#[test]
fn e030_varexo_param_assigned() {
    let text = check_mod("e030/varexo_param.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "E030");
    assert!(
        got[0]
            .message
            .contains("Symbol betta declared twice with different types")
    );
    assert_span_in(&text, &got[0], "parameters rho betta;", "betta");
}

#[test]
fn e030_varexo_det() {
    let text = check_mod("e030/varexo_det.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "E030");
    assert!(
        got[0]
            .message
            .contains("Symbol e declared twice with different types")
    );
    assert_last_ident(&text, &got[0], "varexo e;", "e");
}

#[test]
fn e030_model_local_dup() {
    let text = check_mod("e030/model_local_dup.mod");
    let got = rust_e030(&text);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].code, "E030");
    assert!(
        got[0]
            .message
            .contains("Local model variable foo declared twice")
    );
    assert_span_in(&text, &got[0], "# foo = 2;", "foo");
}

#[test]
fn e030_model_local_shadow_emits_none() {
    let text = check_mod("e030/model_local_shadow.mod");
    assert!(
        rust_e030(&text).is_empty(),
        "model_local_shadow should be empty"
    );
}

#[test]
fn e030_varexo_det_only() {
    let text = check_mod("e030/varexo_det_only.mod");
    assert!(
        rust_e030(&text).is_empty(),
        "varexo_det_only should be empty"
    );
}
