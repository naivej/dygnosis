use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use dygnosis::expand::expand_report;
use dygnosis::mcp::dynare_expand;
use dygnosis::server::{Backend, new_service};
use dygnosis::span::{LineIndex, Position, Span};
use serde_json::{Value, json};
use tower_lsp::LanguageServer;
use tower_lsp::lsp_types::*;

fn byte_slice(text: &str, span: Span) -> &str {
    &text[span.start as usize..span.end as usize]
}

fn json_slice<'a>(text: &'a str, range: &Value, lsp: bool) -> &'a str {
    // Normalize lone CR without changing byte offsets or doubling CRLF lines.
    let normalized: String = text
        .char_indices()
        .map(|(index, ch)| {
            if ch == '\r' && text.as_bytes().get(index + 1) != Some(&b'\n') {
                '\n'
            } else {
                ch
            }
        })
        .collect();
    let index = LineIndex::new(&normalized);
    let position = |end: bool| {
        if lsp {
            let point = &range[if end { "end" } else { "start" }];
            Position {
                line: point["line"].as_u64().unwrap() as u32,
                character: point["character"].as_u64().unwrap() as u32,
            }
        } else {
            Position {
                line: range[if end { "end_line" } else { "line" }]
                    .as_u64()
                    .unwrap() as u32
                    - 1,
                character: range[if end { "end_column" } else { "column" }]
                    .as_u64()
                    .unwrap() as u32
                    - 1,
            }
        }
    };
    let offset = |end| {
        if lsp {
            index.offset_utf16(&normalized, position(end))
        } else {
            index.offset(&normalized, position(end))
        }
    };
    &text[offset(false) as usize..offset(true) as usize]
}

#[test]
fn emitted_ranges_keep_all_scopes_locals_static_rows_and_utf16_text() {
    let source = "heterogeneity_dimension d;\r\nvar y; var(heterogeneity=d) a;\rmodel;\n#k=1;\n[static] y=k;\n[dynamic,name='😀'] y=y(-1);\nend;\nmodel(heterogeneity=d); #h=2; [static] a=h; [dynamic] a=a(-1); end;\n";
    let report = expand_report(source);
    assert!(report.complete && report.model_map.complete);
    assert_eq!(report.n_equations, 2);
    assert_eq!(report.navigation.len(), 6);
    let texts: Vec<_> = report
        .navigation
        .iter()
        .map(|row| byte_slice(&report.effective_text, row.effective_span))
        .collect();
    assert_eq!(
        texts,
        [
            "#k = 1",
            "[static] y = k",
            "[dynamic, name = '😀'] y = y(-1)",
            "#h = 2",
            "[static] a = h",
            "[dynamic] a = a(-1)"
        ]
    );
    assert!(
        report
            .navigation
            .windows(2)
            .all(|rows| rows[0].effective_span.end < rows[1].effective_span.start)
    );
    assert_eq!(
        report
            .navigation
            .iter()
            .filter(|row| row.equation.number.is_some())
            .count(),
        2
    );
    assert_eq!(report.navigation[2].equation.number, Some(1));
    assert_eq!(report.navigation[5].equation.number, Some(1));
    assert_eq!(
        report.navigation[5].equation.dimension.as_deref(),
        Some("d")
    );
    let result = dynare_expand(source, None, None);
    for (row, expected) in result["navigation"].as_array().unwrap().iter().zip(texts) {
        assert_eq!(
            json_slice(
                result["effective_text"].as_str().unwrap(),
                &row["effective_range"],
                false
            ),
            expected
        );
        assert!(!row["written_locations"].as_array().unwrap().is_empty());
    }
}

#[test]
fn repeated_nested_macro_copies_keep_distinct_ranges_and_directive_sites() {
    let source = "var y; model;\n@#for i in 1:2\n@#if i > 0\n@#for j in 1:2\ny=@{i}+@{j};\n@#endfor\n@#endif\n@#endfor\nend;\n";
    let report = expand_report(source);
    assert_eq!(report.navigation.len(), 4);
    let rows = &report.navigation;
    assert!(
        rows.windows(2)
            .all(|pair| pair[0].equation.id != pair[1].equation.id
                && pair[0].effective_span != pair[1].effective_span)
    );
    assert!(
        rows.iter()
            .all(|row| row.equation.source.segments == rows[0].equation.source.segments)
    );
    for row in rows {
        assert_eq!(
            row.macro_frames
                .iter()
                .map(|frame| frame.kind.as_str())
                .collect::<Vec<_>>(),
            ["for", "if", "for"]
        );
        assert!(
            byte_slice(source, row.macro_frames[0].directive_segments[0].span)
                .starts_with("@#for i")
        );
        assert!(
            byte_slice(source, row.macro_frames[1].directive_segments[0].span)
                .starts_with("@#if i")
        );
        assert!(
            byte_slice(source, row.macro_frames[2].directive_segments[0].span)
                .starts_with("@#for j")
        );
        assert_eq!(
            byte_slice(source, row.equation.source.segments[0].span),
            "y=@{i}+@{j}"
        );
    }
    assert_eq!(
        rows.iter()
            .map(|row| row.macro_frames[0].value.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["1", "1", "2", "2"]
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.macro_frames[2].value.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["1", "2", "1", "2"]
    );
}

#[test]
fn removed_replacement_rows_keep_emitted_order_and_surviving_numbers() {
    let source = "var y z; model; #a=1; [name='old'] y=a; [static] z=0; [dynamic,name='keep'] z=z(-1); end; model_replace('old'); [name='new'] y=2; end;";
    let report = expand_report(source);
    assert_eq!(report.navigation.len(), 5);
    assert_eq!(report.n_equations, 2);
    let old = &report.navigation[1];
    assert!(!old.equation.active);
    assert_eq!(old.equation.number, None);
    assert_eq!(
        byte_slice(&report.effective_text, old.effective_span),
        "[name = 'old'] y = a"
    );
    assert_eq!(report.navigation[3].equation.number, Some(1));
    assert_eq!(report.navigation[4].equation.number, Some(2));
    assert_ne!(
        report.navigation[3].equation.statement_id,
        report.navigation[4].equation.statement_id
    );
}

#[test]
fn partial_row_macro_copies_and_taken_branches_keep_their_context() {
    let source = "var y; model; y=0\n@#for i in 1:2\n+@{i}\n@#endfor\n;\n@#if 0\ny=1;\n@#elseif 1\ny=2;\n@#else\ny=3;\n@#endif\nend;";
    let report = expand_report(source);
    assert_eq!(report.navigation.len(), 2);
    let partial = &report.navigation[0];
    assert_eq!(
        byte_slice(&report.effective_text, partial.effective_span),
        "y = 0+1+2"
    );
    assert_eq!(
        partial
            .macro_frames
            .iter()
            .map(|frame| frame.value.as_deref().unwrap())
            .collect::<Vec<_>>(),
        ["1", "2"]
    );
    let branch = &report.navigation[1].macro_frames[0];
    assert_eq!(branch.kind, "elseif");
    assert!(byte_slice(source, branch.directive_segments[0].span).starts_with("@#elseif"));
    assert!(
        report.origins[0].origin_frames.is_empty(),
        "legacy partial-row origins keep their meaning"
    );
}

#[test]
fn cross_file_rows_and_macro_bodies_are_clipped_into_verified_targets() {
    let source = "var y; model;\n@#for i in 1:2\ny=\n@#include \"rhs.inc\"\n;\n@#endfor\nend;";
    let files = HashMap::from([
        ("root.mod".to_string(), source.to_string()),
        ("rhs.inc".to_string(), "@{i}\n".to_string()),
    ]);
    let result = dynare_expand(source, Some("root.mod"), Some(&files));
    assert_eq!(result["complete"], true, "{result}");
    for (index, row) in result["navigation"].as_array().unwrap().iter().enumerate() {
        assert_eq!(
            json_slice(
                result["effective_text"].as_str().unwrap(),
                &row["effective_range"],
                false
            ),
            format!("y = {}", index + 1)
        );
        let locations = row["written_locations"].as_array().unwrap();
        assert_eq!(locations.len(), 2);
        let snippets: Vec<_> = locations
            .iter()
            .map(|location| {
                let file = location["file"].as_str().unwrap();
                json_slice(&files[file], &location["range"], false)
            })
            .collect();
        assert_eq!(snippets, ["y=", "@{i}"]);
        let frame = &row["macro_frames"][0];
        assert_eq!(frame["value"], (index + 1).to_string());
        assert_eq!(frame["directive_locations"][0]["file"], "root.mod");
        assert!(frame["body_locations"].as_array().unwrap().len() >= 2);
        for target in frame["body_locations"].as_array().unwrap() {
            assert!(
                !json_slice(
                    &files[target["file"].as_str().unwrap()],
                    &target["range"],
                    false
                )
                .is_empty()
            );
        }
    }
}

#[test]
fn incomplete_macro_parse_and_missing_include_withhold_navigation() {
    for source in [
        "var y; model; y=@{missing}; end;",
        "var y; model; y=1;",
        "@#include \"missing.inc\"\nvar y; model; y=1; end;",
    ] {
        let result = dynare_expand(source, None, None);
        assert_eq!(result["complete"], false, "{result}");
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["navigation"], json!([]));
    }
}

#[tokio::test]
async fn missing_macro_terminators_withhold_model_facts_in_both_transports() {
    let base = "var y; model; y=0; end;\n";
    let (service, _socket) = new_service();
    let backend = service.inner();
    let root = Url::parse("file:///C:/dygnosis-preview/termination.mod").unwrap();
    for (open_suffix, close_suffix) in [
        ("@#if 1\n", "@#endif\n"),
        ("@#if 0\n", "@#endif\n"),
        ("@#ifdef absent\n", "@#endif\n"),
        ("@#ifndef absent\n", "@#endif\n"),
        ("@#for i in 1:1\n", "@#endfor\n"),
        ("@#for i in []\n", "@#endfor\n"),
        ("@#if 0\n@#for i in 1:1\n", "@#endfor\n@#endif\n"),
        ("@#for i in []\n@#if 1\n", "@#endif\n@#endfor\n"),
    ] {
        let unclosed = format!("{base}{open_suffix}");
        let closed = format!("{unclosed}\n{close_suffix}");
        let unclosed_report = expand_report(&unclosed);
        let closed_report = expand_report(&closed);
        // The pin parses the whole macro file before interpreting its text.
        assert!(!unclosed_report.complete);
        assert!(closed_report.complete);
        assert!(!unclosed_report.navigation_complete, "{unclosed}");
        assert!(closed_report.navigation_complete, "{closed}");
        assert_eq!(unclosed_report.n_equations, 0);
        assert!(unclosed_report.origins.is_empty());
        assert!(!unclosed_report.model_map.complete);
        assert_eq!(closed_report.n_equations, 1);
        assert!(!dygnosis::check_e062(&dygnosis::parse(&unclosed)).is_empty());
        assert!(dygnosis::check_e062(&dygnosis::parse(&closed)).is_empty());
        for (text, expected_complete) in [(&unclosed, false), (&closed, true)] {
            let mcp = dynare_expand(text, None, None);
            open(backend, &root, text, 1).await;
            let lsp = preview(backend, &root).await;
            for result in [&mcp, &lsp] {
                assert_eq!(result["complete"], expected_complete, "{text}: {result}");
                assert_eq!(
                    result["navigation"].as_array().unwrap().len(),
                    usize::from(expected_complete)
                );
                if !expected_complete {
                    assert_eq!(result["status"], "incomplete");
                }
            }
            assert_eq!(mcp["n_equations"], usize::from(expected_complete));
            assert_eq!(
                mcp["origins"].as_array().unwrap().len(),
                usize::from(expected_complete)
            );
            assert_eq!(
                lsp["origins"].as_array().unwrap().len(),
                usize::from(expected_complete)
            );
            assert_eq!(mcp["effective_text"], lsp["effective_text"]);
        }
    }
    // Actual model rows inside an unfinished active block also lose navigation.
    for (opener, closer) in [("@#if 1", "@#endif"), ("@#for i in 1:1", "@#endfor")] {
        let unclosed = format!("{opener}\n{base}");
        let closed = format!("{unclosed}{closer}\n");
        for (text, expected_complete) in [(&unclosed, false), (&closed, true)] {
            let report = expand_report(text);
            assert_eq!(report.complete, expected_complete);
            assert_eq!(report.n_equations, usize::from(expected_complete));
            assert_eq!(report.navigation_complete, expected_complete);
            let mcp = dynare_expand(text, None, None);
            open(backend, &root, text, 2).await;
            let lsp = preview(backend, &root).await;
            for result in [&mcp, &lsp] {
                assert_eq!(result["complete"], expected_complete, "{text}: {result}");
                assert_eq!(
                    result["navigation"].as_array().unwrap().len(),
                    usize::from(expected_complete)
                );
                assert_eq!(
                    result["origins"].as_array().unwrap().len(),
                    usize::from(expected_complete)
                );
            }
        }
    }
}

#[tokio::test]
async fn included_closers_cannot_make_an_unterminated_written_file_navigable() {
    let root = Url::parse("file:///C:/dygnosis-preview/split-block.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/split-block.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (opener, closer) in [("@#if 1", "@#endif"), ("@#for i in 1:1", "@#endfor")] {
        let source = format!("{opener}\nvar y; model; y=0; end;\n@#include \"split-block.inc\"\n");
        let body = format!("{closer}\n");
        let files = HashMap::from([
            (root.as_str().to_string(), source.clone()),
            (include.as_str().to_string(), body.clone()),
        ]);
        let mcp = dynare_expand(&source, Some(root.as_str()), Some(&files));
        open(backend, &root, &source, 1).await;
        open(backend, &include, &body, 1).await;
        let lsp = preview(backend, &root).await;
        for result in [&mcp, &lsp] {
            assert_eq!(result["complete"], false, "{result}");
            assert_eq!(result["navigation"], json!([]));
            assert_eq!(result["origins"].as_array().unwrap().len(), 0);
        }
        assert_eq!(mcp["n_equations"], 0);
        let valid_source = "var y; model;\n@#include \"split-block.inc\"\nend;";
        let valid_body = format!("{opener}\ny=0;\n{closer}\n");
        let files = HashMap::from([
            (root.as_str().to_string(), valid_source.to_string()),
            (include.as_str().to_string(), valid_body.clone()),
        ]);
        let mcp = dynare_expand(valid_source, Some(root.as_str()), Some(&files));
        open(backend, &root, valid_source, 2).await;
        open(backend, &include, &valid_body, 2).await;
        let lsp = preview(backend, &root).await;
        for result in [&mcp, &lsp] {
            assert_eq!(result["complete"], true, "{result}");
            assert_eq!(result["navigation"].as_array().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn branch_structure_proof_agrees_in_free_mapped_and_lsp_previews() {
    let root = Url::parse("file:///C:/dygnosis-preview/branches.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (branches, expected_complete) in [
        ("@#else\n@#else\n", false),
        ("@#else\n@#elseif 1\n", false),
        ("@#else\n", true),
        ("@#elseif 0\n@#else\n", true),
        ("", true),
    ] {
        let source = format!("@#if 1\nvar y; model; y=0; end;\n{branches}@#endif\n");
        let report = expand_report(&source);
        assert_eq!(report.complete, expected_complete);
        assert_eq!(report.model_map.complete, expected_complete);
        assert_eq!(report.n_equations, usize::from(expected_complete));
        assert_eq!(report.navigation_complete, expected_complete);
        assert_eq!(
            dygnosis::check_e062(&dygnosis::parse(&source)).is_empty(),
            expected_complete
        );
        let free = dynare_expand(&source, None, None);
        let files = HashMap::from([(root.as_str().to_string(), source.clone())]);
        let mapped = dynare_expand(&source, Some(root.as_str()), Some(&files));
        open(backend, &root, &source, 1).await;
        let lsp = preview(backend, &root).await;
        assert_eq!(free["effective_text"], mapped["effective_text"]);
        assert_eq!(free["effective_text"], lsp["effective_text"]);
        assert_eq!(free["n_equations"], mapped["n_equations"]);
        for result in [&free, &mapped, &lsp] {
            assert_eq!(result["complete"], expected_complete, "{source}: {result}");
            assert_eq!(
                result["navigation"].as_array().unwrap().len(),
                usize::from(expected_complete)
            );
            assert_eq!(
                result["origins"].as_array().unwrap().len(),
                usize::from(expected_complete)
            );
            if !expected_complete {
                assert_eq!(result["status"], "incomplete");
            }
        }
    }
}

#[tokio::test]
async fn collected_macro_errors_gate_navigation_in_every_input_mode() {
    let root = Url::parse("file:///C:/dygnosis-preview/tuple-arity.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (directive, expected_complete) in [
        ("@#for(i,j) in [(1,2,3)]", false),
        ("@#for(i) in [(1,2)]", true),
        ("@#for(i,j) in [(1,2)]", true),
        ("@#for i in [1,2]", true),
    ] {
        let source = format!("var y; model; y=0; end;\n{directive}\n\n@#endfor\n");
        // Multiple indices unpack the tuple; a single index keeps it whole.
        let model = dygnosis::parse(&source);
        assert_eq!(
            model
                .macro_type_errors
                .iter()
                .any(|(_, code, _)| *code == "E284"),
            !expected_complete
        );
        assert_eq!(model.macro_incomplete_span.is_none(), expected_complete);
        let report = expand_report(&source);
        assert_eq!(report.complete, expected_complete);
        assert_eq!(report.n_equations, usize::from(expected_complete));
        assert_eq!(report.origins.len(), usize::from(expected_complete));
        assert_eq!(report.navigation_complete, expected_complete);
        let free = dynare_expand(&source, None, None);
        let files = HashMap::from([(root.as_str().to_string(), source.clone())]);
        let mapped = dynare_expand(&source, Some(root.as_str()), Some(&files));
        open(backend, &root, &source, 1).await;
        let lsp = preview(backend, &root).await;
        for result in [&free, &mapped, &lsp] {
            assert_eq!(
                result["complete"], expected_complete,
                "{directive}: {result}"
            );
            assert_eq!(
                result["navigation"].as_array().unwrap().len(),
                usize::from(expected_complete)
            );
            assert_eq!(
                result["origins"].as_array().unwrap().len(),
                usize::from(expected_complete)
            );
        }
        assert_eq!(free["effective_text"], mapped["effective_text"]);
        assert_eq!(free["effective_text"], lsp["effective_text"]);
        assert_eq!(free["n_equations"], mapped["n_equations"]);
    }
}

#[tokio::test]
async fn dormant_include_contents_do_not_refuse_navigation_or_supply_targets() {
    let root = Url::parse("file:///C:/dygnosis-preview/activity.mod").unwrap();
    let bad = Url::parse("file:///C:/dygnosis-preview/bad.inc").unwrap();
    let definitions = Url::parse("file:///C:/dygnosis-preview/defs.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    let base = "var y; model; y=0; end;\n";
    for (source, defs, body, expected_complete) in [
        (
            format!("{base}@#if 0\n@#include \"bad.inc\"\n@#endif\n"),
            "",
            "@#if 1\n",
            true,
        ),
        (
            format!("@#if 1\n{base}@#if 0\n@#include \"bad.inc\"\n@#endif\n@#endif\n"),
            "",
            "@#if 1\n",
            true,
        ),
        (
            format!("{base}@#if 1\n@#include \"bad.inc\"\n@#endif\n"),
            "",
            "@#if 1\n",
            false,
        ),
        (
            format!("{base}@#for i in []\n@#include \"bad.inc\"\n@#endfor\n"),
            "",
            "@#if 1\n",
            true,
        ),
        (
            format!("{base}@#include \"defs.inc\"\n@#if enabled\n@#include \"bad.inc\"\n@#endif\n"),
            "@#define enabled=0\n",
            "@#if 1\n",
            true,
        ),
        (
            format!("{base}@#include \"defs.inc\"\n@#if enabled\n@#include \"bad.inc\"\n@#endif\n"),
            "@#define enabled=1\n",
            "@#if 1\n",
            false,
        ),
        (
            format!("{base}@#include \"defs.inc\"\n@#if enabled\n@#include \"bad.inc\"\n@#endif\n"),
            "@#define enabled=length([1,2])\n",
            "@#if 1\n",
            false,
        ),
        (
            format!("{base}@#include \"defs.inc\"\n"),
            "",
            "@#if 1\n",
            true,
        ),
    ] {
        let files = HashMap::from([
            (root.as_str().to_string(), source.clone()),
            (bad.as_str().to_string(), body.to_string()),
            (definitions.as_str().to_string(), defs.to_string()),
        ]);
        let mcp = dynare_expand(&source, Some(root.as_str()), Some(&files));
        open(backend, &root, &source, 1).await;
        open(backend, &bad, body, 1).await;
        open(backend, &definitions, defs, 1).await;
        let lsp = preview(backend, &root).await;
        for result in [&mcp, &lsp] {
            assert_eq!(result["complete"], expected_complete, "{source}: {result}");
            if expected_complete {
                assert_eq!(result["navigation"].as_array().unwrap().len(), 1);
            } else {
                assert_eq!(result["navigation"], json!([]));
            }
        }
        assert_eq!(mcp["effective_text"], lsp["effective_text"]);
        if expected_complete {
            assert_eq!(mcp["n_equations"], 1);
            assert_eq!(mcp["origins"].as_array().unwrap().len(), 1);
            assert_eq!(
                lsp["navigation"][0]["written_locations"][0]["uri"],
                root.as_str()
            );
            for frame in lsp["navigation"][0]["macro_frames"].as_array().unwrap() {
                for location in frame["directive_locations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .chain(frame["body_locations"].as_array().unwrap())
                {
                    assert_eq!(location["uri"], root.as_str());
                }
            }
        }
    }
    // A dormant malformed file cannot corrupt expansion or navigation.
    let source = format!("{base}@#if 0\n@#include \"bad.inc\"\n@#endif\n");
    let body = "@#else\nvar z; model; z=1; end;\n";
    let files = HashMap::from([
        (root.as_str().to_string(), source.clone()),
        (bad.as_str().to_string(), body.to_string()),
    ]);
    let mcp = dynare_expand(&source, Some(root.as_str()), Some(&files));
    open(backend, &root, &source, 1).await;
    open(backend, &bad, body, 1).await;
    let lsp = preview(backend, &root).await;
    for result in [&mcp, &lsp] {
        assert!(!result["effective_text"].as_str().unwrap().contains("z = 1"));
        assert_eq!(result["complete"], true);
        assert_eq!(result["navigation"].as_array().unwrap().len(), 1);
    }
    assert_eq!(mcp["n_equations"], 1);
}

#[tokio::test]
async fn included_definitions_and_nested_active_blocks_keep_verified_macro_context() {
    let root = Url::parse("file:///C:/dygnosis-preview/definitions.mod").unwrap();
    let definitions = Url::parse("file:///C:/dygnosis-preview/definitions.inc").unwrap();
    let leaf = Url::parse("file:///C:/dygnosis-preview/leaf.inc").unwrap();
    let body = Url::parse("file:///C:/dygnosis-preview/equations.inc").unwrap();
    let source = "var y;\n@#include \"definitions.inc\"\nmodel;\n@#if enabled\n@#include \"equations.inc\"\n@#endif\nend;";
    let files = HashMap::from([
        (root.as_str().to_string(), source.to_string()),
        (
            definitions.as_str().to_string(),
            "@#include \"leaf.inc\"\n".to_string(),
        ),
        (
            leaf.as_str().to_string(),
            "@#define enabled=1\n".to_string(),
        ),
        (
            body.as_str().to_string(),
            "@#for i in 1:2\ny=@{i};\n@#endfor\n".to_string(),
        ),
    ]);
    let mcp = dynare_expand(source, Some(root.as_str()), Some(&files));
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (file, text) in &files {
        open(backend, &Url::parse(file).unwrap(), text, 1).await;
    }
    let lsp = preview(backend, &root).await;
    for result in [&mcp, &lsp] {
        assert_eq!(result["complete"], true, "{result}");
        assert_eq!(result["navigation"].as_array().unwrap().len(), 2);
        for (index, row) in result["navigation"].as_array().unwrap().iter().enumerate() {
            assert_eq!(row["macro_frames"][0]["kind"], "if");
            assert_eq!(row["macro_frames"][1]["kind"], "for");
            assert_eq!(row["macro_frames"][1]["value"], (index + 1).to_string());
        }
    }
    assert_eq!(mcp["n_equations"], 2);
    assert_eq!(
        lsp["navigation"][0]["written_locations"][0]["uri"],
        body.as_str()
    );
    assert_eq!(
        lsp["navigation"][0]["macro_frames"][0]["directive_locations"][0]["uri"],
        root.as_str()
    );
    assert_eq!(
        lsp["navigation"][0]["macro_frames"][1]["directive_locations"][0]["uri"],
        body.as_str()
    );
}

async fn open(backend: &Backend, uri: &Url, text: &str, version: i32) {
    backend
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "dynare".into(),
                version,
                text: text.into(),
            },
        })
        .await;
}

async fn preview(backend: &Backend, root: &Url) -> Value {
    backend
        .execute_command(ExecuteCommandParams {
            command: "dynare/showEffectiveModel".into(),
            arguments: vec![json!({"root_uri":root})],
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap()
}

async fn readable_preview(backend: &Backend, root: &Url) -> Value {
    backend
        .execute_command(ExecuteCommandParams {
            command: "dynare/showEffectiveModel".into(),
            arguments: vec![json!({"root_uri":root, "layout":"readable"})],
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap()
}

async fn source_preview(backend: &Backend, root: &Url) -> Value {
    backend
        .execute_command(ExecuteCommandParams {
            command: "dynare/showEffectiveModel".into(),
            arguments: vec![json!({"root_uri":root, "layout":"source"})],
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap()
}

fn token_texts(text: &str) -> Vec<(dygnosis::lexer::TokenKind, String)> {
    dygnosis::lexer::tokenize(text)
        .iter()
        .map(|token| (token.kind, token.text(text).to_string()))
        .collect()
}

fn same_preview_facts(compact: &Value, layout: &Value) {
    assert_eq!(
        token_texts(compact["effective_text"].as_str().unwrap()),
        token_texts(layout["effective_text"].as_str().unwrap())
    );
    let mut without_layout = layout.clone();
    without_layout["effective_text"] = compact["effective_text"].clone();
    without_layout
        .as_object_mut()
        .unwrap()
        .remove("source_navigation_schema_version");
    without_layout
        .as_object_mut()
        .unwrap()
        .remove("source_navigation");
    without_layout
        .as_object_mut()
        .unwrap()
        .remove("macro_ranges");
    without_layout
        .as_object_mut()
        .unwrap()
        .remove("document_symbols");
    for (display, old) in without_layout["navigation"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(compact["navigation"].as_array().unwrap())
    {
        assert_eq!(
            token_texts(json_slice(
                layout["effective_text"].as_str().unwrap(),
                &display["effective_range"],
                true
            )),
            token_texts(json_slice(
                compact["effective_text"].as_str().unwrap(),
                &old["effective_range"],
                true
            )),
        );
        display["effective_range"] = old["effective_range"].clone();
    }
    assert_eq!(without_layout, *compact);
}

#[tokio::test]
async fn readable_layout_separates_statements_tags_locals_and_blocks_without_changing_shared_output()
 {
    let source = "var y; parameters rho; rho=0.9; model; #k=1; [name='α😀'] y=\r\n rho*y(-1)+k; end; initval; y=1; end;";
    let root = Url::parse("file:///C:/dygnosis-preview/readable.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    let initialized = backend
        .initialize(InitializeParams::default())
        .await
        .unwrap();
    let experimental = initialized.capabilities.experimental.unwrap();
    assert_eq!(
        experimental["dygnosis"]["effectivePreview"]["readable_layout"],
        true
    );
    assert_eq!(
        experimental["dygnosis"]["effectivePreview"]["source_layout"],
        true
    );
    assert_eq!(
        experimental["dygnosis"]["effectivePreview"]["macro_ranges"],
        true
    );
    open(backend, &root, source, 1).await;
    let compact = preview(backend, &root).await;
    let expanded = expand_report(source);
    let mcp = dynare_expand(source, None, None);
    let equations = dygnosis::dynare_equations(source, None, None, None, None);
    let compare = dygnosis::dynare_compare_models(source, source, None, None, None, None, None);
    let extract =
        dygnosis::dynare_extract(source, None, None, &["α😀".into()], &HashMap::new(), None)
            .unwrap();
    let formatted = dygnosis::format_text(source, "  ");
    let readable = readable_preview(backend, &root).await;
    assert_eq!(readable["complete"], true);
    assert_eq!(
        readable["effective_text"],
        "var y ;\nparameters rho ;\nrho = 0.9 ;\nmodel ;\n    #k = 1 ;\n    [name = 'α😀'] y = rho*y(-1)+k ;\nend ;\ninitval ;\n    y = 1 ;\nend ;"
    );
    same_preview_facts(&compact, &readable);
    assert_eq!(
        preview(backend, &root).await,
        compact,
        "readable request must not mutate cached expansion"
    );
    assert_eq!(expand_report(source), expanded);
    assert_eq!(dynare_expand(source, None, None), mcp);
    assert_eq!(
        dygnosis::dynare_equations(source, None, None, None, None),
        equations
    );
    assert_eq!(
        dygnosis::dynare_compare_models(source, source, None, None, None, None, None),
        compare
    );
    assert_eq!(
        dygnosis::dynare_extract(source, None, None, &["α😀".into()], &HashMap::new(), None)
            .unwrap(),
        extract
    );
    assert_eq!(dygnosis::format_text(source, "  "), formatted);
}

#[tokio::test]
async fn readable_layout_preserves_strings_native_text_and_matrix_contents() {
    let source = "var y; verbatim; A=[1 2;3 4]; fprintf('a;b😀'); end; disp([1 2;3 4]);\nmodel; [name='a;b😀'] y=1; end;";
    let root = Url::parse("file:///C:/dygnosis-preview/native.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &root, source, 1).await;
    let compact = preview(backend, &root).await;
    let readable = readable_preview(backend, &root).await;
    same_preview_facts(&compact, &readable);
    let text = readable["effective_text"].as_str().unwrap();
    assert!(
        text.contains("    A =[1 2 ; 3 4] ; fprintf('a;b😀') ;\nend ;"),
        "{text}"
    );
    assert!(text.contains("disp([1 2 ; 3 4]) ;"), "{text}");
    assert!(text.contains("    [name = 'a;b😀'] y = 1 ;"), "{text}");
    assert_eq!(readable["navigation"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn readable_layout_uses_original_statement_facts_after_native_line_boundaries() {
    let root = Url::parse("file:///C:/dygnosis-preview/native-boundary.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (block, expected) in [
        (
            "conditional_forecast_paths; var y; periods 1; values 1; end;",
            "conditional_forecast_paths ;\n    var y ;\n    periods 1 ;\n    values 1 ;\nend ;",
        ),
        (
            "svar_identification; upper_cholesky; end;",
            "svar_identification ;\n    upper_cholesky ;\nend ;",
        ),
    ] {
        for native in ["", "disp('x');\n", "disp([1 2;3 4]);\r\n"] {
            let source = format!("{native}var y;\nmodel; y=1; end;\n{block}\n");
            open(backend, &root, &source, 1).await;
            let compact = preview(backend, &root).await;
            let readable = readable_preview(backend, &root).await;
            assert_eq!(readable["complete"], true, "{readable}");
            assert!(
                readable["effective_text"]
                    .as_str()
                    .unwrap()
                    .ends_with(expected),
                "{readable}"
            );
            same_preview_facts(&compact, &readable);
            assert_eq!(preview(backend, &root).await, compact);
        }
    }
}

#[tokio::test]
async fn readable_include_macro_copies_have_separate_ranges_and_keep_written_targets_on_refresh() {
    let source = "var y; model;\r\n@#include \"readable.inc\"\r\nend;";
    let body = "@#for i in 1:2\r\n#k@{i}=@{i}; [name='😀'] y=k@{i}+\r\n@{i};\r\n@#endfor\r\n";
    let root = Url::parse("file:///C:/dygnosis-preview/includes.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/readable.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &root, source, 1).await;
    open(backend, &include, body, 1).await;
    let compact = preview(backend, &root).await;
    let first = readable_preview(backend, &root).await;
    same_preview_facts(&compact, &first);
    assert_eq!(first["complete"], true, "{first}");
    assert_eq!(
        first["effective_text"],
        "var y ;\nmodel ;\n    #k1 = 1 ;\n    [name = '😀'] y = k1+\n1 ;\n    #k2 = 2 ;\n    [name = '😀'] y = k2+\n2 ;\nend ;"
    );
    let rows = first["navigation"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1]["written_locations"], rows[3]["written_locations"]);
    assert_ne!(rows[1]["effective_range"], rows[3]["effective_range"]);
    assert_eq!(rows[1]["effective_range"]["start"]["line"], 3);
    assert_eq!(rows[3]["effective_range"]["start"]["line"], 6);
    for row in [&rows[1], &rows[3]] {
        let range = &row["effective_range"];
        assert_eq!(
            range["end"]["line"].as_u64().unwrap(),
            range["start"]["line"].as_u64().unwrap() + 1,
            "the mapped equation must retain both emitted lines"
        );
    }
    for row in rows {
        assert_eq!(row["written_locations"][0]["uri"], include.as_str());
        assert_eq!(
            row["macro_frames"][0]["directive_locations"][0]["uri"],
            include.as_str()
        );
    }
    assert_eq!(
        readable_preview(backend, &root).await,
        first,
        "jump revalidation returns the same display copy"
    );
    open(backend, &include, &body.replace("k@{i}+", "k@{i}+1+"), 2).await;
    let refreshed = readable_preview(backend, &root).await;
    assert_ne!(refreshed["revision"], first["revision"]);
    assert!(
        refreshed["effective_text"]
            .as_str()
            .unwrap()
            .contains("    [name = '😀'] y = k2+1+\n2 ;")
    );
    same_preview_facts(&preview(backend, &root).await, &refreshed);
}

#[tokio::test]
async fn readable_incomplete_previews_keep_partial_text_and_withhold_navigation() {
    let root = Url::parse("file:///C:/dygnosis-preview/partial.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for source in [
        "var y; model; y=1;",
        "var y; model; y=@{missing}; end;",
        "var y; model; y=1;\n@#include \"missing.inc\"\nend;",
    ] {
        open(backend, &root, source, 1).await;
        let compact = preview(backend, &root).await;
        let readable = readable_preview(backend, &root).await;
        assert_eq!(readable["complete"], false, "{readable}");
        assert_eq!(readable["status"], "incomplete");
        assert_eq!(readable["navigation"], json!([]));
        assert!(
            readable["effective_text"]
                .as_str()
                .unwrap()
                .starts_with("var y ;\n"),
            "{source}: {readable}"
        );
        same_preview_facts(&compact, &readable);
    }
}

#[tokio::test]
async fn source_layout_keeps_written_spacing_and_leaves_shared_output_unchanged() {
    let source = "var y;\nmodel;\ny=y(-1);\nend;\n";
    let root = Url::parse("file:///C:/dygnosis-preview/source.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &root, source, 1).await;
    let compact = preview(backend, &root).await;
    let mcp = dynare_expand(source, None, None);
    let formatted = dygnosis::format_text(source, "  ");
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    assert_eq!(
        source_view["effective_text"],
        "var y;\nmodel;\ny=y(-1);\nend;\n"
    );
    same_preview_facts(&compact, &source_view);
    assert_eq!(preview(backend, &root).await, compact);
    assert_eq!(dynare_expand(source, None, None), mcp);
    assert_eq!(dygnosis::format_text(source, "  "), formatted);
    assert_ne!(
        source_view["effective_text"],
        readable_preview(backend, &root).await["effective_text"]
    );
}

#[tokio::test]
async fn source_layout_covers_macros_includes_branches_and_crlf() {
    let root = Url::parse("file:///C:/dygnosis-preview/source-macros.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/source-body.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "var y;\r\n@#if 0\r\nbad=1;\r\n@#else\r\nmodel;\r\n@#include \"source-body.inc\"\r\nend;\r\n@#endif\r\n",
        1,
    )
    .await;
    open(
        backend,
        &include,
        "@#for i in 1:2\n#k@{i}=@{i}; [name='😀'] y=k@{i}+@{i};\n@#endfor",
        1,
    )
    .await;
    let compact = preview(backend, &root).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    let text = source_view["effective_text"].as_str().unwrap();
    assert!(!text.contains('\r'), "{text}");
    assert!(!text.contains("bad"), "{text}");
    assert!(!text.contains("@#"), "{text}");
    assert!(text.contains("#k1=1;"), "{text}");
    assert!(text.contains("#k2=2;"), "{text}");
    assert!(text.contains("[name='😀'] y=k1+1;"), "{text}");
    assert!(text.contains("[name='😀'] y=k2+2;"), "{text}");
    same_preview_facts(&compact, &source_view);
    let rows = source_view["navigation"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        json_slice(text, &rows[1]["effective_range"], true),
        "[name='😀'] y=k1+1"
    );
    assert_eq!(
        json_slice(text, &rows[3]["effective_range"], true),
        "[name='😀'] y=k2+2"
    );
}

#[tokio::test]
async fn source_incomplete_previews_withhold_navigation() {
    let root = Url::parse("file:///C:/dygnosis-preview/source-partial.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &root, "var y; model; y=@{missing}; end;", 1).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], false, "{source_view}");
    assert_eq!(source_view["status"], "incomplete");
    assert_eq!(source_view["navigation"], json!([]));
    let text = source_view["effective_text"].as_str().unwrap();
    assert!(text.contains("var y"), "{source_view}");
    assert!(
        !text.contains("@{missing}"),
        "the failed interpolation is not emitted: {source_view}"
    );
    assert!(
        !text.contains("end;"),
        "text after the failure is not emitted: {source_view}"
    );
}

#[tokio::test]
async fn source_layout_drops_include_directive_indent_and_keeps_file_spacing() {
    let root = Url::parse("file:///C:/dygnosis-preview/include-indent.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/include-indent-body.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "var y;\nmodel;\n  @#include \"include-indent-body.inc\"\nend;\n",
        1,
    )
    .await;
    open(backend, &include, "y=1;\n", 1).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    assert_eq!(
        source_view["effective_text"],
        "var y;\nmodel;\ny=1;\nend;\n"
    );
    same_preview_facts(&preview(backend, &root).await, &source_view);
}

#[tokio::test]
async fn source_layout_include_without_final_newline_keeps_line_separator() {
    let root = Url::parse("file:///C:/dygnosis-preview/include-nonew.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/include-nonew-body.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "var y;\nmodel;\n@#include \"include-nonew-body.inc\"\nend;\n",
        1,
    )
    .await;
    open(backend, &include, "y=1;", 1).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    assert_eq!(
        source_view["effective_text"],
        "var y;\nmodel;\ny=1;\nend;\n"
    );
    same_preview_facts(&preview(backend, &root).await, &source_view);
}

#[tokio::test]
async fn source_layout_dormant_include_emits_no_text() {
    let root = Url::parse("file:///C:/dygnosis-preview/include-dormant.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/include-dormant-body.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "var y;\n@#if 0\n  @#include \"include-dormant-body.inc\"\n@#endif\nmodel;\ny=1;\nend;\n",
        1,
    )
    .await;
    open(backend, &include, "  leaked=1;\n", 1).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    assert_eq!(
        source_view["effective_text"],
        "var y;\nmodel;\ny=1;\nend;\n"
    );
    assert!(
        !source_view["effective_text"]
            .as_str()
            .unwrap()
            .contains("leaked")
    );
}

#[tokio::test]
async fn lsp_and_mcp_agree_on_utf16_scalar_ranges_and_written_source_versions() {
    let source = "var y; model;\r\n[name='😀'] y=1;\rend;";
    let root = Url::parse("file:///C:/dygnosis-preview/root.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    let initialized = backend
        .initialize(InitializeParams::default())
        .await
        .unwrap();
    assert_eq!(
        initialized.capabilities.experimental.unwrap()["dygnosis"]["effectivePreview"]["navigation_schema_version"],
        1
    );
    open(backend, &root, source, 7).await;
    let lsp = preview(backend, &root).await;
    let mcp = dynare_expand(source, None, None);
    assert_eq!(lsp["navigation_schema_version"], 1);
    assert_eq!(lsp["root_uri"], root.as_str());
    assert_eq!(lsp["document_version"], 7);
    assert_eq!(lsp["complete"], true);
    assert_eq!(lsp["effective_text"], mcp["effective_text"]);
    assert_eq!(lsp["navigation"][0]["id"], mcp["navigation"][0]["id"]);
    let expanded = lsp["effective_text"].as_str().unwrap();
    assert_eq!(
        json_slice(expanded, &lsp["navigation"][0]["effective_range"], true),
        json_slice(expanded, &mcp["navigation"][0]["effective_range"], false)
    );
    let lsp_end = lsp["navigation"][0]["effective_range"]["end"]["character"]
        .as_u64()
        .unwrap();
    let mcp_end = mcp["navigation"][0]["effective_range"]["end_column"]
        .as_u64()
        .unwrap();
    assert_eq!(
        lsp_end, mcp_end,
        "one extra UTF-16 unit cancels MCP's one-based column"
    );
    let target = &lsp["navigation"][0]["written_locations"][0];
    assert_eq!(target["uri"], root.as_str());
    assert_eq!(target["document_version"], 7);
    assert_eq!(target["range"]["start"]["line"], 1);
    assert_eq!(
        json_slice(source, &target["range"], true),
        "[name='😀'] y=1"
    );
}

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Files(PathBuf);
impl Files {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "dygnosis-preview-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }
    fn write(&self, name: &str, text: &str) -> Url {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        Url::from_file_path(path).unwrap()
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn unopened_roots_refresh_disk_include_overlay_and_settings_revisions() {
    let files = Files::new();
    let root = files.write("root.mod", "var y; model;\n@#include \"body.inc\"\nend;");
    let include = files.write("body.inc", "y=1;");
    let (service, _socket) = new_service();
    let backend = service.inner();
    let first = preview(backend, &root).await;
    assert_eq!(first["complete"], true, "{first}");
    let candidates = first["dependency_candidates"].as_array().unwrap();
    for uri in [&root, &include] {
        assert!(candidates.iter().any(|candidate| {
            dygnosis::include_resolver::normalize_uri(candidate.as_str().unwrap())
                == dygnosis::include_resolver::normalize_uri(uri.as_str())
        }));
    }
    assert!(first["document_version"].is_null());
    assert_eq!(
        first["navigation"][0]["written_locations"][0]["uri"],
        include.as_str()
    );
    files.write("body.inc", "y=2;");
    let disk = preview(backend, &root).await;
    assert_ne!(disk["revision"], first["revision"]);
    assert!(disk["effective_text"].as_str().unwrap().contains("y = 2"));
    open(backend, &include, "y=3;", 4).await;
    let overlay = preview(backend, &root).await;
    assert_ne!(overlay["revision"], disk["revision"]);
    assert!(
        overlay["effective_text"]
            .as_str()
            .unwrap()
            .contains("y = 3")
    );
    assert_eq!(
        overlay["navigation"][0]["written_locations"][0]["document_version"],
        4
    );
    backend
        .did_change_configuration(DidChangeConfigurationParams {
            settings: json!({"dynare":{"formatIndent":4}}),
        })
        .await;
    let configured = preview(backend, &root).await;
    assert_eq!(configured["revision"], overlay["revision"]);
    assert_eq!(configured["navigation"], overlay["navigation"]);
    backend
        .did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: include },
        })
        .await;
    let closed = preview(backend, &root).await;
    assert_ne!(closed["revision"], configured["revision"]);
    assert!(closed["effective_text"].as_str().unwrap().contains("y = 2"));
}

#[tokio::test]
async fn root_ownership_virtual_targets_and_missing_includes_never_guess() {
    let root = Url::parse("file:///C:/dygnosis-preview/owner.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/shared.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "var y; model;\n@#include \"shared.inc\"\nend;",
        1,
    )
    .await;
    open(backend, &include, "y=1;", 2).await;
    let mapped = preview(backend, &root).await;
    assert_eq!(mapped["complete"], true);
    assert_eq!(preview(backend, &include).await["code"], "ROOT_REQUIRED");
    let other = Url::parse("file:///C:/dygnosis-preview/other.dyn").unwrap();
    open(
        backend,
        &other,
        "var y; model; y=0;\n@#include \"shared.inc\"\nend;",
        1,
    )
    .await;
    let other_preview = preview(backend, &other).await;
    assert_ne!(mapped["root_uri"], other_preview["root_uri"]);
    assert_ne!(mapped["revision"], other_preview["revision"]);
    assert_eq!(
        mapped["navigation"][0]["written_locations"],
        other_preview["navigation"][1]["written_locations"]
    );
    let missing = Url::parse("file:///C:/dygnosis-preview/missing.mod").unwrap();
    open(
        backend,
        &missing,
        "var y; model; y=1;\n@#include \"absent.inc\"\nend;",
        1,
    )
    .await;
    let incomplete = preview(backend, &missing).await;
    assert_eq!(incomplete["navigation"], json!([]));
    assert!(
        incomplete["dependency_candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|uri| uri.as_str().unwrap().ends_with("/absent.inc"))
    );
    let virtual_root = Url::parse("custom-preview://test/root.mod").unwrap();
    open(backend, &virtual_root, "var y; model; y=1; end;", 1).await;
    let virtual_preview = preview(backend, &virtual_root).await;
    assert_eq!(
        virtual_preview["navigation"][0]["written_locations"],
        json!([])
    );
    let untitled = Url::parse("untitled:Unsaved.mod").unwrap();
    open(backend, &untitled, "var y; model; y=1; end;", 1).await;
    assert_eq!(
        preview(backend, &untitled).await["navigation"][0]["written_locations"][0]["uri"],
        untitled.as_str()
    );
}

#[tokio::test]
async fn source_navigation_maps_declarations_macros_includes_and_identifiers() {
    let root = Url::parse("file:///C:/dygnosis-preview/source-nav.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/source-nav-body.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    let initialized = backend
        .initialize(InitializeParams::default())
        .await
        .unwrap();
    assert_eq!(
        initialized.capabilities.experimental.unwrap()["dygnosis"]["effectivePreview"]["source_navigation_schema_version"],
        1
    );
    open(
        backend,
        &root,
        "var y;\n@#for j in 1:2\nparameters beta_@{j};\n@#endfor\nmodel;\n@#include \"source-nav-body.inc\"\n// note 😀\nend;\n",
        1,
    )
    .await;
    open(backend, &include, "y=1;\n", 1).await;
    let compact = preview(backend, &root).await;
    let source_view = source_preview(backend, &root).await;
    same_preview_facts(&compact, &source_view);
    assert_eq!(source_view["source_navigation_schema_version"], 1);
    assert!(compact.get("source_navigation").is_none());
    let text = source_view["effective_text"].as_str().unwrap();
    assert!(text.contains("parameters beta_1;"));
    assert!(text.contains("parameters beta_2;"));
    assert!(text.contains("y=1;"));
    assert!(text.contains("// note 😀"));
    let regions = source_view["source_navigation"].as_array().unwrap();
    assert!(!regions.is_empty(), "{source_view}");
    let ids: Vec<_> = regions
        .iter()
        .filter(|region| region["kind"] == "identifier")
        .collect();
    assert_eq!(ids.len(), 2, "{regions:?}");
    for region in &ids {
        assert_eq!(
            json_slice(text, &region["effective_range"], true)
                .chars()
                .filter(|ch| ch.is_ascii_digit())
                .count(),
            1
        );
        assert!(json_slice(text, &region["effective_range"], true).starts_with("beta_"));
        assert_eq!(
            json_slice(
                "var y;\n@#for j in 1:2\nparameters beta_@{j};\n@#endfor\nmodel;\n@#include \"source-nav-body.inc\"\n// note 😀\nend;\n",
                &region["written_location"]["range"],
                true
            ),
            "beta_@{j}"
        );
        assert_eq!(region["written_location"]["uri"], root.as_str());
    }
    let include_hit = regions.iter().find(|region| {
        region["written_location"]["uri"] == include.as_str()
            && json_slice(text, &region["effective_range"], true).contains("y=1")
    });
    assert!(include_hit.is_some(), "{regions:?}");
    let comment = regions
        .iter()
        .find(|region| json_slice(text, &region["effective_range"], true).contains("note 😀"));
    assert!(comment.is_some(), "{regions:?}");
}

#[tokio::test]
async fn verbatim_rescan_keeps_exact_source_preview_and_following_include_navigation() {
    let root = Url::parse("file:///C:/dygnosis-preview/verbatim-rescan.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/verbatim-rescan.inc").unwrap();
    let root_text = "var y;\n@#include \"verbatim-rescan.inc\"\n";
    // The ordinary lexer would treat the rest as an unclosed comment. The
    // pinned raw terminator resumes Dynare at the following declaration.
    let child_text = "verbatim;\n/*end;\nparameters p; p=1;\nmodel; y=p; end;\n";
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &include, child_text, 1).await;
    open(backend, &root, root_text, 1).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    let text = source_view["effective_text"].as_str().unwrap();
    assert_eq!(text, format!("var y;\n{child_text}"));
    assert_eq!(
        source_view["navigation"].as_array().unwrap().len(),
        1,
        "{source_view}"
    );
    let regions = source_view["source_navigation"].as_array().unwrap();
    for written in ["parameters p;", "y=p;"] {
        assert!(
            regions.iter().any(|region| {
                region["written_location"]["uri"] == include.as_str()
                    && json_slice(text, &region["effective_range"], true).contains(written)
                    && json_slice(child_text, &region["written_location"]["range"], true)
                        .contains(written)
            }),
            "missing written navigation for {written}: {source_view}"
        );
    }
}

#[tokio::test]
async fn verbatim_rescan_preserves_each_include_loop_copy_and_written_equation() {
    let root = Url::parse("file:///C:/dygnosis-preview/verbatim-loop.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/verbatim-loop.inc").unwrap();
    let root_text = "var y;\n@#for j in 1:2\n@#include \"verbatim-loop.inc\"\n@#endfor\n";
    let child_text = "verbatim;\n/*end;\nmodel;y=@{j};end;\n";
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &include, child_text, 1).await;
    open(backend, &root, root_text, 1).await;
    let files = HashMap::from([
        (
            "C:/dygnosis-preview/verbatim-loop.mod".to_string(),
            root_text.to_string(),
        ),
        (
            "C:/dygnosis-preview/verbatim-loop.inc".to_string(),
            child_text.to_string(),
        ),
    ]);
    let mcp = dynare_expand(
        root_text,
        Some("C:/dygnosis-preview/verbatim-loop.mod"),
        Some(&files),
    );
    assert_eq!(mcp["complete"], true, "{mcp}");
    for (view, lsp) in [
        (mcp, false),
        (preview(backend, &root).await, true),
        (source_preview(backend, &root).await, true),
    ] {
        assert_eq!(view["complete"], true, "{view}");
        let text = view["effective_text"].as_str().unwrap();
        let rows = view["navigation"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{view}");
        for (row, value) in rows.iter().zip(["1", "2"]) {
            let equation = json_slice(text, &row["effective_range"], lsp);
            assert_eq!(equation.replace(' ', ""), format!("y={value}"));
            let target = &row["written_locations"][0];
            let owner = if lsp { "uri" } else { "file" };
            assert!(
                target[owner]
                    .as_str()
                    .unwrap()
                    .ends_with("verbatim-loop.inc"),
                "{row}"
            );
            let range = &target["range"];
            assert_eq!(json_slice(child_text, range, lsp), "y=@{j}");
            let frame = row["macro_frames"]
                .as_array()
                .unwrap()
                .iter()
                .find(|frame| frame["kind"] == "for")
                .unwrap();
            assert_eq!(frame["variable"], "j");
            assert_eq!(frame["value"], value);
        }
        if lsp && view.get("source_navigation").is_some() {
            assert_eq!(
                text,
                "var y;\nverbatim;\n/*end;\nmodel;y=1;end;\nverbatim;\n/*end;\nmodel;y=2;end;\n"
            );
            let regions = view["source_navigation"].as_array().unwrap();
            let substitutions: Vec<_> = regions
                .iter()
                .filter(|row| row["kind"] == "substitution")
                .collect();
            assert_eq!(substitutions.len(), 2, "{view}");
            for row in substitutions {
                assert_eq!(
                    json_slice(child_text, &row["written_location"]["range"], true),
                    "@{j}"
                );
            }
        }
    }
}

#[tokio::test]
async fn source_navigation_keeps_nested_names_and_clears_incomplete_replacements() {
    // Nested execution once lost the identifier target, and a later failed
    // substitution must never retain links or tint from its successful predecessor.
    let root = Url::parse("file:///C:/dygnosis-preview/source-nav-nested.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    let mut version = 0;
    for (outer, inner) in [(1, 1), (2, 3), (3, 2)] {
        for newline in ["\n", "\r\n"] {
            let source = format!("@#for i in 1:{outer}\n@#for j in 2:{}\nparameters beta_@{{i}}_@{{j}};\n@#endfor\n@#endfor\nvar y;\nmodel;\ny=1;\nend;\n", inner+1).replace('\n',newline);
            version += 1;
            open(backend, &root, &source, version).await;
            let view = source_preview(backend, &root).await;
            assert_eq!(view["complete"], true, "{source}");
            let text = view["effective_text"].as_str().unwrap();
            let names: Vec<_> = view["source_navigation"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|region| region["kind"] == "identifier")
                .map(|region| {
                    assert_eq!(
                        json_slice(&source, &region["written_location"]["range"], true),
                        "beta_@{i}_@{j}"
                    );
                    json_slice(text, &region["effective_range"], true)
                })
                .collect();
            let expected: Vec<_> = (1..=outer)
                .flat_map(|i| (2..=inner + 1).map(move |j| format!("beta_{i}_{j}")))
                .collect();
            assert_eq!(names, expected, "{source}");
            version += 1;
            open(backend, &root, "var y; model; y=@{missing}; end;", version).await;
            let incomplete = source_preview(backend, &root).await;
            assert_eq!(incomplete["complete"], false);
            assert_eq!(incomplete["source_navigation_schema_version"], 1);
            for field in ["source_navigation", "macro_ranges", "navigation"] {
                assert_eq!(incomplete[field], json!([]), "{field} after {source}");
            }
        }
    }
}
#[tokio::test]
async fn source_navigation_keeps_every_character_of_multitoken_substitutions() {
    // A substitution spanning several identifiers is one target. Losing its
    // whitespace or turning a prefix into a separate source identifier is wrong.
    let root = Url::parse("file:///C:/dygnosis-preview/source-nav-list.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (version, value) in ["a gamma", "a  gamma delta", "q alpha2 x1 y3"]
        .into_iter()
        .enumerate()
    {
        let literal = format!("@{{\"{value}\"}}");
        let source = format!("parameters beta_{literal};\nvar y; model; y=1; end;\n");
        open(backend, &root, &source, version as i32 + 1).await;
        let view = source_preview(backend, &root).await;
        assert_eq!(view["complete"], true, "{source}");
        let text = view["effective_text"].as_str().unwrap();
        let regions = view["source_navigation"].as_array().unwrap();
        let substitutions: Vec<_> = regions
            .iter()
            .filter(|r| r["kind"] == "substitution")
            .collect();
        let [substitution] = substitutions.as_slice() else {
            panic!("{regions:?}")
        };
        assert_eq!(
            json_slice(text, &substitution["effective_range"], true),
            value
        );
        assert_eq!(
            json_slice(&source, &substitution["written_location"]["range"], true),
            literal
        );
        assert!(!regions.iter().any(|r| r["kind"] == "identifier"));
    }
}
#[tokio::test]
async fn source_navigation_mixed_newlines_keep_names_and_include_boundaries() {
    let root = Url::parse("file:///C:/dygnosis-preview/source-nav-mixed.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/mixed.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    // Every mapped byte needs an owner when files disagree about line endings.
    let mut version = 0;
    for a in ["\n", "\r\n", "\r"] {
        for b in ["\n", "\r\n", "\r"] {
            let source = &format!(
                "@#define j=1{a}var y;{a}// 🧮 root{b}@#include \"mixed.inc\"{b}model; y=1; end;{a}"
            );
            let body = &format!("// λ include{a}parameters beta_@{{j}};{b}");
            version += 1;
            open(backend, &root, source, version).await;
            open(backend, &include, body, version).await;
            let view = source_preview(backend, &root).await;
            assert_eq!(view["complete"], true, "{view}");
            let text = view["effective_text"].as_str().unwrap();
            let regions = view["source_navigation"].as_array().unwrap();
            let name = regions
                .iter()
                .find(|region| region["kind"] == "identifier")
                .expect("identifier");
            assert_eq!(
                json_slice(body, &name["written_location"]["range"], true),
                "beta_@{j}"
            );
            for region in regions.iter().filter(|region| region["kind"] == "copy") {
                let written = if region["written_location"]["uri"] == root.as_str() {
                    source
                } else {
                    body
                };
                assert_eq!(
                    json_slice(text, &region["effective_range"], true),
                    json_slice(written, &region["written_location"]["range"], true)
                        .replace("\r\n", "\n")
                        .replace('\r', "\n"),
                    "{region}"
                );
            }
            let reconstructed: String = regions
                .iter()
                .map(|region| json_slice(text, &region["effective_range"], true))
                .collect();
            assert_eq!(
                reconstructed, text,
                "all characters have a written source: {view}"
            );
        }
    }
}
#[tokio::test]
async fn source_preview_keeps_loop_iterations_without_include_calls() {
    let root = Url::parse("file:///C:/dygnosis-preview/no-hit.mod").unwrap();
    // Include receipts must not determine which loop iterations are emitted.
    let (service, _socket) = new_service();
    let backend = service.inner();
    for i in 1..=3 {
        let include = root.join(&format!("{i}.inc")).unwrap();
        open(backend, &include, "", 1).await;
    }
    for (version, condition) in ["i<=2", "i>1", "i!=2", "i>3", "i>=1"]
        .into_iter()
        .enumerate()
    {
        let source = format!(
            "var y1 y2 y3;\nmodel;\n@#for i in [1,2,3]\ny@{{i}}=@{{i}};\n@#if {condition}\n@#include (string)i+\".inc\"\n@#endif\n@#endfor\nend;\n@#echo i\n"
        );
        open(backend, &root, &source, version as i32 + 1).await;
        let compact = preview(backend, &root).await;
        let source_view = source_preview(backend, &root).await;
        assert_eq!(source_view["complete"], true, "{source_view}");
        same_preview_facts(&compact, &source_view);

        let text = source_view["effective_text"].as_str().unwrap();
        let rows: Vec<_> = source_view["navigation"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| json_slice(text, &row["effective_range"], true))
            .collect();
        assert_eq!(rows, ["y1=1", "y2=2", "y3=3"], "{condition}");
        assert_eq!(text, "var y1 y2 y3;\nmodel;\ny1=1;\ny2=2;\ny3=3;\nend;\n");
        assert_eq!(source_view["macro_messages"][0]["message"], "3");
    }
}
#[tokio::test]
async fn source_navigation_quoted_substitutions_keep_copied_text_and_tint_separate() {
    // The surrounding copied text stays unshaded even when a supplementary
    // character changes the UTF-16 column of a shorter or longer expansion.
    let root = Url::parse("file:///C:/dygnosis-preview/source-nav-quoted.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    let mut version = 0;
    for prefix in ["prefix", "🧮α", ""] {
        for suffix in ["suffix", "β🙂", ""] {
            for value in ["2", "104"] {
                let source = format!(
                    "@#define j = {value}\nvar y; model; [name='{prefix}@{{j}}{suffix}'] y=1; end;\n"
                );
                version += 1;
                open(backend, &root, &source, version).await;
                let view = source_preview(backend, &root).await;
                assert_eq!(view["complete"], true, "{source}");
                let text = view["effective_text"].as_str().unwrap();
                assert!(
                    text.contains(&format!("'{prefix}{value}{suffix}'")),
                    "{text}"
                );
                let region = view["source_navigation"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["kind"] == "substitution")
                    .unwrap();
                assert_eq!(json_slice(text, &region["effective_range"], true), value);
                assert_eq!(
                    json_slice(&source, &region["written_location"]["range"], true),
                    "@{j}"
                );
                assert_eq!(
                    view["macro_ranges"],
                    json!([region["effective_range"]]),
                    "{source}"
                );
                same_preview_facts(&preview(backend, &root).await, &view);
            }
        }
    }
}
#[tokio::test]
async fn incomplete_status_keeps_independent_errors_and_written_include_locations() {
    let root = Url::parse("file:///C:/dygnosis-preview/status-missing.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    for (source, line) in [
        (
            "@#include \"absent.inc\"\n@#define n = 1 in \"x\"\nvar y; model; y=0; end;\n",
            0,
        ),
        (
            "var y;\n@#include \"absent.inc\"\n@#define n = 1 in \"x\"\nmodel; y=0; end;\n",
            1,
        ),
    ] {
        open(backend, &root, source, 1).await;
        let info = backend
            .execute_command(ExecuteCommandParams {
                command: "dynare/modelInfo".into(),
                arguments: vec![json!({"root_uri":root})],
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap();
        let reasons = info["incomplete_reasons"].as_array().unwrap();
        // E061 stops the root. The later `@#define n = 1 in "x"` is not evaluated.
        assert_eq!(reasons.len(), 1, "{info}");
        assert_eq!(reasons[0]["code"], "E061");
        assert_eq!(reasons[0]["location"]["range"]["start"]["line"], line);
        assert_eq!(
            json_slice(source, &reasons[0]["location"]["range"], true),
            "@#include \"absent.inc\""
        );
        assert_eq!(reasons[0]["location"]["uri"], root.as_str());
        assert!(reasons.iter().all(|reason| reason["code"] != "E285"));
    }
}

#[tokio::test]
async fn ordinary_diagnostic_pull_rows_have_the_published_root_revision() {
    let root = Url::parse("file:///C:/dygnosis-preview/ordinary-provenance.mod").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(backend, &root, "var y; model; y=missing; end;", 1).await;
    let view = source_preview(backend, &root).await;
    let report = backend
        .diagnostic(DocumentDiagnosticParams {
            text_document: TextDocumentIdentifier { uri: root.clone() },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    let report = serde_json::to_value(report).unwrap();
    let ordinary = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["code"] == "E020")
        .unwrap();
    assert_eq!(ordinary["data"]["root"], root.as_str());
    assert!(
        ordinary["data"]["input_revision"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert!(
        view["revision"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
}

#[tokio::test]
async fn source_layout_macro_ranges_shade_bodies_includes_and_identifiers() {
    let root = Url::parse("file:///C:/dygnosis-preview/macro-tint.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/macro-tint-body.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "@#define j=2\nparameters beta_@{j};\nvar y;\n@#for i in 1:1\nparameters gamma_@{i};\n@#endfor\nmodel;\n@#include \"macro-tint-body.inc\"\ny=1;\nend;\n",
        1,
    )
    .await;
    open(backend, &include, "#z=1;\n", 1).await;
    let source_view = source_preview(backend, &root).await;
    let readable = readable_preview(backend, &root).await;
    let compact = preview(backend, &root).await;
    assert!(source_view.get("macro_ranges").is_some(), "{source_view}");
    assert!(readable.get("macro_ranges").is_none(), "{readable}");
    assert!(compact.get("macro_ranges").is_none(), "{compact}");
    assert_eq!(source_view["complete"], true, "{source_view}");
    let text = source_view["effective_text"].as_str().unwrap();
    let ranges = source_view["macro_ranges"].as_array().unwrap();
    assert!(!ranges.is_empty(), "{source_view}");
    let shaded: Vec<_> = ranges
        .iter()
        .map(|range| json_slice(text, range, true))
        .collect();
    let joined = shaded.join("|");
    assert!(joined.contains("beta_2"), "{joined}");
    assert!(joined.contains("parameters gamma_1;"), "{joined}");
    assert!(joined.contains("#z=1;"), "{joined}");
    assert!(!joined.contains("var y"), "{joined}");
    assert!(!joined.contains("y=1;"), "{joined}");
    // Adjacent/overlapping ranges are already merged server-side.
    assert!(ranges.windows(2).all(|pair| {
        let end = &pair[0]["end"];
        let start = &pair[1]["start"];
        end["line"].as_u64().unwrap() < start["line"].as_u64().unwrap()
            || (end["line"] == start["line"]
                && end["character"].as_u64().unwrap() < start["character"].as_u64().unwrap())
    }));
}

#[tokio::test]
async fn source_navigation_name_in_included_loop_body() {
    let root = Url::parse("file:///C:/dygnosis-preview/source-nav-inc-loop.mod").unwrap();
    let include = Url::parse("file:///C:/dygnosis-preview/source-nav-inc-loop.inc").unwrap();
    let (service, _socket) = new_service();
    let backend = service.inner();
    open(
        backend,
        &root,
        "var y;\n@#for j in 1:2\n@#include \"source-nav-inc-loop.inc\"\n@#endfor\nmodel;\ny=1;\nend;\n",
        1,
    )
    .await;
    open(backend, &include, "parameters beta_@{j};\n", 1).await;
    let source_view = source_preview(backend, &root).await;
    assert_eq!(source_view["complete"], true, "{source_view}");
    let text = source_view["effective_text"].as_str().unwrap();
    let ids: Vec<_> = source_view["source_navigation"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|region| region["kind"] == "identifier")
        .collect();
    assert_eq!(ids.len(), 2, "{ids:?}");
    for region in ids {
        assert!(json_slice(text, &region["effective_range"], true).starts_with("beta_"));
        assert_eq!(region["written_location"]["uri"], include.as_str());
        assert_eq!(
            json_slice(
                "parameters beta_@{j};\n",
                &region["written_location"]["range"],
                true
            ),
            "beta_@{j}"
        );
    }
}
