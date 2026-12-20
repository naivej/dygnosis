use dygnosis::server::{Backend, initialize_result, new_service};
use serde_json::{Value, json};
use tower_lsp::LanguageServer;
use tower_lsp::lsp_types::*;

async fn command(server: &Backend, name: &str, input: Value) -> Value {
    server
        .execute_command(ExecuteCommandParams {
            command: name.to_owned(),
            arguments: vec![input],
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap()
}

async fn open(server: &Backend, uri: &Url, text: &str) {
    server
        .did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "dynare".to_owned(),
                version: 1,
                text: text.to_owned(),
            },
        })
        .await;
}

async fn change(server: &Backend, uri: &Url, text: &str) {
    server
        .did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: 2,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.to_owned(),
            }],
        })
        .await;
}

fn historical(id: &str, value: u8, load_include: bool) -> Value {
    let mut sources = json!({"root.mod":{"kind":"text","text":"@#include \"part\"\n"}});
    if load_include {
        sources["part"] =
            json!({"kind":"text","text":format!("var y; model; [name='r'] y={value}; end;")});
    }
    json!({"kind":"git","input_id":id,"root_file":"root.mod","repository_uri":"file:///C:/snapshot-lsp",
        "commit":if id == "before" { "a".repeat(40) } else { "b".repeat(40) },
        "manifest":{"root.mod":{"mode":"100644","object_id":"c".repeat(40)},"part":{"mode":"100644","object_id":"d".repeat(40)}},
        "sources":sources})
}

#[test]
fn snapshot_capability_is_additive_and_advertises_bounded_source_negotiation() {
    let capabilities = initialize_result().capabilities;
    assert!(
        capabilities
            .execute_command_provider
            .unwrap()
            .commands
            .contains(&"dynare/compareModelSnapshots".to_owned())
    );
    let extensions = capabilities.experimental.unwrap();
    for (field, version) in [
        ("semantic_schema_version", 3),
        ("source_changes_schema_version", 2),
        ("coverage_schema_version", 1),
    ] {
        assert_eq!(
            extensions["dygnosis"]["compareModelSnapshots"][field], version,
            "compareModelSnapshots.{field}"
        );
    }
    assert!(extensions["dygnosis"].get("compareModels").is_none());
    assert_eq!(
        extensions["dygnosis"]["compareModelSnapshots"]["schema_version"],
        1
    );
    assert_eq!(
        extensions["dygnosis"]["compareModelSnapshots"]["navigation_schema_version"],
        2
    );
    assert_eq!(
        extensions["dygnosis"]["compareModelSnapshots"]["needs_sources"],
        true
    );
}

#[tokio::test]
async fn working_revision_remains_pinned_across_source_rounds_and_uses_unsaved_includes() {
    let (service, _socket) = new_service();
    let server = service.inner();
    let root = Url::parse("file:///C:/snapshot-lsp/root.mod").unwrap();
    let part = Url::parse("file:///C:/snapshot-lsp/part").unwrap();
    let unrelated = Url::parse("file:///C:/snapshot-lsp/unrelated.mod").unwrap();
    open(server, &part, "var y; model; [name='r'] y=2; end;").await;
    open(server, &root, "@#include \"part\"\n").await;
    let info = command(server, "dynare/modelInfo", json!({"root_uri":root})).await;
    let mut request = json!({"schema_version":1,"before":historical("before",1,false),
        "after":{"kind":"working","input_id":"after","root_uri":root,"expected_revision":info["revision"]}});
    let pending = command(server, "dynare/compareModelSnapshots", request.clone()).await;
    assert_eq!(pending["state"], "needs_sources");
    assert_eq!(
        pending["requests"],
        json!([{"side":"before","input_id":"before","file_keys":["part"]}])
    );
    assert!(pending.get("diff").is_none());
    open(server, &unrelated, "var z; model; z=7; end;").await;
    request["before"] = historical("before", 1, true);
    let result = command(server, "dynare/compareModelSnapshots", request.clone()).await;
    assert_eq!(result["state"], "result", "{result}");
    assert_eq!(
        result["diff"]["semantic"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["family"] == "equations" && row["change"] == "changed")
            .count(),
        1
    );
    assert_eq!(
        result["inputs"]["after"]["source_policy"],
        "editor_buffers_and_disk"
    );
    assert_eq!(
        result["inputs"]["after"]["expected_revision"],
        info["revision"]
    );
    let preserved = command(server, "dynare/modelInfo", json!({"root_uri":root})).await;
    assert_eq!(
        preserved["revision"], info["revision"],
        "historical capture must not alter the live workspace"
    );
    change(server, &part, "var y; model; [name='r'] y=3; end;").await;
    let rejected = command(server, "dynare/compareModelSnapshots", request).await;
    assert_eq!(rejected["state"], "failure");
    assert_eq!(rejected["side"], "after");
    assert_eq!(rejected["code"], "INPUT_CHANGED");
    assert!(rejected.get("diff").is_none());
}

#[tokio::test]
async fn two_fixed_inputs_survive_live_edits_and_keep_legacy_file_comparison() {
    let (service, _socket) = new_service();
    let server = service.inner();
    let live = Url::parse("file:///C:/snapshot-fixed/live.mod").unwrap();
    open(server, &live, "var y; model; [name='r'] y=9; end;").await;
    let request = json!({"schema_version":1,"before":historical("before",1,true),"after":historical("after",2,true)});
    let result = command(server, "dynare/compareModelSnapshots", request.clone()).await;
    assert_eq!(result["state"], "result");
    change(server, &live, "var y; model; [name='r'] y=10; end;").await;
    assert_eq!(
        command(server, "dynare/compareModelSnapshots", request).await,
        result
    );
    let invalid = command(
        server,
        "dynare/compareModelSnapshots",
        json!({"schema_version":2}),
    )
    .await;
    assert_eq!(invalid["code"], "INVALID_ARGUMENTS");
}

#[tokio::test]
async fn historical_capture_uses_the_model_roots_current_work_setting() {
    // Guards Git model capture bypassing the selected root's engine setting.
    let (service, _socket) = new_service();
    let server = service.inner();
    let folder = Url::parse("file:///C:/snapshot-lsp").unwrap();
    server.initialize(InitializeParams {
        workspace_folders: Some(vec![WorkspaceFolder { uri: folder.clone(), name: "model".into() }]),
        initialization_options: Some(json!({"configuration":{"schemaVersion":1,"loose":{},"folders":[{"uri":folder,"settings":{"macroWorkLimit":1000}}]}})),
        ..Default::default()
    }).await.unwrap();
    let text = "@#for i in 1:100\nvar y@{i};\n@#endfor\nmodel;\n@#for i in 1:100\ny@{i}=0;\n@#endfor\nend;\n";
    let mut before = historical("before", 1, true);
    before["sources"]["root.mod"]["text"] = json!(text);
    let request = json!({"schema_version":1,"before":before,"after":historical("after",2,true)});
    let stopped = command(server, "dynare/compareModelSnapshots", request.clone()).await;
    assert_eq!(stopped["state"], "failure", "{stopped}");
    assert_eq!(stopped["side"], "before", "{stopped}");
    assert_eq!(
        stopped["coverage"]["before"]["work_limits"][0]["ceiling"], 1000,
        "{stopped}"
    );
    server
        .did_change_configuration(DidChangeConfigurationParams {
            settings: json!({"dynare":{"macroWorkLimit":100000}}),
        })
        .await;
    let completed = command(server, "dynare/compareModelSnapshots", request).await;
    assert_eq!(completed["state"], "result", "{completed}");
    assert_eq!(completed["inputs"]["before"]["macro_work_limit"], 100000);
}

async fn comparison_with_trees(server: &Backend, request: Value, reuse: Value) -> Value {
    server
        .execute_command(ExecuteCommandParams {
            command: "dynare/compareModelSnapshots".into(),
            arguments: vec![request, json!({"reuse_manifests":reuse})],
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn tree_reuse_has_the_same_results_as_resending_every_file_and_never_crosses_inputs() {
    // One manifest can serve many active include rounds. Reuse must never
    // accept the other side's spelling, suppress a source failure, or change
    // the response a client using the original full request would receive.
    let (service, _socket) = new_service();
    let server = service.inner();
    let mut complete = json!({"schema_version":1, "before":historical("before",1,true),
                              "after":historical("after",2,true)});
    let initial = json!({"schema_version":1, "before":historical("before",1,false),
                         "after":historical("after",2,false)});
    let expected = command(server, "dynare/compareModelSnapshots", complete.clone()).await;
    assert_eq!(expected["state"], "result");
    let plain = command(server, "dynare/compareModelSnapshots", initial.clone()).await;
    assert_eq!(plain["state"], "needs_sources");
    assert!(plain.get("manifest_id").is_none());
    for side in ["before", "after"] {
        complete[side]["manifest"] = json!({});
    }
    for side in ["before", "after"] {
        for field in [
            "input_id",
            "repository_uri",
            "commit",
            "root_file",
            "manifest",
        ] {
            let pending = comparison_with_trees(server, initial.clone(), json!(true)).await;
            assert_eq!(pending["requests"], plain["requests"]);
            let id = pending["manifest_id"].as_str().expect("tree was retained");
            let mut wrong = complete.clone();
            wrong[side][field] = match field {
                "manifest" => initial[side]["manifest"].clone(),
                "commit" => json!("9".repeat(40)),
                _ => json!("different"),
            };
            let miss = comparison_with_trees(server, wrong, json!(id)).await;
            assert_eq!(miss["state"], "needs_manifests", "{side} {field}: {miss}");
            assert!(miss.get("diff").is_none());
        }
        let first = comparison_with_trees(server, initial.clone(), json!(true)).await;
        let second = comparison_with_trees(server, initial.clone(), json!(true)).await;
        let miss =
            comparison_with_trees(server, complete.clone(), first["manifest_id"].clone()).await;
        assert_eq!(miss["state"], "needs_manifests");
        let current =
            comparison_with_trees(server, complete.clone(), second["manifest_id"].clone()).await;
        assert_eq!(current, expected);
        let expired =
            comparison_with_trees(server, complete.clone(), second["manifest_id"].clone()).await;
        assert_eq!(expired["state"], "needs_manifests");

        let pending = comparison_with_trees(server, initial.clone(), json!(true)).await;
        let mut refused = complete.clone();
        refused[side]["sources"]["part"] =
            json!({"kind":"failure","code":"missing_object","message":"Object is unavailable."});
        let result = comparison_with_trees(server, refused, pending["manifest_id"].clone()).await;
        assert_eq!(result["state"], "failure");
        assert_eq!(result["side"], side);
        assert_eq!(result["code"], "missing_object");
    }
}
