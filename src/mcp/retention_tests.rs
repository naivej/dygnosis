use super::*;
use crate::mcp::canonical;
use crate::mcp::source;

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use crate::engine::language::parser::PARSE_EXPANDED_BUILDS;

const MODEL: &str = "parameters rho; rho=.8; var y; model; y=rho*y(-1); end;";

#[test]
fn retained_overlay_cannot_hide_transport_bytes_from_the_cache_limit() {
    // The request was decoded before the allocation owner existed. Even a
    // supplied file that no equation references must count if it survives.
    for bytes in [0, 128 * 1024, 512 * 1024] {
        let cache = store(limits(384 * 1024, 1));
        let mut args = info_args(map_input(MODEL));
        args["source"]["files"]["unused.inc"] = Value::String(" ".repeat(bytes));
        let (answer, _, _) = run_call(Some(&cache), "dynare_model_info", args.clone());
        assert_eq!(answer["outcome"]["status"], "ok");
        {
            let state = cache.locked();
            assert_eq!(
                state.entries.is_empty(),
                bytes > cache.limits.bytes,
                "{bytes}"
            );
            if let Some(entry) = state.entries.first() {
                assert!(entry.charge() >= bytes, "missing {bytes} source bytes");
            }
        }
        let (again, hit, _) = run_call(Some(&cache), "dynare_model_info", args);
        assert_eq!(hit, bytes <= cache.limits.bytes);
        assert_eq!(again, answer);
    }
}

#[test]
fn retiring_models_stay_charged_and_do_not_block_other_queries() {
    // Guards admitting new idle models before an evicted graph has actually
    // been destroyed, without holding the store lock across that destruction.
    let cache = store(limits(16 * 1024 * 1024, 1));
    run_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(MODEL)),
    );
    let old = cache.locked().entries[0].source.model_weak();
    let worker_store = Arc::clone(&cache);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    std::thread::scope(|threads| {
        let worker = threads.spawn(move || {
            RETIRE_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    ready_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }))
            });
            run_call(
                Some(&worker_store),
                "dynare_model_info",
                info_args(text_input("var b;model;b=0;end;")),
            )
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (sibling_tx, sibling_rx) = std::sync::mpsc::channel();
        let sibling_store = Arc::clone(&cache);
        threads.spawn(move || {
            sibling_tx
                .send(run_call(
                    Some(&sibling_store),
                    "dynare_model_info",
                    info_args(text_input("var c;model;c=1;end;")),
                ))
                .unwrap();
        });
        let sibling = sibling_rx.recv_timeout(Duration::from_secs(5));
        let charged = {
            let state = cache.locked();
            assert_eq!(state.retiring, 1);
            assert!(state.entries.is_empty());
            assert!(state.retiring_bytes > 0);
            cache.charge(&state)
        };
        let alive = old.upgrade().is_some();
        release_tx.send(()).unwrap();
        assert_eq!(
            sibling.expect("retirement blocked another query").0["outcome"]["status"],
            "ok"
        );
        assert!(alive);
        assert!(charged <= cache.limits.bytes);
        assert_eq!(worker.join().unwrap().0["outcome"]["status"], "ok");
    });
    assert!(old.upgrade().is_none());
    let state = cache.locked();
    assert_eq!(state.retiring, 0);
    assert_eq!(state.entries.len(), 1);
    assert!(cache.charge(&state) <= cache.limits.bytes);
}

#[test]
fn identity_work_skips_oversized_and_cancelled_inputs_and_stops_mid_hash() {
    // Guards scanning a known oversized source before the resolver can refuse,
    // and cancellation delayed until an entire allowed payload has been hashed.
    let control = RequestControl::default();
    let oversized = text_input(&"x".repeat(control.limits.max_file_bytes + 1));
    assert!(fingerprint(&oversized, &control, None).is_none());
    let allowed = text_input(&"x".repeat(512 * 1024));
    control.cancelled.store(true, Ordering::Relaxed);
    assert!(fingerprint(&allowed, &control, None).is_none());
    control.cancelled.store(false, Ordering::Relaxed);
    crate::engine::control::cancel_after(&control.cancelled, 64);
    assert!(fingerprint(&allowed, &control, None).is_none());
    assert!(control.cancelled.load(Ordering::Relaxed));

    let mut limited = RequestControl::default();
    limited.limits.max_source_bytes = 512;
    let source = text_input(&format!("//{}\nvar y;model;y=0;end;", "\t".repeat(200)));
    assert!(identity_eligible(&source, &limited, None));
    assert!(
        fingerprint(&source, &limited, None).is_none(),
        "serialized identity exceeded its finite budget"
    );
    let cache = store(limits(16 * 1024 * 1024, 1));
    let expected = run_call(None, "dynare_model_info", info_args(source.clone())).0;
    let session = Session::new(&cache);
    let _scope = session.enter();
    limited.retention = Some(Arc::clone(&session));
    let flag = Arc::clone(&limited.cancelled);
    let actual = canonical::dispatch("dynare_model_info", info_args(source), limited);
    session.finish(&actual, &flag);
    assert_eq!(actual.unwrap().structured_content.unwrap(), expected);
    assert!(
        cache.locked().entries.is_empty(),
        "ineligible identity was retained"
    );
}

fn text_input(text: &str) -> SourceInput {
    SourceInput::Text {
        text: text.to_owned(),
    }
}

fn map_input(text: &str) -> SourceInput {
    SourceInput::Map {
        root: "root.mod".into(),
        files: std::collections::BTreeMap::from([("root.mod".into(), text.into())]),
        root_text: None,
        include_dirs: Vec::new(),
        owner_roots: Vec::new(),
    }
}

struct Call {
    result: Result<rmcp::model::CallToolResult, rmcp::ErrorData>,
    hit: bool,
    parse_builds: usize,
    session: Option<Arc<Session>>,
    cancelled: Arc<AtomicBool>,
    _allocations: Option<crate::retained_memory::Scope>,
}

fn prepare_call(store: Option<&Arc<Store>>, tool: &str, arguments: Value) -> Call {
    prepare_call_with_cancelled(store, tool, arguments, Arc::new(AtomicBool::new(false)))
}

fn prepare_call_with_cancelled(
    store: Option<&Arc<Store>>,
    tool: &str,
    arguments: Value,
    cancelled: Arc<AtomicBool>,
) -> Call {
    let session = store.map(Session::new);
    let control = RequestControl {
        cancelled: Arc::clone(&cancelled),
        retention: session.clone(),
        ..Default::default()
    };
    let allocations = session.as_ref().map(|session| session.enter());
    PARSE_EXPANDED_BUILDS.with(|builds| builds.set(0));
    let result = crate::engine::control::run(Some(Arc::clone(&cancelled)), || {
        canonical::dispatch(tool, arguments, control)
    })
    .map_err(|_| rmcp::ErrorData::internal_error("Request cancelled", None))
    .and_then(|result| result);
    let hit = session.as_ref().is_some_and(|session| session.locked().hit);
    let parse_builds = PARSE_EXPANDED_BUILDS.with(std::cell::Cell::get);
    Call {
        result,
        hit,
        parse_builds,
        session,
        cancelled,
        _allocations: allocations,
    }
}

fn finish(call: Call) -> (Value, bool, usize) {
    if let Some(session) = &call.session {
        session.finish(&call.result, &call.cancelled);
    }
    call.cancelled.store(true, Ordering::Relaxed);
    let result = call.result.expect("canonical request should succeed");
    let value = result
        .structured_content
        .expect("canonical result is structured");
    (value, call.hit, call.parse_builds)
}

fn run_call(store: Option<&Arc<Store>>, tool: &str, arguments: Value) -> (Value, bool, usize) {
    finish(prepare_call(store, tool, arguments))
}

fn text_comparison() -> Value {
    json!({
        "comparison": {
            "kind": "sources",
            "before": text_input("var x y z; model; x=1; y=2; z=3; end;"),
            "after": text_input("var x y z; model; x=4; y=5; z=6; end;"),
        },
        "page_size": 1
    })
}

fn next_comparison(mut arguments: Value, previous: &Value) -> Value {
    assert!(previous["selection"]["continuation"].is_string());
    arguments["continuation"] = previous["selection"]["continuation"].clone();
    arguments["expected_revision_a"] = previous["inputs"][0]["revision"].clone();
    arguments["expected_revision_b"] = previous["inputs"][1]["revision"].clone();
    arguments
}

fn compare_call(store: Option<&Arc<Store>>, arguments: Value) -> (Value, u64) {
    reset_timings(true);
    let (response, _, _) = run_call(store, "dynare_compare_models", arguments);
    (response, timings()["comparison"]["calls"].as_u64().unwrap())
}

fn checked_page(store: &Arc<Store>, arguments: Value) -> Value {
    reset_timings(true);
    let (response, hit, builds) = run_call(Some(store), "dynare_compare_models", arguments.clone());
    assert!(hit);
    assert_eq!(timings()["comparison"]["calls"].as_u64(), Some(0));
    assert!(
        timings()["identity"]["calls"].as_u64().unwrap() <= 2,
        "rehashed a verified source to return it to the cache"
    );
    assert_eq!(
        builds, 0,
        "reparsed a checked input on continuation for {arguments}"
    );
    assert_eq!(response, compare_call(None, arguments).0);
    response
}

#[test]
fn first_comparison_can_transfer_only_independent_parameter_values() {
    // A direct comparison has both inputs in one request. A checked
    // literal fork must keep Before intact and must not skip After's
    // projection, including its file locations and revision.
    for input in [text_input, map_input] {
        for n in [3, 11, 109] {
            let names = (0..n).map(|i| format!("p{i}")).collect::<Vec<_>>();
            let model = |digit| {
                let mut text = format!("var y; parameters {};\n", names.join(" "));
                for name in &names {
                    text.push_str(&format!("{name}=0.{digit};\n"));
                }
                text.push_str("model; y=p0*y(-1); end;");
                text
            };
            for (suffix, reusable) in [("", true), ("p0=p1+1;", false)] {
                let args = json!({"comparison":{"kind":"sources","before":input(&(model(4)+suffix)),"after":input(&(model(6)+suffix))},"page_size":1});
                let cache = store(Limits::default());
                let (expected, _, builds) = run_call(None, "dynare_compare_models", args.clone());
                let (first, hit, actual) =
                    run_call(Some(&cache), "dynare_compare_models", args.clone());
                assert_eq!(first, expected);
                assert!(!hit);
                assert_eq!(actual + usize::from(reusable), builds, "n={n} {suffix}");
                let next = next_comparison(args, &first);
                checked_page(&cache, next);
            }
        }
    }
}

#[test]
fn text_pages_reuse_verified_facts_until_the_last_page() {
    // Guards recomputing a valid next page and serving an old diff for an edited input.
    let cache = store(Limits::default());
    let input = text_comparison();
    let (first, calls) = compare_call(Some(&cache), input.clone());
    assert_eq!(calls, 1);
    assert!(cache.locked().entries[0].comparison.is_some());
    let next = next_comparison(input.clone(), &first);
    let second = checked_page(&cache, next.clone());
    assert_ne!(
        first["data"]["semantic"]["rows"][0]["snapshot_pointer"],
        second["data"]["semantic"]["rows"][0]["snapshot_pointer"]
    );

    let last = next_comparison(input.clone(), &second);
    let last_page = checked_page(&cache, last);
    assert!(last_page["selection"]["continuation"].is_null());
    assert!(cache.locked().entries[0].comparison.is_none());

    compare_call(Some(&cache), input);
    let mut stale = next;
    stale["comparison"]["after"] = json!(text_input("var x y z; model; x=4; y=5; z=7; end;"));
    let (refused, calls) = compare_call(Some(&cache), stale);
    assert_eq!(calls, 0);
    assert!(refused["selection"].is_null());
    assert!(reason_code(&refused, "INPUT_CHANGED"));
    assert!(cache.locked().entries.is_empty());
}

#[test]
fn supplied_pages_keep_both_include_origins_and_refuse_changes_to_either_body() {
    // A continuation can project the same checked graph, even across files.
    // Reusing on one unchanged side alone would return stale rows or locations.
    let root = "var x y z; model;\n@#include \"row.inc\"\nend;\n";
    for disk_before in [false, true] {
        for disk_after in [false, true] {
            for change in ["before", "after"] {
                let cache = store(Limits::default());
                let before = DiskFixture::new();
                let after = DiskFixture::new();
                let input = |folder: &DiskFixture, disk: bool, body: &str| {
                    if disk {
                        folder.write("root.mod", root);
                        folder.write("row.inc", body);
                        json!(folder.input("root.mod"))
                    } else {
                        json!({"kind":"map","root":"root.mod","files":{"root.mod":root,"row.inc":body}})
                    }
                };
                let args = json!({"comparison":{"kind":"sources",
                    "before":input(&before,disk_before,"x=1; y=2; z=3;\n"),
                    "after":input(&after,disk_after,"x=4; y=5; z=6;\n")},
                    "page_size":1});
                let (first, calls) = compare_call(Some(&cache), args.clone());
                assert_eq!(calls, 1, "{first}");
                let next = next_comparison(args.clone(), &first);
                let second = checked_page(&cache, next);
                let mut stale = next_comparison(args, &second);
                let (folder, disk) = if change == "before" {
                    (&before, disk_before)
                } else {
                    (&after, disk_after)
                };
                if disk {
                    folder.write("row.inc", "x=7; y=8; z=9;\n");
                } else {
                    stale["comparison"][change]["files"]["row.inc"] = json!("x=7; y=8; z=9;\n");
                }
                let (refused, calls) = compare_call(Some(&cache), stale);
                assert!(reason_code(&refused, "INPUT_CHANGED"), "{refused}");
                assert_eq!(calls, 0);
                assert!(refused["selection"].is_null());
            }
        }
    }
}

#[test]
fn pages_compare_distinct_executions_of_the_same_file_and_recheck_each_configuration() {
    // A comparison of two macro choices needs the After execution even when the
    // files are identical. Neither changing a choice nor a work limit may reuse it.
    let model =
        "var x y z; model;\n@#ifdef ALT\nx=1; y=2; z=3;\n@#else\nx=4; y=5; z=6;\n@#endif\nend;\n";
    for source in [
        json!(text_input(model)),
        json!({"kind":"map", "root":"a.mod", "files":{"a.mod":model}}),
    ] {
        for side in ["analysis_a", "analysis_b"] {
            for changed in [side, "macro_work_limit"] {
                let cache = store(Limits::default());
                let mut args = json!({"comparison":{"kind":"sources","before":source,"after":source},"page_size":1});
                args[side] = json!({"defines":[{"name":"ALT","expression":"1"}]});
                let first = compare_call(Some(&cache), args.clone()).0;
                assert_ne!(
                    first["inputs"][0]["revision"], first["inputs"][1]["revision"],
                    "{first}"
                );
                let second = checked_page(&cache, next_comparison(args.clone(), &first));
                let mut next = next_comparison(args, &second);
                next[changed] = if changed == side {
                    json!({})
                } else {
                    json!(100000)
                };
                let (refused, calls) = compare_call(Some(&cache), next.clone());
                assert!(reason_code(&refused, "INPUT_CHANGED"), "{refused}");
                assert_eq!(calls, 0);
                assert_eq!(refused, compare_call(None, next).0);
            }
        }
    }
}

#[test]
fn direct_calibration_edits_keep_two_independent_checked_revisions() {
    // An agent often diagnoses a draft, changes literals and compares
    // the two results. A borrowed parse must never overwrite the baseline,
    // carry its old value into the edit, or count as an exact input hit.
    for input in [text_input, map_input] {
        for (initial, value) in [
            ("0.5", "0.2"),
            ("0.5", "0.9"),
            ("0.5", "1.0"),
            ("0.5; q=0; p=0.4", "0.7; q=1; p=0.9"),
        ] {
            for tool in ["dynare_diagnose", "dynare_model_info", "dynare_expand"] {
                use crate::engine::language::expand::MODEL_MAP_BUILDS;
                let cache = store(limits(16 * 1024 * 1024, 2));
                let make = |v| {
                    input(&format!(
                        "var y; parameters p q; p={v}; model; y=p*y(-1); end;"
                    ))
                };
                let (before, after) = (make(initial), make(value));
                let original = run_call(Some(&cache), tool, info_args(before.clone())).0;
                let expected = run_call(None, tool, info_args(after.clone())).0;
                // The edit changes emitted text, but leaves both the
                // written and emitted positions of every token intact.
                MODEL_MAP_BUILDS.set(0);
                let (seen, hit, builds) = run_call(Some(&cache), tool, info_args(after.clone()));
                assert_eq!(seen, expected);
                if tool == "dynare_expand" {
                    assert_ne!(
                        seen["data"]["effective_text"],
                        original["data"]["effective_text"]
                    );
                    assert_eq!(seen["data"]["n_equations"], 1);
                }
                assert_eq!(
                    MODEL_MAP_BUILDS.get(),
                    0,
                    "remapped {initial} -> {value} with {tool}"
                );
                assert_ne!(seen, original);
                assert!(!hit);
                assert_eq!(builds, 0, "reparsed {initial} -> {value} with {tool}");
                let args = json!({"comparison":{"kind":"sources","before":before,"after":after}});
                let expected_diff = run_call(None, "dynare_compare_models", args.clone()).0;
                let (diff, hit, builds) = run_call(Some(&cache), "dynare_compare_models", args);
                assert_eq!(diff, expected_diff);
                assert!(hit);
                assert_eq!(builds, 0);
                for (source, reply) in [(after, seen), (before, original)] {
                    let (again, hit, builds) = run_call(Some(&cache), tool, info_args(source));
                    assert_eq!(again, reply);
                    assert!(hit);
                    assert_eq!(builds, 0);
                }
                let state = cache.locked();
                assert_eq!(state.slots(), 2);
                assert!(cache.charge(&state) <= cache.limits.bytes);
            }
        }
    }
}

#[test]
fn a_fork_rechecks_supplied_companions_and_cannot_publish_over_a_sibling_on_cancel() {
    // Syntax can retain companion mentions but neither file availability
    // nor the values or guards returned by another worker.
    for present in [true, false] {
        let args = |value: &str, helper| {
            let mut source = map_input(&MODEL.replace(".8", value));
            let SourceInput::Map { files, .. } = &mut source else {
                unreachable!()
            };
            if helper {
                files.insert(
                    "root_steadystate.m".into(),
                    "function y=steadystate; y=1; end".into(),
                );
            }
            info_args(source)
        };
        let cache = store(limits(16 * 1024 * 1024, 2));
        let tool = "dynare_model_info";
        let before = args(".8", present);
        let after = args(".7", !present);
        let original = run_call(Some(&cache), tool, before.clone()).0;
        let expected = run_call(None, tool, after.clone()).0;
        let pending = prepare_call(Some(&cache), tool, after.clone());
        assert_eq!(pending.parse_builds, 0);
        assert_eq!(
            pending.result.as_ref().unwrap().structured_content.as_ref(),
            Some(&expected)
        );
        assert!(cache.locked().entries.is_empty());
        let (sibling, hit, _) = run_call(Some(&cache), tool, before.clone());
        assert_eq!(sibling, original);
        assert!(!hit);
        pending.cancelled.store(true, Ordering::Relaxed);
        finish(pending);
        assert_eq!(cache.locked().slots(), 1);
        assert!(run_call(Some(&cache), tool, before).1);
        let (accepted, hit, parses) = run_call(Some(&cache), tool, after);
        assert_eq!(accepted, expected);
        assert!(!hit);
        assert_eq!(parses, 0);
    }
}

#[test]
fn literal_forks_exclude_dependent_edits_and_do_not_chain() {
    // Spelling alone is not a proof. An earlier assignment may already
    // have affected folded syntax, and a second partner could hide charge.
    for input in [text_input, map_input] {
        for (after, tail) in [
            ("2", "q=p+1;"),
            ("2", "shocks; var e=p; end;"),
            ("10", ""),
            ("p+1", ""),
            ("2", "@#define enabled = 1"),
        ] {
            let cache = store(limits(16 * 1024 * 1024, 4));
            let source = |v: &str| {
                info_args(input(&format!(
                    "var y; varexo e; parameters p q; p={v}; model; y=p+e; end;\n{tail}\n"
                )))
            };
            run_call(Some(&cache), "dynare_model_info", source("1"));
            let expected = run_call(None, "dynare_model_info", source(after)).0;
            use crate::engine::language::expand::MODEL_MAP_BUILDS;
            MODEL_MAP_BUILDS.set(0);
            let (seen, hit, builds) = run_call(Some(&cache), "dynare_model_info", source(after));
            assert!(MODEL_MAP_BUILDS.get() > 0, "stale map {after:?} {tail:?}");
            assert_eq!(seen, expected);
            assert!(!hit);
            assert!(builds > 0, "stale edit {after:?} {tail:?}");
        }

        for slots in [1, 2, 4] {
            let cache = store(limits(16 * 1024 * 1024, slots));
            for digit in 1..=5 {
                let args = info_args(input(&MODEL.replace(".8", &format!(".{digit}"))));
                let expected = run_call(None, "dynare_diagnose", args.clone()).0;
                let (result, hit, builds) = run_call(Some(&cache), "dynare_diagnose", args);
                assert_eq!(result, expected);
                assert!(!hit);
                assert_eq!(
                    builds == 0,
                    slots >= 2 && digit % 2 == 0,
                    "{slots} slots, edit {digit}"
                );
                let state = cache.locked();
                assert!(state.slots() <= slots);
                assert!(cache.charge(&state) <= cache.limits.bytes);
            }
        }
    }
}

// A comparison must neither rebuild an inspected side nor borrow the
// other side's rows, even when only a page of one scope was requested.
#[test]
fn comparison_borrows_counted_rows_from_each_checked_revision_independently() {
    use crate::engine::analysis::equations::EQUATION_FACT_BUILDS;
    for build in [text_input, map_input] {
        let source = |value| {
            build(&format!(
                "var x y; heterogeneity_dimension h; var(heterogeneity=h) a; \
             model; #m={value}; [name='first'] x=m; y=x(-1); end; \
             model(heterogeneity=h); [name='policy'] a={value}; end;"
            ))
        };
        let (a, b) = (source(1), source(2));
        for mask in 0u32..4 {
            let cache = store(limits(16 * 1024 * 1024, 4));
            for (flag, input) in [(1, &a), (2, &b)] {
                let tool = if mask & flag != 0 {
                    "dynare_equations"
                } else {
                    "dynare_model_info"
                };
                let mut args = json!({"source":input});
                if tool == "dynare_equations" {
                    args["page_size"] = json!(1);
                }
                let checked = run_call(Some(&cache), tool, args).0;
                assert_eq!(checked["outcome"]["status"], "ok", "{checked}");
            }
            let args = json!({"comparison":{"kind":"sources","before":a,"after":b}});
            let expected = run_call(None, "dynare_compare_models", args.clone()).0;
            EQUATION_FACT_BUILDS.set(0);
            let (seen, hit, builds) = run_call(Some(&cache), "dynare_compare_models", args.clone());
            assert_eq!(seen, expected, "{args}");
            assert!(hit && builds == 0, "{args}");
            assert_eq!(
                EQUATION_FACT_BUILDS.get(),
                2 - mask.count_ones() as usize,
                "{mask} {args}"
            );
        }
    }
}

#[test]
fn comparisons_of_checked_revisions_do_not_parse_either_side_again() {
    // After an agent checks the original and the edit, comparing them
    // must preserve the exact response and both reusable captures.
    for first in [text_input, map_input] {
        for second in [text_input, map_input] {
            for paged in [true, false] {
                let cache = store(Limits::default());
                let a = first("var x y z; model; x=1; y=2; z=3; end;");
                let b = second("var x y z; model; x=4; y=5; z=6; end;");
                for source in [&a, &b] {
                    let (checked, _, _) =
                        run_call(Some(&cache), "dynare_diagnose", json!({"source":source}));
                    assert_eq!(checked["outcome"]["status"], "ok");
                }
                for (before, after) in [(&a, &b), (&b, &a)] {
                    let args = json!({"comparison":{"kind":"sources","before":before,"after":after},
                        "page_size": if paged { 1 } else { 50 } });
                    let expected = run_call(None, "dynare_compare_models", args.clone()).0;
                    let (seen, hit, builds) =
                        run_call(Some(&cache), "dynare_compare_models", args.clone());
                    assert_eq!(seen, expected, "{args}");
                    assert!(hit, "{args}");
                    assert_eq!(builds, 0, "reparsed checked input {args}");
                    if paged {
                        let next = next_comparison(args.clone(), &seen);
                        checked_page(&cache, next);
                    }
                    for source in [before, after] {
                        let expected =
                            run_call(None, "dynare_model_info", json!({"source":source})).0;
                        let (result, hit, builds) =
                            run_call(Some(&cache), "dynare_model_info", json!({"source":source}));
                        assert_eq!(expected, result);
                        assert!(hit, "{source:?}");
                        assert_eq!(builds, 0, "{source:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn comparisons_recheck_warm_disk_inputs_before_reusing_either_revision() {
    // After may change between diagnosis and comparison. Both guarded
    // refusals and unguarded fresh comparisons must match a cold read.
    for changed_before in [false, true] {
        for guarded in [false, true] {
            let before = DiskFixture::new();
            let after = DiskFixture::new();
            let cache = store(Limits::default());
            let mut args = json!({"comparison":{"kind":"sources"}});
            let mut revisions = Vec::new();
            for (file, value, side, key) in [
                (&before, ".4", "before", "expected_revision_a"),
                (&after, ".5", "after", "expected_revision_b"),
            ] {
                file.write(
                    "main.mod",
                    "parameters p;\n@#include \"cal.inc\"\nvar y; model; y=p*y(-1); end;",
                );
                file.write("cal.inc", &format!("p={value};\n"));
                let input = file.input("main.mod");
                let (checked, _, _) =
                    run_call(Some(&cache), "dynare_model_info", info_args(input.clone()));
                assert_eq!(checked["outcome"]["status"], "ok");
                args["comparison"][side] = json!(input);
                revisions.push(checked["inputs"][0]["revision"].clone());
                if guarded {
                    args[key] = checked["inputs"][0]["revision"].clone();
                }
            }
            let changed = if changed_before { &before } else { &after };
            changed.write("cal.inc", "p=.6;\n");
            let expected = run_call(None, "dynare_compare_models", args.clone()).0;
            let (actual, hit, _) = run_call(Some(&cache), "dynare_compare_models", args.clone());
            assert!(hit);
            assert_eq!(actual, expected, "{args}");
            if guarded {
                assert!(reason_code(&actual, "INPUT_CHANGED"), "{actual}");
                assert_eq!(cache.locked().slots(), usize::from(changed_before));
            } else {
                // The two independently captured directories do not prove
                // correspondence between their same-named includes.
                assert_eq!(actual["outcome"]["status"], "partial");
                assert!(reason_code(&actual, "source_correspondence_unproved"));
                for (i, old) in revisions.into_iter().enumerate() {
                    assert_eq!(
                        actual["inputs"][i]["revision"] != old,
                        changed_before == (i == 0)
                    );
                }
                let (repeated, hit, builds) = run_call(Some(&cache), "dynare_compare_models", args);
                assert!(hit);
                assert_eq!(repeated, actual);
                assert_eq!(builds, 0);
            }
        }
    }
}

#[test]
fn both_charges_expire_together_and_cancelled_pairs_cannot_replace_a_sibling() {
    // Losing the second owner undercharges the store. Keeping either half
    // after eviction or cancellation could also return an unchecked model.
    for cancel in [true, false] {
        let cache = store(limits(16 * 1024 * 1024, 2));
        let args = text_comparison();
        let source = |side: &str| json!({"source":args["comparison"][side]});
        for key in ["before", "after"] {
            run_call(Some(&cache), "dynare_model_info", source(key));
        }
        let models: Vec<_> = cache
            .locked()
            .entries
            .iter()
            .map(|e| e.source.model_weak())
            .collect();
        assert!(models.iter().all(|m| m.upgrade().is_some()));
        let pending = prepare_call(Some(&cache), "dynare_compare_models", args.clone());
        assert!(cache.locked().entries.is_empty());
        if cancel {
            pending.cancelled.store(true, Ordering::Relaxed);
            let (_, hit, _) = run_call(Some(&cache), "dynare_model_info", source("after"));
            assert!(!hit);
            finish(pending);
            assert_eq!(cache.locked().slots(), 1);
            assert!(run_call(Some(&cache), "dynare_model_info", source("after")).1);
        } else {
            finish(pending);
            let state = cache.locked();
            assert_eq!(state.slots(), 2);
            let e = &state.entries[0];
            let other = e.paired.as_ref().unwrap();
            assert!(other.owner.bytes() > MODEL.len());
            assert_eq!(
                cache.charge(&state),
                cache.owner.bytes() + e.owner.bytes() + other.owner.bytes()
            );
            drop(state);
            run_call(
                Some(&cache),
                "dynare_model_info",
                info_args(text_input(MODEL)),
            );
            assert_eq!(cache.locked().slots(), 1, "pair occupied only one slot");
        }
        assert!(models.iter().all(|m| m.upgrade().is_none()));
    }
}

#[test]
fn comparison_admission_obeys_paging_and_connection_budget() {
    // Guards retaining a one-page result, expensive comparison graphs bypassing the byte limit,
    // discarding the source entry under pressure, and loss of continuation on a miss.
    let input = text_comparison();
    let eager_limits = Limits::default();
    let eager = store(eager_limits);
    let mut summary = input.clone();
    summary["sections"] = json!(["summary"]);
    compare_call(Some(&eager), summary);
    assert!(eager.locked().entries[0].comparison.is_none());
    let mut single_page = input.clone();
    single_page["page_size"] = json!(50);
    compare_call(Some(&eager), single_page);
    assert!(eager.locked().entries[0].comparison.is_none());

    let with_graph = store(eager_limits);
    let first = prepare_call(Some(&with_graph), "dynare_compare_models", input.clone());
    // Measure both admission boundaries using this allocator and this graph.
    let session = first.session.as_ref().unwrap();
    let charged = session.locked().owner.bytes();
    let after = session
        .locked()
        .candidate
        .as_mut()
        .unwrap()
        .comparison
        .as_mut()
        .unwrap()
        .after
        .take()
        .unwrap();
    drop(after);
    let graph_only = session.locked().owner.bytes();
    let graph = session
        .locked()
        .candidate
        .as_mut()
        .unwrap()
        .comparison
        .take();
    drop(graph);
    let before_only = session.locked().owner.bytes();
    let first = finish(first).0;
    assert!(charged > graph_only && graph_only > before_only);

    let partial = store(Limits {
        bytes: eager.owner.bytes() + graph_only + (charged - graph_only) / 2,
        ..eager_limits
    });
    assert_eq!(compare_call(Some(&partial), input.clone()).0, first);
    {
        let state = partial.locked();
        let comparison = state.entries[0]
            .comparison
            .as_ref()
            .expect("lost the prepared rows");
        assert!(comparison.after.is_none());
        assert!(partial.charge(&state) <= partial.limits.bytes);
    }
    let next = next_comparison(input.clone(), &first);
    reset_timings(true);
    let (second, hit, builds) = run_call(Some(&partial), "dynare_compare_models", next.clone());
    assert!(hit);
    assert_eq!(
        builds, 1,
        "only the evicted side should require a fresh parse"
    );
    assert_eq!(timings()["comparison"]["calls"].as_u64(), Some(0));
    assert_eq!(second, compare_call(None, next).0);

    let constrained = store(Limits {
        bytes: eager.owner.bytes() + before_only + (graph_only - before_only) / 2,
        ..eager_limits
    });
    let (under_budget, _) = compare_call(Some(&constrained), input.clone());
    assert_eq!(under_budget, first);
    {
        let state = constrained.locked();
        assert_eq!(state.entries.len(), 1);
        assert!(state.entries[0].comparison.is_none());
        assert!(constrained.charge(&state) <= constrained.limits.bytes);
    }
    let next = next_comparison(input, &under_budget);
    reset_timings(true);
    let (second, source_hit, _) =
        run_call(Some(&constrained), "dynare_compare_models", next.clone());
    assert!(source_hit);
    assert_eq!(timings()["comparison"]["calls"].as_u64(), Some(1));
    assert_eq!(second, compare_call(None, next).0);
}

fn info_args(input: SourceInput) -> Value {
    json!({"source":input})
}

fn run_sequence(store: Option<&Arc<Store>>, input: SourceInput) -> Vec<(Value, bool, usize)> {
    let source = serde_json::to_value(&input).unwrap();
    let common = json!({"source":source});
    let mut out = Vec::new();
    out.push(run_call(store, "dynare_model_info", common.clone()));
    let (equations, hit, builds) = run_call(
        store,
        "dynare_equations",
        json!({"source":source,"equation":{"kind":"index","scope":"aggregate","index":0}}),
    );
    let equation = equations["data"]["equations"][0]["equation_id"].clone();
    let revision = equations["inputs"][0]["revision"].clone();
    assert!(!equation.is_null() && !revision.is_null());
    assert!(
        !equations["data"]["equations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    out.push((equations, hit, builds));
    out.push(run_call(
        store,
        "dynare_expand",
        json!({"source":source,"equation":{"kind":"id","equation_id":equation},"expected_revision":revision}),
    ));
    assert!(
        !out[2].0["data"]["navigation"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    out.push(run_call(
        store,
        "dynare_symbol_info",
        json!({"source":source,"symbol":{"kind":"name","name":"rho"},"sections":["definition","metadata"]}),
    ));
    out.push(run_call(store, "dynare_diagnose", common));
    out
}

fn store(limits: Limits) -> Arc<Store> {
    Store::new(limits, false)
}

fn limits(bytes: usize, entries: usize) -> Limits {
    Limits {
        bytes,
        entries,
        ..Limits::default()
    }
}

struct DiskFixture(std::path::PathBuf);

impl DiskFixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let path = std::env::temp_dir().join(format!(
            "dygnosis-retention-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }

    fn input(&self, root: &str) -> SourceInput {
        SourceInput::Disk {
            root: self.0.join(root).to_string_lossy().into_owned(),
            include_dirs: Vec::new(),
            owner_roots: Vec::new(),
        }
    }
}

impl Drop for DiskFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn reason_code(value: &Value, code: &str) -> bool {
    value["outcome"]["reasons"]
        .as_array()
        .is_some_and(|reasons| reasons.iter().any(|reason| reason["code"] == code))
}

#[test]
fn completed_text_and_map_sequences_match_uncached_results_and_skip_parse_on_hits() {
    // Guards cached Workspace reuse across MCP tools without changing any canonical result.
    for input in [text_input(MODEL), map_input(MODEL)] {
        let expected = run_sequence(None, input.clone());
        let cache = store(limits(16 * 1024 * 1024, 4));
        let actual = run_sequence(Some(&cache), input);
        assert_eq!(actual.len(), expected.len());
        for (value, _, _) in &actual {
            assert_eq!(value["outcome"]["status"], "ok");
            assert!(
                !value["coverage"].is_null(),
                "request omitted coverage facts"
            );
        }
        for (index, ((value, hit, builds), (reference, _, _))) in
            actual.iter().zip(&expected).enumerate()
        {
            assert_eq!(
                value, reference,
                "canonical response at sequence step {index}"
            );
            assert_eq!(*hit, index != 0, "hit at sequence step {index}");
            if index > 0 {
                assert_eq!(*builds, 0, "reused analysis reparsed at step {index}");
            }
        }
        assert_eq!(cache.locked().entries.len(), 1);
    }
}

// A second selector must use the same checked facts while still projecting its
// own rows, even after the previous request's cancellation flag has been set.
#[test]
fn projections_share_only_the_current_snapshots_checked_facts() {
    for build in [text_input, map_input] {
        for text in [MODEL, "var y; parameters rho; model; y=rho; end;"] {
            let cache = store(limits(16 * 1024 * 1024, 4));
            let input = build(text);
            for (tool, arguments, counter, builds) in [
                (
                    "dynare_symbol_info",
                    json!({"source":input,"symbol":{"kind":"name","name":"rho"},"sections":["definition"]}),
                    "semantic_captures",
                    1,
                ),
                (
                    "dynare_diagnose",
                    json!({"source":input}),
                    "origin_checks",
                    1,
                ),
                (
                    "dynare_symbol_info",
                    json!({"source":input,"symbol":{"kind":"name","name":"y"},"sections":["references","metadata"]}),
                    "semantic_captures",
                    0,
                ),
                (
                    "dynare_diagnose",
                    json!({"source":input, "severity":"WARNING"}),
                    "origin_checks",
                    0,
                ),
            ] {
                let expected = run_call(None, tool, arguments.clone()).0;
                reset_work();
                let (actual, _, _) = run_call(Some(&cache), tool, arguments);
                assert_eq!(actual, expected);
                assert_eq!(work()[counter], builds, "{tool}: {text}");
            }
        }
    }
}

#[test]
fn assignment_pages_and_symbols_share_one_trace_per_checked_revision() {
    // A continuation or a different symbol used to evaluate every assignment
    // again. Even a width-preserving calibration edit needs a new trace.
    for build in [text_input, map_input] {
        let cache = store(limits(16 * 1024 * 1024, 4));
        for (literal, doubled) in [("0.5", 1.0), ("0.7", 1.4)] {
            let source = build(&format!(
                "parameters rho beta; rho={literal}; beta=rho*2; rho=beta+1; var y; model; y=rho; end;"
            ));
            let mut page = json!({"source":source, "sections":["assignments"], "page_size":1});
            for (index, expected) in [doubled / 2.0, doubled, doubled + 1.0]
                .into_iter()
                .enumerate()
            {
                let cold = run_call(None, "dynare_model_info", page.clone()).0;
                reset_work();
                let (actual, _, _) = run_call(Some(&cache), "dynare_model_info", page.clone());
                assert_eq!(actual, cold);
                assert_eq!(
                    actual["data"]["assignments"][0]["value"], expected,
                    "{actual}"
                );
                assert_eq!(work()["assignment_traces"], usize::from(index == 0));
                page["continuation"] = actual["selection"]["continuation"].clone();
                page["expected_revision"] = actual["inputs"][0]["revision"].clone();
            }
            let args = json!({"source":source, "symbol":{"kind":"name","name":"beta"}, "sections":["assignments"]});
            let cold = run_call(None, "dynare_symbol_info", args.clone()).0;
            reset_work();
            let (actual, _, _) = run_call(Some(&cache), "dynare_symbol_info", args);
            assert_eq!(actual, cold);
            assert_eq!(
                actual["data"]["binding"]["assignment_values"][0]["value"], doubled,
                "{actual}"
            );
            assert_eq!(work()["assignment_traces"], 0);
        }
    }
}

#[test]
fn diagnose_then_actions_checks_only_the_proposed_revision() {
    // Discovery and no-op bulk repair repeated the whole diagnostic pass.
    // A real repair must still check its proposed bytes and never publish
    // those proposed facts as a diagnosis of the unchanged request.
    for build in [text_input, map_input] {
        for (text, repairs) in [(MODEL, false), ("var y;\nmodel;\ny=1\nend;\n", true)] {
            let cache = store(limits(16 * 1024 * 1024, 4));
            let input = build(text);
            let original = run_call(Some(&cache), "dynare_diagnose", json!({"source":input})).0;
            for mode in [
                json!({"action_kind":"diagnostic_fix"}),
                json!({"fixes":true}),
                json!({"fixes":true,"code":"E001"}),
            ] {
                let mut args = mode.clone();
                args["source"] = json!(input);
                let expected = run_call(None, "dynare_actions", args.clone()).0;
                reset_work();
                let (actual, hit, _) = run_call(Some(&cache), "dynare_actions", args);
                assert!(hit, "{mode} {text}");
                assert_eq!(actual, expected);
                if mode["fixes"] == true {
                    assert_eq!(actual["proposal"].is_object(), repairs, "{actual}");
                }
                assert_eq!(
                    work()["origin_checks"],
                    u32::from(repairs),
                    "{mode} {text} {:?}",
                    work()
                );
                assert_eq!(
                    run_call(Some(&cache), "dynare_diagnose", json!({"source":input})).0,
                    original
                );
            }
        }
    }
}

#[test]
fn both_calibration_revisions_resolve_their_own_symbol_and_ranges() {
    // An index shared by paired captures cannot keep an earlier value,
    // revision-bound ID or source range when a reference moves.
    use crate::engine::analysis::symbols::ORDINARY_SITE_BUILDS;
    for build in [text_input, map_input] {
        let args = |value, rhs| {
            json!({
                "source":build(&format!("var y; parameters p q; p={value}; q=1; model; y={rhs}*y(-1); end;")),
                "symbol":{"kind":"name","name":"p"},
                "sections":["definition","references","metadata"]
            })
        };
        for (edited, rebuild) in [
            (args("0.9", "p"), false),
            (args("0.9", "p+q"), true),
            (args("0.9", "q"), true),
        ] {
            let cache = store(limits(16 * 1024 * 1024, 2));
            let name = "dynare_symbol_info";
            let first = args("0.1", "p");
            let prior = run_call(Some(&cache), name, first.clone()).0;
            assert_eq!(prior["outcome"]["status"], "ok", "{prior}");
            let fresh = run_call(None, name, edited.clone()).0;
            ORDINARY_SITE_BUILDS.set(0);
            let (current, hit, _) = run_call(Some(&cache), name, edited.clone());
            assert!(!hit);
            assert_eq!(current, fresh);
            assert_ne!(current, prior);
            assert_eq!(ORDINARY_SITE_BUILDS.get(), usize::from(rebuild), "{edited}");
            assert_eq!(run_call(Some(&cache), name, first).0, prior);
        }
    }
}

#[test]
fn calibration_edits_can_share_counted_equations_but_must_project_each_revision() {
    // One selected row populates the whole checked collection. A new
    // parameter value cannot move those rows. A different lag, source
    // layout or block must not inherit the old timing or positions.
    use crate::engine::analysis::equations::EQUATION_FACT_BUILDS;
    for build in [text_input, map_input] {
        for block in [
            "",
            "heterogeneity_dimension h; var(heterogeneity=h) a; model(heterogeneity=h); a=p; end;",
        ] {
            let make = |v, lag, suffix| {
                build(&format!(
                    "var y z; parameters p; p={v}; model; #m=p; [name='first'] y=m; [name='next'] z=y({lag}); end; {block}{suffix}"
                ))
            };
            let before = make("0.5", "-1", "");
            for (after, independent) in [
                (make("0.8", "-1", ""), false),
                (make("0.8", "+1", ""), true),
                (make("0.89", "-1", ""), true),
                (make("0.8", "-1", " model; y=z; end;"), true),
            ] {
                let cache = store(limits(16 * 1024 * 1024, 2));
                let tool = "dynare_equations";
                let first = json!({"source":before,"page_size":1});
                let prior = run_call(Some(&cache), tool, first.clone()).0;
                assert_eq!(prior["outcome"]["status"], "ok", "{prior}");
                let args = info_args(after);
                let expected = run_call(None, tool, args.clone()).0;
                EQUATION_FACT_BUILDS.set(0);
                let (seen, hit, _) = run_call(Some(&cache), tool, args.clone());
                assert_eq!(seen, expected, "{args}");
                assert_ne!(
                    seen["inputs"][0]["revision"],
                    prior["inputs"][0]["revision"]
                );
                assert!(!hit);
                assert_eq!(
                    EQUATION_FACT_BUILDS.get(),
                    usize::from(independent),
                    "{args}"
                );
                assert_eq!(run_call(Some(&cache), tool, first).0, prior);
                let state = cache.locked();
                assert!(cache.charge(&state) <= cache.limits.bytes);
            }
        }
    }
}

#[test]
fn repeated_equation_selectors_share_typed_rows_only_with_unchanged_equations() {
    use crate::engine::analysis::equations::EQUATION_FACT_BUILDS;
    for build in [text_input, map_input] {
        let cache = store(limits(16 * 1024 * 1024, 4));
        for c in ["1", "2"] {
            let input = build(&format!(
                "var y z; model; #m={c}; [name='first'] y=m; [name='next'] z=y; end;"
            ));
            for (selector, builds) in [
                (json!({"page_size":1}), 1),
                (json!({"name":"next"}), 0),
                (json!({"symbol":{"kind":"name","name":"m"}}), 0),
                (json!({"name":"absent"}), 0),
            ] {
                let mut args = selector;
                args["source"] = json!(input);
                let expected = run_call(None, "dynare_equations", args.clone()).0;
                EQUATION_FACT_BUILDS.set(0);
                let actual = run_call(Some(&cache), "dynare_equations", args.clone()).0;
                assert_eq!(actual, expected, "{args}");
                assert_eq!(EQUATION_FACT_BUILDS.get(), builds, "{args}");
            }
        }
    }
}

#[test]
fn ledger_counts_model_storage_and_rejects_oversized_retention_without_changing_results() {
    // Guards admission using allocated analysis bytes rather than source text length.
    let input = text_input(MODEL);
    let cache = store(limits(16 * 1024 * 1024, 1));
    let (cached, _, _) = run_call(Some(&cache), "dynare_model_info", info_args(input.clone()));
    let entry_bytes = cache.locked().entries[0].owner.bytes();
    assert!(
        entry_bytes > MODEL.len(),
        "ledger counted only the source payload"
    );

    let refused = store(limits(1, 1));
    let expected = run_call(None, "dynare_model_info", info_args(input.clone())).0;
    let (first, hit, _) = run_call(
        Some(&refused),
        "dynare_model_info",
        info_args(input.clone()),
    );
    assert_eq!(first, expected);
    assert!(!hit);
    assert!(refused.locked().entries.is_empty());
    let (second, hit, builds) = run_call(Some(&refused), "dynare_model_info", info_args(input));
    assert_eq!(second, expected);
    assert!(!hit);
    assert!(builds > 0, "oversized result was retained");
    assert!(refused.locked().entries.is_empty());
    assert_eq!(cached, expected);
}

#[test]
fn byte_budget_evicts_a_real_entry_and_releases_its_model() {
    // Guards eviction when two individually admissible allocated entries exceed the byte budget.
    let staging = store(limits(usize::MAX, 4));
    run_call(
        Some(&staging),
        "dynare_model_info",
        info_args(text_input("var a; model; a=0; end;")),
    );
    run_call(
        Some(&staging),
        "dynare_model_info",
        info_args(text_input("var b; model; b=1; end;")),
    );
    let (entry_a, entry_b) = {
        let mut state = staging.locked();
        (state.entries.remove(0), state.entries.remove(0))
    };
    let weak_a = entry_a.source.model_weak();
    let bytes_a = entry_a.owner.bytes();
    let bytes_b = entry_b.owner.bytes();

    let mut bounded = store(limits(usize::MAX, 4));
    let root_bytes = bounded.owner.bytes();
    let byte_budget = root_bytes.saturating_add(bytes_a.max(bytes_b));
    Arc::get_mut(&mut bounded).unwrap().limits.bytes = byte_budget;
    assert!(bounded.publish(entry_a));
    assert!(bounded.publish(entry_b));
    assert_eq!(bounded.locked().entries.len(), 1);
    assert!(
        weak_a.upgrade().is_none(),
        "byte eviction kept the old model alive"
    );
    let state = bounded.locked();
    assert!(state.entries[0].owner.bytes() <= bytes_a.max(bytes_b));
    assert!(bounded.charge(&state) <= byte_budget);
}

#[test]
fn entry_limit_evicts_least_recently_used_model_and_releases_its_owner() {
    // Guards the entry-count bound, LRU recency refresh, and Arc release on eviction.
    let cache = store(limits(16 * 1024 * 1024, 2));
    let model_a = "var a; model; a=0; end;";
    let model_b = "var b; model; b=1; end;";
    let model_c = "var c; model; c=2; end;";
    run_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(model_a)),
    );
    run_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(model_b)),
    );
    let (weak_a, weak_b) = {
        let state = cache.locked();
        (
            state.entries[0].source.model_weak(),
            state.entries[1].source.model_weak(),
        )
    };
    assert!(
        run_call(
            Some(&cache),
            "dynare_model_info",
            info_args(text_input(model_a))
        )
        .1
    );
    run_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(model_c)),
    );
    assert_eq!(cache.locked().entries.len(), 2);
    assert!(
        weak_a.upgrade().is_some(),
        "recently used model was evicted"
    );
    assert!(
        weak_b.upgrade().is_none(),
        "least recently used model remained live"
    );
}

#[test]
fn independent_connection_stores_do_not_share_entries_or_models() {
    // Guards connection ownership: equal source keys in another connection remain cold.
    let first_store = store(limits(16 * 1024 * 1024, 2));
    let second_store = store(limits(16 * 1024 * 1024, 2));
    let input = text_input(MODEL);
    run_call(
        Some(&first_store),
        "dynare_model_info",
        info_args(input.clone()),
    );
    let first_model = first_store.locked().entries[0].source.model_weak();
    let (_, hit, builds) = run_call(Some(&second_store), "dynare_model_info", info_args(input));
    let second_model = second_store.locked().entries[0].source.model_weak();
    assert!(!hit);
    assert!(builds > 0);
    assert!(!first_model.ptr_eq(&second_model));
}

#[tokio::test]
async fn idle_reaper_expires_without_a_request_and_close_rejects_late_publication() {
    // Guards timer-driven expiry and prevents a worker finishing after disconnect from republishing.
    let connection = Connection::new(
        Limits {
            bytes: 16 * 1024 * 1024,
            entries: 2,
            idle: Duration::from_millis(20),
        },
        false,
    );
    let cache = connection.store();
    run_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(MODEL)),
    );
    assert_eq!(cache.locked().entries.len(), 1);

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        cache.locked().entries.is_empty(),
        "expiry required another request"
    );
    let (_, hit, _) = run_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(MODEL)),
    );
    assert!(!hit, "expired analysis was still reusable");

    let pending = prepare_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input("var z; model; z=3; end;")),
    );
    let pending_session = pending.session.as_ref().unwrap();
    assert!(pending_session.locked().candidate.is_some());
    drop(connection);
    assert!(cache.locked().closed);
    assert!(cache.locked().entries.is_empty());
    pending_session.finish(&pending.result, &pending.cancelled);
    assert!(
        cache.locked().entries.is_empty(),
        "late completion republished after close"
    );
}

#[test]
fn cancelled_request_does_not_publish_completed_source() {
    // Guards cancellation between analysis completion and cache publication.
    let cache = store(limits(16 * 1024 * 1024, 1));
    let pending = prepare_call(
        Some(&cache),
        "dynare_model_info",
        info_args(text_input(MODEL)),
    );
    pending.cancelled.store(true, Ordering::Relaxed);
    pending
        .session
        .as_ref()
        .unwrap()
        .finish(&pending.result, &pending.cancelled);
    assert!(cache.locked().entries.is_empty());
}

#[test]
fn disk_missing_include_change_refuses_old_revision_then_reads_new_facts() {
    // Guards negative lookup candidates: a newly created include cannot reuse stale cached model facts.
    let fixture = DiskFixture::new();
    fixture.write(
        "root.mod",
        "@#include \"child.inc\"\nvar y; model; y=beta*y(-1); end;",
    );
    let input = fixture.input("root.mod");
    let cache = store(limits(16 * 1024 * 1024, 2));
    let (before, _, _) = run_call(Some(&cache), "dynare_model_info", info_args(input.clone()));
    assert_eq!(before["outcome"]["status"], "partial");
    let old_revision = before["inputs"][0]["revision"].clone();
    assert!(!cache.locked().entries.is_empty());

    fixture.write("child.inc", "parameters beta;\n");
    let stale = json!({"source":input,"expected_revision":old_revision});
    let (refused, hit, _) = run_call(Some(&cache), "dynare_model_info", stale);
    assert!(hit, "test did not check out the old cached result");
    assert_eq!(refused["outcome"]["status"], "refused");
    assert!(reason_code(&refused, "INPUT_CHANGED"));
    assert!(
        cache.locked().entries.is_empty(),
        "stale entry was republished"
    );

    let (fresh, _, _) = run_call(Some(&cache), "dynare_model_info", info_args(input.clone()));
    let uncached = run_call(None, "dynare_model_info", info_args(input)).0;
    assert_eq!(fresh, uncached, "fresh read differs from uncached analysis");
    assert_ne!(fresh["inputs"][0]["revision"], old_revision);
    assert_eq!(fresh["outcome"]["status"], "ok");
}

#[test]
fn source_structure_inspection_matches_uncached_result_and_rejects_a_racing_edit() {
    // Guards source inspection after warm reuse and blocks publication when its guarded root changes mid-capture.
    let fixture = DiskFixture::new();
    fixture.write("root.mod", MODEL);
    let input = fixture.input("root.mod");
    let cache = store(limits(16 * 1024 * 1024, 2));
    let (warm, _, _) = run_call(Some(&cache), "dynare_model_info", info_args(input.clone()));
    let old_revision = warm["inputs"][0]["revision"].clone();
    let inspect = json!({"source":input,"sections":["source_structure"]});
    let (cached_inspection, hit, _) = run_call(Some(&cache), "dynare_model_info", inspect.clone());
    let uncached_inspection = run_call(None, "dynare_model_info", inspect.clone()).0;
    assert!(
        hit,
        "source inspection did not use the warm completed analysis"
    );
    assert_eq!(cached_inspection, uncached_inspection);
    assert!(cached_inspection["data"]["source_structure"].is_object());

    let path = fixture.0.join("root.mod");
    let race_path = path.clone();
    let race_args =
        json!({"source":input,"sections":["source_structure"],"expected_revision":old_revision});
    let (raced, hit, _) = source::with_capture_hook(
        source::CaptureBoundary::SourceStructure,
        move || std::fs::write(race_path, "var y; model; y=1; end;\n").unwrap(),
        || run_call(Some(&cache), "dynare_model_info", race_args),
    );
    assert!(hit, "race did not check out the retained source");
    assert_eq!(raced["outcome"]["status"], "refused");
    assert!(reason_code(&raced, "INPUT_CHANGED"));
    assert!(
        cache.locked().entries.is_empty(),
        "racing input facts were published"
    );
}

#[test]
fn inactive_include_declaration_hover_reuses_its_source_only_cache() {
    // Guards a warm include declaration hover avoiding another parser build while preserving effective output.
    let input = SourceInput::Map {
        root: "root.mod".into(),
        files: std::collections::BTreeMap::from([
            (
                "root.mod".into(),
                "@#if 1\nvar mu_cngdp (long_name='Active consumption');\nmodel;\nmu_cngdp=0;\nend;\n@#else\n@#include \"nested/parameters_initial.inc\"\nmodel;\ny=mu_cngdp(1);\ny=pac_expectation(pm)+temp;\nend;\n@#endif\n".into(),
            ),
            (
                "nested/parameters_initial.inc".into(),
                "var mu_cngdp $C$ (long_name='Dormant consumption'); parameters beta; pac_model(model_name=pm,discount=beta); model; #temp=mu_cngdp; end;\n".into(),
            ),
        ]),
        root_text: None,
        include_dirs: Vec::new(),
        owner_roots: Vec::new(),
    };
    let source = serde_json::to_value(&input).unwrap();
    let query = json!({"source":source,"view":"source","symbol":{"kind":"target","file":"root.mod","line":9,"column":5}});
    let effective_query = json!({"source":source});
    let cache = store(limits(64 * 1024 * 1024, 1));
    let expected_effective = run_call(None, "dynare_model_info", effective_query.clone()).0;

    let (cold, cold_hit, cold_builds) = run_call(Some(&cache), "dynare_symbol_info", query.clone());
    assert!(!cold_hit);
    assert_eq!(
        cold["data"]["candidates"].as_array().unwrap().len(),
        1,
        "{cold}"
    );
    assert_eq!(
        cold["data"]["candidates"][0]["long_name"], "Dormant consumption",
        "{cold}"
    );
    assert_eq!(cold["data"]["candidates"][0]["tex_name"], "C", "{cold}");

    let (warm, warm_hit, warm_builds) = run_call(Some(&cache), "dynare_symbol_info", query);
    assert!(warm_hit, "warm include declaration query missed retention");
    assert_eq!(warm, cold);
    assert_eq!(warm_builds, 0, "warm declaration hover rebuilt a parser");
    assert!(cold_builds > 0, "cold request did not exercise parser work");

    let use_line = "y=pac_expectation(pm)+temp;";
    for (name, kind, expression) in [
        ("pm", "pac_model", None),
        ("temp", "model_local_variable", Some("mu_cngdp")),
    ] {
        let args = json!({"source":source,"view":"source","symbol":{"kind":"target","line":10,"column":use_line.find(name).unwrap()+1}});
        let (result, hit, builds) = run_call(Some(&cache), "dynare_symbol_info", args.clone());
        assert!(hit);
        assert_eq!(builds, 0, "typed/local lookup rebuilt written facts");
        assert_eq!(
            result["data"]["candidates"][0]["written_kind"], kind,
            "{result}"
        );
        if let Some(expression) = expression {
            assert_eq!(
                result["data"]["candidates"][0]["expression"], expression,
                "{result}"
            );
        }
        let (again, hit, builds) = run_call(Some(&cache), "dynare_symbol_info", args);
        assert!(hit);
        assert_eq!(builds, 0);
        assert_eq!(again, result);
    }

    let (actual_effective, effective_hit, _) =
        run_call(Some(&cache), "dynare_model_info", effective_query);
    assert!(effective_hit);
    assert_eq!(actual_effective, expected_effective);
}

#[test]
fn cancelled_checkout_does_not_block_a_sibling_or_replace_its_entry() {
    // Guards that a checked-out entry holds no store lock during analysis and cannot erase a sibling publish on cancellation.
    let cache = store(limits(16 * 1024 * 1024, 2));
    let input = text_input(MODEL);
    run_call(Some(&cache), "dynare_model_info", info_args(input.clone()));
    let cancellation = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancellation);
    let worker_store = Arc::clone(&cache);
    let worker_input = input.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (worker_tx, worker_rx) = std::sync::mpsc::channel();
    let (sibling_tx, sibling_rx) = std::sync::mpsc::channel();

    std::thread::scope(|threads| {
        threads.spawn(move || {
            let call = source::with_capture_hook(
                source::CaptureBoundary::AnalysisMetadata,
                move || {
                    ready_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                },
                || {
                    prepare_call_with_cancelled(
                        Some(&worker_store),
                        "dynare_model_info",
                        info_args(worker_input),
                        worker_cancel,
                    )
                },
            );
            let hit = call.hit;
            if let Some(session) = &call.session {
                session.finish(&call.result, &call.cancelled);
            }
            worker_tx.send((hit, call.result.is_err())).unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let sibling_store = Arc::clone(&cache);
        let sibling_input = input.clone();
        threads.spawn(move || {
            sibling_tx
                .send(run_call(
                    Some(&sibling_store),
                    "dynare_model_info",
                    info_args(sibling_input),
                ))
                .unwrap();
        });
        let sibling = sibling_rx.recv_timeout(Duration::from_secs(5));
        cancellation.store(true, Ordering::Relaxed);
        release_tx.send(()).unwrap();
        let worker = worker_rx.recv_timeout(Duration::from_secs(5));

        let sibling = sibling.expect("sibling request blocked behind a cache checkout");
        let worker = worker.expect("cancelled worker did not finish after release");
        assert!(!sibling.1, "sibling unexpectedly hit the checked-out entry");
        assert_eq!(sibling.0["outcome"]["status"], "ok");
        assert!(worker.0, "worker did not start from the cached entry");
        assert!(worker.1, "cancelled worker returned an analysis result");
        let state = cache.locked();
        assert_eq!(state.entries.len(), 1);
        assert_eq!(
            state.entries[0].key,
            fingerprint(&input, &RequestControl::default(), None).unwrap()
        );
    });
}

#[test]
fn repeated_companion_queries_reuse_sites_but_recheck_current_files() {
    // A hit used to re-expand the whole document just to find the same
    // command options. Files and missing candidates must still be observed.
    use crate::engine::workspace::companion::SITE_SCANS;
    let text = "@#for i in 1:8\nvar x@{i};\n@#endfor\nmodel;\n@#for i in 1:8\nx@{i}=1;\n@#endfor\nend;\nsteady;\n";
    let disk = DiskFixture::new();
    disk.write("root.mod", text);
    for input in [map_input(text), disk.input("root.mod")] {
        let cache = store(limits(16 * 1024 * 1024, 4));
        let mut previous = None;
        for (i, body) in [None, None, Some("a"), Some("b"), None]
            .into_iter()
            .enumerate()
        {
            if let Some(body) = body {
                disk.write("root_steadystate.m", body);
            } else if i > 1 {
                std::fs::remove_file(disk.0.join("root_steadystate.m")).unwrap();
            }
            let args = info_args(input.clone());
            let fresh = run_call(None, "dynare_model_info", args.clone()).0;
            SITE_SCANS.set(0);
            crate::engine::workspace::ROOT_SNAPSHOTS.set(0);
            crate::engine::workspace::INPUT_REVISION_CHECKS.set(0);
            let (cached, hit, _) = run_call(Some(&cache), "dynare_model_info", args);
            assert_eq!(cached, fresh, "step {i}");
            if i == 1 {
                assert!(hit);
                assert_eq!(
                    crate::engine::workspace::ROOT_SNAPSHOTS.get(),
                    1,
                    "rebuilt an unchanged retention entry after the request copy"
                );
                assert_eq!(
                    SITE_SCANS.get(),
                    0,
                    "re-expanded a retained model for companion sites"
                );
                assert_eq!(
                    crate::engine::workspace::INPUT_REVISION_CHECKS.get(),
                    1,
                    "metadata and the retained configuration repeated the same owner acquisition"
                );
            }
            let revision = cached["inputs"][0]["revision"].as_str().unwrap().to_owned();
            if let Some(old) = previous {
                assert_eq!(
                    revision != old,
                    i > 1 && matches!(input, SourceInput::Disk { .. })
                );
            }
            previous = Some(revision);
        }
    }
}
