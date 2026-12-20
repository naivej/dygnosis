//! First-request analysis reuse with current edited source locations.

use super::*;
use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;

#[tokio::test]
async fn formatting_uses_request_indentation_for_documents_and_selections() {
    // Guards the formatter ignoring LSP options in either entry point.
    let uri = Url::parse("untitled:indentation.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    let source = "var y;\nmodel;\ny=0;\nend;\ndisp(1);\n";
    open_source(server, &uri, source.into(), 1).await;
    let document = TextDocumentIdentifier { uri };
    let options = FormattingOptions {
        tab_size: 3,
        insert_spaces: true,
        ..Default::default()
    };
    let document_edits = server
        .formatting(DocumentFormattingParams {
            text_document: document.clone(),
            options: options.clone(),
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    let expected = "var y;\nmodel;\n   y = 0;\nend;\ndisp(1);\n";
    assert_eq!(document_edits[0].new_text, expected);
    assert_eq!(
        crate::mcp::dynare_format(source, Some(&json!(3))).unwrap()["formatted_text"],
        expected
    );
    for (tab_size, insert_spaces, expected) in [
        (3, true, "   y = 0;"),
        (0, true, "    y = 0;"),
        (33, true, "    y = 0;"),
        (4, false, "\ty = 0;"),
    ] {
        let range_edits = server
            .range_formatting(DocumentRangeFormattingParams {
                text_document: document.clone(),
                range: Range::new(Position::new(2, 0), Position::new(3, 0)),
                options: FormattingOptions {
                    tab_size,
                    insert_spaces,
                    ..options.clone()
                },
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(range_edits[0].new_text, expected);
    }
}

#[tokio::test]
async fn formatting_splits_only_complete_selected_constructs() {
    let uri = Url::parse("untitled:compact-format.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    let source = "var y; parameters a abc;\na=1; abc=2;\nmodel; y=a+abc; end;\n";
    open_source(server, &uri, source.into(), 1).await;
    let options = FormattingOptions {
        tab_size: 2,
        insert_spaces: true,
        ..Default::default()
    };
    let document = TextDocumentIdentifier { uri: uri.clone() };
    server.lock_inner().settings.apply(&json!({
        "format": { "splitStatements": true, "alignAssignments": true }
    }));
    let document_edits = server
        .formatting(DocumentFormattingParams {
            text_document: document.clone(),
            options: options.clone(),
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    let expected = "var y;\nparameters a abc;\na   = 1;\nabc = 2;\nmodel;\n  y = a + abc;\nend;\n";
    assert_eq!(document_edits[0].new_text, expected);
    let full = server
        .range_formatting(DocumentRangeFormattingParams {
            text_document: document.clone(),
            range: Range::new(Position::new(2, 0), Position::new(3, 0)),
            options: options.clone(),
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(full[0].new_text, "model;\n  y = a + abc;\nend;");
    let (cut, splits, withheld) = server
        .format_document_edits(
            &uri,
            Some(Range::new(Position::new(2, 1), Position::new(2, 18))),
            "  ",
        )
        .unwrap();
    assert_eq!(splits, 0);
    assert!(withheld > 0);
    assert!(cut.is_none_or(|edits| !edits[0].new_text.contains('\n')));
    change_source(server, &uri, expected.into(), 2).await;
    let unchanged = server
        .formatting(DocumentFormattingParams {
            text_document: document,
            options,
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap();
    assert!(unchanged.is_none());
}

#[tokio::test]
async fn native_tint_maps_mixed_lines_and_verbatim_bodies() {
    // Guards tint leaking onto Dynare prefixes, verbatim delimiters or macro directives.
    let uri = Url::parse("untitled:native-tint.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    let source = "var y; disp(1);\ncalibration = sum([1,2]);\nverbatim;\ndisp('hello');\nend;\nmodel;\ny=0;\nend;\n";
    open_source(server, &uri, source.into(), 1).await;
    let result = server.model_info_command(&[json!({"root_uri":uri})]);
    let ranges: Vec<Range> = serde_json::from_value(result["native_ranges"].clone()).unwrap();
    assert_eq!(
        ranges,
        vec![
            Range::new(Position::new(0, 7), Position::new(0, 15)),
            Range::new(Position::new(1, 0), Position::new(1, 25)),
            Range::new(Position::new(2, 9), Position::new(4, 0)),
        ]
    );
    // Native regions can stop between CR and LF. Editor columns exclude CR.
    change_source(server, &uri, source.replace('\n', "\r\n"), 2).await;
    let result = server.model_info_command(&[json!({"root_uri":uri})]);
    let windows_ranges: Vec<Range> =
        serde_json::from_value(result["native_ranges"].clone()).unwrap();
    assert_eq!(windows_ranges, ranges);
    let changed = "@#for i in 1:2\n@#if i==1\nverbatim;\n@#endif\nsteady;\n@#if i==1\nend;\n@#endif\n@#endfor\n";
    change_source(server, &uri, changed.into(), 3).await;
    let result = server.model_info_command(&[json!({"root_uri":uri})]);
    assert!(
        !result["native_ranges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|range| range["start"]["line"] == 4),
        "{result}"
    );
}

#[tokio::test]
async fn inactive_named_command_keyword_keeps_catalog_help() {
    // Guards an inactive PAC name losing written declaration help while its keyword keeps the same catalog help.
    for active in [true, false] {
        for newline in ["\n", "\r\n"] {
            let uri = Url::parse("untitled:inactive-pac-syntax.mod").unwrap();
            let (service, _socket) = new_service();
            let server = service.inner();
            let source = "parameters beta; beta=.9;\n@#if 1\npac_model(model_name=active,discount=beta);\n@#else\npac_model(model_name=dormant,discount=beta);\n@#endif\n";
            let source = source
                .replace("@#if 1", if active { "@#if 1" } else { "@#if 0" })
                .replace('\n', newline);
            open_source(server, &uri, source, 1).await;
            let mut descriptions = Vec::new();
            for line in [2, 4] {
                let hover = server
                    .hover_at(&TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, 2),
                    })
                    .expect("PAC command help");
                let text = serde_json::to_string(&hover.contents).unwrap();
                assert!(!text.contains("model information is unavailable"), "{text}");
                descriptions.push(text);
            }
            assert_eq!(descriptions[0], descriptions[1]);
            for line in [2, 4] {
                let expected = if (line == 2) == active {
                    "**PAC model**"
                } else {
                    "**Written PAC model**"
                };
                let hover = server
                    .hover_at(&TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, 22),
                    })
                    .expect("named model help");
                let text = serde_json::to_string(&hover).unwrap();
                assert!(text.contains(expected), "{text}");
            }
        }
    }
}

#[tokio::test]
async fn trivia_color_range_does_not_wait_for_pending_model_work() {
    // Guards a comment-range color request waiting for model work that cannot
    // contribute a token inside the requested trivia.
    let uri = Url::parse("untitled:trivia-colors.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    open_source(
        server,
        &uri,
        "// a comment\nvar y; model; y=0; end;".into(),
        1,
    )
    .await;
    let output = server.output_gate.lock().await;
    let response = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        server.semantic_tokens_range(SemanticTokensRangeParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(1, 0)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }),
    )
    .await
    .expect("comment colors waited for model analysis")
    .unwrap();
    assert!(
        matches!(response, Some(SemanticTokensRangeResult::Tokens(tokens)) if tokens.data.is_empty())
    );
    assert!(server.lock_inner().semantic_views.is_empty());
    drop(output);
    server.wait_document_analysis(Some(&uri)).await;
}

#[test]
fn trivia_color_proof_keeps_macro_and_quoted_name_ranges() {
    // Guards macro text inside comments and accepted quoted external names
    // being mistaken for lexer trivia.
    let uri = Url::parse("untitled:conservative-colors.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for source in [
        "// @{name}\nvar y;",
        "external_function(name='fname', nargs=1);\n",
    ] {
        server.store_document(uri.clone(), source.into(), 1);
        assert!(
            !server
                .written_colors_empty(&uri, Range::new(Position::new(0, 0), Position::new(1, 0)))
        );
    }
}

#[tokio::test]
async fn range_colors_keep_sites_after_a_macro_changes_lexical_context() {
    // Guards a macro before the requested range ending a written comment and
    // making later accepted name sites visible only in the effective source.
    let uri = Url::parse("untitled:macro-comment-colors.mod").unwrap();
    let source = "var y; model; /* @{\"*/\"} y=0; end;";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), source.into(), 1);
    let start = source.find("y=0").unwrap() as u32;
    let range = Range::new(Position::new(0, start), Position::new(0, start + 3));
    let full = server.semantic_tokens(&uri, None).unwrap();
    let mut column = 0;
    let expected: Vec<_> = full
        .data
        .iter()
        .filter_map(|token| {
            assert_eq!(token.delta_line, 0);
            column += token.delta_start;
            pos_in_range_half_open(Position::new(0, column), range).then_some((
                column,
                token.length,
                token.token_type,
                token.token_modifiers_bitset,
            ))
        })
        .collect();
    assert!(
        !expected.is_empty(),
        "effective copied variable lost its color"
    );
    let response = server
        .semantic_tokens_range(SemanticTokensRangeParams {
            text_document: TextDocumentIdentifier { uri },
            range,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    let Some(SemanticTokensRangeResult::Tokens(tokens)) = response else {
        panic!("range colors unavailable");
    };
    let mut column = 0;
    let actual: Vec<_> = tokens
        .data
        .iter()
        .map(|token| {
            assert_eq!(token.delta_line, 0);
            column += token.delta_start;
            (
                column,
                token.length,
                token.token_type,
                token.token_modifiers_bitset,
            )
        })
        .collect();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn range_colors_keep_an_includes_inherited_lexical_context() {
    // Guards a locally empty comment range hiding accepted sites when an
    // earlier sibling include changes the effective comment context.
    let directory =
        std::env::temp_dir().join(format!("dygnosis-color-include-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let root_text = "@#include \"prefix.inc\"\n@#include \"body.mod\"\n";
    let body_text = "% */ var y; model; y=0; end;";
    // A .mod file can be included too; its suffix cannot prove root context.
    std::fs::write(directory.join("prefix.inc"), "/*").unwrap();
    std::fs::write(directory.join("body.mod"), body_text).unwrap();
    std::fs::write(directory.join("root.mod"), root_text).unwrap();
    let root = Url::from_file_path(directory.join("root.mod")).unwrap();
    let body = Url::from_file_path(directory.join("body.mod")).unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(root.clone(), root_text.into(), 1);
    server.upsert(body.clone(), body_text.into(), 1);
    assert_eq!(server.lock_inner().context_roots(&body), [root]);
    let full = server.semantic_tokens(&body, None).unwrap();
    assert!(
        !full.data.is_empty(),
        "inherited effective sites lost their colors"
    );
    let response = server
        .semantic_tokens_range(SemanticTokensRangeParams {
            text_document: TextDocumentIdentifier { uri: body },
            range: Range::new(Position::new(0, 0), Position::new(1, 0)),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    let Some(SemanticTokensRangeResult::Tokens(tokens)) = response else {
        panic!("range colors unavailable");
    };
    std::fs::remove_dir_all(directory).unwrap();
    assert_eq!(tokens, full);
}

#[test]
fn selection_range_lexes_once_and_keeps_equation_boundaries() {
    // Guards a whole-document lexical pass for every cursor and equation
    // membership being tested after repeated position conversion.
    let uri = Url::parse("untitled:selection-work.mod").unwrap();
    let source = "// \u{1f600}\r\nvar y;\r\nmodel;\r\ny=0;\r\nend;\r\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), source.into(), 1);
    let positions = [
        Position::new(3, 0),
        Position::new(3, 3),
        Position::new(4, 0),
    ];
    let expected: Vec<_> = positions
        .iter()
        .map(|position| {
            server
                .selection_ranges(&uri, &[*position])
                .unwrap()
                .remove(0)
        })
        .collect();
    source_projection::SELECTION_TOKEN_SCANS.with(|scans| scans.set(0));
    let cursors: Vec<_> = positions.into_iter().cycle().take(128).collect();
    let actual = server.selection_ranges(&uri, &cursors).unwrap();
    assert_eq!(
        source_projection::SELECTION_TOKEN_SCANS.with(std::cell::Cell::get),
        1
    );
    for (index, selection) in actual.iter().enumerate() {
        assert_eq!(selection, &expected[index % expected.len()]);
    }
    assert_eq!(
        actual[0].range,
        Range::new(Position::new(3, 0), Position::new(3, 1))
    );
    assert_eq!(
        actual[0].parent.as_ref().unwrap().range,
        Range::new(Position::new(3, 0), Position::new(3, 3))
    );
    let inner = server.lock_inner();
    let model = inner.workspace.get_model(uri.as_str()).unwrap();
    let equation = &model.equations[0];
    assert!(equation_at_byte(model, equation.span.start).is_some());
    assert!(equation_at_byte(model, equation.span.end).is_some());
    assert!(equation_at_byte(model, equation.span.end + 1).is_none());
}

#[test]
fn colors_only_calculate_negotiated_timing_modifiers() {
    // Guards visiting equations for timing when neither timing modifier can
    // appear in the client's color result.
    let uri = Url::parse("untitled:color-timing-work.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), "var y; model; y=y(+1); end;".into(), 1);
    source_projection::COLOR_TIMING_ANALYSES.with(|analyses| analyses.set(0));
    let ordinary = server.semantic_tokens(&uri, None).unwrap();
    assert!(!ordinary.data.is_empty());
    assert_eq!(
        source_projection::COLOR_TIMING_ANALYSES.with(std::cell::Cell::get),
        0
    );
    server.lock_inner().semantic_mapping.forward = 1;
    let timing = server.semantic_tokens(&uri, None).unwrap();
    assert_eq!(
        source_projection::COLOR_TIMING_ANALYSES.with(std::cell::Cell::get),
        1
    );
    assert!(
        timing
            .data
            .iter()
            .any(|token| token.token_modifiers_bitset == 1)
    );
}

#[test]
fn colors_do_not_materialize_unrelated_definitions() {
    // A one-line color range used to allocate a declaration and a source
    // path for every symbol. All occurrences still need the same color.
    use crate::engine::analysis::symbols::OWNED_ORIGINS;
    let uri = Url::parse("untitled:cheap-roles.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for (revision, count) in [1, 32, 257].into_iter().enumerate() {
        let names = (0..count)
            .map(|i| format!("z{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let text = format!("var y {names};\nmodel;\ny=y(-1);\nend;\n");
        server.upsert(uri.clone(), text, revision as i32 + 1);
        OWNED_ORIGINS.set(0);
        let range = Range::new(Position::new(2, 0), Position::new(3, 0));
        let tokens = server.semantic_tokens(&uri, Some(range)).unwrap();
        let positions = tokens
            .data
            .iter()
            .map(|token| (token.delta_line, token.delta_start, token.length))
            .collect::<Vec<_>>();
        assert_eq!(positions, [(2, 0, 1), (0, 2, 1)]);
        assert_eq!(tokens.data[0].token_type, tokens.data[1].token_type);
        assert_eq!(OWNED_ORIGINS.get(), 0, "{count} unused symbols");
    }
}

#[test]
fn range_colors_keep_the_same_sites_as_full_colors() {
    // Guards range pruning losing model locals, quoted typed names, native
    // boundaries or names adjacent to macro interpolation.
    fn decoded(tokens: SemanticTokens) -> Vec<(Position, u32, u32, u32)> {
        let mut line = 0;
        let mut column = 0;
        tokens
            .data
            .into_iter()
            .map(|token| {
                line += token.delta_line;
                column = if token.delta_line == 0 {
                    column + token.delta_start
                } else {
                    token.delta_start
                };
                (
                    Position::new(line, column),
                    token.length,
                    token.token_type,
                    token.token_modifiers_bitset,
                )
            })
            .collect()
    }
    let uri = Url::parse("untitled:range-color-sites.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for source in [
        "external_function(name='fname', nargs=1);\nvar y; model; # local = y(+1); y=local; end;\n",
        "@#define suffix = \"x\"\nvar yx; model; y@{suffix}=0; end;\n",
        "native=1;\r\nvar y; model; y=y(+1); end;\r\n",
    ] {
        server.upsert(uri.clone(), source.into(), 1);
        let full = decoded(server.semantic_tokens(&uri, None).unwrap());
        for range in [
            Range::new(Position::new(0, 0), Position::new(1, 0)),
            Range::new(Position::new(1, 4), Position::new(2, 0)),
            Range::new(Position::new(0, 23), Position::new(0, 28)),
        ] {
            let expected: Vec<_> = full
                .iter()
                .filter(|(position, ..)| pos_in_range_half_open(*position, range))
                .cloned()
                .collect();
            assert_eq!(
                decoded(server.semantic_tokens(&uri, Some(range)).unwrap()),
                expected
            );
        }
    }
}

async fn open_source(server: &Backend, uri: &Url, text: String, version: i32) {
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "dynare".into(),
                version,
                text,
            },
        })
        .await;
}

async fn change_source(server: &Backend, uri: &Url, text: String, version: i32) {
    server
        .did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text,
            }],
        })
        .await;
}

#[tokio::test]
async fn equation_tags_have_written_help_without_borrowing_variable_hover() {
    // A literal tag has the same syntax help in active and inactive source.
    // Unknown tags and punctuation cannot borrow equal-name declarations.
    let uri = Url::parse("untitled:label-collision.mod").unwrap();
    for (condition, newline, prefix, tags) in [0, 1].into_iter().flat_map(|condition| {
        ["\n", "\r\n"].into_iter().flat_map(move |newline| {
            [
                ("", "name='y',endogenous='y',other='name'"),
                ("/* 🚀 λ */ ", "name='y',other='name',endogenous='y'"),
            ]
            .into_iter()
            .map(move |(prefix, tags)| (condition, newline, prefix, tags))
        })
    }) {
        let source = format!(
            "var y name;\n@#if {condition}\nmodel; {prefix}[{tags}] y=name+log(1); end;\n@#endif\n"
        )
        .replace('\n', newline);
        let (service, _socket) = new_service();
        let server = service.inner();
        server.upsert(uri.clone(), source.clone(), 1);
        let at = |byte| TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: span_range(&LineIndex::new(&source), &source, Span::new(byte, byte)).start,
        };
        for (needle, offset) in [
            ("[name", 0),
            ("name='y'", 6),
            ("other=", 0),
            ("'name'", 1),
            ("] y=", 0),
        ] {
            let pos = at(source.find(needle).unwrap() + offset);
            assert!(
                !server.hover_may_need_model(&pos),
                "display tag stayed eligible: {condition}/{needle}"
            );
            assert!(
                server.hover_at(&pos).is_none(),
                "display tag acquired hover: {condition}/{needle}"
            );
        }
        for (needle, offset, key, explanation) in [
            ("[name", 1, "name", "`resid`"),
            (
                "endogenous=",
                0,
                "endogenous",
                "declare an endogenous variable",
            ),
        ] {
            let byte = source.find(needle).unwrap() + offset;
            let hover = server
                .hover_at(&at(byte))
                .unwrap_or_else(|| panic!("missing written tag hover: {condition}/{needle}"));
            let HoverContents::Markup(markup) = hover.contents else {
                panic!("expected Markdown tag help");
            };
            assert!(
                markup
                    .value
                    .starts_with(&format!("**`{key}` equation tag**"))
            );
            assert!(markup.value.contains(explanation), "{}", markup.value);
        }
        let endogenous_value = source.find("endogenous='y'").unwrap() + 12;
        let pos = at(endogenous_value);
        assert!(server.syntax_hover_at(&pos).is_none());
        let hover = server.hover_at(&pos);
        if condition == 1 {
            let hover = hover.expect("an active endogenous tag names a bound variable");
            let ordinary = server
                .hover_at(&at(source.find("y=name").unwrap()))
                .expect("the ordinary variable has hover");
            assert_eq!(hover.contents, ordinary.contents);
            let index = LineIndex::new(&source);
            assert_eq!(
                hover.range,
                Some(span_range(
                    &index,
                    &source,
                    Span::new(endogenous_value, endogenous_value + 1)
                ))
            );
        } else {
            assert!(hover.is_none(), "an inactive tag has no model binding");
        }
        for needle in ["y=name", "name+log", "log(1)"] {
            assert!(
                server.hover_at(&at(source.find(needle).unwrap())).is_some(),
                "lost body hover: {condition}/{needle}"
            );
        }
    }
}

#[tokio::test]
async fn hover_resolves_each_file_spelling_once_and_rechecks_it_before_return() {
    // Nested providers used to open the same Windows path dozens of times.
    // Each alias may need a separate proof, including escaped URI characters.
    use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
    for name in ["model.mod", "é #1 %.mod", "sub folder/λ.mod"] {
        let uri = Url::from_file_path(std::env::temp_dir().join("dygnosis path checks").join(name))
            .unwrap();
        let source = "parameters beta; beta=.9; var y; model; y=beta*y(-1); end;";
        let (service, _socket) = new_service();
        let server = service.inner();
        server.upsert(uri.clone(), source.into(), 1);
        for needle in ["y=beta", "beta*y"] {
            let pos = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, source.find(needle).unwrap() as u32),
            };
            let expected = server.model_hover_at(&pos).unwrap();
            PATH_LOOKUPS.with(|count| count.set(0));
            let actual = server.model_hover_at(&pos).unwrap();
            assert_eq!(actual, expected);
            let lookups = PATH_LOOKUPS.with(std::cell::Cell::get);
            assert!(
                lookups <= 4,
                "{uri}, {needle} needed {lookups} independent lookups for one URI and its path"
            );
        }
    }
}

#[tokio::test]
async fn option_lists_read_help_without_expanding_choice_records() {
    // Listing a command's options used to decode the grammar, citations
    // and value domains of every sibling, even when none was selected.
    use crate::engine::catalog::syntax::{DETAIL_ROWS, records};
    let uri = Url::parse("untitled:syntax-options.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for (i, command) in ["estimation", "stoch_simul", "osr"].into_iter().enumerate() {
        let expected: Vec<_> = records()
            .iter()
            .filter(|row| row.kind == "option" && row.parent.as_deref() == Some(command))
            .map(|row| (row.name.as_str(), row.summary.as_str()))
            .collect();
        assert!(!expected.is_empty());
        for spelling in [command.to_owned(), command.to_ascii_uppercase()] {
            let text = format!("{spelling}();");
            server.upsert(
                uri.clone(),
                text,
                (i * 2 + 1 + usize::from(spelling != command)) as i32,
            );
            let pos = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, (spelling.len() + 1) as u32),
            };
            DETAIL_ROWS.set(0);
            let CompletionResponse::Array(items) = server.complete(&pos, None).unwrap() else {
                panic!("missing options of {spelling}");
            };
            let reads = DETAIL_ROWS.get();
            assert!(
                items
                    .iter()
                    .filter_map(|item| match &item.documentation {
                        Some(Documentation::String(help)) =>
                            Some((item.label.as_str(), help.as_str())),
                        _ => None,
                    })
                    .eq(expected.iter().copied()),
                "{spelling} returned {} items for {} options",
                items.len(),
                expected.len()
            );
            assert_eq!(reads, 0, "{spelling}");
        }
    }
}

#[tokio::test]
async fn parameter_hover_and_completion_do_not_load_every_option_value() {
    // Asking for a calibration on first open used to decode the entire
    // reference. Keep both written help and the current semantic value.
    use crate::engine::catalog::syntax::FULL_CATALOG_READS;
    let uri = Url::parse("untitled:syntax-heads.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for (i, name) in ["rstar1", "rho_z", "GainY"].into_iter().enumerate() {
        let value = 81 + i;
        let text =
            format!("var y; parameters {name}; {name}={value}; model; y={name}*exp(y(-1)); end;");
        let pos = |offset| TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(0, offset as u32),
        };
        server.upsert(uri.clone(), text.clone(), (i + 1) as i32);
        FULL_CATALOG_READS.set(0);
        for offset in [text.find(name).unwrap(), text.rfind(name).unwrap()] {
            let point = pos(offset + 1);
            let hover = server.hover_at(&point).unwrap();
            assert!(
                serde_json::to_string(&hover.contents)
                    .unwrap()
                    .contains(&value.to_string()),
                "{hover:?}"
            );
            let CompletionResponse::Array(items) = server.complete(&point, None).unwrap() else {
                panic!("expected completions at {offset} in {text}");
            };
            assert!(items.iter().any(|item| item.label == name), "{text}");
        }
        for (word, help) in [
            ("parameters", "declares parameters"),
            ("model", "equations of the model"),
            ("exp", "exponential"),
        ] {
            let point = pos(text.find(word).unwrap() + 1);
            let hover = server
                .hover_at(&point)
                .unwrap_or_else(|| panic!("{text} {word}"));
            let HoverContents::Markup(help_text) = hover.contents else {
                panic!("missing {word} markup in {text}");
            };
            assert!(
                help_text.value.to_ascii_lowercase().contains(help),
                "{word} in {text}: {}",
                help_text.value
            );
        }
        assert_eq!(FULL_CATALOG_READS.get(), 0, "{text}");
    }
}

#[tokio::test]
async fn ordinary_completion_and_hover_reuse_the_written_lexer_after_edits() {
    // Repeated lexical providers used to rescan the entire document on each
    // keystroke. Editing a same-length name must also replace those tokens.
    use crate::engine::language::expand::PREVIEW_BUILDS;
    use crate::engine::language::lexer::TOKENIZED_BYTES;
    for checked in [false, true] {
        let uri = Url::parse("untitled:lexical-check.mod").unwrap();
        let (service, _socket) = new_service();
        let server = service.inner();
        for (i, name) in ["alpha", "gamma", "alpha"].into_iter().enumerate() {
            let value = 21 + i;
            let text = format!(
                "{}var y; parameters {name}; {name}={value}; model; y={name}*y(-1); end;",
                "% λ🚀\r\n".repeat(400)
            );
            let pos = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(
                    400,
                    text.lines().last().unwrap().rfind(name).unwrap() as u32 + 2,
                ),
            };
            let bytes = text.len();
            server.upsert(uri.clone(), text, (i + 1) as i32);
            // A plain root's completed diagnostics already prove expansion.
            // Neither name completion nor hover needs written preview rows.
            if checked {
                server.wait_document_analysis(Some(&uri)).await;
            }
            PREVIEW_BUILDS.set(0);
            let expected = server.complete(&pos, None).unwrap();
            let hover = server.model_hover_at(&pos).unwrap();
            if checked {
                assert_eq!(PREVIEW_BUILDS.get(), 0, "{name}");
            }
            assert!(
                serde_json::to_string(&hover.contents)
                    .unwrap()
                    .contains(&value.to_string()),
                "{hover:?}"
            );
            TOKENIZED_BYTES.set(0);
            assert_eq!(server.complete(&pos, None).unwrap(), expected);
            assert_eq!(server.model_hover_at(&pos).unwrap(), hover);
            assert!(
                TOKENIZED_BYTES.get() < bytes,
                "{name} scanned {} bytes for {bytes} bytes of source",
                TOKENIZED_BYTES.get()
            );
        }
    }
}

#[tokio::test]
async fn macro_completion_reuses_only_the_matching_written_and_spliced_lexers() {
    // An include edit changes the effective text without changing the active
    // document. A stale lexical view can hide a name or return its old value.
    use crate::engine::language::lexer::TOKENIZED_BYTES;
    let folder = std::env::temp_dir().join(format!("lexer-test-{}", std::process::id()));
    let root = Url::from_file_path(folder.join("root.mod")).unwrap();
    let child = Url::from_file_path(folder.join("params.inc")).unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for (version, (name, value)) in [("alpha", 23), ("alpha", 24), ("gamma", 25), ("alpha", 23)]
        .into_iter()
        .enumerate()
    {
        let text = format!(
            "@#define N = 1\n@#include \"params.inc\"\n{}var y; model; y={name}*y(-1); end;",
            "% λ🚀\r\n".repeat(400)
        );
        let pos = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: root.clone() },
            position: Position::new(
                402,
                text.lines().last().unwrap().rfind(name).unwrap() as u32 + 2,
            ),
        };
        let bytes = text.len();
        server.upsert(
            child.clone(),
            format!("parameters {name}; {name}={value};\n"),
            version as i32 + 1,
        );
        if version != 1 {
            server.upsert(root.clone(), text, version as i32 + 1);
        }
        let expected = server.complete(&pos, None).unwrap();
        assert!(
            matches!(&expected, CompletionResponse::Array(items) if items.iter().any(|item|item.label==name)),
            "{version}"
        );
        let hover = server.model_hover_at(&pos).unwrap();
        assert!(
            serde_json::to_string(&hover.contents)
                .unwrap()
                .contains(&value.to_string()),
            "{version}: {hover:?}"
        );
        TOKENIZED_BYTES.set(0);
        assert_eq!(server.complete(&pos, None).unwrap(), expected);
        assert_eq!(server.model_hover_at(&pos).unwrap(), hover);
        assert!(
            TOKENIZED_BYTES.get() < bytes,
            "{name} scanned {} bytes for {bytes} bytes of source",
            TOKENIZED_BYTES.get()
        );
    }
}

#[cfg(feature = "mcp-reuse")]
#[tokio::test]
async fn existing_completion_labels_are_not_copied_to_check_written_candidates() {
    // The fallback is often empty. Long declared names should not be
    // allocated again just to deduplicate the written inventory.
    use crate::retained_memory::{Owner, Scope};
    let (service, _socket) = new_service();
    let server = service.inner();
    let uri = Url::parse("untitled:completion-labels.mod").unwrap();
    for n in [1, 17, 199] {
        let peak = |suffix: &str| {
            let names: Vec<_> = (0..n).map(|i| format!("v{i}{suffix}")).collect();
            let text = format!("var {} extra; model; extra=1; end;", names.join(" "));
            let cursor = text.find("extra=1").unwrap() as u32;
            server.store_document(uri.clone(), text, (n + suffix.len()) as i32);
            let inventory = server
                .lock_inner()
                .workspace
                .source_inventory(uri.as_str())
                .unwrap();
            let mut items = Vec::with_capacity(n);
            items.extend(names.iter().map(|name| CompletionItem {
                label: name.clone(),
                detail: Some("verified".into()),
                ..CompletionItem::default()
            }));
            let owner = Owner::new();
            {
                let _scope = Scope::enter(Arc::clone(&owner));
                append_written_candidates(&mut items, &inventory, cursor);
            }
            assert_eq!(items.len(), n + 1);
            assert!(
                items[..n]
                    .iter()
                    .all(|item| item.detail.as_deref() == Some("verified"))
            );
            assert_eq!(items[n].label, "extra");
            assert!(
                items.capacity() <= items.len() * 5 / 4,
                "fallback doubled the list"
            );
            owner.peak_bytes()
        };
        assert_eq!(peak(""), peak(&"q".repeat(48)), "{n} names");
    }
}

#[test]
fn completion_allocates_for_the_visible_declarations_in_display_order() {
    // Repeated growth used to leave space for another copy of most of
    // the response. Keep display order and insertion spelling intact.
    for n in [127, 713, 2051] {
        let names = (0..n).map(|i| format!("rho{i}")).collect::<Vec<_>>();
        let model = crate::parse(&format!("var y; varexo u; parameters {};", names.join(" ")));
        for language in ["expression", "top_level"] {
            let context = syntax_intel::Context {
                language,
                parent: None,
            };
            let items = default_completions(
                &model,
                &PresentationSettings::default(),
                true,
                true,
                &context,
            );
            let first = items
                .iter()
                .position(|item| {
                    item.label == "y" && item.kind == Some(CompletionItemKind::VARIABLE)
                })
                .unwrap();
            assert_eq!(items[first + 1].label, "u");
            for (index, name) in names.iter().enumerate() {
                let item = &items[first + 2 + index];
                assert_eq!(&item.label, name);
                assert_eq!(item.insert_text.as_deref(), Some(name.as_str()));
                assert_eq!(item.kind, Some(CompletionItemKind::CONSTANT));
            }
            assert_eq!(
                items
                    .iter()
                    .any(|item| item.kind == Some(CompletionItemKind::SNIPPET)),
                language == "top_level"
            );
            assert!(
                items.capacity() <= items.len() * 5 / 4,
                "{} slots for {} completions",
                items.capacity(),
                items.len()
            );
        }
    }
}

#[tokio::test]
async fn local_completion_does_not_double_a_full_declaration_list() {
    // Local names come after the declarations and used to double the
    // backing allocation of the whole completion response for a single row.
    let (service, _socket) = new_service();
    let server = service.inner();
    let uri = Url::parse("untitled:locals.mod").unwrap();
    for n in [127, 713, 2051] {
        let names = (0..n).map(|i| format!("rho{i}")).collect::<Vec<_>>();
        let text = format!(
            "var y; parameters {}; model; # scale = rho0; y = scale; end;",
            names.join(" ")
        );
        let pos = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(0, text.rfind("scale").unwrap() as u32 + 1),
        };
        server.upsert(uri.clone(), text, n);
        let CompletionResponse::Array(items) = server.complete(&pos, None).unwrap() else {
            panic!("expected local names");
        };
        assert_eq!(items.iter().filter(|item| item.label == "scale").count(), 1);
        assert!(
            items
                .iter()
                .any(|item| &item.label == names.last().unwrap())
        );
        assert!(
            items.capacity() <= items.len() * 5 / 4,
            "{} slots for {} completions",
            items.capacity(),
            items.len()
        );
    }
}

#[test]
fn shared_completion_matches_the_whole_item_without_a_cross_product() {
    // An included file can have several owners. Equal labels can describe
    // different symbols, edits or snippets. Keep only exact matches from
    // every owner, in the first owner's order, even with duplicate labels.
    for count in [1, 17, 233] {
        let group: Vec<_> = (0..count)
            .flat_map(|index| {
                [CompletionItemKind::VARIABLE, CompletionItemKind::SNIPPET]
                    .into_iter()
                    .map(move |kind| CompletionItem {
                        label: format!("x{index}"),
                        kind: Some(kind),
                        detail: Some(format!("description {index}")),
                        insert_text: Some(format!("name{index}")),
                        ..CompletionItem::default()
                    })
            })
            .collect();
        let others: Vec<_> = group
            .iter()
            .rev()
            .enumerate()
            .filter_map(|(i, item)| {
                let mut item = item.clone();
                match i % 5 {
                    1 => item.detail = Some("different declaration".into()),
                    2 => item.insert_text = None,
                    3 => return None,
                    _ => {}
                }
                Some(item)
            })
            .collect();
        let mut items = group.clone();
        items.extend_from_slice(&group);
        let expected: Vec<_> = items
            .iter()
            .filter(|item| others.contains(item))
            .cloned()
            .collect();
        COMPLETION_COMPARISONS.set(0);
        retain_shared_completions(&mut items, &others);
        assert_eq!(items, expected);
        assert!(
            COMPLETION_COMPARISONS.get() <= 4 * group.len(),
            "{} full comparisons for {} labels",
            COMPLETION_COMPARISONS.get(),
            count
        );
    }
}

#[tokio::test]
async fn completion_providers_share_a_checked_revision_for_each_root() {
    // Metadata and symbol providers used to read every candidate twice each.
    // The next request must still see same-size replacements and corrections.
    use crate::engine::workspace::INPUT_REVISION_CHECKS;
    let (service, _socket) = new_service();
    let server = service.inner();
    for uri in [
        Url::parse("untitled:completion-check.mod").unwrap(),
        Url::from_file_path(std::env::temp_dir().join("dygnosis completion λ.mod")).unwrap(),
    ] {
        for (i, name) in ["alpha", "gamma", "alpha"].into_iter().enumerate() {
            let text = format!("var y; parameters {name}; {name}=1; model; y={name}*y(-1); end;");
            let pos = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(0, text.rfind(name).unwrap() as u32 + 2),
            };
            server.upsert(uri.clone(), text, (i + 1) as i32);
            let first = server.complete(&pos, None);
            INPUT_REVISION_CHECKS.set(0);
            let again = server.complete(&pos, None);
            assert_eq!(first, again, "{uri} {name}");
            let Some(CompletionResponse::Array(items)) = again else {
                panic!("{uri} {name}")
            };
            assert!(items.iter().any(|item| item.label == name), "{uri} {name}");
            assert_eq!(INPUT_REVISION_CHECKS.get(), 1, "{uri} {name}");
        }
    }
}

#[tokio::test]
async fn navigation_checks_each_root_once_and_tracks_replaced_and_missing_declarations() {
    // Independent providers must agree on one capture. A same-size rewrite,
    // removal or recreation between requests must still change their targets.
    use crate::engine::workspace::INPUT_REVISION_CHECKS;
    let dir = std::env::temp_dir().join(format!("dygnosis navigation λ {}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let include = dir.join("p.inc");
    let uri = Url::from_file_path(dir.join("root.mod")).unwrap();
    let target = Url::from_file_path(&include).unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    let text = "@#include \"p.inc\"\nvar x; model; x=coef*x(-1); end;";
    let pos = TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position: Position::new(1, 17),
    };
    let reference = Range::new(Position::new(1, 16), Position::new(1, 20));
    let params = GotoDefinitionParams {
        text_document_position_params: pos.clone(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    std::fs::write(&include, "parameters coef; coef=.4;\n% λ\n").unwrap();
    server.upsert(uri.clone(), text.into(), 1);
    for line in [Some(0), Some(1), None, Some(0)] {
        match line {
            None => std::fs::remove_file(&include).unwrap(),
            Some(0) => std::fs::write(&include, "parameters coef; coef=.4;\n% λ\n").unwrap(),
            Some(_) => std::fs::write(&include, "% λ\nparameters coef; coef=.5;\n").unwrap(),
        }
        let declaration = line.map(|row| {
            Location::new(
                target.clone(),
                Range::new(Position::new(row, 11), Position::new(row, 15)),
            )
        });
        INPUT_REVISION_CHECKS.set(0);
        let definition = server.goto_definition(params.clone()).await.unwrap();
        assert_eq!(
            definition,
            declaration.clone().map(GotoDefinitionResponse::Scalar),
            "{line:?}"
        );
        assert_eq!(INPUT_REVISION_CHECKS.get(), 1, "definition {line:?}");
        INPUT_REVISION_CHECKS.set(0);
        assert_eq!(
            server.goto_declaration(params.clone()).await.unwrap(),
            definition
        );
        assert_eq!(INPUT_REVISION_CHECKS.get(), 1, "declaration {line:?}");
        for include_declaration in [true, false] {
            INPUT_REVISION_CHECKS.set(0);
            let references = server
                .references(ReferenceParams {
                    text_document_position: pos.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: ReferenceContext {
                        include_declaration,
                    },
                })
                .await
                .unwrap()
                .unwrap_or_default();
            assert_eq!(INPUT_REVISION_CHECKS.get(), 1, "references {line:?}");
            if let Some(location) = &declaration {
                assert_eq!(references.contains(location), include_declaration);
                assert!(
                    references
                        .iter()
                        .any(|site| site.uri == uri && site.range == reference)
                );
            } else {
                assert!(references.iter().all(|site| site.uri != target));
            }
        }
        INPUT_REVISION_CHECKS.set(0);
        let marks = server
            .document_highlight(DocumentHighlightParams {
                text_document_position_params: pos.clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap_or_default();
        if line.is_some() {
            assert!(marks.iter().any(|mark| mark.range == reference));
        }
        assert_eq!(INPUT_REVISION_CHECKS.get(), 1, "highlights {line:?}");
    }
    std::fs::remove_file(include).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[tokio::test]
async fn hover_providers_share_one_current_root_input_proof() {
    // Guards source, local and typed hover providers independently rereading
    // the same exact disk and missing-candidate inputs in one locked request.
    use crate::engine::workspace::{INPUT_FILE_READS, INPUT_REVISION_CHECKS};
    let uri = Url::parse("untitled:shared-hover-proof.mod").unwrap();
    let source = "var y; parameters p; p=.9; model; y=p*y(-1); end;";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), source.into(), 1);
    let pos = TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri },
        position: Position::new(0, source.find("y=p").unwrap() as u32),
    };
    server.hover_at(&pos).expect("warm the binding view");
    INPUT_REVISION_CHECKS.with(|checks| checks.set(0));
    INPUT_FILE_READS.with(|reads| reads.set(0));
    let before = Backend::model_hover_from_inputs(&mut server.lock_inner(), &pos)
        .expect("unshared provider chain");
    let before_checks = INPUT_REVISION_CHECKS.with(std::cell::Cell::get);
    let before_reads = INPUT_FILE_READS.with(std::cell::Cell::get);
    INPUT_REVISION_CHECKS.with(|checks| checks.set(0));
    INPUT_FILE_READS.with(|reads| reads.set(0));
    let hover = server.hover_at(&pos).expect("current endogenous hover");
    assert!(
        serde_json::to_string(&hover)
            .unwrap()
            .contains("Endogenous")
    );
    assert_eq!(
        INPUT_REVISION_CHECKS.with(std::cell::Cell::get),
        1,
        "hover providers repeated input validation"
    );
    let after_reads = INPUT_FILE_READS.with(std::cell::Cell::get);
    assert_eq!(hover, before);
    assert!(before_checks > 1);
    assert!(
        after_reads < before_reads,
        "shared proof repeated every source observation"
    );
    println!(
        "hover_input_proofs: captures={before_checks}->1 candidate_observations={before_reads}->{after_reads}; final exact-byte check retained"
    );
}

#[tokio::test]
async fn equation_label_does_not_wait_for_pending_model_analysis() {
    // Written tag help and negative answers must finish before a cold model check.
    let uri = Url::parse("untitled:pending-label.mod").unwrap();
    let source = "var y(long_name='y'); model; [name='y',custom='y'] y=0; end; // y\n/* y */\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    open_source(server, &uri, source.into(), 1).await;
    let output = server.output_gate.lock().await;
    for (byte, has_hover) in [
        (source.find("'y'").unwrap() + 1, false),
        (source.find("name='y',").unwrap(), true),
        (source.find("name='y',").unwrap() + 6, false),
        (source.find("custom='y'").unwrap() + 8, false),
        (source.find("// y").unwrap() + 3, false),
        (source.find("/* y").unwrap() + 3, false),
        (source.find("=0").unwrap() + 1, false),
    ] {
        let index = LineIndex::new(source);
        let hover = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            server.hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: span_range(&index, source, Span::new(byte, byte)).start,
                },
                work_done_progress_params: Default::default(),
            }),
        )
        .await
        .expect("equation label waited for unrelated model facts")
        .unwrap();
        assert_eq!(hover.is_some(), has_hover);
        assert!(server.lock_inner().semantic_views.is_empty());
    }
    drop(output);
    server.wait_document_analysis(Some(&uri)).await;
}

#[tokio::test]
async fn non_name_hover_reuses_written_tokens_without_semantic_work() {
    // Guards warm negative requests rebuilding executed models or bindings.
    let uri = Url::parse("untitled:negative-hover.mod").unwrap();
    let source = "var y(long_name='y'); model; [name='y'] y=0; end; // y\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.store_document(uri.clone(), source.into(), 1);
    let inventory = server
        .lock_inner()
        .workspace
        .source_inventory(uri.as_str())
        .unwrap();
    PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
    for (byte, has_hover) in [
        (source.find("'y'").unwrap() + 1, false),
        (source.find("[name='y']").unwrap() + 1, true),
        (source.find("[name='y']").unwrap() + 7, false),
        (source.find("// y").unwrap() + 3, false),
    ] {
        assert_eq!(
            server
                .hover_at(&TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(0, byte as u32),
                })
                .is_some(),
            has_hover
        );
    }
    assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
    let inner = server.lock_inner();
    assert!(inner.semantic_views.is_empty());
    assert!(
        !inner
            .workspace
            .has_joined_source_at(&normalize_uri(uri.as_str())),
        "negative hover expanded the model"
    );
    assert!(Arc::ptr_eq(
        &inventory,
        &inner.workspace.source_inventory(uri.as_str()).unwrap()
    ));
}

#[tokio::test]
async fn hover_eligibility_keeps_quoted_names_semantic_tags_and_macros() {
    // Guards a literal-string shortcut hiding parser-owned names or macro help.
    let uri = Url::parse("untitled:eligible-hover.mod").unwrap();
    let source = "@#define FLAG=1\nexternal_function(name='ext',nargs=1);\nvar y; model; [endogenous='y',mcp='y>0'] y=ext(y(-1)); end;\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), source.into(), 1);
    for (needle, offset, expected) in [
        ("'ext'", 1, Some("External function")),
        ("endogenous='y'", 12, None),
        ("mcp='y>0'", 5, None),
        ("y=ext", 0, Some("Endogenous")),
        ("@#define", 3, Some("define")),
    ] {
        let byte = source.find(needle).unwrap() + offset;
        let index = LineIndex::new(source);
        let pos = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: span_range(&index, source, Span::new(byte, byte)).start,
        };
        assert!(server.hover_may_need_model(&pos), "lost eligible {needle}");
        if let Some(expected) = expected {
            let hover = server
                .hover_at(&pos)
                .unwrap_or_else(|| panic!("lost {needle} hover"));
            assert!(serde_json::to_string(&hover).unwrap().contains(expected));
        }
    }
}

#[tokio::test]
async fn hover_eligibility_preserves_dormant_source_and_uncertain_strings() {
    // Guards dropping source receipts/declarations or guessing a literal role in recovery
    // and interpolated strings. These positions keep their existing provider.
    let uri = Url::parse("untitled:uncertain-hover.mod").unwrap();
    for (source, needle, offset, expected) in [
        (
            "var y;\n@#if 0\nmodel; [name='y'] y=0; end;\n@#endif\nmodel; y=1; end;",
            "y=0",
            0,
            Some("**Written endogenous variable**"),
        ),
        (
            "@#define K=1\nvar y; model; [name='y_@{K}'] y=0; end;",
            "'y_",
            1,
            None,
        ),
        ("var y; model; [name='y", "'y", 1, None),
        ("external_function(name='ext", "'ext", 1, None),
        ("var y; disp('y'); model; y=0; end;", "'y'", 1, None),
    ] {
        let (service, _socket) = new_service();
        let server = service.inner();
        server.upsert(uri.clone(), source.into(), 1);
        let byte = source.find(needle).unwrap() + offset;
        let index = LineIndex::new(source);
        let pos = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: span_range(&index, source, Span::new(byte, byte)).start,
        };
        assert!(
            server.hover_may_need_model(&pos),
            "lost source/uncertain site {source}"
        );
        if let Some(expected) = expected {
            let hover = server.hover_at(&pos).expect("dormant source receipt");
            assert!(serde_json::to_string(&hover).unwrap().contains(expected));
        }
    }
}

#[tokio::test]
async fn literal_command_hover_does_not_build_effective_semantics() {
    // Guards a catalog hover starting include expansion and symbol analysis
    // while the current edited model has no effective analysis yet.
    let uri = Url::parse("untitled:cheap-command.mod").unwrap();
    let source = "var y;\nmodel; y=0; end;\nsteady;\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    {
        let mut inner = server.lock_inner();
        inner.workspace.update_document(uri.as_str(), source);
        inner.docs.insert(
            uri.clone(),
            OpenDoc {
                overlay_key: normalize_uri(uri.as_str()),
                text: source.into(),
                version: 1,
            },
        );
    }
    let hover = server
        .hover_at(&TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(2, 2),
        })
        .unwrap();
    assert!(serde_json::to_string(&hover).unwrap().contains("Newton"));
    let inner = server.lock_inner();
    assert!(
        inner.semantic_views.is_empty(),
        "command help constructed semantic bindings"
    );
}

// Completion includes the position just after a name, even a bare @# at
// EOF. A macro prefix can overlap the directive starting at the same byte.
#[test]
fn directive_lookup_stays_local_to_the_cursor_line() {
    use crate::engine::language::macro_expand::scan_macro_tokens;
    for nl in ["\n", "\r\n"] {
        for count in [0, 1, 512] {
            let before = format!("@#?define X=1{nl}y=@{{X}};{nl}").repeat(count);
            for name in ["", "de", "define", "else"] {
                let start = before.len() + 4;
                let text = format!("{before}  @#{name}");
                let tokens = scan_macro_tokens(&text);
                for byte in start - 2..=text.len() {
                    DIRECTIVE_CANDIDATES.set(0);
                    let range = macro_directive_name_with_tokens(&text, byte as u32, &tokens);
                    assert_eq!(
                        range,
                        (byte >= start).then(|| Span::new(start, text.len())),
                        "{name} {byte}"
                    );
                    assert!(
                        DIRECTIVE_CANDIDATES.get() <= 1,
                        "scanned earlier directives for {name} at {byte}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn written_options_and_macro_directives_return_help_before_model_checks() {
    // Guards cheap help falling through to model checks and written native or
    // comment text acquiring Dynare syntax help through the early path.
    let uri = Url::parse("untitled:cheap-options.mod").unwrap();
    let source = "@#define FLAG=1\nvar y; model; y=0; end;\nstoch_simul(order=1);\nsteady(solve_algo=1);\nverbatim;\nsteady;\nend;\n// steady;\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    open_source(server, &uri, source.into(), 1).await;
    for (line, character, expected) in [
        (0, 3, "define"),
        (2, 14, "Order of Taylor approximation"),
        (3, 9, "steady` option"),
    ] {
        let hover = server
            .syntax_hover_at(&TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, character),
            })
            .unwrap_or_else(|| panic!("written {expected} help needs no effective model"));
        assert!(serde_json::to_string(&hover).unwrap().contains(expected));
    }
    for line in [5, 7] {
        assert!(
            server
                .syntax_hover_at(&TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, if line == 5 { 1 } else { 4 }),
                })
                .is_none()
        );
    }
    assert!(server.lock_inner().semantic_views.is_empty());
    server.wait_document_analysis(Some(&uri)).await;
}

#[tokio::test]
async fn input_commits_before_checks_and_first_semantic_request_uses_the_worker_result() {
    // Guards an input handler parsing under the request lock and a semantic
    // request starting a second analysis instead of joining the current job.
    let uri = Url::parse("untitled:deferred-input.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "dynare".into(),
                version: 1,
                text: "var y; parameters p; p=1; model; #local=p; y=local; end;\nsteady;".into(),
            },
        })
        .await;
    assert_eq!(
        PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get),
        0,
        "input commits must not parse or diagnose the model"
    );
    assert!(server.lock_inner().document_analysis.has_pending(&uri));
    let result = server
        .execute_command(ExecuteCommandParams {
            command: "dynare/modelInfo".into(),
            arguments: vec![json!({"root_uri":uri})],
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["complete"], true, "{result}");
    assert_eq!(result["n_equations"], 1);
    assert_eq!(
        PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get),
        0,
        "semantic request reparsed the completed worker snapshot"
    );
}

#[tokio::test]
async fn obsolete_document_check_cannot_replace_edited_model_facts() {
    // Guards an old background snapshot publishing model facts or diagnostics
    // after a newer input has committed while its output was blocked.
    let uri = Url::parse("untitled:deferred-stale.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "dynare".into(),
                version: 1,
                text: "var before; model; before=0; end;".into(),
            },
        })
        .await;
    let output = server.output_gate.lock().await;
    while server.lock_inner().document_analysis.cancellation.is_none() {
        tokio::task::yield_now().await;
    }
    server.store_document(uri.clone(), "var after; model; after=1; end;".into(), 2);
    server.lock_inner().queue_document_analysis(&uri);
    drop(output);
    server.wait_document_analysis(Some(&uri)).await;
    let result = server.model_info_command(&[json!({"root_uri":uri})]);
    assert_eq!(result["complete"], true, "{result}");
    assert_eq!(result["document_version"], 2);
    assert_eq!(result["endogenous"], json!(["after"]));
}

#[tokio::test]
async fn unrelated_input_preserves_inflight_work_and_valid_semantic_requests() {
    // Guards an independent model request waiting for another root's check,
    // and an edit cancelling a compatible job for that other root.
    let a = Url::parse("untitled:a-pending.mod").unwrap();
    let b = Url::parse("untitled:b-valid.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(a.clone(), "var a; model; a=0; end;".into(), 1);
    server.upsert(b.clone(), "var b; model; b=0; end;".into(), 1);
    server.store_document(a.clone(), "var a; model; a=1; end;".into(), 2);
    server.lock_inner().queue_document_analysis(&a);
    let output = server.output_gate.lock().await;
    server.kick_document_analysis();
    let cancellation = loop {
        if let Some(flag) = server.lock_inner().document_analysis.cancellation.clone() {
            break flag;
        }
        tokio::task::yield_now().await;
    };
    let hover = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        server.hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: b.clone() },
                position: Position::new(0, 4),
            },
            work_done_progress_params: Default::default(),
        }),
    )
    .await
    .expect("valid B hover waited for A's blocked check")
    .unwrap();
    assert!(hover.is_some());
    server.store_document(b.clone(), "var b; model; b=2; end;".into(), 2);
    server.lock_inner().queue_document_analysis(&b);
    assert!(
        !cancellation.load(std::sync::atomic::Ordering::Relaxed),
        "B cancelled A's compatible job"
    );
    drop(output);
    server.wait_document_analysis(None).await;
    assert_eq!(
        server.model_info_command(&[json!({"root_uri":a})])["document_version"],
        2
    );
    assert_eq!(
        server.model_info_command(&[json!({"root_uri":b})])["document_version"],
        2
    );
}

#[tokio::test]
async fn unrelated_merge_does_not_publish_a_pending_documents_empty_report() {
    // Guards another workspace check publishing a temporary empty report at
    // the edited version before that document's own check has completed.
    let a = Url::parse("untitled:pending-publication.mod").unwrap();
    let b = Url::parse("untitled:unrelated-publication.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    let source = "var y; model; y=missing; end;";
    server.upsert(a.clone(), source.into(), 1);
    server.upsert(b.clone(), "var x; model; x=0; end;".into(), 1);
    let checked = server.lock_inner().published[&a].diagnostics();
    assert!(!checked.is_empty());
    server.store_document(a.clone(), format!("{source}\n// edit"), 2);
    server.lock_inner().queue_document_analysis(&a);
    {
        let mut inner = server.lock_inner();
        let publications = inner.merge_diagnostics(Some(&b));
        assert!(publications.iter().all(|(uri, _, _)| uri != &a));
        assert_eq!(inner.published[&a].diagnostics(), checked);
        assert_eq!(inner.published[&a].version, Some(1));
    }
    server.wait_document_analysis(Some(&a)).await;
    let inner = server.lock_inner();
    assert_eq!(inner.published[&a].version, Some(2));
    let current = inner.published[&a].diagnostics();
    drop(inner);
    assert!(!current.is_empty());
    assert_eq!(server.pull_items(&a), current);
}

#[tokio::test]
async fn newly_discovered_include_edit_rejects_the_completed_old_snapshot() {
    // Guards dependency edits omitted by the prior root's dependency set:
    // the completed snapshot must validate the dependencies it actually read.
    let folder =
        std::env::temp_dir().join(format!("dygnosis-new-dependency-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let root = Url::from_file_path(folder.join("root.mod")).unwrap();
    let helper = Url::from_file_path(folder.join("body.inc")).unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(helper.clone(), "y=1;".into(), 1);
    server.upsert(root.clone(), "var y; model; y=0; end;".into(), 1);
    server.store_document(
        root.clone(),
        "var y; model;\n@#include \"body.inc\"\nend;".into(),
        2,
    );
    server.lock_inner().queue_document_analysis(&root);
    let output = server.output_gate.lock().await;
    server.kick_document_analysis();
    while server
        .lock_inner()
        .document_analysis
        .completed_snapshot
        .as_ref()
        != Some(&root)
    {
        tokio::task::yield_now().await;
    }
    server.store_document(helper.clone(), "y=2;".into(), 2);
    server.lock_inner().queue_document_analysis(&helper);
    drop(output);
    server.wait_document_analysis(Some(&root)).await;
    let result = server.model_info_command(&[json!({"root_uri":root})]);
    assert_eq!(result["complete"], true, "{result}");
    assert_eq!(result["equations"][0]["text"], "y = 2");
    std::fs::remove_dir(&folder).unwrap();
}

#[tokio::test]
async fn saving_unchanged_inputs_reuses_the_guarded_diagnostic_report() {
    // Guards checking the same model again when Save follows completed checks
    // and all source, include, lookup and configuration guards still match.
    let root = Url::parse("untitled:unchanged-save.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(root.clone(), "var y; model; y=0; end;".into(), 1);
    let before = Arc::clone(&server.lock_inner().reports[&root]);
    server
        .did_save(DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: root.clone() },
            text: None,
        })
        .await;
    server.wait_document_analysis(Some(&root)).await;
    assert!(
        Arc::ptr_eq(&before, &server.lock_inner().reports[&root]),
        "Save discarded a report whose exact inputs were still valid"
    );
}

#[test]
fn source_limit_explains_partial_results_once_and_clears_after_recovery() {
    // Guards silent empty source results, repeated notices from adjacent
    // providers, and reporting code that starts an unnecessary source parse.
    let uri = Url::parse("file:///C:/dygnosis-source-intelligence/limited.mod").unwrap();
    let mut inner = Inner::default();
    inner
        .workspace
        .set_root_macro_work_limit(uri.as_str(), crate::MacroWorkLimit::new(1).unwrap());
    inner
        .workspace
        .update_document(uri.as_str(), "var y;\nmodel;\ny=0;\nend;\n");
    assert!(inner.source_inspection_notice(&uri).is_none());
    assert!(
        inner
            .workspace
            .cached_source_inventory(uri.as_str())
            .is_none()
    );
    inner.workspace.source_inventory(uri.as_str()).unwrap();
    let message = inner.source_inspection_notice(&uri).unwrap();
    assert!(message.contains("limited.mod"));
    assert!(message.contains("work allowance"));
    assert!(message.contains("Available Outline entries and folds are retained"));
    assert!(inner.source_inspection_notice(&uri).is_none());
    inner
        .workspace
        .set_root_macro_work_limit(uri.as_str(), Default::default());
    inner.workspace.source_inventory(uri.as_str()).unwrap();
    assert!(inner.source_inspection_notice(&uri).is_none());
    assert!(!inner.source_inspection_notices.contains_key(&uri));
    inner
        .workspace
        .set_root_macro_work_limit(uri.as_str(), crate::MacroWorkLimit::new(1).unwrap());
    inner.workspace.source_inventory(uri.as_str()).unwrap();
    assert!(inner.source_inspection_notice(&uri).is_some());
}

#[tokio::test]
async fn written_intelligence_shares_inventory_without_accepting_dormant_model_facts() {
    // Guards a parse per source feature and dormant declarations/equations
    // acquiring semantic labels or changing the effective equation count.
    let uri = Url::parse("file:///C:/dygnosis-source-intelligence/model.mod").unwrap();
    let source = "@#define FLAG=0\r\nvar live;\r\n@#if FLAG\r\nvar dormant;\r\nmodel;\r\n[name='sleeping'] dormant=1;\r\nend;\r\n@#else\r\nmodel; live=1; end;\r\n@#endif\r\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), source.into(), 1);
    let before = server.model_info_command(&[json!({"root_uri":uri})]);
    assert_eq!(before["n_equations"], 1);
    let inventory = server
        .lock_inner()
        .workspace
        .source_inventory(uri.as_str())
        .unwrap();
    PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
    assert!(server.folding_ranges(&uri).is_some());
    let rows = server.doc_symbols(&uri, true).unwrap();
    fn find<'a>(rows: &'a [DocumentSymbol], name: &str) -> Option<&'a DocumentSymbol> {
        rows.iter().find_map(|row| {
            if row.name == name {
                Some(row)
            } else {
                row.children
                    .as_deref()
                    .and_then(|children| find(children, name))
            }
        })
    }
    let candidate = find(&rows, "dormant").unwrap();
    assert!(
        !candidate
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("static"))
    );
    let equation = find(&rows, "sleeping").unwrap();
    assert!(equation.detail.is_none());
    assert_eq!(
        find(&rows, "@#if FLAG").unwrap().detail.as_deref(),
        Some("inactive")
    );
    assert_eq!(find(&rows, "FLAG").unwrap().detail, None);
    // The temporary view must filter document symbols and preserve workspace search.
    server
        .outline_activity_changed(OutlineFilters {
            filters: vec![OutlineFilter {
                root_uri: uri.clone(),
                activity: OutlineActivity::Active,
            }],
        })
        .await;
    let active = server.doc_symbols(&uri, true).unwrap();
    assert!(find(&active, "live").is_some());
    assert!(find(&active, "dormant").is_none());
    assert!(
        server
            .workspace_symbols("dormant")
            .iter()
            .any(|symbol| symbol.name == "dormant")
    );
    server
        .outline_activity_changed(OutlineFilters { filters: vec![] })
        .await;
    assert!(find(&server.doc_symbols(&uri, true).unwrap(), "dormant").is_some());
    let byte = source.find("dormant=1").unwrap() as u32 + 8;
    let context = server
        .lock_inner()
        .syntax_context(&uri, source, byte, false)
        .unwrap();
    assert_eq!(context.language, "model_expression");
    assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
    assert!(Arc::ptr_eq(
        &inventory,
        &server
            .lock_inner()
            .workspace
            .source_inventory(uri.as_str())
            .unwrap()
    ));
    let after = server.model_info_command(&[json!({"root_uri":uri})]);
    assert_eq!(after["n_equations"], 1);
}

#[tokio::test]
async fn model_info_after_edits_reuses_the_checked_parse_and_keeps_current_origins() {
    // Guards a second core parse while preparing the first model-information
    // response after an edit, and stale semantic facts, include locations or
    // document versions.
    let root = Url::parse("file:///C:/dygnosis-edit-analysis/root.mod").unwrap();
    let child = Url::parse("file:///C:/dygnosis-edit-analysis/rows.inc").unwrap();
    let root_text = "var y z1 z2;\r\nparameters p;\r\np=1;\r\nmodel;\r\n#local=p;\r\n@#include \"rows.inc\"\r\nend;\r\n";
    let child_text = "/* 😀 */ [name='first'] y=local;\r\n@#for k in 1:2\r\n[name='copy'] z@{k}=y(-1)+@{k};\r\n@#endfor\r\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    open_source(server, &child, child_text.into(), 1).await;
    open_source(server, &root, root_text.into(), 1).await;
    let arguments = [json!({"root_uri":root,"document_uri":child})];
    let mut previous_revision = None;

    for phase in 0..4 {
        if phase == 1 {
            change_source(server, &root, format!("// root shift\r\n{root_text}"), 2).await;
        } else if phase == 2 {
            change_source(
                server,
                &child,
                format!("// include shift\r\n{child_text}"),
                2,
            )
            .await;
        } else if phase == 3 {
            let changed_root = root_text.replace("#local=p;", "#local=p+1;");
            change_source(server, &root, format!("// root shift\r\n{changed_root}"), 3).await;
        }
        server.wait_document_analysis(Some(&root)).await;
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        let result = server.model_info_command(&arguments);
        let parse_builds = PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get);

        assert_eq!(result["complete"], true, "{result}");
        assert_eq!(result["n_equations"], 3);
        assert_eq!(result["document_version"], if phase >= 2 { 2 } else { 1 });
        assert_eq!(
            result["model_locals"]["definitions"][0]["expression"],
            if phase == 3 { "p+1" } else { "p" }
        );
        assert_eq!(
            result["model_locals"]["definitions"][0]["origin"]["uri"],
            root.as_str()
        );
        let equations = result["equations"].as_array().unwrap();
        let facts: Vec<_> = equations
            .iter()
            .map(|row| {
                (
                    row["name"].as_str().unwrap(),
                    row["number"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(facts, [("first", 1), ("copy", 2), ("copy", 3)]);
        assert_eq!(equations[0]["location"]["uri"], child.as_str());
        assert_eq!(
            equations[0]["location"]["range"]["start"],
            json!({"line":usize::from(phase >= 2),"character":9})
        );
        assert_eq!(equations[1]["location"], equations[2]["location"]);
        assert_eq!(
            equations[1]["location"]["range"]["start"]["line"],
            if phase >= 2 { 3 } else { 2 }
        );
        if let Some(previous_revision) = previous_revision {
            assert_ne!(result["revision"], previous_revision);
        }
        previous_revision = Some(result["revision"].clone());
        assert_eq!(
            parse_builds, 0,
            "first model-information request must reuse the checked core parse (phase {phase})"
        );

        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        assert_eq!(server.model_info_command(&arguments), result);
        assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
    }
}

fn highlight_at(uri: &Url, source: &str, byte: usize) -> DocumentHighlightParams {
    let index = LineIndex::new(source);
    DocumentHighlightParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: span_range(&index, source, Span::new(byte, byte)).start,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

#[tokio::test]
async fn presentation_requests_join_the_pending_document_check() {
    // Guards refresh-capable clients calculating the edited model on the
    // request thread while the document worker already owns that calculation.
    for provider in ["hints", "tokens", "range", "highlights"] {
        let uri = Url::parse("untitled:pending-presentation.mod").unwrap();
        let (service, _socket) = new_service();
        let server = service.inner();
        {
            let mut inner = server.lock_inner();
            inner.hint_refresh = true;
            inner.token_refresh = true;
        }
        let source = "parameters p; p=1+2; var y; model; y=p; end;";
        open_source(server, &uri, source.into(), 1).await;
        let output = server.output_gate.lock().await;
        // Isolate model construction from the separate written-inventory parse.
        server
            .lock_inner()
            .workspace
            .source_inventory(uri.as_str())
            .unwrap();
        PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
        let request = async {
            let document = TextDocumentIdentifier { uri: uri.clone() };
            let range = Range::new(Position::new(0, 0), Position::new(1, 0));
            match provider {
                "hints" => serde_json::to_value(
                    server
                        .inlay_hint(InlayHintParams {
                            text_document: document,
                            range,
                            work_done_progress_params: Default::default(),
                        })
                        .await
                        .unwrap(),
                )
                .unwrap(),
                "tokens" => serde_json::to_value(
                    server
                        .semantic_tokens_full(SemanticTokensParams {
                            text_document: document,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap(),
                )
                .unwrap(),
                "range" => serde_json::to_value(
                    server
                        .semantic_tokens_range(SemanticTokensRangeParams {
                            text_document: document,
                            range,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap(),
                )
                .unwrap(),
                _ => serde_json::to_value(
                    server
                        .document_highlight(highlight_at(&uri, source, source.find("y=p").unwrap()))
                        .await
                        .unwrap(),
                )
                .unwrap(),
            }
        };
        tokio::pin!(request);
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(25), request.as_mut()).await;
        assert!(
            early.is_err(),
            "{provider} bypassed its pending worker: {early:?}"
        );
        assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
        drop(output);
        let result = request.await;
        if provider == "hints" {
            assert_eq!(result[0]["label"], "= 3");
        } else if provider == "highlights" {
            assert!(result.as_array().unwrap().len() >= 2);
        } else {
            assert!(
                !result["data"].as_array().unwrap().is_empty(),
                "{provider} lost its colors"
            );
        }
        assert_eq!(
            PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get),
            0,
            "{provider} reparsed the adopted worker result"
        );
    }
}

#[test]
fn name_views_borrow_the_retained_effective_model() {
    // Guards completion, colors and highlights making a full Model copy on
    // each read instead of borrowing the model already held by Workspace.
    let uri = Url::parse("untitled:shared-name-views.mod").unwrap();
    let mut inner = Inner::default();
    inner
        .workspace
        .update_document(uri.as_str(), "var y; model; y=0; end;");
    let retained = inner
        .workspace
        .effective_model_snapshot(uri.as_str())
        .unwrap();
    let first = inner.name_views(&uri).unwrap();
    let second = inner.name_views(&uri).unwrap();
    let report = inner
        .workspace
        .expand_report_snapshot(uri.as_str())
        .unwrap();
    assert_eq!(
        first[0].0.source.as_ptr(),
        retained.source.as_ptr(),
        "name view copied the model"
    );
    assert_eq!(second[0].0.source.as_ptr(), retained.source.as_ptr());
    assert!(
        Arc::ptr_eq(&first[0].1, &report),
        "name view copied the written map"
    );
    inner
        .workspace
        .update_document(uri.as_str(), "var z; model; z=0; end;");
    let edited = inner.name_views(&uri).unwrap();
    assert_eq!(first[0].0.name(first[0].0.endogenous[0].name), "y");
    assert_eq!(edited[0].0.name(edited[0].0.endogenous[0].name), "z");
    assert!(!Arc::ptr_eq(&first[0].0, &edited[0].0));
    assert!(!Arc::ptr_eq(&first[0].1, &edited[0].1));
}

#[tokio::test]
async fn quick_fixes_outside_the_requested_range_do_not_validate_roots() {
    // Guards a routine lightbulb request checking disk inputs for fixes that
    // cannot be returned at the requested position.
    let uri = Url::parse("untitled:unrelated-fix.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), "var y;\nmodel;\ny=0;\n".into(), 1);
    assert!(
        server.lock_inner().published[&uri]
            .routes
            .iter()
            .any(|row| row.diagnostic.fix.is_some())
    );
    crate::engine::workspace::INPUT_REVISION_CHECKS.with(|checks| checks.set(0));
    let actions = server.quick_fixes(&CodeActionParams {
        text_document: TextDocumentIdentifier { uri },
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        context: CodeActionContext {
            diagnostics: Vec::new(),
            only: None,
            trigger_kind: Some(CodeActionTriggerKind::AUTOMATIC),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    assert!(actions.is_none());
    assert_eq!(
        crate::engine::workspace::INPUT_REVISION_CHECKS.with(std::cell::Cell::get),
        0,
        "an out-of-range fix checked root inputs"
    );
}

#[tokio::test]
async fn repeated_hint_ranges_reuse_the_same_calculation() {
    // Guards idle/range requests repeating assignment evaluation and hint
    // grouping for the same current model instead of reusing their result.
    let uri = Url::parse("untitled:idle-parameter-hints.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(
        uri.clone(),
        "parameters p; p=1+2; var y; model; y=p; end;".into(),
        1,
    );
    let params = InlayHintParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: Range::new(Position::new(0, 0), Position::new(1, 0)),
        work_done_progress_params: Default::default(),
    };
    let before = server.value_hints(&params);
    assert!(!before.is_empty());
    VALUE_HINT_SOURCE_INDEXES.with(|indexes| indexes.set(0));
    let repeated = server.value_hints(&params);
    assert_eq!(
        serde_json::to_value(&repeated).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    assert_eq!(
        VALUE_HINT_SOURCE_INDEXES.with(std::cell::Cell::get),
        0,
        "unchanged hints repeated source projection"
    );
    server.upsert(
        uri,
        "parameters p; p=1+3; var y; model; y=p; end;".into(),
        2,
    );
    let edited = server.value_hints(&params);
    assert_eq!(
        serde_json::to_value(&edited[0].label).unwrap(),
        json!("= 4")
    );
    server
        .did_close(DidCloseTextDocumentParams {
            text_document: params.text_document,
        })
        .await;
    assert!(
        server.lock_inner().parameter_hints.is_empty(),
        "closed hint result retained"
    );
    assert!(
        server.written_sources.lock().unwrap().is_empty(),
        "closed source retained"
    );
}

#[tokio::test]
async fn include_keyword_and_computed_arguments_remain_model_eligible() {
    // Guards rejecting the whole directive when only its literal path has no
    // hover or binding answer. Computed arguments need their macro provider.
    let uri = Url::parse("untitled:include-eligibility.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    let source = "@#include \"a.inc\"\n";
    server.store_document(uri.clone(), source.into(), 1);
    let keyword = highlight_at(&uri, source, source.find("include").unwrap() + 1)
        .text_document_position_params;
    let hover = server
        .written_hover_at(&keyword)
        .flatten()
        .expect("include syntax help");
    assert!(serde_json::to_string(&hover).unwrap().contains("include"));
    for source in ["@#include target\n", "@#include \"@{target}.inc\"\n"] {
        server.store_document(uri.clone(), source.into(), 2);
        let target = highlight_at(&uri, source, source.find("target").unwrap() + 1)
            .text_document_position_params;
        assert!(
            server.written_binding_may_exist(&target),
            "computed include was rejected"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn written_hover_does_not_wait_for_the_mutable_model_lock() {
    // Guards source-only requests being serialized behind unrelated model
    // projection. No model facts can contribute to the include-path answer.
    let uri = Url::parse("untitled:independent-written-requests.mod").unwrap();
    let source = "@#include \"expectations/pac_pce-expression.inc\"\nvar y; model; y=0; end;";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.store_document(uri.clone(), source.into(), 1);
    let reader = server.clone();
    let position = highlight_at(&uri, source, source.find("pac_pce-expression").unwrap() + 2)
        .text_document_position_params;
    let holder = server.clone();
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    let held = tokio::task::spawn_blocking(move || {
        let _guard = holder.lock_inner();
        locked.send(()).unwrap();
        released.recv().unwrap();
    });
    ready.await.unwrap();
    let mut request = tokio::spawn(async move {
        reader
            .hover(HoverParams {
                text_document_position_params: position,
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
    });
    let completed = tokio::time::timeout(std::time::Duration::from_millis(250), &mut request).await;
    release.send(()).unwrap();
    held.await.unwrap();
    assert!(
        completed.is_ok(),
        "written hover waited for the model mutex"
    );
    assert!(completed.unwrap().unwrap().is_none());
}

#[tokio::test]
async fn display_labels_and_literal_include_paths_skip_model_requests() {
    // Guards automatic hover/highlight requests waiting for model analysis at
    // source positions that cannot have a binding or model hover result.
    let source =
        "@#include \"expectations/pac_pce-expression.inc\"\nvar y; model; [name='y'] y=0; end;";
    for target in ["label_highlight", "include_hover", "include_highlight"] {
        let uri = Url::parse("untitled:negative-editor-requests.mod").unwrap();
        let (service, _socket) = new_service();
        let server = service.inner();
        open_source(server, &uri, source.into(), 1).await;
        let output = server.output_gate.lock().await;
        let byte = if target == "label_highlight" {
            source.find("'y'").unwrap() + 1
        } else {
            source.find("pac_pce-expression.inc").unwrap() + 4
        };
        let position = highlight_at(&uri, source, byte);
        let request = async {
            if target == "include_hover" {
                serde_json::to_value(
                    server
                        .hover(HoverParams {
                            text_document_position_params: position.text_document_position_params,
                            work_done_progress_params: Default::default(),
                        })
                        .await
                        .unwrap(),
                )
                .unwrap()
            } else {
                serde_json::to_value(server.document_highlight(position).await.unwrap()).unwrap()
            }
        };
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), request)
            .await
            .unwrap_or_else(|_| panic!("{target} waited for model analysis"));
        assert!(result.is_null(), "{target} fabricated model information");
        assert!(server.lock_inner().semantic_views.is_empty());
        drop(output);
        server.wait_document_analysis(Some(&uri)).await;
    }
}

#[tokio::test]
async fn automatic_stored_fixes_join_the_pending_document_check() {
    // Guards an in-range stored fix rebuilding edited file-root analysis
    // under the request lock before its obsolete revision can be rejected.
    let uri =
        Url::from_file_path(std::env::temp_dir().join("dygnosis-pending-stored-fix.mod")).unwrap();
    let source = "var y;\nmodel;\ny=0;\n";
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), source.into(), 1);
    let stored_fix = || {
        server.lock_inner().published[&uri]
            .routes
            .iter()
            .find(|row| row.diagnostic.fix.is_some())
            .unwrap()
            .lsp_diagnostic
            .clone()
    };
    let old = stored_fix();
    change_source(server, &uri, format!("{source}// edited\n"), 2).await;
    let output = server.output_gate.lock().await;
    server
        .lock_inner()
        .workspace
        .source_inventory(uri.as_str())
        .unwrap();
    PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
    let params = |note: Diagnostic| CodeActionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: note.range,
        context: CodeActionContext {
            diagnostics: vec![note],
            only: Some(vec![CodeActionKind::QUICKFIX]),
            trigger_kind: Some(CodeActionTriggerKind::AUTOMATIC),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let request = server.code_action(params(old));
    tokio::pin!(request);
    let early = tokio::time::timeout(std::time::Duration::from_millis(25), request.as_mut()).await;
    assert!(
        early.is_err(),
        "stored fix bypassed pending analysis: {early:?}"
    );
    assert_eq!(PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get), 0);
    drop(output);
    assert!(
        request.await.unwrap().is_none(),
        "obsolete diagnostic kept its fix"
    );
    assert_eq!(
        PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get),
        0,
        "automatic fix repeated the worker's model parse"
    );
    let current = server
        .code_action(params(stored_fix()))
        .await
        .unwrap()
        .unwrap();
    assert!(
        current.iter().any(|action| {
            matches!(action, CodeActionOrCommand::CodeAction(action) if action.edit.is_some())
        }),
        "current automatic quick fix was lost"
    );
}

#[tokio::test]
async fn automatic_requests_share_pending_work_and_omit_templates() {
    // Guards the lightbulb timer bypassing pending analysis or building an
    // unrequested shock template. Explicit requests still receive templates.
    let uri = Url::parse("untitled:rest-during-check.mod").unwrap();
    let source = "var y; varexo e; model; [name='y'] y=e; end; stoch_simul;";
    let (service, _socket) = new_service();
    let server = service.inner();
    open_source(server, &uri, source.into(), 1).await;
    let output = server.output_gate.lock().await;
    let request = server.code_action(CodeActionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        context: CodeActionContext {
            diagnostics: Vec::new(),
            only: None,
            trigger_kind: Some(CodeActionTriggerKind::AUTOMATIC),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), request.as_mut())
            .await
            .is_err(),
        "automatic code actions bypassed their pending worker"
    );
    assert!(server.lock_inner().semantic_views.is_empty());
    drop(output);
    let automatic = request.await.unwrap().unwrap_or_default();
    assert!(!automatic.iter().any(|action| {
        matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Insert stochastic shocks template")
    }), "automatic request built a shock template");
    let highlighted = server
        .document_highlight(highlight_at(&uri, source, source.find("y=e").unwrap()))
        .await
        .unwrap();
    let highlighted = highlighted.expect("equation name lost occurrence highlights");
    assert!(highlighted.len() >= 2);
    let invoked = server
        .code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            context: CodeActionContext {
                diagnostics: Vec::new(),
                only: None,
                trigger_kind: Some(CodeActionTriggerKind::INVOKED),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap();
    let invoked = invoked.expect("explicit code action lost the shock template");
    assert!(invoked.iter().any(|action| {
        matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Insert stochastic shocks template")
    }));
}

#[tokio::test]
async fn unchanged_diagnostics_are_not_published_again() {
    // Guards a finished check republishing the same diagnostics and making the
    // editor load code actions again.
    let uri = Url::parse("untitled:stable-diagnostics.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.upsert(uri.clone(), "var y; model; y=0; end;".into(), 1);
    let again = server.lock_inner().merge_diagnostics(Some(&uri));
    assert!(
        again.is_empty(),
        "unchanged diagnostics were published again: {again:?}"
    );
}

#[tokio::test]
async fn unchanged_routes_skip_deduplication_but_withdrawn_owners_drop_their_copies() {
    // Completing another root used to reformat every shared diagnostic key.
    // Reuse must end when an owner stops including the file, even though
    // neither the written child nor the other owner's input has changed.
    let dir = std::env::temp_dir().join(format!("route-test-{}", std::process::id()));
    let url = |name: &str| Url::from_file_path(dir.join(name)).unwrap();
    let child = url("shared.inc");
    let copies = |n| "@#include \"shared.inc\"\n".repeat(n);
    for first in ["a.mod", "z.mod"] {
        for count in 2..=4 {
            let (service, _socket) = new_service();
            let server = service.inner();
            server.store_document(child.clone(), "var y; model; y=1; y=1; end;\n".into(), 1);
            server.upsert(url(first), copies(1), 1);
            let visible = || {
                // Every visible diagnostic can borrow the exact routed row.
                // A second resident copy duplicates messages and fix metadata
                // in every closed model throughout workspace rechecks.
                let inner = server.lock_inner();
                let publication = &inner.published[&child];
                let routed = &publication.routes;
                let mut notes = Vec::new();
                for note in publication.visible() {
                    assert!(
                        routed
                            .iter()
                            .any(|row| std::ptr::eq(note, &row.lsp_diagnostic)),
                        "copied row for {first} and {count} occurrences"
                    );
                    notes.push(note.clone());
                }
                notes
            };
            let single = server.pull_items(&child);
            assert!(!single.is_empty());
            assert_eq!(visible(), single);
            let other = url("m.mod");
            server.upsert(other.clone(), copies(count), 1);
            let shared = server.pull_items(&child);
            assert!(shared.len() > single.len());
            assert_eq!(visible(), shared);
            PRESENTATION_KEYS.with(|keys| keys.set(0));
            assert!(server.lock_inner().merge_diagnostics(None).is_empty());
            assert_eq!(server.pull_items(&child), shared);
            assert_eq!(PRESENTATION_KEYS.with(std::cell::Cell::get), 0);
            server.upsert(other, "var x; model; x=0; end;".into(), 2);
            assert_eq!(server.pull_items(&child), single);
            assert_eq!(visible(), single);
        }
    }
}

#[tokio::test]
async fn workspace_pull_resolves_open_versions_once_across_unopened_includes() {
    // A pull used to canonicalize every open path for each unopened include.
    // Check the version advertised to clients as the open subset changes.
    use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
    let dir = std::env::temp_dir().join(format!("pull-versions-{}", std::process::id()));
    let root = Url::from_file_path(dir.join("main.mod")).unwrap();
    for open in [0, 2, 5, 8] {
        let (service, _socket) = new_service();
        let server = service.inner();
        let mut source = "var y0 y1 y2 y3 y4 y5 y6 y7;\nmodel;\n".to_owned();
        let mut expected = HashMap::from([(root.clone(), Some(1i64))]);
        for n in 0..8 {
            let name = format!("part{n}.inc");
            let uri = Url::from_file_path(dir.join(&name)).unwrap();
            let body = format!("y{n}=missing{n};\n");
            source.push_str(&format!("@#include \"{name}\"\n"));
            if n < open {
                server.store_document(uri.clone(), body, n + 2);
            } else {
                server
                    .lock_inner()
                    .workspace
                    .update_document(uri.as_str(), &body);
            }
            let published = if n < open {
                uri
            } else {
                file_url_from_path_key(&normalize_uri(uri.as_str())).unwrap()
            };
            expected.insert(published, (n < open).then_some(i64::from(n + 2)));
        }
        source.push_str("end;");
        server.upsert(root.clone(), source, 1);
        PATH_LOOKUPS.with(|count| count.set(0));
        let result = server
            .workspace_diagnostic(WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();
        let WorkspaceDiagnosticReportResult::Report(report) = result else {
            panic!()
        };
        let actual: HashMap<_, _> = report
            .items
            .into_iter()
            .map(|item| {
                let WorkspaceDocumentDiagnosticReport::Full(file) = item else {
                    panic!()
                };
                (file.uri, file.version)
            })
            .collect();
        assert_eq!(actual, expected);
        let lookups = PATH_LOOKUPS.with(std::cell::Cell::get);
        assert!(
            lookups <= expected.len(),
            "{open} open required {lookups} lookups"
        );
    }
}

#[tokio::test]
async fn a_pending_edit_shares_path_lookups_with_the_same_publication() {
    // Recomputing the pending roots' paths for every report delayed the
    // edited document. Its last published version must remain authoritative.
    use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
    let dir = std::env::temp_dir().join(format!("pending-versions-{}", std::process::id()));
    let (service, _socket) = new_service();
    let server = service.inner();
    let models: Vec<_> = (1..=9)
        .map(|i| Url::from_file_path(dir.join(format!("m{i}.mod"))).unwrap())
        .collect();
    for uri in &models {
        server.upsert(uri.clone(), "var y; model; y=missing; end;".into(), 1);
    }
    for uri in models.iter().step_by(3) {
        server.store_document(uri.clone(), "var y; model; y=1; end;".into(), 2);
        let mut inner = server.lock_inner();
        inner.queue_document_analysis(uri);
        PATH_LOOKUPS.with(|count| count.set(0));
        assert!(inner.merge_diagnostics(models.last()).is_empty());
        let lookups = PATH_LOOKUPS.with(std::cell::Cell::get);
        assert!(
            lookups <= models.len(),
            "{} models required {lookups} path lookups",
            models.len()
        );
        for model in &models {
            let published = &inner.published[model];
            assert_eq!(published.version, Some(1));
            assert!(published.visible().next().is_some());
        }
    }
}

#[tokio::test]
async fn ordinary_hover_does_not_collect_all_references_to_exclude_typed_names() {
    // Typed hover used to construct a full ordinary reference inventory on
    // the first hover after every edit, even with no typed declarations.
    use crate::engine::analysis::symbols::REFERENCE_LOOKUPS;
    let root = Url::parse("untitled:ordinary-hover.mod").unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    for (version, count) in [1, 32, 1000].into_iter().enumerate() {
        let source = format!(
            "var y; parameters p; p=.9; model; y=p*y(-1){}; end;",
            "+p".repeat(count)
        );
        server.upsert(root.clone(), source.clone(), version as i32 + 1);
        for (needle, word) in [
            ("y;", "Endogenous"),
            ("p=.9", "Parameter"),
            ("y(-1)", "Endogenous"),
        ] {
            let pos = TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: root.clone() },
                position: Position::new(0, source.find(needle).unwrap() as u32),
            };
            REFERENCE_LOOKUPS.with(|count| count.set(0));
            let hover = server.hover_at(&pos).unwrap();
            assert!(serde_json::to_string(&hover).unwrap().contains(word));
            assert_eq!(REFERENCE_LOOKUPS.with(std::cell::Cell::get), 0, "{needle}");
        }
    }
}

#[tokio::test]
async fn each_edit_observes_each_open_alias_once_and_releases_the_observation() {
    // Storing, retiring aliases and scheduling checks must agree on a path
    // even with many tabs. The next edit observes all aliases afresh.
    use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
    let dir = std::env::temp_dir().join(format!("dygnosis-edit-keys-{}", std::process::id()));
    let (service, _socket) = new_service();
    let server = service.inner();
    let mut models = Vec::new();
    for count in [1, 6, 24] {
        while models.len() < count {
            let uri = Url::from_file_path(dir.join(format!("open{}.mod", models.len()))).unwrap();
            server.store_document(uri.clone(), "var y; model; y=0; end;".into(), 1);
            models.push(uri);
        }
        let uri = models.last().unwrap();
        for version in 2..=3 {
            let text = format!("var y; model; y={version}; end;");
            PATH_LOOKUPS.set(0);
            change_source(server, uri, text.clone(), version).await;
            assert_eq!(PATH_LOOKUPS.get(), models.len(), "version {version}");
            let inner = server.lock_inner();
            assert_eq!(inner.docs[uri].text, text);
            assert!(inner.document_analysis.has_pending(uri));
            normalize_uri(uri.as_str());
            assert_eq!(PATH_LOOKUPS.get(), models.len() + 1);
        }
    }
}

#[tokio::test]
async fn unrelated_tabs_cannot_change_a_single_source_model_info_proof() {
    // An unrelated tab's URI cannot change locations projected from a
    // single root segment. An edit to that root still invalidates the proof.
    use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
    let dir = std::env::temp_dir().join(format!("dygnosis-info-{}", std::process::id()));
    let root = Url::from_file_path(dir.join("active.mod")).unwrap();
    let (service, _socket) = new_service();
    let server = service.inner();
    server.store_document(root.clone(), "var x; model; x=0; end;".into(), 1);
    let request = |id: Value| {
        use crate::engine::workspace::INPUT_REVISION_CHECKS;
        INPUT_REVISION_CHECKS.set(0);
        let answer = server
            .execute(
                "dynare/modelInfo",
                &[json!({"root_uri":root,"if_snapshot":id,"document_ranges":true})],
            )
            .unwrap();
        // A second revision could pair one model with another capture's analysis metadata.
        assert_eq!(
            INPUT_REVISION_CHECKS.get(),
            1,
            "modelInfo repeated its root proof"
        );
        answer
    };
    let full = request(Value::Null);
    let proof = full["snapshot_id"].clone();
    assert!(proof.is_string(), "{full}");
    PATH_LOOKUPS.set(0);
    assert_eq!(request(proof.clone())["unchanged"], true);
    let initial = PATH_LOOKUPS.get();
    for i in 0..24 {
        let other = Url::from_file_path(dir.join(format!("other{i}.mod"))).unwrap();
        server.store_document(other, "var y; model; y=1; end;".into(), 1);
        PATH_LOOKUPS.set(0);
        let response = request(proof.clone());
        assert_eq!(
            response["unchanged"], true,
            "tab {i} invalidated unrelated ranges"
        );
        assert!(
            PATH_LOOKUPS.get() <= initial,
            "looked up unrelated aliases at tab {i}"
        );
    }
    server.store_document(root.clone(), "var x; model; x=1; end;".into(), 2);
    let current = request(proof);
    assert_ne!(full["revision"], current["revision"]);
    assert_eq!(current["document_version"], 2);
    assert!(current.get("unchanged").is_none());
}

#[tokio::test]
async fn undo_reuses_only_the_previous_exact_parse_and_rechecks_document_version() {
    // Undo or redo of a plain file can reuse syntax. A new input generation
    // still owns its displayed ranges, diagnostics and symbol values.
    for nl in ["\n", "\r\n", "\r"] {
        let root = Url::parse("untitled:undo.mod").unwrap();
        let (service, _socket) = new_service();
        let server = service.inner();
        let source = |value: &str| {
            format!("// λ😀\nvar y;\nparameters p;\np={value};\nmodel;\ny=p;\nend;")
                .replace('\n', nl)
        };
        let args = [json!({"root_uri":root,"document_ranges":true})];
        for (i, (value, builds)) in [
            ("1", 1),
            ("0", 0), // Same-width independent edit, even the first time.
            ("1", 0),
            ("0", 0),
            (".75", 1),
            ("1", 1),
            (".75", 0),
        ]
        .into_iter()
        .enumerate()
        {
            let version = 1 + i as i32;
            let text = source(value);
            PARSE_EXPANDED_BUILDS.set(0);
            server.store_document(root.clone(), text.clone(), version);
            let result = server.model_info_command(&args);
            assert_eq!(result["document_version"], version, "{result}");
            assert_eq!(
                PARSE_EXPANDED_BUILDS.get(),
                builds,
                "{nl:?} revision {version}"
            );
            let (reference, _socket) = new_service();
            reference
                .inner()
                .store_document(root.clone(), text, version);
            let expected = reference.inner().model_info_command(&args);
            assert_eq!(result, expected, "{nl:?} revision {version}");
        }
    }
}
