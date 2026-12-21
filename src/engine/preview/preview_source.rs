//! Source-layout editor display copy. Keeps written spaces and line breaks.

use crate::engine::analysis::source_inventory::SourceInventory;
use crate::engine::language::expand::{ExpandReport, same_completed_parser_input};
use crate::engine::language::lexer::{Token, TokenKind, tokenize};
use crate::engine::language::macro_expand::{
    IncompleteReason, MacroReplay, SourceFragment, SourceLayoutGap,
    expand_macros_with_source_layout_configured,
};
use crate::engine::language::model::Model;
use crate::engine::language::parser::{join_lexemes_recorded, parse_expanded_controlled};
use crate::engine::language::span::Span;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct SourcePreview {
    pub text: String,
    pub ranges: Vec<Span>,
    pub token_spans: Vec<Option<Span>>,
    // Compact join offsets already verified against these same displayed tokens.
    pub(crate) emitted: Vec<(Span, usize)>,
    pub hover_inventory: Option<Box<SourceInventory>>,
    /// False when active tokens disagree with the stored expansion.
    pub proven: bool,
    /// Contiguous display pieces with written spans in include-spliced source.
    pub(crate) fragments: Vec<SourceFragment>,
}

/// Build the source-layout preview. `None` only when the stored expansion
/// cannot be reproduced from `model.source`.
///
/// `gaps` comes from the include splice: leftover directive indent and line
/// endings that must not appear as written display text.
#[cfg(test)]
pub(crate) fn source(
    report: &ExpandReport,
    model: &Model,
    gaps: &[SourceLayoutGap],
    line_segments: &[(Span, u32)],
) -> Option<SourcePreview> {
    source_with_evaluations(
        report,
        model,
        gaps,
        line_segments,
        &[],
        crate::engine::macro_work::MacroWorkLimit::default(),
        false,
    )
    .ok()
    .flatten()
}

pub(crate) fn source_with_evaluations(
    report: &ExpandReport,
    model: &Model,
    gaps: &[SourceLayoutGap],
    line_segments: &[(Span, u32)],
    evaluations: &[MacroReplay],
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    hover: bool,
) -> Result<Option<SourcePreview>, Vec<IncompleteReason>> {
    let original = &report.effective_text;
    let (tokens, _, _, layout, reasons) = expand_macros_with_source_layout_configured(
        &model.source,
        gaps,
        line_segments,
        evaluations,
        &mut crate::engine::language::macro_expr::MacroBudget::with_limit(macro_work_limit, None),
        model.analysis_context.clone(),
        model.macro_source.as_deref(),
    );
    if !reasons.is_empty() {
        return Err(reasons);
    }
    // Replay owns the layout and its independent work allowance. A
    // completed parse can supply tokens only if replay reproduces every
    // parser input, including emitted origins and unchanged token indices.
    let reusable = report.complete
        && report.navigation_complete
        && report.model_map.complete
        && same_completed_parser_input(model, &model.source, &tokens, macro_work_limit);
    let copy_model;
    let copied = if reusable {
        drop(tokens);
        &model.expanded_tokens
    } else {
        copy_model = crate::engine::language::parser::parse_expanded_context_controlled(
            &model.source,
            tokens,
            None,
            macro_work_limit,
            model.analysis_context.clone(),
            model.macro_discarded.clone(),
        );
        &copy_model.expanded_tokens
    };
    let mut emitted = Vec::with_capacity(copied.len());
    let copy = join_lexemes_recorded(&model.source, copied, |index, span| {
        emitted.push((span, index));
    });
    if copy != *original {
        return Ok(None);
    }
    drop(copy);

    // The display independently needs raw-block recovery. Only an identical
    // plain, unconfigured lexer stream can use the same completed parse.
    let shared = model.macro_source.as_ref().filter(|source| {
        reusable
            && model.analysis_context.is_none()
            && model.invocation_analysis.is_none()
            && model.macro_discarded.is_none()
            && source.is_plain()
            && layout.text == model.source
    });
    let raw = shared.map_or_else(
        || Arc::new(tokenize(&layout.text)),
        |source| source.raw_tokens(&layout.text),
    );
    enum Display {
        Shared(Arc<Vec<Token>>),
        Parsed(Box<Model>),
    }
    let display = if shared.is_some()
        && same_completed_parser_input(model, &layout.text, &raw, macro_work_limit)
    {
        Display::Shared(raw)
    } else {
        Display::Parsed(Box::new(parse_expanded_controlled(
            &layout.text,
            Arc::unwrap_or_clone(raw),
            None,
            macro_work_limit,
        )))
    };
    let proof = match &display {
        Display::Shared(_) => model,
        Display::Parsed(parsed) => parsed,
    };
    let proven = matches!(display, Display::Shared(_))
        || (token_stream_agrees(&layout.text, &model.source, copied, &proof.expanded_tokens)
            && (reusable
                || token_stream_agrees(
                    &layout.text,
                    &model.source,
                    &model.expanded_tokens,
                    &proof.expanded_tokens,
                )));
    let (ranges, token_spans) = if proven {
        if !reusable {
            // Matching text and token kinds alone do not prove whitespace
            // or generated native boundaries for the original model.
            emitted.clear();
            let _ = join_lexemes_recorded(&model.source, &model.expanded_tokens, |i, span| {
                emitted.push((span, i));
            });
        }
        map_navigation(
            report,
            &emitted,
            &model.expanded_tokens,
            &proof.expanded_tokens,
        )
        .unwrap_or_default()
    } else {
        (Vec::new(), Vec::new())
    };
    let proven = proven && ranges.len() == report.navigation.len();
    let mut hover_inventory = if proven && hover {
        SourceInventory::expanded_display_rows(&layout.text, proof, macro_work_limit).map(Box::new)
    } else {
        None
    };
    if let Some(inventory) = &mut hover_inventory {
        inventory.lexical_tokens = match display {
            Display::Shared(raw) => raw,
            Display::Parsed(mut parsed) => Arc::new(std::mem::take(&mut parsed.expanded_tokens)),
        };
    }
    Ok(Some(SourcePreview {
        text: layout.text,
        ranges,
        token_spans,
        emitted,
        hover_inventory,
        proven,
        fragments: layout.fragments,
    }))
}

fn token_stream_agrees(display: &str, src: &str, expanded: &[Token], proof: &[Token]) -> bool {
    let mut proof = proof.iter().filter(|token| token.kind != TokenKind::Eof);
    for token in expanded.iter().filter(|token| token.kind != TokenKind::Eof) {
        let Some(got) = proof.next() else {
            return false;
        };
        if got.kind != token.kind || got.text(display) != token.text(src) {
            return false;
        }
    }
    proof.next().is_none()
}

#[cfg(test)]
thread_local! {
    static NAVIGATION_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn map_navigation(
    report: &ExpandReport,
    emitted: &[(Span, usize)],
    expanded: &[Token],
    proof: &[Token],
) -> Option<(Vec<Span>, Vec<Option<Span>>)> {
    let mut proof = proof.iter().filter(|token| token.kind != TokenKind::Eof);
    let mut display_of = Vec::with_capacity(expanded.len());
    for token in expanded {
        display_of.push(if token.kind == TokenKind::Eof {
            None
        } else {
            Some(proof.next()?.span)
        });
    }
    if proof.next().is_some() {
        return None;
    }
    // The join appends nonempty pieces in display order. Empty tokens can
    // leave holes in the parser indices but never in this search table.
    let map = |span: Span| -> Option<Span> {
        let start = emitted
            .binary_search_by_key(&span.start, |(join, _)| {
                #[cfg(test)]
                NAVIGATION_PROBES.update(|n| n + 1);
                join.start
            })
            .ok()?;
        let end = emitted
            .binary_search_by_key(&span.end, |(join, _)| {
                #[cfg(test)]
                NAVIGATION_PROBES.update(|n| n + 1);
                join.end
            })
            .ok()?;
        Some(Span {
            start: display_of[emitted[start].1]?.start,
            end: display_of[emitted[end].1]?.end,
        })
    };
    let ranges = report
        .navigation
        .iter()
        .map(|row| map(row.effective_span))
        .collect::<Option<Vec<_>>>()?;
    Some((ranges, display_of))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::language::expand::expand_report;
    use crate::engine::language::parser::parse;
    use crate::engine::workspace::Workspace;

    fn preview(text: &str) -> SourcePreview {
        let report = expand_report(text);
        let model = parse(text);
        source(&report, &model, &[], &[]).expect("source layout")
    }

    #[test]
    fn source_preview_tracks_each_equation_without_searching_every_prefix() {
        // A linear search for each endpoint used to make preview quadratic.
        // Reverse the requests so the answer cannot depend on row order.
        for count in [3, 37, 257] {
            for newline in ["\n", "\r\n"] {
                let rows = (1..=count)
                    .map(|i| format!("y = {i}; // 🧮\n"))
                    .collect::<String>();
                let text = format!("var y; model;\n{rows}end;").replace('\n', newline);
                let mut report = expand_report(&text);
                let model = parse(&text);
                report.navigation.reverse();
                NAVIGATION_PROBES.set(0);
                let result = source(&report, &model, &[], &[]).unwrap();
                assert!(result.proven);
                assert_eq!(result.ranges.len(), count);
                for (span, i) in result.ranges.iter().zip((1..=count).rev()) {
                    let row = &result.text[span.start as usize..span.end as usize];
                    assert_eq!(row.trim_end_matches(';'), format!("y = {i}"));
                }
                let limit = 2 * count * (model.expanded_tokens.len().ilog2() as usize + 2);
                assert!(
                    NAVIGATION_PROBES.get() <= limit,
                    "{} probes for {count} rows",
                    NAVIGATION_PROBES.get()
                );
            }
        }
    }

    #[test]
    fn source_preview_of_identical_plain_text_reuses_the_completed_parse() {
        use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;
        // The source replay and display proof used to parse the same plain
        // stream twice. A different display still needs independent proof.
        for preamble in ["", "// 🧮\n", "@#define v=2\n"] {
            let text = format!("{preamble}var y; model; y = 2; end;\n");
            let report = expand_report(&text);
            let model = parse(&text);
            for hover in [true, false] {
                PARSE_EXPANDED_BUILDS.set(0);
                let result = source_with_evaluations(
                    &report,
                    &model,
                    &[],
                    &[],
                    &[],
                    Default::default(),
                    hover,
                )
                .unwrap()
                .unwrap();
                assert!(result.proven);
                assert_eq!(result.hover_inventory.is_some(), hover);
                assert_eq!(result.ranges.len(), 1);
                assert_eq!(
                    PARSE_EXPANDED_BUILDS.get(),
                    usize::from(preamble.starts_with('@')),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn source_layout_retains_its_own_actual_work_stop() {
        // Guards a complete compact model hiding a source-layout resource stop,
        // and a source worker silently using the default allowance.
        let text = "var y; model; y=0; end;\n";
        let report = expand_report(text);
        let model = parse(text);
        assert!(report.complete);
        let reasons = source_with_evaluations(
            &report,
            &model,
            &[],
            &[],
            &[],
            crate::engine::macro_work::MacroWorkLimit::new(1).unwrap(),
            false,
        )
        .unwrap_err();
        assert_eq!(reasons[0].limit_name, Some("iteration work"));
        assert_eq!(reasons[0].limit_ceiling, Some((1, "work units")));
        assert!(
            source_with_evaluations(
                &report,
                &model,
                &[],
                &[],
                &[],
                crate::engine::macro_work::MacroWorkLimit::new(10000).unwrap(),
                false,
            )
            .unwrap()
            .unwrap()
            .proven
        );
    }

    fn preview_with_includes(root: &str, root_text: &str, files: &[(&str, &str)]) -> SourcePreview {
        let mut ws = Workspace::default();
        for (path, text) in files {
            ws.update_document(path, *text);
        }
        ws.update_document(root, root_text);
        let model = ws.get_effective_model(root).unwrap().clone();
        let report = ws.expand_report(root).unwrap().clone();
        let gaps = ws.source_layout_gaps(root);
        let lines = ws.source_line_segments(root);
        let evaluations = ws.source_evaluations(root);
        source_with_evaluations(
            &report,
            &model,
            &gaps,
            &lines,
            &evaluations,
            crate::engine::macro_work::MacroWorkLimit::default(),
            false,
        )
        .expect("complete source expansion")
        .expect("source layout")
    }

    #[test]
    fn include_collection_effects_reach_source_layout() {
        let root = "/preview-replay/root.mod";
        let text = "@#define k=0\nvar y; model;\n@#for i in [k for k in [1,2]]\n@#include \"body.inc\"\n@#endfor\nend;\n";
        let layout = preview_with_includes(
            root,
            text,
            &[(
                "/preview-replay/body.inc",
                "@#if k==2\ny=1;\n@#else\ny=0;\n@#endif\n",
            )],
        );
        assert!(layout.proven, "{layout:?}");
        assert_eq!(layout.text.matches("y=1;").count(), 2, "{}", layout.text);
        assert!(!layout.text.contains("y=0;"), "{}", layout.text);
    }

    #[test]
    fn keeps_compact_assignment_spacing() {
        let layout = preview("var y;\nmodel;\ny=c;\nend;\n");
        assert!(layout.proven, "{layout:?}");
        assert!(layout.text.contains("y=c;"), "{}", layout.text);
        assert!(!layout.text.contains("y = c"), "{}", layout.text);
    }

    #[test]
    fn keeps_tabs_blanks_trailing_spaces_and_comments() {
        let src = "var y;\nmodel;\n\t// keep\ny=c;   \n\nend;\n";
        let layout = preview(src);
        assert!(layout.proven, "{}", layout.text);
        assert!(layout.text.contains("\t// keep\n"), "{}", layout.text);
        assert!(layout.text.contains("y=c;   \n\nend;"), "{}", layout.text);
    }

    #[test]
    fn substitutes_only_interpolation_inside_quotes() {
        let src = "@#for j in 1:2\nparameters beta_@{j};\n@#endfor\nvar y;\nmodel;\n[name='eq@{j}'] y=1;\nend;\n";
        // j remains from the loop; last value is 2
        let layout = preview(src);
        assert!(layout.proven, "{}", layout.text);
        assert!(
            layout.text.contains("parameters beta_1;"),
            "{}",
            layout.text
        );
        assert!(
            layout.text.contains("parameters beta_2;"),
            "{}",
            layout.text
        );
        assert!(!layout.text.contains("@#"), "{}", layout.text);
    }

    #[test]
    fn quoted_interpolation_keeps_surrounding_quotes() {
        let layout = preview("@#define j=2\nvar y;\nmodel;\n[name='eq@{j}'] y=1;\nend;\n");
        assert!(layout.proven, "{}", layout.text);
        assert!(
            layout.text.contains("name='eq2'"),
            "expected quoted name, got {}",
            layout.text
        );
        assert!(!layout.text.contains("@{"), "{}", layout.text);
    }

    #[test]
    fn discards_inactive_branch_text() {
        let src = "var y;\n@#if 0\nbad=1;\n@#else\ny=c;\n@#endif\nmodel;\ny=1;\nend;\n";
        let layout = preview(src);
        assert!(layout.proven, "{}", layout.text);
        assert!(layout.text.contains("y=c;"), "{}", layout.text);
        assert!(!layout.text.contains("bad"), "{}", layout.text);
        assert!(!layout.text.contains("@#"), "{}", layout.text);
    }

    #[test]
    fn normalizes_crlf_to_lf() {
        let layout = preview("var y;\r\nmodel;\r\ny=c;\r\nend;\r\n");
        assert!(!layout.text.contains('\r'), "{:?}", layout.text.as_bytes());
        assert!(layout.text.contains("y=c;"), "{}", layout.text);
        assert_eq!(layout.text, preview("var y;\nmodel;\ny=c;\nend;\n").text);
        assert!(layout.proven, "{layout:?}");
    }

    #[test]
    fn preserves_quoted_native_and_matrix_text() {
        let src = "var y; verbatim; A=[1 2;3 4]; fprintf('a;b😀'); end; model; y=1; end;";
        let layout = preview(src);
        assert!(layout.proven, "{}", layout.text);
        assert!(layout.text.contains("A=[1 2;3 4]"), "{}", layout.text);
        assert!(layout.text.contains("fprintf('a;b😀')"), "{}", layout.text);
    }

    #[test]
    fn empty_for_leaves_no_directive_line() {
        let layout = preview("var y;\nmodel;\n@#for i in []\ny=1;\n@#endfor\nend;\n");
        assert_eq!(layout.text, "var y;\nmodel;\nend;\n");
        assert!(layout.proven, "{layout:?}");
    }

    #[test]
    fn nested_for_repeats_written_body_spacing() {
        let layout = preview("var y;\nmodel;\n@#for i in 1:2\n  y=@{i};\n@#endfor\nend;\n");
        assert_eq!(layout.text, "var y;\nmodel;\n  y=1;\n  y=2;\nend;\n");
        assert!(layout.proven, "{layout:?}");
    }

    #[test]
    fn indented_active_include_drops_directive_indent() {
        let layout = preview_with_includes(
            "C:/probe/root.mod",
            "model;\n  @#include \"inner.mod\"\nend;\n",
            &[("C:/probe/inner.mod", "y=1;\n")],
        );
        assert_eq!(layout.text, "model;\ny=1;\nend;\n");
        assert!(layout.proven, "{layout:?}");
    }

    #[test]
    fn include_without_final_newline_keeps_unwritten_separator() {
        let layout = preview_with_includes(
            "C:/probe/root.mod",
            "model;\n@#include \"inner.mod\"\nend;\n",
            &[("C:/probe/inner.mod", "y=1;")],
        );
        assert_eq!(layout.text, "model;\ny=1;\nend;\n");
        assert!(layout.proven, "{layout:?}");
        let separator = layout
            .fragments
            .iter()
            .find(|fragment| {
                fragment.written.is_none()
                    && &layout.text[fragment.display.start as usize..fragment.display.end as usize]
                        == "\n"
            })
            .expect("boundary newline fragment");
        assert_eq!(
            &layout.text[separator.display.start as usize..separator.display.end as usize],
            "\n"
        );
        // The unwritten separator sits between the include body and `end`.
        assert!(layout.text[..separator.display.start as usize].ends_with("y=1;"));
        assert!(layout.text[separator.display.end as usize..].starts_with("end;"));
    }

    #[test]
    fn dormant_include_contributes_no_text() {
        let layout = preview_with_includes(
            "C:/probe/root.mod",
            "var y;\n@#if 0\n  @#include \"inner.mod\"\n@#endif\nmodel;\ny=1;\nend;\n",
            &[("C:/probe/inner.mod", "  leaked=1;\n")],
        );
        assert_eq!(layout.text, "var y;\nmodel;\ny=1;\nend;\n");
        assert!(!layout.text.contains("leaked"), "{}", layout.text);
        assert!(layout.proven, "{layout:?}");
    }

    #[test]
    fn included_file_leading_spaces_stay() {
        let layout = preview_with_includes(
            "C:/probe/root.mod",
            "model;\n  @#include \"inner.mod\"\nend;\n",
            &[("C:/probe/inner.mod", "  y=1;\n")],
        );
        assert_eq!(layout.text, "model;\n  y=1;\nend;\n");
        assert!(layout.proven, "{layout:?}");
    }

    #[test]
    fn fewer_ranges_than_rows_keep_preview_unproven() {
        let text = "var y;\nmodel;\ny=1;\nend;\n";
        let mut report = expand_report(text);
        let model = parse(text);
        let ok = source(&report, &model, &[], &[]).expect("source layout");
        assert!(!report.navigation.is_empty());
        assert!(ok.proven, "{ok:?}");
        assert_eq!(ok.ranges.len(), report.navigation.len());
        // Unmappable effective spans make map_navigation fail; source() then
        // keeps an empty range list and clears proven so showEffectiveModel
        // returns incomplete with empty navigation instead of indexing past it.
        report.navigation[0].effective_span = Span::new(usize::MAX / 2, usize::MAX / 2 + 1);
        let short = source(&report, &model, &[], &[]).expect("source layout");
        assert!(
            short.ranges.len() < report.navigation.len(),
            "{:?} vs {}",
            short.ranges.len(),
            report.navigation.len()
        );
        assert!(!short.proven, "{short:?}");
    }
}
