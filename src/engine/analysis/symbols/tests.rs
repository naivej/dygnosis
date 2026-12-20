//! Shared binding tests guard semantic selection before transport conversion.

use super::*;
use std::collections::BTreeMap;

fn model(text: &str) -> SemanticModel {
    capture("root.mod", &[("root.mod", text)], "revision")
}

fn capture(root: &str, files: &[(&str, &str)], revision: &str) -> SemanticModel {
    let files: BTreeMap<_, _> = files
        .iter()
        .map(|(file, text)| ((*file).into(), (*text).into()))
        .collect();
    let mut workspace = Workspace::overlay_documents(&files);
    SemanticModel::capture(&mut workspace, root, revision.into()).unwrap()
}

fn choose(view: &SemanticModel, name: &str) -> Binding {
    view.select(Selector::Name(name)).unwrap().unwrap()
}

// Completion must visit every execution of a repeated written token even
// when include offsets reverse direction or interpolation anchors overlap.
#[test]
fn local_cursor_candidates_keep_all_executions_in_source_order() {
    for copies in [1, 3, 11] {
        for n in [16, 65] {
            let rows: String = (0..n)
                .map(|i| format!("#q{i}_@{{j}}=y(-1)+@{{j}};\r\n"))
                .collect();
            let text = format!(
                "var y; model;\n@#for j in 1:{copies}\n@#include \"defs.inc\"\n@#endfor\ny=q0_1; end;"
            );
            let view = capture(
                "root.mod",
                &[("root.mod", &text), ("defs.inc", &rows)],
                "cursor",
            );
            let tokens = &view.model.expanded_tokens;
            let all: Vec<_> = tokens
                .iter()
                .map(|token| view.written(token.span))
                .collect();
            for byte in [
                1,
                rows.find("y(").unwrap() as u32 + 1,
                rows.rfind("@{j}").unwrap() as u32 + 1,
                rows.len() as u32,
            ] {
                let matches = |&order: &usize| {
                    all[order].as_ref().is_some_and(|(file, span)| {
                        file == "defs.inc" && span.start <= byte && byte <= span.end
                    })
                };
                let expected: Vec<_> = (0..tokens.len()).filter(matches).collect();
                let projected: Vec<_> = view
                    .token_candidates(Span {
                        start: byte,
                        end: byte,
                    })
                    .collect();
                if byte == 1 {
                    assert!(expected.len() >= copies);
                    if n == 65 {
                        assert!(
                            projected.len() < tokens.len() / 2,
                            "cursor lookup scanned all tokens"
                        );
                    }
                }
                assert_eq!(
                    projected.into_iter().filter(matches).collect::<Vec<_>>(),
                    expected,
                    "{byte} in {n} × {copies}"
                );
            }
        }
    }
}

// Guards deep model copies and one declaration-history scan per queried name.
#[test]
fn binding_inventory_borrows_model_and_indexes_declarations_once() {
    let names: Vec<_> = (0..128).map(|i| format!("x{i}")).collect();
    let equations: String = names
        .iter()
        .map(|name| format!("{name}=p*{name}(-1);\n"))
        .collect();
    let text = format!("var {};parameters p;model;{equations}end;", names.join(" "));
    let mut workspace = Workspace::overlay_documents(&BTreeMap::from([("root.mod".into(), text)]));
    let owner = workspace.effective_model_snapshot("root.mod").unwrap();
    let view = SemanticModel::capture(&mut workspace, "root.mod", "indexed".into()).unwrap();
    assert!(Arc::ptr_eq(&owner, &view.model));
    ordinary::DECLARATION_EVENT_VISITS.with(|count| count.set(0));
    for _ in 0..2 {
        for name in &names {
            let binding = choose(&view, name);
            assert_eq!(binding.kind, "var");
            assert!(binding.declaration.is_some());
        }
    }
    assert_eq!(
        ordinary::DECLARATION_EVENT_VISITS.with(std::cell::Cell::get),
        owner.symbol_type_events.len()
    );
}

#[test]
fn declaration_roles_and_refusals_match_parser_events_by_token_order() {
    // A refused declaration or an unrelated token with the same name
    // must not acquire a declaration role. A type change is a reference.
    for count in [1, 4, 59] {
        let vars = (0..count).map(|n| format!("v{n} ")).collect::<String>();
        let rows = (0..count)
            .map(|n| format!("v{n}=a*v{n}(-1);"))
            .collect::<String>();
        for tail in [
            "",
            "change_type(varexo) v0;",
            "parameters v0 bad;",
            "verbatim; a=v0; end;",
        ] {
            let source = format!("parameters a; var {vars}; {tail} model; {rows} end;");
            let view = model(&source);
            let expected = view
                .model
                .type_event_occurrences
                .iter()
                .filter_map(|(i, range)| {
                    let event = &view.model.symbol_type_events[*i];
                    (view.accepted_events.contains(i) && !event.changed)
                        .then_some((view.model.name(event.name), range.start))
                })
                .collect::<HashSet<_>>();
            let mut declarations = HashSet::new();
            for (name, site) in view.accepted_ordinary_sites() {
                let key = (name, site.order);
                assert_eq!(
                    site.declaration,
                    expected.contains(&key),
                    "{key:?} {source}"
                );
                if site.declaration {
                    declarations.insert(key);
                }
                assert!(view.parse_stop.is_none_or(|stop| site.order < stop));
            }
            assert!(
                declarations.iter().any(|(name, _)| *name == "a"),
                "{source} {declarations:?}"
            );
            assert!(
                declarations.iter().any(|(name, _)| *name == "v0"),
                "{source}"
            );
        }
    }
}

#[cfg(feature = "mcp-reuse")]
#[test]
fn a_single_lookup_uses_the_accepted_name_index_without_expanding_other_bindings() {
    // The inventory used to repeat the event walk, hash every spelling and
    // allocate a full slot for every key, even after a digit-only revision.
    use crate::retained_memory::{Owner, Scope};
    for n in [1, 97, 1501] {
        let variables = (0..n)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        for tail in ["", "change_type(varexo) x0;", "parameters x0 bad;"] {
            let text = format!(
                "var {variables}; parameters p; p=2; {tail} model; #u=p; x0=sin(u)+p; end;"
            );
            let view = model(&text);
            let _ = view.ordinary_declarations().unwrap();
            let owner = Owner::new();
            let selected = {
                let _scope = Scope::enter(owner.clone());
                choose(&view, "p")
            };
            assert_eq!(selected.kind, "parameters");
            let bytes = owner.peak_bytes();
            assert!(
                bytes <= n * 24 + 4096,
                "{bytes} bytes for {n} names and {tail}"
            );
            let all = view.bindings();
            for name in [
                "p",
                "x0",
                &format!("x{}", n - 1),
                "bad",
                "u",
                "sIn",
                "absent",
            ] {
                for by_position in [false, true] {
                    let expected = all
                        .iter()
                        .filter(|b| {
                            b.name == name
                                || by_position && b.kind == "external_function"
                                || b.identity == Identity::Builtin
                                    && b.name.eq_ignore_ascii_case(name)
                        })
                        .collect::<Vec<_>>();
                    let narrow = view
                        .binding_candidates(Some(name), by_position)
                        .collect::<Vec<_>>();
                    assert_eq!(narrow, expected, "{tail}: {name}");
                }
            }
        }
    }
}

#[test]
fn selecting_one_ordinary_symbol_does_not_copy_every_written_origin() {
    // A definition request used to own a filename for every unrelated
    // reference. Preserve the exact sites through both includes and macros.
    for count in [32, 257] {
        let declarations = (0..count)
            .map(|i| format!("v{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = (0..count)
            .map(|i| format!("v{i}=v{i}(-1);\n"))
            .collect::<String>();
        let prefix =
            format!("parameters rate; rate=.5; var {declarations} y;\nmodel;\ny=rate*y(-1);\n");
        for execution in ["literal", "include", "macro"] {
            let expanded = match execution {
                "include" => "@#include \"body.inc\"\n".to_string(),
                "macro" => format!(
                    "@#for i in 0:{}\nv@{{i}}=v@{{i}}(-1);\n@#endfor\n",
                    count - 1
                ),
                _ => body.clone(),
            };
            let text = format!("{prefix}{expanded}end;");
            let view = capture(
                "root.mod",
                &[("root.mod", &text), ("body.inc", &body)],
                "rev",
            );
            OWNED_ORIGINS.set(0);
            let binding = choose(&view, "rate");
            assert_eq!(
                OWNED_ORIGINS.get(),
                1,
                "{execution}: selecting one name built unrelated declarations"
            );
            OWNED_ORIGINS.set(0);
            HASHED_SITES.set(0);
            SITE_NAME_LOOKUPS.set(0);
            REFERENCE_LOOKUPS.set(0);
            for (byte, _) in text.match_indices("rate") {
                let selected = view
                    .select(Selector::Target {
                        file: "root.mod",
                        byte: byte as u32 + 1,
                    })
                    .unwrap()
                    .unwrap();
                assert_eq!(selected.id, binding.id);
            }
            let sites = view.references(&binding, true);
            let expected = text
                .match_indices("rate")
                .map(|(at, _)| ("root.mod", Span::new(at, at + 4)))
                .collect::<Vec<_>>();
            assert_eq!(
                sites
                    .iter()
                    .map(|r| {
                        let (file, span) = r.written.as_ref().unwrap();
                        (file.as_str(), *span)
                    })
                    .collect::<Vec<_>>(),
                expected,
                "{execution}"
            );
            assert!(sites[0].declaration && sites[1..].iter().all(|r| !r.declaration));
            assert!(
                OWNED_ORIGINS.get() <= sites.len(),
                "{} origins for {execution}",
                OWNED_ORIGINS.get()
            );
            assert_eq!(
                REFERENCE_LOOKUPS.get(),
                1,
                "{execution} copied references during selection"
            );
            let full = view.bindings();
            assert_eq!(full.iter().find(|b| b.name == "rate"), Some(&binding));
            for name in ["v0".to_owned(), format!("v{}", count - 1), "y".to_owned()] {
                let row = full.iter().find(|b| b.name == name).unwrap();
                assert_eq!(
                    view.select(Selector::Id(&row.id)).unwrap().as_ref(),
                    Some(row)
                );
                assert_eq!(choose(&view, &name), *row);
                // First and last macro iterations can share both written
                // ranges but still need their own two reads and declaration.
                let references = view.references(row, true);
                assert_eq!(references.len(), 3, "{execution} {name}: {references:?}");
                assert!(references[0].declaration);
                assert!(references[1..].iter().all(|r| !r.declaration));
            }
            if execution != "macro" {
                assert_eq!(
                    HASHED_SITES.get(),
                    0,
                    "{execution}: indexed resolved token positions a second time by span"
                );
                assert_eq!(
                    SITE_NAME_LOOKUPS.get(),
                    0,
                    "{execution}: looked up already resolved spellings"
                );
            }
        }
    }
}

// Empty written targets must not ask every binding to construct references.
// Quoted external declarations and semantic tag operands remain real targets.
#[test]
fn target_selection_prunes_inert_text_before_reference_queries() {
    let text = "external_function(name='ext',nargs=1);var y;parameters p;model;[name='label',mcp='y>0']y=ext(p);end;\n// comment\n@#include \"body.inc\"\n";
    let view = capture(
        "root.mod",
        &[("root.mod", text), ("body.inc", "")],
        "targets",
    );
    for needle in ["label", "comment"] {
        REFERENCE_LOOKUPS.with(|count| count.set(0));
        assert!(
            view.select(Selector::Target {
                file: "root.mod",
                byte: text.find(needle).unwrap() as u32,
            })
            .unwrap()
            .is_none(),
            "{needle}"
        );
        assert_eq!(
            REFERENCE_LOOKUPS.with(std::cell::Cell::get),
            0,
            "inert {needle} constructed binding references"
        );
    }
    assert!(
        view.select(Selector::Target {
            file: "root.mod",
            byte: text.find("body.inc").unwrap() as u32,
        })
        .unwrap()
        .is_none()
    );
    for (needle, expected) in [("'ext'", "ext"), ("y>0", "y")] {
        let byte = text.find(needle).unwrap() as u32 + u32::from(needle.starts_with('\''));
        assert_eq!(
            view.select(Selector::Target {
                file: "root.mod",
                byte
            })
            .unwrap()
            .unwrap()
            .name,
            expected
        );
    }
}

// Repeated selections and reference providers share one accepted callback/call
// inventory, rather than rebuilding it once for each binding and request.
#[test]
fn binding_queries_share_accepted_call_collection() {
    ACCEPTED_CALL_COLLECTIONS.with(|count| count.set(0));
    let view = model("parameters p;p=.5;var y;model;y=sin(p)+cos(p)+y(-1);end;");
    for _ in 0..2 {
        for name in ["p", "sin", "cos"] {
            let binding = choose(&view, name);
            assert!(!view.references(&binding, true).is_empty());
        }
    }
    assert_eq!(
        ACCEPTED_CALL_COLLECTIONS.with(std::cell::Cell::get),
        1,
        "accepted calls were rebuilt across binding queries"
    );
}

// Masking an interpolation can merge its placeholder with a literal NAME.
// Source intelligence must not change Target selection or repeat raw lexing.
#[test]
fn target_selection_keeps_raw_names_beside_macro_interpolations() {
    let text = "@#define empty=\"\"\nparameters p;var y;model;y=p@{empty}+@{empty}p;end;";
    let mut workspace =
        Workspace::overlay_documents(&BTreeMap::from([("root.mod".into(), text.into())]));
    let raw = SemanticModel::capture(&mut workspace, "root.mod", "same".into()).unwrap();
    workspace.source_inventory("root.mod").unwrap();
    let cached = SemanticModel::capture(&mut workspace, "root.mod", "same".into()).unwrap();
    for byte in [
        text.find("p@{").unwrap(),
        text.find("@{empty}p").unwrap() + "@{empty}".len(),
    ] {
        assert_eq!(
            cached.target_name("root.mod", byte as u32).as_deref(),
            Some("p")
        );
        assert_eq!(
            cached
                .select(Selector::Target {
                    file: "root.mod",
                    byte: byte as u32
                })
                .unwrap(),
            raw.select(Selector::Target {
                file: "root.mod",
                byte: byte as u32
            })
            .unwrap()
        );
    }
    assert_eq!(
        cached.raw_source_tokens("root.mod").unwrap().as_ptr(),
        cached.raw_source_tokens("root.mod").unwrap().as_ptr()
    );
}

// A macro can close a raw comment before copied source. Raw-trivia proof must
// not hide its accepted binding, across ordinary, local, builtin or named roles.
#[test]
fn target_selection_keeps_accepted_sites_after_macro_delimiters() {
    for (text, needle, expected) in [
        ("var y; model; /* @{\"*/\"} y=0; end;", "y=0", "y"),
        ("var y; model; #q=1; /* @{\"*/\"} y=q; end;", "q;", "q"),
        ("var y; model; /* @{\"*/\"} y=sin(y); end;", "sin(y)", "sin"),
        (
            "var y;model;[name='Y']y=0;end; /* @{\"*/\"} var_model(model_name=vm,eqtags=['Y']);",
            "vm,",
            "vm",
        ),
    ] {
        let view = model(text);
        assert!(view.complete, "{text}");
        let binding = view
            .select(Selector::Target {
                file: "root.mod",
                byte: text.find(needle).unwrap() as u32,
            })
            .unwrap()
            .expect("accepted copied site was hidden by raw trivia");
        assert_eq!(binding.name, expected);
        assert!(view.references(&binding, true).iter().any(|site| {
            site.written.as_ref().is_some_and(|(file, span)| {
                file == "root.mod" && span.start == text.find(needle).unwrap() as u32
            })
        }));
    }

    // An include can inherit a comment opened by an earlier sibling include,
    // even when its own source has no macros.
    let body = "% */ var y; model; y=0; end;";
    let view = capture(
        "root.mod",
        &[
            (
                "root.mod",
                "@#include \"prefix.inc\"\n@#include \"body.inc\"\n",
            ),
            ("prefix.inc", "/*"),
            ("body.inc", body),
        ],
        "inherited",
    );
    let selected = view
        .select(Selector::Target {
            file: "body.inc",
            byte: body.find("y=0").unwrap() as u32,
        })
        .unwrap()
        .expect("inherited lexical context hid the accepted binding");
    assert_eq!(selected.name, "y");

    // Generated tokens can retain the complete interpolation as their anchor.
    // Keep selection at its delimiter eligible for the same accepted binding.
    let text = "var y; model; y=@{\"y\"}; end;";
    let view = model(text);
    let binding = choose(&view, "y");
    let byte = text.find("@{").unwrap() as u32;
    let anchored = view.references(&binding, true).iter().any(|site| {
        site.written
            .as_ref()
            .is_some_and(|(file, span)| file == "root.mod" && span.start <= byte && byte < span.end)
    });
    assert!(anchored, "fixture needs an accepted interpolation anchor");
    assert_eq!(
        view.select(Selector::Target {
            file: "root.mod",
            byte
        })
        .unwrap()
        .unwrap()
        .id,
        binding.id
    );
}

// A stopped lazy build must not poison the same immutable view for a later
// uncancelled query. Both bindings and projected call sites publish atomically.
#[test]
fn cancelled_binding_and_call_projection_do_not_publish_partial_facts() {
    use std::sync::atomic::AtomicBool;
    let view = model("parameters p;p=.5;var y;model;y=sin(p)+cos(p);end;");
    let flag = Arc::new(AtomicBool::new(false));
    ordinary::DECLARATION_EVENT_VISITS.with(|count| count.set(0));
    crate::engine::control::cancel_after(&flag, 7);
    assert!(crate::engine::control::run(Some(flag), || view.bindings()).is_err());
    assert!(view.bindings.get().is_none());
    assert!(view.ordinary_facts().declarations.get().is_none());
    assert!(ordinary::DECLARATION_EVENT_VISITS.with(std::cell::Cell::get) > 0);
    let binding = choose(&view, "sin");
    let flag = Arc::new(AtomicBool::new(false));
    crate::engine::control::cancel_after(&flag, 2);
    assert!(crate::engine::control::run(Some(flag), || view.references(&binding, true)).is_err());
    assert!(view.call_sites.get().is_none());
    assert_eq!(view.references(&binding, true).len(), 1);
}

// Source intelligence must not make Rename omit dormant uses or introduce a
// collision in a skipped branch, even when the selected model is complete.
#[test]
fn conditional_source_names_withhold_complete_rename() {
    for dormant in [
        "p=2;",
        "parameters rho;",
        "unknown(p);",
        "p + missing_fragment",
    ] {
        let view = model(&format!(
            "var y;parameters p;model;y=p;end;\n@#if 0\n{dormant}\n@#endif\n"
        ));
        assert!(view.complete, "{dormant}");
        assert_eq!(
            rename(std::slice::from_ref(&view), 0, &choose(&view, "p"), "rho").unwrap_err(),
            CONDITIONAL_EDIT,
            "{dormant}"
        );
    }
}

// Neither comments nor certified verbatim text are alternate Dynare bindings;
// unrelated inactive names must not disable a proven ordinary Rename.
#[test]
fn unrelated_conditional_source_keeps_rename_available() {
    let view = model(
        "var y;parameters p;model;y=p;end;\n@#if 0\n// p rho\nparameters other;\nverbatim;\np=rho;\nend;\n@#endif\n",
    );
    assert!(view.complete);
    assert!(rename(std::slice::from_ref(&view), 0, &choose(&view, "p"), "rho").is_ok());
}

// A skipped include or interpolation may contain any symbol. Proving a rename
// must not open that include or execute it with invented macro values.
#[test]
fn dormant_generated_source_keeps_edit_uncertainty() {
    for (dormant, refusal) in [
        ("@#include \"unavailable.inc\"", CONDITIONAL_INCLUDE),
        ("@{unknown}", CONDITIONAL_GENERATED),
    ] {
        let view = model(&format!(
            "var y;parameters p;model;y=p;end;\n@#if 0\n{dormant}\n@#endif\n"
        ));
        assert!(view.complete);
        assert_eq!(view.sources.len(), 1, "dormant acquisition: {dormant}");
        assert_eq!(
            rename(std::slice::from_ref(&view), 0, &choose(&view, "p"), "rho").unwrap_err(),
            refusal
        );
    }
}

// Quoted semantic tag operands can hide a use or declaration. Display labels
// with the same spelling still have no symbol role.
#[test]
fn conditional_semantic_tags_participate_in_edit_proof() {
    for (tag, allowed) in [
        ("mcp='p>0'", false),
        ("endogenous='p'", false),
        ("name='p'", true),
    ] {
        let view = model(&format!(
            "var y;parameters p;model;y=p;\n@#if 0\n[{tag}] y=0;\n@#endif\nend;"
        ));
        let result = rename(std::slice::from_ref(&view), 0, &choose(&view, "p"), "rho");
        if allowed {
            assert!(result.is_ok(), "{tag}: {result:?}");
        } else {
            assert_eq!(result.unwrap_err(), CONDITIONAL_EDIT, "{tag}");
        }
    }
}

// One active occurrence does not prove the same written site in another visit.
#[test]
fn mixed_include_occurrences_refuse_conditional_rename() {
    let view = capture(
        "root.mod",
        &[
            (
                "root.mod",
                "var y;parameters p;model;\n@#for mode in [0,1]\n@#include \"body.inc\"\n@#endfor\nend;",
            ),
            ("body.inc", "@#if mode\ny=p;\n@#endif\n"),
        ],
        "mixed",
    );
    assert!(view.complete);
    assert_eq!(
        rename(std::slice::from_ref(&view), 0, &choose(&view, "p"), "rho").unwrap_err(),
        CONDITIONAL_EDIT
    );
}

// Initial definitions are real invocation inputs. Written-site overrides are
// previews and cannot issue source edits, even when they produce a valid model.
#[test]
fn preview_refuses_rename_while_initial_inputs_keep_source_proof() {
    use crate::engine::analysis_configuration::{
        AnalysisConfiguration, AnalysisOverride, InitialDefinition,
    };
    let text = "@#define flag=1\nvar y;parameters p;model;y=p;end;\n@#if flag\nparameters unrelated;\n@#endif\n";
    let mut workspace =
        Workspace::overlay_documents(&BTreeMap::from([("root.mod".into(), text.into())]));
    workspace
        .set_root_analysis_configuration(
            "root.mod",
            AnalysisConfiguration {
                defines: vec![InitialDefinition {
                    name: "flag".into(),
                    expression: "0".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    let initial = SemanticModel::capture(&mut workspace, "root.mod", "initial".into()).unwrap();
    assert!(!initial.model.is_analysis_preview());
    assert!(
        rename(
            std::slice::from_ref(&initial),
            0,
            &choose(&initial, "p"),
            "rho"
        )
        .is_ok()
    );
    let inventory = workspace.source_inventory("root.mod").unwrap();
    let mut target = inventory
        .sites
        .iter()
        .find(|site| site.name.as_deref() == Some("flag"))
        .unwrap()
        .target
        .clone();
    target.file = Some("root.mod".into());
    workspace
        .set_root_analysis_configuration(
            "root.mod",
            AnalysisConfiguration {
                overrides: vec![AnalysisOverride::Definition {
                    target,
                    expression: "0".into(),
                }],
                ..Default::default()
            },
        )
        .unwrap();
    let preview = SemanticModel::capture(&mut workspace, "root.mod", "preview".into()).unwrap();
    assert!(preview.complete);
    assert_eq!(
        rename(
            std::slice::from_ref(&preview),
            0,
            &choose(&preview, "p"),
            "rho"
        )
        .unwrap_err(),
        ANALYSIS_PREVIEW
    );
}

// Literal proof is lazy and shares existing syntax tokens. A plain Rename must
// not introduce an inert source parse or tokenize once for every occurrence.
#[test]
fn rename_reuses_written_tokens_without_eager_source_inventory() {
    let mut workspace = Workspace::overlay_documents(&BTreeMap::from([(
        "root.mod".into(),
        "var y;parameters p;model;y=p;end;".into(),
    )]));
    let view = SemanticModel::capture(&mut workspace, "root.mod", "plain".into()).unwrap();
    assert!(workspace.cached_source_inventory("root.mod").is_none());
    assert!(view.source_tokens["root.mod"].get().is_none());
    assert!(rename(std::slice::from_ref(&view), 0, &choose(&view, "p"), "rho").is_ok());
    assert!(workspace.cached_source_inventory("root.mod").is_none());
    let first = view.written_tokens("root.mod").unwrap().as_ptr();
    assert_eq!(view.written_tokens("root.mod").unwrap().as_ptr(), first);

    let inventory = workspace.source_inventory("root.mod").unwrap();
    let cached = SemanticModel::capture(&mut workspace, "root.mod", "cached".into()).unwrap();
    assert!(
        rename(
            std::slice::from_ref(&cached),
            0,
            &choose(&cached, "p"),
            "rho"
        )
        .is_ok()
    );
    let SourceTokens::Inventory {
        inventory: reused, ..
    } = cached.source_tokens["root.mod"].get().unwrap()
    else {
        panic!("an available lexical inventory must be reused")
    };
    assert!(Arc::ptr_eq(reused, &inventory));
}

// A stopped literal proof must not publish a cache entry into a captured view
// that can be queried again after cancellation is cleared.
#[test]
fn cancelled_written_proof_does_not_publish_its_cache() {
    use std::sync::atomic::AtomicBool;
    let view = model("var y;parameters p;model;y=p;end;");
    let flag = Arc::new(AtomicBool::new(false));
    // The first check enters the controlled call; stop at the publication check.
    crate::engine::control::cancel_after(&flag, 1);
    assert!(crate::engine::control::run(Some(flag), || view.written_tokens("root.mod")).is_err());
    assert!(view.source_tokens["root.mod"].get().is_none());
    assert!(view.written_tokens("root.mod").is_some());
}

#[test]
fn row_targets_use_the_parser_receipts_without_indexing_unrelated_numbers() {
    // Homotopy and OSR rows own an exact first token. Looking it up used
    // to visit all tokens, even for a model with neither kind of row.
    use crate::engine::control;
    for width in [160, 400] {
        for tail in [
            "",
            "homotopy_setup; p,0,1; q,1,0; end;",
            "osr_params p q; osr_params_bounds; q,-1,1; p,0,2; end;",
        ] {
            let text = format!(
                "var y; parameters p q; model; y=p*q{}; end;\n{tail}",
                "+1".repeat(width)
            );
            let view = model(&text);
            let mut found = HashSet::new();
            // Enough work for all the named slots, even with the longer
            // tail. A pass over the unrelated arithmetic would exhaust it.
            let completed = control::within_checks(view.model.expanded_tokens.len() / 2, || {
                ordinary::visit_binding_sites(&view.model, &mut |id, span| {
                    found.insert((view.model.name(id), span));
                });
            });
            assert!(completed.is_ok(), "scanned unrelated tokens for {tail:?}");
            for name in ["p", "q"] {
                let binding = choose(&view, name);
                let references = view.references(&binding, true);
                for token in &view.model.expanded_tokens {
                    if token.kind != TokenKind::Ident || token.text(&view.model.source) != name {
                        continue;
                    }
                    let span = token.span;
                    assert!(found.contains(&(name, span)), "{span:?} in {tail}");
                    assert!(
                        references.iter().any(|site| site.span == span),
                        "{span:?} in {tail}"
                    );
                }
            }
        }
    }
}

// Every accepted row slot and value must participate in the shared binding;
// otherwise navigation loses uses and complete Rename is refused.
#[test]
fn syntax_rows_retain_all_ordinary_binding_sites() {
    for tail in [
        "priors;a,0.5,,,beta_pdf,0.5,0.1;end;",
        "conditional_forecast_paths;var y;periods 1;values (a);end;",
        "moment_calibration;y,y,[-1,1];end;",
        "irf_calibration;y,e,[0,1];end;",
        "varobs y;observation_trends;y(a);end;",
        "deterministic_trends;y(a);end;",
    ] {
        let text = format!("var y;varexo e;parameters a;a=0.5;model;y=a*y(-1)+e;end;{tail}");
        let view = model(&text);
        for name in ["a", "y", "e"] {
            let binding = choose(&view, name);
            for site in view.references(&binding, true) {
                if let Some((file, span)) = site.written {
                    assert_eq!(
                        view.select(Selector::Target {
                            file: &file,
                            byte: span.start
                        })
                        .unwrap()
                        .unwrap()
                        .id,
                        binding.id
                    );
                }
            }
            assert!(
                rename(
                    std::slice::from_ref(&view),
                    0,
                    &binding,
                    &format!("renamed_{name}")
                )
                .is_ok(),
                "{tail}: {name}"
            );
        }
    }
}

// Special operators keep their exact keyword range and do not become an
// ordinary symbol, while their argument retains its own binding.
#[test]
fn special_operators_have_queryable_calls_and_no_editable_declaration() {
    let text = "var y;model;y=EXPECTATION(-1)(y)+steady_state(y);end;";
    let view = model(text);
    for (name, spelling) in [
        ("expectation", "EXPECTATION"),
        ("STEADY_STATE", "steady_state"),
    ] {
        let binding = choose(&view, name);
        assert_eq!(binding.kind, "builtin_function");
        assert!(binding.declaration.is_none());
        let sites = view.references(&binding, true);
        assert_eq!(sites.len(), 1);
        let (_, span) = sites[0].written.as_ref().unwrap();
        assert_eq!(&text[span.start as usize..span.end as usize], spelling);
        assert_eq!(
            view.select(Selector::Target {
                file: "root.mod",
                byte: span.start
            })
            .unwrap()
            .unwrap()
            .id,
            binding.id
        );
        assert_eq!(
            rename(std::slice::from_ref(&view), 0, &binding, "other")
                .unwrap_err()
                .code,
            "BUILTIN_SYMBOL"
        );
    }
}

// A recovered controlled block must not claim the complete source needed for
// Rename, even if all ordinary declarations and equations remain available.
#[test]
fn refused_controlled_path_withholds_complete_source_claim() {
    let view = model(
        "var y;varexo e;model;y=e;end;perfect_foresight_controlled_paths;exogenize y;endogenize e;periods 1;values 2;end;",
    );
    assert!(!view.model.controlled_paths[0].completed);
    assert!(!view.complete);
    assert_eq!(
        rename(std::slice::from_ref(&view), 0, &choose(&view, "y"), "z").unwrap_err(),
        INCOMPLETE
    );
}

// Family-owned E001 syntax records must withhold the same complete source
// claim as parser-owned errors. Separator recovery cannot make Rename safe.
#[test]
fn refused_family_syntax_withholds_complete_source_claim() {
    for tail in [
        "moment_calibration;y,y,-1,1;end;",
        "observation_trends;y(a+);end;",
    ] {
        let view = model(&format!("var y;parameters a;model;y=a;end;{tail}"));
        assert!(!view.complete, "{tail}");
        assert_eq!(
            rename(std::slice::from_ref(&view), 0, &choose(&view, "y"), "z").unwrap_err(),
            INCOMPLETE
        );
    }
}

// These ordinary list readers are shared by conditional and controlled paths.
// A completed separator cannot hide refused tokens or run stanza callbacks.
#[test]
fn refused_ordinary_path_lists_withhold_completion_and_callbacks() {
    for (periods, values) in [
        ("1", "-2^2"),
        ("1,", "2"),
        ("1 garbage", "2"),
        (":1", "2"),
        ("1:", "2"),
    ] {
        for tail in [
            format!(
                "perfect_foresight_controlled_paths;exogenize y;periods {periods};values {values};endogenize e;end;"
            ),
            format!("conditional_forecast_paths;var y;periods {periods};values {values};end;"),
        ] {
            let view = model(&format!("var y;varexo e;model;y=e;end;{tail}"));
            assert!(!view.complete, "{tail}");
            assert!(
                view.model
                    .controlled_paths
                    .iter()
                    .all(|block| !block.completed
                        && block.stanzas.iter().all(|row| !row.callback_completed)),
                "{tail}"
            );
            assert_eq!(
                rename(std::slice::from_ref(&view), 0, &choose(&view, "y"), "z").unwrap_err(),
                INCOMPLETE
            );
        }
    }
}

// DATE is grammatical in a period list, but the conditional block callback
// refuses it and therefore cannot support a complete source edit proposal.
#[test]
fn conditional_date_callback_withholds_complete_source_claim() {
    let view =
        model("var y;model;y=0;end;conditional_forecast_paths;var y;periods 2000Q1;values 2;end;");
    assert!(!view.complete);
    assert_eq!(
        rename(std::slice::from_ref(&view), 0, &choose(&view, "y"), "z").unwrap_err(),
        INCOMPLETE
    );
}

// A worker stop during semantic occurrence or Rename verification must discard
// its unfinished result; pure calls outside that worker scope still complete.
#[test]
fn cancellation_discards_symbol_reference_and_rename_work() {
    use std::sync::{Arc, atomic::AtomicBool};
    let view = model("var y;parameters p;model;\n@#for i in 1:100\ny=p;\n@#endfor\nend;");
    let binding = choose(&view, "p");
    let flag = Arc::new(AtomicBool::new(false));
    crate::engine::control::cancel_after(&flag, 8);
    let result = crate::engine::control::run(Some(flag), || view.references(&binding, true));
    assert!(
        result.is_err(),
        "cancelled occurrence walk must not publish rows"
    );
    let flag = Arc::new(AtomicBool::new(false));
    crate::engine::control::cancel_after(&flag, 8);
    let result = crate::engine::control::run(Some(flag), || {
        rename(std::slice::from_ref(&view), 0, &binding, "rho")
    });
    assert!(
        result.is_err(),
        "cancelled verification must not publish edits"
    );
    assert!(
        !rename(&[view], 0, &binding, "rho")
            .unwrap()
            .edits
            .is_empty()
    );
}

// A filename, option key, native line or comment cannot become a bound use.
#[test]
fn ordinary_references_use_accepted_name_slots() {
    let text = "var y;parameters order;order=0.9;model;y=order;end;\nstoch_simul(order=1) y;\nload_params_and_steady_state(order);\nverbatim;\norder=2;\nend;\n// order\n";
    let view = model(text);
    let binding = choose(&view, "order");
    let references = view.references(&binding, true);
    let written: Vec<_> = references
        .iter()
        .filter_map(|site| site.written.as_ref())
        .map(|(_, span)| *span)
        .collect();
    for marker in ["order=1", "order);", "order=2", "// order"] {
        let start = text.find(marker).unwrap() + usize::from(marker.starts_with("// ")) * 3;
        assert!(
            !written.iter().any(|span| span.start == start as u32),
            "unbound slot: {marker}"
        );
    }
    assert!(
        written
            .iter()
            .any(|span| span.start as usize == text.find("order;").unwrap())
    );
    assert!(
        written
            .iter()
            .any(|span| span.start as usize == text.find("order=0.9").unwrap())
    );
    assert!(
        written
            .iter()
            .any(|span| span.start as usize == text.find("y=order").unwrap() + 2)
    );
    assert!(
        view.select(Selector::Target {
            file: "root.mod",
            byte: text.find("order=1").unwrap() as u32
        })
        .unwrap()
        .is_none()
    );
    assert_eq!(rename(&[view], 0, &binding, "rho").unwrap_err(), BINDING);
}

// A name selects scoped candidates; a written use selects its own definition.
#[test]
fn local_candidates_and_selected_scope_are_distinct() {
    let text = "heterogeneity_dimension h k;\nvar(heterogeneity=h) a;var(heterogeneity=k) b;\nmodel(heterogeneity=h);#helper=1;a=helper;end;\nmodel(heterogeneity=k);#helper=2;b=helper;end;";
    let view = model(text);
    let ambiguous = view.select(Selector::Name("helper")).unwrap_err();
    assert_eq!(ambiguous.reason.code, "AMBIGUOUS_SYMBOL");
    assert!(
        ambiguous
            .candidates
            .iter()
            .any(|binding| binding.dimension.as_deref() == Some("h"))
    );
    assert!(
        ambiguous
            .candidates
            .iter()
            .any(|binding| binding.dimension.as_deref() == Some("k"))
    );
    let byte = text.find("b=helper").unwrap() + 2;
    let binding = view
        .select(Selector::Target {
            file: "root.mod",
            byte: byte as u32,
        })
        .unwrap()
        .unwrap();
    assert_eq!(binding.dimension.as_deref(), Some("k"));
    assert!(
        view.references(&binding, true)
            .iter()
            .all(|site| site.dimension.as_deref() == Some("k"))
    );
    let proposal = rename(&[view], 0, &binding, "firm_helper").unwrap();
    assert!(
        proposal
            .edits
            .iter()
            .all(|edit| edit.span.start as usize >= text.find("model(heterogeneity=k)").unwrap())
    );
}

// Selecting one shared declaration does not waive the other scopes' uses.
#[test]
fn shared_local_declaration_refuses_complete_rename() {
    let view = model(
        "model_local_variable helper;heterogeneity_dimension h k;var(heterogeneity=h) a;var(heterogeneity=k) b;model(heterogeneity=h);#helper=1;a=helper;end;model(heterogeneity=k);#helper=2;b=helper;end;",
    );
    let candidates = view
        .select(Selector::Name("helper"))
        .unwrap_err()
        .candidates;
    assert_eq!(
        rename(&[view], 0, &candidates[0], "next_helper").unwrap_err(),
        BINDING
    );
}

// Repeated macro executions retain occurrences while one source edit is unique.
#[test]
fn repeated_occurrences_keep_identity_and_deduplicate_edits() {
    let text = "var y;parameters p;model;\n@#for i in [1,2]\ny=p;\n@#endfor\nend;";
    let view = model(text);
    let binding = choose(&view, "p");
    let occurrences = view.references(&binding, false);
    let uses: Vec<_> = occurrences
        .iter()
        .filter(|site| site.role == "use")
        .collect();
    assert_eq!(uses.len(), 2);
    assert_ne!(uses[0].order, uses[1].order);
    assert_eq!(uses[0].written, uses[1].written);
    let proposal = rename(&[view], 0, &binding, "rho").unwrap();
    assert_eq!(
        proposal
            .edits
            .iter()
            .filter(|edit| edit.span.start as usize == text.find("y=p").unwrap() + 2)
            .count(),
        1
    );
}

// Literal semantic names can be edited without changing quote or bound text.
#[test]
fn tag_references_and_generated_bounds_preserve_literal_edits() {
    for (from, to) in [("y", "z"), ("output_2", "Y"), ("X", "next_value")] {
        for gap in ["", "  ", "\t"] {
            for (op, bound) in [(">", "@{bound}"), ("<", "0"), (">", "-2")] {
                let render = |name: &str| {
                    format!(
                        "@#define bound=0\nvar {name};model;[name='label {from}',mcp='{gap}{name}{gap}{op} {bound}'] {name}=0;end;"
                    )
                };
                let text = render(from);
                let view = model(&text);
                let byte = text.find(&format!("{from}{gap}{op}")).unwrap() as u32;
                let binding = view
                    .select(Selector::Target {
                        file: "root.mod",
                        byte,
                    })
                    .unwrap()
                    .unwrap();
                assert!(view.references(&binding, true).iter().any(|site| {
                    site.role == "tag_reference"
                        && site
                            .written
                            .as_ref()
                            .is_some_and(|(_, span)| span.start == byte)
                }));
                let proposal = rename(&[view], 0, &binding, to).unwrap();
                let mut result = text;
                for edit in proposal.edits.iter().rev() {
                    result.replace_range(
                        edit.span.start as usize..edit.span.end as usize,
                        &edit.replacement,
                    );
                }
                assert_eq!(result, render(to));
            }
        }
    }
}

// A stale binding ID cannot silently select the same name in a new snapshot.
#[test]
fn binding_identity_requires_its_original_snapshot() {
    let first = capture("root.mod", &[("root.mod", "var y;model;y=1;end;")], "first");
    let binding = choose(&first, "y");
    let second = capture(
        "root.mod",
        &[("root.mod", "var y;model;y=2;end;")],
        "second",
    );
    assert!(second.select(Selector::Id(&binding.id)).unwrap().is_none());
    assert_eq!(
        rename(&[second], 0, &binding, "z").unwrap_err().code,
        "INPUT_CHANGED"
    );
}

#[test]
fn builtin_order_uses_only_accepted_call_nodes() {
    // Looking for built-ins used to scan every literal and arithmetic
    // node. Nested calls must still appear in arena order, with a single
    // binding per spelling and independent references for every call.
    for n in [1, 39, 509] {
        for tail in ["", "+cos(y)+sin(y)", "+sin(y)+cos(y)"] {
            let text = format!(
                "var y; parameters p; model; y={}+exp(sin(y)){tail}; end; verbatim; log(y); end;",
                vec!["p"; n].join("+")
            );
            let view = model(&text);
            BINDING_NODES.set(0);
            let bindings = view.bindings();
            let builtin = bindings
                .iter()
                .filter(|b| b.identity == Identity::Builtin)
                .map(|b| b.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                builtin,
                if tail.is_empty() {
                    vec!["sin", "exp"]
                } else {
                    vec!["sin", "exp", "cos"]
                }
            );
            let calls = view.references(&choose(&view, "SiN"), false);
            assert_eq!(calls.len(), 1 + usize::from(!tail.is_empty()));
            assert!(
                calls
                    .iter()
                    .map(|c| c.span.start as usize)
                    .eq(text.match_indices("sin").map(|(i, _)| i))
            );
            assert!(
                BINDING_NODES.get() <= view.accepted_calls.len(),
                "{} visits in {n} terms",
                BINDING_NODES.get()
            );
        }
    }
}

// Built-in calls have accepted references but never ordinary Rename ownership.
#[test]
fn builtin_calls_are_explicit_and_do_not_select_native_lookalikes() {
    let text = "var y;model;y=exp(y(-1));end;\nverbatim;\nexp(y);\nend;";
    let view = model(text);
    let binding = choose(&view, "exp");
    assert_eq!(binding.kind, "builtin_function");
    let sites = view.references(&binding, true);
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].role, "call");
    assert_eq!(
        sites[0].written.as_ref().unwrap().1.start as usize,
        text.find("exp").unwrap()
    );
    assert_eq!(
        rename(&[view], 0, &binding, "other").unwrap_err().code,
        "BUILTIN_SYMBOL"
    );
}

// Shared edits require compatible declarations, and collisions in any owner
// withhold the entire proposal. An unrelated owner's spelling adds no edits.
#[test]
fn rename_closes_over_only_affected_checked_owners() {
    let files = [
        (
            "first.mod",
            "@#include \"decl.inc\"\nvar y;model;\n@#include \"equation.inc\"\nend;",
        ),
        (
            "second.mod",
            "@#include \"decl.inc\"\nvar y;model;\n@#include \"equation.inc\"\nend;",
        ),
        ("unrelated.mod", "parameters p;var y;model;y=p;end;"),
        ("decl.inc", "parameters p;"),
        ("equation.inc", "y=p;"),
    ];
    let first = capture("first.mod", &files, "revision");
    let second = capture("second.mod", &files, "revision");
    let unrelated = capture("unrelated.mod", &files, "revision");
    let binding = choose(&first, "p");
    let proposal = rename(&[first, second, unrelated], 0, &binding, "rho").unwrap();
    assert_eq!(proposal.roots, vec!["first.mod", "second.mod"]);
    assert!(
        proposal
            .edits
            .iter()
            .all(|edit| edit.file == "decl.inc" || edit.file == "equation.inc")
    );

    let first = capture("first.mod", &files, "revision");
    let collision_files = [
        files[0],
        (
            "second.mod",
            "@#include \"decl.inc\"\nparameters rho;var y;model;\n@#include \"equation.inc\"\nend;",
        ),
        files[3],
        files[4],
    ];
    let second = capture("second.mod", &collision_files, "revision");
    let binding = choose(&first, "p");
    assert_eq!(
        rename(&[first, second], 0, &binding, "rho").unwrap_err(),
        COLLISION
    );
}

// One macro literal cannot be edited when one execution is native MATLAB.
#[test]
fn repeated_literal_with_native_execution_withholds_rename() {
    let text = "parameters p;var y;\n@#for block in [\"model\",\"verbatim\"]\n@{block};\ny=p;\nend;\n@#endfor\n";
    let view = model(text);
    let binding = choose(&view, "p");
    let roles = ordinary::token_roles(&view.model);
    assert!(
        view.model
            .statements
            .iter()
            .any(|statement| statement.name == "verbatim")
    );
    assert!(
        view.references(&binding, true)
            .iter()
            .all(|site| roles[site.order] != ordinary::TokenRole::Excluded)
    );
    assert_eq!(rename(&[view], 0, &binding, "rho").unwrap_err(), BINDING);
}

// Parse refusal takes precedence over a later binding-capture decision.
#[test]
fn rename_refuses_to_capture_unresolved_replacement_uses() {
    for (from, to) in [("helper", "other"), ("Beta_1", "aX"), ("p", "parameter_2")] {
        for expression in [
            format!("{from}+{to}"),
            format!("{to}-2*{from}"),
            format!("({to}+{from})*{to}"),
        ] {
            for declaration in [
                format!("model;#{from}=1;"),
                format!("parameters {from};model;"),
            ] {
                let view = model(&format!("var y;{declaration}y={expression};end;"));
                let binding = choose(&view, from);
                assert_eq!(
                    rename(&[view], 0, &binding, to).unwrap_err().code,
                    "INCOMPLETE_INPUT",
                    "{declaration} {expression}"
                );
            }
            // VAREXP accepts an unresolved read. Rename must not silently
            // bind it, even if it occurs before or on both sides of a use.
            let view = model(&format!(
                "parameters {from};var_expectation_model(model_name=m,expression={expression},auxiliary_model_name=aux,horizon=1);"
            ));
            let binding = choose(&view, from);
            assert_eq!(
                rename(&[view], 0, &binding, to).unwrap_err().code,
                "BINDING_CAPTURE",
                "{expression}"
            );
        }
    }
}

// Compatible owners can share one verified local declaration and definition.
// Different definitions or scopes must withhold all edits.
#[test]
fn shared_local_owners_require_matching_written_binding_and_scope() {
    let files = [
        (
            "a.mod",
            "var y;\n@#include \"decl.inc\"\nmodel;\n@#include \"def.inc\"\ny=helper;end;",
        ),
        (
            "b.mod",
            "var z;\n@#include \"decl.inc\"\nmodel;\n@#include \"def.inc\"\nz=helper;end;",
        ),
        ("decl.inc", "model_local_variable helper;"),
        ("def.inc", "#helper=1;"),
    ];
    let first = capture("a.mod", &files, "revision");
    let second = capture("b.mod", &files, "revision");
    let binding = choose(&first, "helper");
    let proposal = rename(&[first, second], 0, &binding, "shared_helper").unwrap();
    assert_eq!(proposal.roots, vec!["a.mod", "b.mod"]);
    assert_eq!(
        proposal
            .edits
            .iter()
            .filter(|edit| edit.file == "def.inc")
            .count(),
        1
    );
    assert!(proposal.edits.iter().any(|edit| edit.file == "a.mod"));
    assert!(proposal.edits.iter().any(|edit| edit.file == "b.mod"));

    let first = capture("a.mod", &files, "revision");
    let other_files = [
        files[0],
        (
            "b.mod",
            "var z;\n@#include \"decl.inc\"\nmodel;#helper=2;z=helper;end;",
        ),
        files[2],
        files[3],
    ];
    let second = capture("b.mod", &other_files, "revision");
    let binding = choose(&first, "helper");
    assert_eq!(
        rename(&[first, second], 0, &binding, "shared_helper").unwrap_err(),
        BINDING
    );
}

#[cfg(feature = "mcp-reuse")]
#[test]
fn sparse_reads_retain_sites_instead_of_spare_capacity_for_every_declaration() {
    // A single declaration used to retain room for four uses in a private
    // allocation. Every actual read still needs its own ordered occurrence.
    use crate::retained_memory::{Owner, Scope};
    for n in [71, 509, 1501] {
        let names = (0..n).map(|i| format!("v{i}")).collect::<Vec<_>>();
        let read = &names[n / 2];
        for count in [1, 9, 73] {
            let expression = vec![read.as_str(); count].join("+");
            let text = format!(
                "parameters {}; v1=v0; var y; model; y={expression}; end;",
                names.join(" ")
            );
            let view = model(&text);
            let binding = choose(&view, read);
            let owner = Owner::new();
            let total = {
                let _scope = Scope::enter(owner.clone());
                view.accepted_ordinary_sites().count()
            };
            let bytes = owner.bytes();
            assert!(
                bytes <= total * 80 + 4096,
                "{bytes} bytes for {total} sites"
            );
            let sites = view.references(&binding, true);
            assert_eq!(sites.len(), count + 1);
            assert!(sites[0].declaration);
            assert!(sites[1..].iter().all(|r| !r.declaration));
            assert!(sites.windows(2).all(|w| w[0].order < w[1].order));
            for r in sites {
                assert_eq!(&text[r.span.start as usize..r.span.end as usize], read);
            }
        }
    }
}

// Guards bulk color-site projection using equal text as evidence. Only the
// parser's declaration/write/read sites can acquire an ordinary role.
#[test]
fn accepted_ordinary_inventory_excludes_native_and_named_lookalikes() {
    let text = "parameters a;a=.5;var y;model;[name='Y']y=a*y(-1);end;var_model(model_name=a,eqtags=['Y']);verbatim;a = a + y;end;";
    let view = model(text);
    let sites: Vec<_> = view
        .accepted_ordinary_sites()
        .filter(|(name, _)| *name == "a")
        .collect();
    let ordinary = view
        .bindings()
        .into_iter()
        .find(|row| row.name == "a" && row.is_ordinary())
        .unwrap();
    let references = view.references(&ordinary, true);
    assert_eq!(sites.len(), 3);
    assert_eq!(
        sites.iter().map(|(_, site)| site.order).collect::<Vec<_>>(),
        references.iter().map(|site| site.order).collect::<Vec<_>>()
    );
    let named_start = text.find("model_name=a").unwrap() as u32 + "model_name=".len() as u32;
    let native_start = text.find("verbatim;").unwrap() as u32;
    assert!(
        sites
            .iter()
            .all(|(_, site)| site.span.start != named_start && site.span.start < native_start)
    );
    let without_declaration = view.references(&ordinary, false);
    assert_eq!(without_declaration.len(), 2);
    assert!(without_declaration.iter().all(|site| !site.declaration));
}

#[test]
fn calibration_edits_reuse_ordinary_positions_but_refresh_the_value_and_rebind_names() {
    // A value-only change used to rebuild all ordinary references. A
    // moved or renamed occurrence must still appear at the current byte.
    for nl in ["\n", "\r\n", "\r"] {
        let mut workspace = Workspace::new();
        for (value, rhs, rebuild) in [
            (1, "p", true),
            (2, "p", false),
            (2, "q", true),
            (3, "q", false),
            (3, "p+q", true),
            (4, "p+q", false),
        ] {
            let text =
                format!("var y; parameters p q; p={value}; q=1;{nl}model; y={rhs}*y(-1); end;");
            let inspect = |view: &SemanticModel| {
                assert_eq!(view.hover_value("p"), Some(value as f64));
                view.references(&choose(view, "p"), true)
                    .into_iter()
                    .map(|site| (site.order, site.span, site.written, site.declaration))
                    .collect::<Vec<_>>()
            };
            let mut fresh = Workspace::new();
            fresh.update_document("root.mod", text.clone());
            let rev = fresh.input_revision("root.mod").unwrap();
            let expected = inspect(&SemanticModel::capture(&mut fresh, "root.mod", rev).unwrap());
            workspace.update_document("root.mod", text.clone());
            let revision = workspace.input_revision("root.mod").unwrap();
            ORDINARY_SITE_BUILDS.set(0);
            ordinary::DECLARATION_EVENT_VISITS.set(0);
            let view = SemanticModel::capture(&mut workspace, "root.mod", revision).unwrap();
            assert_eq!(inspect(&view), expected, "{text:?}");
            assert_eq!(ORDINARY_SITE_BUILDS.get(), usize::from(rebuild), "{text:?}");
            assert_eq!(
                ordinary::DECLARATION_EVENT_VISITS.get() > 0,
                rebuild,
                "{text:?}"
            );
        }
    }
}

#[test]
fn cancelled_site_traversal_does_not_erase_references_on_the_next_request() {
    // An interrupted inventory previously installed an empty map permanently
    // in a shared semantic view. Every retry must see the complete binding.
    use crate::engine::control;
    use std::sync::atomic::AtomicBool;

    for width in [12, 64] {
        let terms = (1..=width)
            .map(|n| format!("+p*y(-{n})"))
            .collect::<String>();
        let text = format!("var y; parameters p; p=0.1; model; y=1{terms}; end;");
        let fresh = model(&text);
        let expected: Vec<_> = fresh
            .references(&choose(&fresh, "p"), true)
            .into_iter()
            .map(|site| (site.order, site.written, site.role))
            .collect();
        assert!(expected.len() >= width);
        for checks in [1, 2, 7, 15, 31, 63] {
            let view = model(&text);
            let binding = choose(&view, "p");
            let flag = Arc::new(AtomicBool::new(false));
            control::cancel_after(&flag, checks);
            let stopped = control::run(Some(flag), || view.accepted_ordinary_sites().count());
            assert!(stopped.is_err(), "no cancellation at {checks}");
            let retried: Vec<_> = view
                .references(&binding, true)
                .into_iter()
                .map(|site| (site.order, site.written, site.role))
                .collect();
            assert_eq!(
                retried, expected,
                "{width} terms, interrupted after {checks} checks"
            );
        }
    }
}

#[test]
fn reference_scopes_ignore_native_tokens_and_do_not_rescan_aggregate_statements() {
    // Each accepted site used to search every preceding statement for a
    // dimension, including models where no dimension could possibly apply.
    use crate::engine::analysis::model_locals::SCOPE_VISITS;
    for n in [1, 17, 100] {
        let prefix = (0..n).map(|i| format!("p={i};\n")).collect::<String>();
        let mut body = "y=sin(p)".to_owned();
        body.push_str(&"+p*y(-1)".repeat(n));
        let text =
            format!("var y; parameters p; {prefix}verbatim;\ny=p;\nend;\nmodel; {body}; end;");
        let view = model(&text);
        let binding = choose(&view, "p");
        let call = choose(&view, "sin");
        SCOPE_VISITS.with(|count| count.set(0));
        let sites = view.references(&binding, true);
        let calls = view.references(&call, true);
        assert_eq!(sites.len(), 2 * n + 2);
        assert_eq!(calls.len(), 1);
        assert!(
            sites
                .iter()
                .chain(&calls)
                .all(|site| site.dimension.is_none())
        );
        assert!(
            !sites
                .iter()
                .any(|site| site.span.start as usize == text.find("y=p;").unwrap() + 2)
        );
        assert_eq!(SCOPE_VISITS.with(std::cell::Cell::get), 0);
    }

    for (first, second) in [("h", "k"), ("k", "h")] {
        let text = format!(
            "heterogeneity_dimension h k; parameters p; p=1;
            var(heterogeneity={first}) a; var(heterogeneity={second}) b;
            model(heterogeneity={first}); a=sin(p); end;
            model(heterogeneity={second}); b=sin(p); end;"
        );
        let view = model(&text);
        for name in ["p", "sin"] {
            let sites = view.references(&choose(&view, name), true);
            let dimensions: Vec<_> = sites
                .iter()
                .filter_map(|site| site.dimension.as_deref())
                .collect();
            assert_eq!(dimensions, [first, second], "{name}");
        }
    }
}

#[test]
fn scope_lookup_matches_the_editable_walk_at_every_statement_boundary() {
    // An indexed lookup must still accept EOF inside an unfinished model,
    // and must ignore openers, gaps, native code and closed terminators.
    use crate::engine::analysis::model_locals::{SCOPE_VISITS, scope_at_order};
    for terminator in ["end;", "end", "", "/* still typing */"] {
        for n in [1, 29] {
            let prefix = "p=0.5;\n".repeat(n);
            let text = format!(
                "heterogeneity_dimension h; parameters p; {prefix}
                var y; var(heterogeneity=h) a;
                model; y=p; end; verbatim; a=p; end;
                model(heterogeneity=h); a=y(-1); {terminator}"
            );
            let view = model(&text);
            let editable = (*view.model).clone();
            let last = view.model.expanded_tokens.len();
            let scopes = |model: &Model| {
                (0..=last)
                    .map(|order| scope_at_order(model, order))
                    .collect::<Vec<_>>()
            };
            let expected = scopes(&editable);
            assert!(expected.iter().any(|value| matches!(value, Some(Some(_)))));
            SCOPE_VISITS.with(|count| count.set(0));
            assert_eq!(
                scopes(&view.model),
                expected,
                "{terminator:?} after {n} assignments"
            );
            let visits = SCOPE_VISITS.with(std::cell::Cell::get);
            assert!(
                visits <= last * 2,
                "{visits} statement visits for {last} tokens"
            );
        }
    }
}

#[test]
fn single_file_locations_keep_constant_storage_across_token_and_name_counts() {
    // A copied origin used to allocate one map entry per token. Preserve
    // arbitrary inner spans, comments, EOF and every reference in that range.
    for ending in ["\n", "\r\n", "\r"] {
        let mut cost = None;
        for n in [1, 16, 1000] {
            let rows = (0..n)
                .map(|i| format!("parameters p{i}; p{i}={i};\n"))
                .collect::<String>();
            let text =
                format!("% λ 😀\n{rows}var y;\nmodel; y=p0*y(-1); end;\n").replace('\n', ending);
            let view = model(&text);
            let len = text.len();
            let expected = |span| Some(("root.mod", span));
            for span in [
                Span::new(0, len),
                Span::new(0, 1),
                Span::new(3, len - 1),
                Span::new(len, len),
            ] {
                assert_eq!(view.written_ref(span), expected(span));
            }
            assert!(view.written_ref(Span::new(len, len + 1)).is_none());
            for token in &view.model.expanded_tokens {
                assert_eq!(view.written_ref(token.span), expected(token.span));
            }
            let binding = choose(&view, "p0");
            let sites = view.references(&binding, true);
            assert_eq!(sites.len(), text.match_indices("p0").count());
            assert!(
                sites
                    .iter()
                    .all(|site| view.written_ref(site.span) == expected(site.span))
            );
            let entries = view.mappings.len();
            assert_eq!(
                *cost.get_or_insert(entries),
                entries,
                "{n} declarations, {ending:?}"
            );
        }
    }
}
