//! Check every checked-in model, including accepted and malformed controls
//! outside the official refusal table.

use super::{fixture, layout, read_path};
use dygnosis::{Diagnostic, Severity, Workspace, analyze, parse, span::Span};
use regex::{Captures, Regex};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

fn collect_models(directory: &Path, models: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            collect_models(&path, models);
        } else if path.extension().is_some_and(|ext| ext == "mod") {
            models.push(path);
        }
    }
}

fn shifted(layout: &layout::Layout<'_>, mut row: Diagnostic) -> Diagnostic {
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bline (\d+)\b").unwrap());
    let extra = layout.text[..layout.offset(0) as usize]
        .matches('\n')
        .count() as u32;
    row.message = LINE
        .replace_all(&row.message, |m: &Captures<'_>| {
            format!("line {}", m[1].parse::<u32>().unwrap() + extra)
        })
        .into_owned();
    let move_span = |span: &mut Span| {
        span.start = layout.offset(span.start);
        span.end = layout.offset(span.end);
    };
    move_span(&mut row.span);
    if let Some((span, _)) = &mut row.display_keyword {
        move_span(span);
    }
    for link in &mut row.related {
        move_span(&mut link.span);
    }
    if let Some(edit) = &mut row.fix {
        edit.start_line += extra;
        edit.end_line += extra;
    }
    row
}

#[test]
fn a_declaration_repair_stays_after_the_last_name() {
    // An earlier comment or valid statement must never acquire the separator.
    for declaration in ["var y", "parameters alpha beta", "varexo shock"] {
        for separator in [" ", "\t", " /* λ */ ", " % text\n", "\n\n"] {
            for previous in ["", "var z; ", "// 😀 ;\n", "parameters p;\np=.9;\n"] {
                let text = format!("{previous}{declaration}{separator}var x;");
                let row = analyze(&parse(&text))
                    .into_iter()
                    .find(|row| row.code == "E001" && row.message.contains("declaration starts"))
                    .unwrap_or_else(|| panic!("missing diagnostic for {text:?}"));
                let fix = row
                    .fix
                    .unwrap_or_else(|| panic!("missing repair for {text:?}"));
                let prefix = format!("{previous}{declaration}");
                let line = prefix.matches('\n').count() as u32;
                let column = prefix.rsplit('\n').next().unwrap().chars().count() as u32;
                assert_eq!((fix.start_line, fix.start_char), (line, column), "{text:?}");
                assert_eq!((fix.end_line, fix.end_char), (line, column), "{text:?}");
                assert_eq!(fix.new_text, ";");
            }
        }
    }
}

#[test]
fn comments_and_line_endings_preserve_diagnostics_links_and_repairs() {
    // Guard dropped/extra rows, unstable order, and mapping fixes or the
    // earlier site of a conflict onto a different identifier after an edit.
    let mut paths = Vec::new();
    collect_models(&fixture(""), &mut paths);
    paths.sort();
    assert!(!paths.is_empty());
    let mut failures = Vec::new();
    for path in &paths {
        let text = read_path(path);
        // After removing a final comment, compare the workspace result
        // with a clean parse even for unfinished blocks and native endings.
        let root = path.to_str().unwrap();
        let mut workspace = Workspace::new();
        workspace.update_document(root, format!("{text}\n// 🧭 trailing note\n"));
        let _ = analyze(workspace.get_model(root).unwrap());
        workspace.update_document(root, &text);
        let original = analyze(&parse(&text));
        assert_eq!(
            analyze(workspace.get_model(root).unwrap()),
            original,
            "{root}"
        );
        // A stable but incorrect severity survives the layout comparison.
        // The catalog's letter must also match what the transports receive.
        for row in &original {
            let letter = match row.severity {
                Severity::Error => 'E',
                Severity::Warning => 'W',
                Severity::Information => 'I',
                Severity::Hint => 'H',
            };
            assert!(row.code.starts_with(letter), "{} {row:?}", path.display());
        }
        for layout in layout::layouts(&text).skip(1) {
            let actual = analyze(&parse(&layout.text));
            let expected: Vec<_> = original
                .iter()
                .cloned()
                .map(|row| shifted(&layout, row))
                .collect();
            if expected != actual {
                let first = actual
                    .iter()
                    .zip(&expected)
                    .take_while(|(a, b)| a == b)
                    .count();
                failures.push(format!(
                    "{}: {:?} -> {:?}",
                    path.display(),
                    expected.get(first),
                    actual.get(first)
                ));
                break;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} files differed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
