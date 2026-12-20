//! Exercise canonical discovery and agent workflows over real stdio.
#![cfg(feature = "mcp-reuse")]
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

#[path = "support/files.rs"]
mod files;
use files::Files;

struct Wire {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
}
impl Wire {
    fn new(edition: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dygnosis-mcp"));
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut wire = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            id: 0,
        };
        let initialized=wire.request("initialize",json!({"protocolVersion":edition,"capabilities":{},"clientInfo":{"name":"canonical-workflow-test","version":"1"}}));
        assert!(initialized["result"].is_object());
        wire.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        wire
    }
    fn send(&mut self, message: Value) {
        writeln!(self.input, "{message}").unwrap();
        self.input.flush().unwrap();
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        loop {
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0, "MCP exited");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }
    fn call(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":args}))
    }
    fn result(&mut self, name: &str, args: Value) -> Value {
        let response = self.call(name, args);
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }
    fn data(&mut self, name: &str, args: Value) -> Value {
        let result = self.result(name, args);
        let parsed: Value = serde_json::from_str(
            result["content"].as_array().unwrap().last().unwrap()["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(result["structuredContent"], parsed);
        assert_eq!(parsed["schema_version"], 3);
        parsed
    }
}
impl Drop for Wire {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
const MODEL: &str = "var y; varexo e; parameters a; a=.5; model; [name='eq'] y=a*y(-1)+e; end;";
fn source() -> Value {
    json!({"kind":"text","text":MODEL})
}

// Index pages must partition the selected forms in reference order. In
// particular a one-row page is not an exact match with its own nested budget.
#[test]
fn syntax_pages_preserve_order_counts_and_context_across_page_sizes() {
    use dygnosis::catalog::syntax::records;

    let mut wire = Wire::new("2025-06-18");
    for kind in ["macro_directive", "declaration", "block"] {
        let expected: Vec<_> = records().iter().filter(|row| row.kind == kind).collect();
        for size in [1, 3, expected.len() - 1, expected.len() + 1] {
            let mut args = json!({"kind":kind.to_uppercase(),"page_size":size});
            for (page_index, chunk) in expected.chunks(size).enumerate() {
                let page = wire.data("dynare_syntax", args.clone());
                let rows = page["data"]["forms"].as_array().unwrap();
                let meta = &page["selection"]["collections"]["forms"];
                assert_eq!(meta["offset"], page_index * size, "{args}");
                assert_eq!(meta["available_matches"], expected.len(), "{args}");
                assert_eq!(meta["returned_count"], chunk.len(), "{args}");
                assert_eq!(rows.len(), chunk.len(), "{args}");
                for (row, expected) in rows.iter().zip(chunk) {
                    assert_eq!(row["id"], expected.id, "{args}");
                    assert_eq!(row["contexts"], json!(expected.contexts), "{args}");
                    assert_eq!(row["option_count"], expected.options.len(), "{args}");
                    assert!(row.get("options").is_none(), "{args}");
                }
                let token = &page["selection"]["continuation"];
                assert_eq!(token.is_null(), (page_index + 1) * size >= expected.len());
                args["continuation"] = token.clone();
            }
        }
    }
}

// Guards a server advertising consolidation but still accepting old wrappers
// or silently returning old/new defaults under the same negotiated protocol.
#[test]
fn diagnostic_pages_keep_exact_file_names_columns_ids_and_unfiltered_totals() {
    let mut wire = Wire::new("2025-06-18");
    for prefix in ["", "/* α🚲 */ ", "% 注释\r\n /* 界 */ "] {
        let included = format!("{prefix}parameters p1 p2 p3 p4 p5;");
        let input = json!({"kind":"map","root":"main.mod","files":{
            "main.mod":"var y;\n@#include \"names.inc\"\nmodel; y=1; end;",
            "names.inc":included
        }});
        let full = wire.data("dynare_diagnose", json!({"source": input, "page_size":100}));
        let expected: Vec<_> = full["data"]["roots"][0]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["code"] == "W010")
            .cloned()
            .collect();
        assert_eq!(expected.len(), 5, "{full}");
        for (index, row) in expected.iter().enumerate() {
            let needle = format!("p{}", index + 1);
            let before = &included[..included.find(&needle).unwrap()];
            let column = before.rsplit('\n').next().unwrap().chars().count() + 1;
            assert_eq!(row["file"], "names.inc");
            assert_eq!(row["line"], before.lines().count());
            assert_eq!(row["column"], column, "{row}");
            assert_eq!(row["end_column"], column + needle.len());
        }
        for size in [1, 2, 4, 9] {
            let mut args = json!({"source":input,"code":"W010","file":"names.inc","severity":"WARNING","page_size":size});
            for (index, chunk) in expected.chunks(size).enumerate() {
                let page = wire.data("dynare_diagnose", args.clone());
                let meta = &page["selection"]["collections"]["diagnostics:main.mod"];
                assert_eq!(meta["offset"], index * size);
                assert_eq!(meta["total_matches"], expected.len());
                assert_eq!(page["data"]["summary"], full["data"]["summary"]);
                assert_eq!(
                    page["data"]["roots"][0]["diagnostics"],
                    json!(chunk),
                    "{args}"
                );
                args["continuation"] = page["selection"]["continuation"].clone();
                args["expected_revision"] = page["data"]["root_revisions"]["main.mod"].clone();
                assert_eq!(
                    args["continuation"].is_null(),
                    (index + 1) * size >= expected.len()
                );
            }
        }
    }
}

#[test]
fn stored_fix_selectors_are_valid_only_for_the_exact_diagnosed_input() {
    let mut wire = Wire::new("2025-06-18");
    for newline in ["\n", "\r\n", "\r"] {
        for before in ["", "/* α🚲 */ "] {
            for (value, edited) in [(".5", ".7"), ("21", "12")] {
                let text = format!(
                    "var y; parameters a;{newline}{before}a={value}{newline}model; y=a; end;"
                );
                let source = json!({"kind":"text","text":text});
                let page = wire.data(
                    "dynare_diagnose",
                    json!({"source":source,"code":"E001","page_size":1}),
                );
                let row = &page["data"]["roots"][0]["diagnostics"][0];
                let mut args = row["fix_selector"].clone();
                assert!(args.is_object(), "{text} {page}");
                assert_eq!(args["diagnostic_ids"][0], row["diagnostic_id"]);
                args["source"] = source;
                let result = wire.data("dynare_actions", args.clone());
                assert!(result["proposal"].is_object(), "{text} {result}");
                args["source"]["text"] = json!(text.replace(value, edited));
                let stale = wire.data("dynare_actions", args);
                assert!(stale["proposal"].is_null(), "{stale}");
                assert_eq!(
                    stale["outcome"]["reasons"][0]["code"], "INPUT_CHANGED",
                    "{stale}"
                );
            }
        }
    }
}

// An agent must be able to discover the paging and edit fields it actually
// receives. A UTF-16 or byte column can replace a different identifier.
#[test]
fn advertised_collections_and_edit_guards_match_usable_wire_results() {
    let mut wire = Wire::new("2025-06-18");
    let list = wire.request("tools/list", json!({}));
    let guidance = |tool: &str, property: &str| {
        let item = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == tool)
            .unwrap();
        item["outputSchema"]["properties"][property]["description"]
            .as_str()
            .unwrap()
    };
    let explains = |description: &str, result: &Value, fields: &[&str]| {
        for field in fields {
            assert!(result.get(field).is_some(), "missing {field} in {result}");
            assert!(
                description
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|word| word == *field),
                "undocumented {field} in {description}"
            );
        }
    };
    let paging = guidance("dynare_model_info", "selection");
    let proposal = guidance("dynare_rename", "proposal");
    for (newline, prefix) in [("\n", ""), ("\r\n", "/* α🚲 */ "), ("\r", "/* 物価 */ ")] {
        for name in ["a", "beta_2"] {
            let render = |id: &str| {
                format!(
                    "% {name}{newline}{prefix}var y; parameters {id}; {id}=0.5; model; y={id}; end;"
                )
            };
            let text = render(name);
            let source = json!({"kind":"text","text":text});
            for size in [1, 2, 3] {
                let mut args = json!({"source":source,"sections":["declarations"],"detail":"compact","page_size":size});
                for (index, expected) in ["y", name].chunks(size).enumerate() {
                    let page = wire.data("dynare_model_info", args.clone());
                    let selection = &page["selection"];
                    explains(paging, selection, &["collections", "continuation"]);
                    let counts = &selection["collections"]["declarations"];
                    explains(
                        paging,
                        counts,
                        &[
                            "returned_count",
                            "available_matches",
                            "total_matches",
                            "offset",
                        ],
                    );
                    assert_eq!(counts["returned_count"], expected.len());
                    assert_eq!(counts["available_matches"], 2);
                    assert_eq!(counts["total_matches"], 2);
                    assert_eq!(counts["offset"], index * size);
                    let rows = page["data"]["declarations"].as_array().unwrap();
                    assert!(
                        rows.iter()
                            .map(|row| row["name"].as_str().unwrap())
                            .eq(expected.iter().copied())
                    );
                    assert_eq!(selection["continuation"].is_null(), (index + 1) * size >= 2);
                    args["continuation"] = selection["continuation"].clone();
                    args["expected_revision"] = page["inputs"][0]["revision"].clone();
                }
            }
            let result = wire.data(
                "dynare_rename",
                json!({"source":source,"symbol":{"kind":"name","name":name},"new_name":"rho"}),
            );
            let plan = &result["proposal"];
            explains(
                proposal,
                plan,
                &[
                    "revision",
                    "inputs",
                    "edits",
                    "checked_owners",
                    "include_dirs",
                    "source_policy",
                ],
            );
            assert_eq!(plan["revision"], result["inputs"][0]["revision"]);
            let input = &plan["inputs"][0];
            explains(
                proposal,
                input,
                &[
                    "file",
                    "identity",
                    "exists",
                    "directory",
                    "length",
                    "byte_sha256",
                    "text_sha256",
                ],
            );
            assert_eq!(input["length"], text.len());
            assert_eq!(input["exists"], true);
            assert_eq!(input["directory"], false);
            assert!(input["byte_sha256"].is_string());
            assert_eq!(input["byte_sha256"], input["text_sha256"]);
            let (_, body) = text.split_once(newline).unwrap();
            let mut chars: Vec<_> = body.chars().collect();
            let mut edits = plan["edits"].as_array().unwrap().clone();
            edits.sort_by_key(|edit| std::cmp::Reverse(edit["range"]["column"].as_u64().unwrap()));
            for edit in edits {
                explains(
                    proposal,
                    &edit,
                    &["file", "range", "expected_text", "new_text"],
                );
                assert_eq!(input["file"], edit["file"]);
                let range = &edit["range"];
                explains(
                    proposal,
                    range,
                    &["line", "column", "end_line", "end_column"],
                );
                assert_eq!(range["line"], 2);
                assert_eq!(range["end_line"], 2);
                let start = range["column"].as_u64().unwrap() as usize - 1;
                let end = range["end_column"].as_u64().unwrap() as usize - 1;
                assert_eq!(
                    edit["expected_text"],
                    chars[start..end].iter().collect::<String>()
                );
                chars.splice(start..end, edit["new_text"].as_str().unwrap().chars());
            }
            assert_eq!(
                chars.into_iter().collect::<String>(),
                render("rho").split_once(newline).unwrap().1
            );
        }
    }
}

#[test]
fn current_contract_rejects_retired_tools_and_arguments_over_stdio() {
    let mut current = Wire::new("2025-06-18");
    let listed = current.request("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        dygnosis::registered_tool_names()
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        assert_eq!(
            tool["outputSchema"]["properties"]["schema_version"]["const"],
            3
        );
    }
    assert_eq!(
        current.call("dynare_model_info", json!({"file_content":MODEL}))["error"]["code"],
        -32602
    );
    let result = current.data("dynare_model_info", json!({"source":source()}));
    assert!(result["data"]["summary"].is_object());
    assert!(result["data"].get("endogenous").is_none());
    for retired in [
        "dynare_find_references",
        "dynare_auto_fix",
        "dynare_explain",
        "dynare_list_diagnostic_codes",
        "dynare_list_options",
        "dynare_related_files",
        "dynare_workspace_diagnose",
        "dynare_code_actions",
    ] {
        let reply = current.call(retired, json!({}));
        assert_eq!(reply["error"]["code"], -32602);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("tools/list")
        );
    }
}

// Guards the actual discovery/call adapter dropping useful merged facts or
// making the caller obtain unrelated identities before a known query or edit.
#[test]
fn direct_agent_reference_inspection_and_edit_workflows_run_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    for name in ["pac_model", "var_model", "diff", "log"] {
        let result = wire.data("dynare_syntax", json!({"name":name}));
        assert!(
            !result["data"]["forms"].as_array().unwrap().is_empty(),
            "{name}"
        );
    }
    let options = wire.data(
        "dynare_syntax",
        json!({"name":"irf","parent":"stoch_simul","kind":"option"}),
    );
    assert!(
        !options["data"]["forms"][0]["signatures"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let explanation = wire.data("dynare_diagnostic_info", json!({"code":"W010"}));
    assert!(
        explanation["data"]["diagnostics"][0]["explanation"]
            .as_str()
            .unwrap()
            .contains("W010")
    );
    let binding = wire.data(
        "dynare_symbol_info",
        json!({"source":source(),"symbol":{"kind":"name","name":"a"}}),
    );
    assert_eq!(binding["data"]["binding"]["name"], "a");
    assert_eq!(binding["data"]["references"].as_array().unwrap().len(), 3);
    let equations = wire.data(
        "dynare_equations",
        json!({"source":source(),"symbol":{"kind":"name","name":"a"}}),
    );
    assert_eq!(equations["data"]["equations"].as_array().unwrap().len(), 1);
    let renamed = wire.data(
        "dynare_rename",
        json!({"source":source(),"symbol":{"kind":"name","name":"a"},"new_name":"rho"}),
    );
    assert_eq!(renamed["proposal"]["edits"].as_array().unwrap().len(), 3);
    assert!(renamed["data"].get("text").is_none());
    let listed = wire.data("dynare_actions", json!({"source":source()}));
    let action = listed["data"]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "long_names")
        .unwrap();
    assert!(action.get("proposal").is_none());
    let selected=wire.data("dynare_actions",json!({"source":source(),"action_id":action["action_id"],"expected_revision":listed["inputs"][0]["revision"]}));
    assert!(selected["proposal"]["edits"].is_array());
    let diagnosis = wire.data("dynare_diagnose", json!({"source":source()}));
    assert_eq!(diagnosis["data"]["roots"][0]["root"], "input:1");
    let batch=wire.data("dynare_diagnose",json!({"batch":{"kind":"map","roots":["root.mod","absent.mod"],"files":{"root.mod":MODEL}}}));
    assert_eq!(batch["data"]["summary"]["checked"], 1);
    assert_eq!(batch["data"]["summary"]["failed"], 1);
}

// Guards protocol edition being treated as the tool-contract selector.
#[test]
fn old_protocol_editions_still_receive_canonical_contract_json() {
    let mut wire = Wire::new("2024-11-05");
    let listed = wire.request("tools/list", json!({}));
    assert!(
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool.get("outputSchema").is_none())
    );
    let result = wire.result("dynare_diagnostic_info", json!({"code":"W010"}));
    assert!(result.get("structuredContent").is_none());
    assert_eq!(result["content"].as_array().unwrap().len(), 1);
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text["schema_version"], 3);
    assert_eq!(text["data"]["diagnostics"][0]["code"], "W010");
}

// Guards a selected named binding inheriting declaration, timing or assignment
// facts from an ordinary symbol with the same spelling through the real adapter.
#[test]
fn typed_bindings_keep_metadata_in_their_own_namespace_over_stdio() {
    let text = "heterogeneity_dimension h;parameters h $H$;h=.5;var y;model;[name='Y']y=h*y(-1);end;var_model(model_name=y,eqtags=['Y']);";
    let source = json!({"kind":"text","text":text});
    let mut wire = Wire::new("2025-06-18");
    for (name, named_kind, ordinary_kind) in [
        ("h", "heterogeneity_dimension", "parameters"),
        ("y", "var_model", "var"),
    ] {
        let ambiguous = wire.data(
            "dynare_symbol_info",
            json!({"source":source,"symbol":{"kind":"name","name":name}}),
        );
        assert_eq!(
            ambiguous["outcome"]["reasons"][0]["code"],
            "AMBIGUOUS_SYMBOL"
        );
        let candidates = ambiguous["data"]["candidates"].as_array().unwrap();
        for kind in [named_kind, ordinary_kind] {
            let candidate = candidates.iter().find(|row| row["kind"] == kind).unwrap();
            let result = wire.data("dynare_symbol_info", json!({"source":source,"symbol":{"kind":"binding","binding_id":candidate["binding_id"]},"expected_revision":ambiguous["inputs"][0]["revision"],"sections":["metadata","assignments","references"]}));
            let binding = &result["data"]["binding"];
            assert_eq!(binding["kind"], kind);
            assert!(binding.get("namespace").is_some());
            if kind == named_kind {
                assert!(binding["timing"].is_null());
                assert!(binding["tex_name"].is_null());
                assert!(binding["written_kind"].is_null());
                assert!(binding["assignment_values"].as_array().unwrap().is_empty());
            } else if name == "h" {
                assert_eq!(binding["tex_name"], "H");
                assert_eq!(binding["assignment_values"][0]["value"], 0.5);
            } else {
                assert!(binding["timing"].is_object());
            }
        }
    }
}

// Guards head-specific labels losing their namespace in ambiguous candidates
// or binding reuse, and a copied label receiving only a partial Rename.
#[test]
fn copied_subsamples_keep_namespaces_and_complete_rename_over_stdio() {
    let text = "parameters a b;a=.5;b=.5;a.subsamples(short=2000Q1:2001Q1);a.short.options(init=.4);b.subsamples=a.subsamples;b.short.options(init=.6);";
    let source = json!({"kind":"text","text":text});
    let mut wire = Wire::new("2025-06-18");
    let ambiguous = wire.data(
        "dynare_symbol_info",
        json!({"source":source,"symbol":{"kind":"name","name":"short"}}),
    );
    let candidates = ambiguous["data"]["candidates"].as_array().unwrap();
    let copied = candidates
        .iter()
        .find(|row| row["namespace"] == "subsamples(b)")
        .unwrap();
    assert!(
        candidates
            .iter()
            .any(|row| row["namespace"] == "subsamples(a)")
    );
    let selector = json!({"kind":"binding","binding_id":copied["binding_id"]});
    let revision = &ambiguous["inputs"][0]["revision"];
    let selected = wire.data(
        "dynare_symbol_info",
        json!({"source":source,"symbol":selector,"expected_revision":revision}),
    );
    assert_eq!(selected["data"]["binding"]["namespace"], "subsamples(b)");
    assert_eq!(selected["data"]["references"].as_array().unwrap().len(), 2);
    let renamed = wire.data(
        "dynare_rename",
        json!({"source":source,"symbol":selector,"expected_revision":revision,"new_name":"early"}),
    );
    assert_eq!(renamed["outcome"]["status"], "changed");
    assert_eq!(renamed["proposal"]["edits"].as_array().unwrap().len(), 3);
}

// Guards known external function/database bindings being reported as absent,
// and a visible-only name edit being proposed without its external effect.
#[test]
fn external_names_expose_metadata_and_specific_refusals_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    let text = "external_function(name='pkg.helper',nargs=1,first_deriv_provided='pkg.deriv');var y;model;y=pkg.helper(y);end;database db;";
    let source = json!({"kind":"text","text":text});
    for (name, kind, count, refusal) in [
        (
            "pkg.helper",
            "external_function",
            2,
            "EXTERNAL_IMPLEMENTATION",
        ),
        (
            "pkg.deriv",
            "external_function",
            1,
            "EXTERNAL_IMPLEMENTATION",
        ),
        ("db", "database", 1, "EXTERNAL_NAMESPACE"),
    ] {
        let selector = json!({"kind":"name","name":name});
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":source,"symbol":selector}),
        );
        assert_eq!(result["data"]["binding"]["kind"], kind);
        assert_eq!(
            result["data"]["references"].as_array().unwrap().len(),
            count
        );
        if kind == "external_function" {
            assert_eq!(
                result["data"]["binding"]["written_kind"],
                "external_function"
            );
        }
        let renamed = wire.data(
            "dynare_rename",
            json!({"source":source,"symbol":selector,"new_name":"other"}),
        );
        assert_eq!(renamed["outcome"]["status"], "refused");
        assert_eq!(renamed["outcome"]["reasons"][0]["code"], refusal);
        assert!(renamed["proposal"].is_null());
    }
}

// Guards real MCP partial-source queries publishing a recovered name before
// its grammar callback, while completed earlier callbacks remain queryable.
#[test]
fn partial_named_grammar_does_not_publish_false_bindings_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    for text in [
        "heterogeneity_dimension ghost",
        "database ghost",
        "var_model(model_name=ghost,",
        "var y;model;y=pac_expectation(ghost,1);end;",
        "pac_target_info(ghost)",
    ] {
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"ghost"}}),
        );
        assert!(result["data"]["binding"].is_null(), "{text}: {result}");
        assert!(result["data"]["references"].as_array().unwrap().is_empty());
    }
    for text in [
        "heterogeneity_dimension ghost;",
        "database ghost;",
        "var_model(model_name=ghost,eqtags=['Y']);",
        "var y;model;y=pac_expectation(ghost)+;end;",
        "pac_target_info(ghost);target",
    ] {
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"ghost"}}),
        );
        assert_eq!(
            result["data"]["binding"]["name"], "ghost",
            "{text}: {result}"
        );
    }
    for (text, accepted) in [
        ("var y;model;y=pac_expectation(ghost);end;", true),
        ("var y;model;y=pac_expectation(ghost,1);end;", false),
        ("var y;epilogue;z=pac_expectation(ghost);end;", false),
    ] {
        let result = wire.data("dynare_symbol_info", json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"pac_expectation"}}));
        assert_eq!(
            !result["data"]["binding"].is_null(),
            accepted,
            "{text}: {result}"
        );
        assert_eq!(
            result["data"]["references"].as_array().unwrap().len(),
            usize::from(accepted),
            "{text}: {result}"
        );
    }
}

// Guards a complete proposal changing an external database column string
// through an ordinary model variable. Refusal must return no partial edits.
#[test]
fn ordinary_symbol_with_explicit_database_field_refuses_rename_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    let base = "var y;varexo e;database db;model;y=.5*y(-1)+e;end;";
    let symbol = json!({"kind":"name","name":"y"});
    let safe = wire.data(
        "dynare_rename",
        json!({"source":{"kind":"text","text":base},"symbol":symbol,"new_name":"z"}),
    );
    assert_eq!(safe["outcome"]["status"], "changed");
    let text = format!("{base}shock_paths;var e;periods 1;values db.y;end;");
    let source = json!({"kind":"text","text":text});
    let info = wire.data(
        "dynare_symbol_info",
        json!({"source":source,"symbol":symbol}),
    );
    assert_eq!(info["data"]["binding"]["kind"], "var");
    assert_eq!(info["data"]["references"].as_array().unwrap().len(), 4);
    let refused = wire.data(
        "dynare_rename",
        json!({"source":source,"symbol":symbol,"new_name":"z"}),
    );
    assert_eq!(refused["outcome"]["status"], "refused");
    assert_eq!(
        refused["outcome"]["reasons"][0]["code"],
        "EXTERNAL_DATABASE_MEMBER"
    );
    assert!(
        refused["outcome"]["reasons"][0]["message"]
            .as_str()
            .unwrap()
            .contains("column")
    );
    assert!(refused["proposal"].is_null());
}

// A syntactically closed command can still refuse before adding its model.
// The canonical query must withhold both the false binding and full coverage.
#[test]
fn refused_semantic_callbacks_withhold_named_bindings_and_full_coverage_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    let base = "var y;parameters p;p=.9;model;[name='Y']y=0;end;";
    for command in [
        "var_model(model_name=ghost);",
        "trend_component_model(model_name=ghost,eqtags=['Y']);",
        "var_expectation_model(model_name=ghost,variable=y,auxiliary_model_name=aux,horizon=1,time_shift=1);",
        "pac_model(model_name=ghost,discount=y);",
    ] {
        let text = format!("{base}{command}");
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"ghost"}}),
        );
        assert!(result["data"]["binding"].is_null(), "{command}: {result}");
        assert_eq!(
            result["coverage"][0]["complete"], false,
            "{command}: {result}"
        );
        let reasons = result["coverage"][0]["reasons"].as_array().unwrap();
        assert!(
            reasons.iter().any(|row| row["code"] == "PARSE_REFUSED"
                && row["message"]
                    .as_str()
                    .is_some_and(|message| !message.is_empty())),
            "{command}: {result}"
        );
    }
    for command in [
        "var_model(model_name=ghost,eqtags=['Y']);",
        "trend_component_model(model_name=ghost,eqtags=['Y'],targets=['Y']);",
        "var_expectation_model(model_name=ghost,variable=y,auxiliary_model_name=aux,horizon=1);",
        "pac_model(model_name=ghost,discount=p);",
    ] {
        let text = format!("{base}{command}");
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"ghost"}}),
        );
        assert_eq!(
            result["data"]["binding"]["name"], "ghost",
            "{command}: {result}"
        );
        assert_eq!(
            result["coverage"][0]["complete"], true,
            "{command}: {result}"
        );
    }
}

// The cause keeps the refused included command's source, even when its action
// boundary is immediately followed by a statement in the root file.
#[test]
fn semantic_parse_refusal_causes_keep_their_own_source_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    for (text, needle) in [
        ("var y;y=1;database later;", "not a parameter"),
        ("var y;model;y=absent;end;database later;", "absent"),
        (
            "var y;model;y=foo(y);end;database later;",
            "external function",
        ),
        (
            "parameters p;std(p).prior(shape=normal,mean=0,stdev=1);database later;",
            "neither endogenous or exogenous",
        ),
        (
            "parameters a;a.options(init=.4) trailing;database later;",
            "Parse callback",
        ),
    ] {
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"later"}}),
        );
        assert!(result["data"]["binding"].is_null(), "{result}");
        assert_eq!(result["coverage"][0]["complete"], false);
        assert!(
            result["coverage"][0]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(needle))),
            "{result}"
        );
    }
    let result = wire.data("dynare_symbol_info", json!({"source":{"kind":"map","root":"root.mod","files":{"root.mod":"@#include \"bad.inc\"\ndatabase later;","bad.inc":"var_model(model_name=ghost);"}},"symbol":{"kind":"name","name":"later"}}));
    assert!(result["data"]["binding"].is_null(), "{result}");
    let reasons = result["coverage"][0]["reasons"].as_array().unwrap();
    let cause = reasons
        .iter()
        .find(|row| row["code"] == "PARSE_REFUSED")
        .unwrap();
    assert!(
        cause["message"].as_str().unwrap().contains("eqtags"),
        "{result}"
    );
    assert!(cause.to_string().contains("bad.inc"), "{result}");
}

// Incomplete prior/options heads and copies retain their earlier declaration,
// but their label/head operands are not accepted References before callback.
#[test]
fn incomplete_subsample_operands_do_not_add_references_over_stdio() {
    let mut wire = Wire::new("2025-06-18");
    let base = "parameters a b;a.subsamples(short=2000Q1:2001Q1);";
    for tail in [
        "a.short.options(",
        "a.short.prior(",
        "a.short.options=b.short.options",
        "a.short.prior=b.short.prior",
    ] {
        let text = format!("{base}{tail}");
        let result = wire.data(
            "dynare_symbol_info",
            json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"short"}}),
        );
        assert_eq!(
            result["data"]["references"].as_array().unwrap().len(),
            1,
            "{tail}: {result}"
        );
        assert_eq!(result["coverage"][0]["complete"], false);
    }
    let text = format!("{base}a.short.options(init=.4);");
    let result = wire.data(
        "dynare_symbol_info",
        json!({"source":{"kind":"text","text":text},"symbol":{"kind":"name","name":"short"}}),
    );
    assert_eq!(result["data"]["references"].as_array().unwrap().len(), 2);
    assert_eq!(result["coverage"][0]["complete"], true);
}

#[test]
fn bulk_fixes_preserve_each_includes_bytes_and_report_the_rechecked_model() {
    // A verified single edit cannot stand in for the combined change. After
    // splicing, every replacement must still target its own captured bytes.
    let mut wire = Wire::new("2025-06-18");
    for nl in ["\n", "\r\n", "\r"] {
        for other in ["\n", "\r\n", "\r"] {
            for (a, b) in [("", ";"), (";", ""), (";", ";")] {
                let mut source = json!({"kind":"map","root":"main.mod","files":{
                    "main.mod":"var y z;\nparameters a b;\n@#include \"calib.inc\"\nmodel;\n@#include \"eqs.inc\"\nend;\n",
                    "calib.inc":format!("a=1{a}{nl}b=2{b}{nl}"),
                    "eqs.inc":format!("y=a{other}z=b{other}")
                }});
                let diagnosed = wire.data("dynare_diagnose", json!({"source":source}));
                let action = wire.data("dynare_actions", json!({"source":source, "fixes":true}));
                let edits = action["proposal"]["edits"].as_array().unwrap();
                assert_eq!(action["proposal"]["checked_owners"], json!(["main.mod"]));
                assert_eq!(
                    action["inputs"][0]["revision"],
                    diagnosed["inputs"][0]["revision"]
                );
                let mut changed = std::collections::BTreeSet::new();
                for edit in edits {
                    let file = edit["file"].as_str().unwrap();
                    assert!(changed.insert(file));
                    assert_eq!(edit["expected_text"], source["files"][file]);
                    assert_ne!(edit["new_text"], edit["expected_text"]);
                    source["files"][file] = edit["new_text"].clone();
                }
                assert_eq!(source["files"]["calib.inc"], format!("a=1;{nl}b=2;{nl}"));
                assert_eq!(
                    source["files"]["eqs.inc"],
                    format!("y=a;{other}z=b;{other}")
                );
                assert_eq!(changed.len(), 1 + usize::from(a.is_empty() || b.is_empty()));
                assert_eq!(
                    action["data"]["fixed_diagnostics"]
                        .as_array()
                        .unwrap()
                        .len(),
                    1 + changed.len()
                );
                let again = wire.data("dynare_actions", json!({"source":source,"fixes":true}));
                assert_eq!(again["outcome"]["status"], "unchanged", "{again}");
                assert!(again["proposal"].is_null());
                assert_eq!(
                    again["data"]["remaining_diagnostics"],
                    action["data"]["remaining_diagnostics"]
                );
            }
        }
    }
}

#[test]
fn stored_line_breaks_belong_to_the_edited_file() {
    // The root and included file can have different line endings, even when
    // both expand into a single LF-normalized parser input.
    let mut wire = Wire::new("2025-06-18");
    for nl in ["\r\n", "\r", "\n"] {
        for (text, expected) in [
            ("var y;\nmodel;\ny=1;", "var y;\nmodel;\ny=1;\nend;"),
            (
                "var y z;\nmodel;\ny=1 z=2;\nend;\n",
                "var y z;\nmodel;\ny=1 ;\nz=2;\nend;\n",
            ),
        ] {
            let text = text.replace('\n', nl);
            for (source, file) in [
                (json!({"kind":"text","text":text}), Value::Null),
                (
                    json!({"kind":"map","root":"main.mod","files":{
                        "main.mod":"@#include \"piece.inc\"\n","piece.inc":text
                    }}),
                    json!("piece.inc"),
                ),
            ] {
                let action = wire.data("dynare_actions", json!({"source":source,"fixes":true}));
                let edit = &action["proposal"]["edits"][0];
                assert_eq!(edit["file"], file, "{action}");
                assert_eq!(edit["expected_text"], text);
                assert_eq!(edit["new_text"], expected.replace('\n', nl));
            }
        }
    }
}

#[test]
fn include_parent_warning_uses_executed_edges_from_the_selected_owners_only() {
    // A supplied key is lexical. Neither a host lookup nor another .mod entry
    // in the file map can prove or erase the second independent owner.
    let mut wire = Wire::new("2025-06-18");
    for prefix in ["", "a/", "c:\\temp\\", "C:/temp/", "/tmp/"] {
        let root = format!("{prefix}part.mod");
        let a = format!("{prefix}a.mod");
        let b = format!("{prefix}b.mod");
        for (other, independent) in [
            ("@#include \"part.mod\"\n", true),
            ("@#include \"a.mod\"\n", false),
            ("@#if 0\n@#include \"part.mod\"\n@#endif\n", false),
            ("@#define file = \"part.mod\"\n@#include file\n", true),
        ] {
            let files = json!({(root.clone()):"var y; model; y=0; end;\n",
                (a.clone()):"@#include \"part.mod\"\n",(b.clone()):other});
            for owners in [vec![], vec![&a], vec![&b, &a], vec![&a, &b], vec![]] {
                let source = json!({"kind":"map","root":root,"files":files,"owner_roots":owners});
                let result = wire.data("dynare_diagnose", json!({"source":source,"code":"W061"}));
                let rows = result["data"]["roots"][0]["diagnostics"]
                    .as_array()
                    .unwrap();
                let expected = independent && owners.len() == 2;
                assert_eq!(rows.len(), usize::from(expected), "{source} {result}");
                if expected {
                    assert_eq!(result["data"]["roots"][0]["root"], root);
                    assert!(rows[0]["file"].is_null());
                    assert!(
                        rows[0]["message"]
                            .as_str()
                            .unwrap()
                            .contains("a.mod, b.mod")
                    );
                }
            }
        }
    }
}

#[test]
fn checked_disk_owners_still_explain_a_shared_file_after_a_proposed_fix() {
    // Rechecking a changed disk root in isolation must not drop W061 or
    // manufacture it for two paths through one parent.
    let mut wire = Wire::new("2025-06-18");
    let files = Files::new();
    let dir = &files.0;
    let root = dir.join("part.mod");
    let a = dir.join("a.mod");
    let b = dir.join("b.mod");
    std::fs::write(&a, "@#include \"part.mod\"\n").unwrap();
    for (target, independent) in [("part.mod", true), ("a.mod", false), ("part.mod", true)] {
        std::fs::write(&b, format!("@#include \"{target}\"\n")).unwrap();
        for owners in [vec![&a, &b], vec![&b, &a], vec![&b]] {
            let source = json!({"kind":"disk","root":root,"owner_roots":owners});
            let original = "var x;\nmodel;\nx=0\nend;\n";
            std::fs::write(&root, original).unwrap();
            let action = wire.data("dynare_actions", json!({"source":source,"fixes":true}));
            assert_eq!(std::fs::read_to_string(&root).unwrap(), original);
            let replacement = &action["proposal"]["edits"][0]["new_text"];
            assert_eq!(replacement, "var x;\nmodel;\nx=0;\nend;\n", "{action}");
            std::fs::write(&root, replacement.as_str().unwrap()).unwrap();
            let checked = wire.data("dynare_actions", json!({"source":source,"fixes":true}));
            let remaining = &checked["data"]["remaining_diagnostics"];
            assert_eq!(
                remaining
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["code"] == "W061"),
                independent && owners.len() == 2,
                "{checked}"
            );
            assert_eq!(
                &action["data"]["remaining_diagnostics"], remaining,
                "{source}"
            );
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn retargeted_disk_include_cannot_reuse_the_old_revision_or_diagnostics() {
    // The old physical file still exists and keeps its bytes. Even an
    // identical new body changes the written file identity.
    let mut wire = Wire::new("2025-06-18");
    for route in ["literal", "includepath", "search"] {
        for (text, error) in [("y=missing;\n", true), ("y=0;\n", false)] {
            let files = Files::new();
            let include = match route {
                "literal" => "@#include \"alias/row.inc\"",
                "includepath" => "@#includepath \"alias\"\n@#include \"row.inc\"",
                _ => "@#include \"row.inc\"",
            };
            files.write("root.mod", &format!("var y; model;\n{include}\nend;\n"));
            files.write("first/row.inc", "y=0;\n");
            files.write("second/row.inc", text);
            files.link_dir("alias", "first");
            let mut source = json!({"kind":"disk","root":files.0.join("root.mod")});
            if route == "search" {
                source["include_dirs"] = json!([files.0.join("alias")]);
            }
            let query = json!({"source":source, "code":"E020"});
            let initial = wire.data("dynare_diagnose", query.clone());
            let revision = &initial["inputs"][0]["revision"];
            assert!(revision.is_string(), "{initial}");
            assert_eq!(initial["data"]["roots"][0]["diagnostics"], json!([]));
            std::fs::rename(files.0.join("alias"), files.0.join("previous")).unwrap();
            files.link_dir("alias", "second");
            let stale = wire.data(
                "dynare_diagnose",
                json!({"source":source, "code":"E020","expected_revision":revision}),
            );
            assert_eq!(
                stale["outcome"]["reasons"][0]["code"], "INPUT_CHANGED",
                "{text} {stale}"
            );
            let after = wire.data("dynare_diagnose", query);
            assert_ne!(&after["inputs"][0]["revision"], revision);
            let rows = after["data"]["roots"][0]["diagnostics"].as_array().unwrap();
            assert_eq!(rows.len(), usize::from(error), "{after}");
            if error {
                assert!(rows[0]["file"].as_str().unwrap().contains("second"));
            }
        }
    }
}

#[cfg(any(unix, windows))]
#[test]
fn swapping_include_links_changes_equation_order_even_with_identical_file_guards() {
    // A set of checked physical files loses the relationship between an
    // include site and its target. Keep that relationship in the revision.
    let files = Files::new();
    files.write(
        "root.mod",
        "var y z; model;\n@#include \"a/row.inc\"\n@#include \"b/row.inc\"\nend;\n",
    );
    files.write("first/row.inc", "y=1;\n");
    files.write("second/row.inc", "z=2;\n");
    let source = json!({"kind":"disk","root":files.0.join("root.mod")});
    let mut wire = Wire::new("2025-06-18");
    let mut prior: Option<Value> = None;
    for (index, (a, b)) in [
        ("first", "second"),
        ("second", "first"),
        ("first", "second"),
    ]
    .into_iter()
    .enumerate()
    {
        files.link_dir("a", a);
        files.link_dir("b", b);
        let info = wire.data("dynare_equations", json!({"source":source}));
        let rows = info["data"]["equations"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{info}");
        for (row, directory) in rows.iter().zip([a, b]) {
            let file = std::path::Path::new(row["origin_uri"].as_str().unwrap());
            assert!(
                file.ends_with(std::path::Path::new(directory).join("row.inc")),
                "{row}"
            );
        }
        if let Some(previous) = prior {
            assert!(
                previous["guards"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
            );
            assert_eq!(info["inputs"][0]["guards"], previous["guards"]);
            assert_ne!(info["inputs"][0]["revision"], previous["revision"]);
        }
        prior = Some(info["inputs"][0].clone());
        for alias in ["a", "b"] {
            std::fs::rename(files.0.join(alias), files.0.join(format!("{alias}{index}"))).unwrap();
        }
    }
}
