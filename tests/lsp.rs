use std::fs;
use std::path::{Path, PathBuf};

use dygnosis::Workspace;
use dygnosis::server::{Backend, diagnostics_for, initialize_result, new_service};
use tower_lsp::LanguageServer;
use tower_lsp::lsp_types::*;

const OUT: &[&str] = &[
    "E040", "W040", "W041", "I041", "W071", "I070", "I071", "W080", "W081", "DYNR",
];

const I050_MESSAGE: &str = "No initval or steady_state_model block. Add an initval block with initial guesses, or a steady_state_model block with closed-form assignments.";

async fn compare_working(backend: &Backend, before: &Url, after: &Url) -> serde_json::Value {
    let before_revision = backend
        .model_input_revision(before)
        .expect("before revision");
    let after_revision = backend.model_input_revision(after).expect("after revision");
    backend.execute_command(ExecuteCommandParams {
        command: "dynare/compareModelSnapshots".into(),
        arguments: vec![serde_json::json!({"schema_version":1,
            "before":{"kind":"working","input_id":"before","root_uri":before,"expected_revision":before_revision},
            "after":{"kind":"working","input_id":"after","root_uri":after,"expected_revision":after_revision}})],
        work_done_progress_params: Default::default(),
    }).await.unwrap().unwrap()
}

fn copilot_mod(archive_dir: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".agents/skills/use-dynare/references/model-archive")
        .join(archive_dir)
        .join(format!("{archive_dir}.mod"));
    // Canonicalize so file URLs have no `..` (Url round-trip must match HashMap keys).
    path.canonicalize()
        .unwrap_or_else(|e| panic!("canonicalize {}: {e}", path.display()))
}

fn read_mod(archive_dir: &str) -> String {
    let path = copilot_mod(archive_dir);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn file_url(path: &Path) -> Url {
    Url::from_file_path(path).unwrap_or_else(|_| panic!("file url for {}", path.display()))
}

fn archive_url(archive_dir: &str) -> Url {
    file_url(&copilot_mod(archive_dir))
}

fn expand_fixture(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/expand")
        .join(name);
    path.canonicalize()
        .unwrap_or_else(|e| panic!("canonicalize {}: {e}", path.display()))
}

fn expand_open(name: &str) -> (Url, String) {
    let path = expand_fixture(name);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n");
    (file_url(&path), text)
}

fn copilot_example(name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".agents/skills/use-dynare/references/examples")
        .join(format!("{name}.mod"));
    path.canonicalize()
        .unwrap_or_else(|e| panic!("canonicalize {}: {e}", path.display()))
}

fn json_range(obj: &serde_json::Value) -> Range {
    serde_json::from_value(obj.get("range").cloned().expect("range")).expect("Range")
}

fn diag_code(d: &Diagnostic) -> String {
    match &d.code {
        Some(NumberOrString::String(s)) => s.clone(),
        Some(NumberOrString::Number(n)) => n.to_string(),
        None => String::new(),
    }
}

fn is_p_digits(code: &str) -> bool {
    let rest = match code.strip_prefix('P') {
        Some(r) => r,
        None => return false,
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

fn assert_thin_codes(diags: &[Diagnostic]) {
    for d in diags {
        let code = diag_code(d);
        assert!(!OUT.contains(&code.as_str()), "Out code published: {code}");
        assert!(!is_p_digits(&code), "preprocessor code published: {code}");
        assert!(
            !d.message.contains("Compute Steady State"),
            "forbidden message: {}",
            d.message
        );
    }
}

fn pull_items(result: DocumentDiagnosticReportResult) -> Vec<Diagnostic> {
    match result {
        DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) => {
            full.full_document_diagnostic_report.items
        }
        other => panic!("expected full document diagnostic report, got {other:?}"),
    }
}

fn open_params(uri: Url, text: String, version: i32) -> DidOpenTextDocumentParams {
    DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri,
            language_id: "dynare".into(),
            version,
            text,
        },
    }
}

fn change_params(uri: Url, text: String, version: i32) -> DidChangeTextDocumentParams {
    DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier { uri, version },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text,
        }],
    }
}

fn close_params(uri: Url) -> DidCloseTextDocumentParams {
    DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri },
    }
}

fn save_params(uri: Url, text: String) -> DidSaveTextDocumentParams {
    DidSaveTextDocumentParams {
        text_document: TextDocumentIdentifier { uri },
        text: Some(text),
    }
}

fn workspace_pull_params() -> WorkspaceDiagnosticParams {
    WorkspaceDiagnosticParams {
        identifier: None,
        previous_result_ids: Vec::new(),
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
    }
}

fn workspace_items(result: WorkspaceDiagnosticReportResult) -> Vec<(Url, Vec<Diagnostic>)> {
    match result {
        WorkspaceDiagnosticReportResult::Report(report) => report
            .items
            .into_iter()
            .map(|item| match item {
                WorkspaceDocumentDiagnosticReport::Full(full) => {
                    (full.uri, full.full_document_diagnostic_report.items)
                }
                other => panic!("expected full workspace report, got {other:?}"),
            })
            .collect(),
        other => panic!("expected workspace report, got {other:?}"),
    }
}

fn pull_params(uri: Url) -> DocumentDiagnosticParams {
    DocumentDiagnosticParams {
        text_document: TextDocumentIdentifier { uri },
        identifier: None,
        previous_result_id: None,
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
    }
}

fn assignment_names(model: &dygnosis::Model) -> Vec<String> {
    model
        .helper_assignments
        .iter()
        .map(|a| model.name(a.name).to_string())
        .collect()
}

#[test]
fn initialize_capabilities_wave_a() {
    let result = initialize_result();
    assert_eq!(
        result.capabilities.text_document_sync,
        Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL))
    );
    match result.capabilities.diagnostic_provider {
        Some(DiagnosticServerCapabilities::Options(ref opts)) => {
            assert!(opts.inter_file_dependencies);
            assert!(opts.workspace_diagnostics);
        }
        other => panic!("expected diagnostic options, got {other:?}"),
    }
    assert_eq!(
        result.server_info.as_ref().map(|s| s.name.as_str()),
        Some("dygnosis")
    );

    let json = serde_json::to_string(&result).expect("serialize initialize result");
    for forbidden in [
        "dynare/computeSteadyState",
        "dynare/runDynare",
        "Compute Steady State",
    ] {
        assert!(
            !json.contains(forbidden),
            "initialize JSON contains {forbidden:?}: {json}"
        );
    }
}

#[allow(deprecated)]
fn init_params(capabilities: ClientCapabilities) -> InitializeParams {
    InitializeParams {
        process_id: None,
        root_path: None,
        root_uri: None,
        initialization_options: None,
        capabilities,
        trace: None,
        workspace_folders: None,
        client_info: None,
        locale: None,
    }
}

#[tokio::test]
async fn initialize_advertises_utf16() {
    let (service, _socket) = new_service();
    let offered = [
        ClientCapabilities::default(),
        ClientCapabilities {
            general: Some(GeneralClientCapabilities {
                position_encodings: Some(vec![PositionEncodingKind::UTF8]),
                ..GeneralClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        },
        ClientCapabilities {
            general: Some(GeneralClientCapabilities {
                position_encodings: Some(vec![
                    PositionEncodingKind::UTF8,
                    PositionEncodingKind::UTF16,
                ]),
                ..GeneralClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        },
    ];
    for capabilities in offered {
        let result = service
            .inner()
            .initialize(init_params(capabilities))
            .await
            .expect("initialize");
        assert_eq!(
            result.capabilities.position_encoding,
            Some(PositionEncodingKind::UTF16)
        );
    }
}

#[tokio::test]
async fn open_trend_rbc_gov_inv_thin_codes() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let from_lib = diagnostics_for(uri.as_str(), &text);
    assert_thin_codes(&from_lib);

    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let pulled = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri))
            .await
            .expect("pull"),
    );
    assert_thin_codes(&pulled);
    assert_eq!(pulled.len(), from_lib.len());
}

#[test]
fn open_mutation_publishes_e001_or_i050() {
    let mutated =
        read_mod("trend_rbc_gov_inv").replacen("log_n = log(n);\n\nend;", "log_n = log(n);\n", 1);
    let e001 = diagnostics_for(archive_url("trend_rbc_gov_inv").as_str(), &mutated);
    assert_thin_codes(&e001);
    assert!(
        e001.iter().any(|d| diag_code(d) == "E001"),
        "expected E001 after delete model end; got {:?}",
        e001.iter().map(diag_code).collect::<Vec<_>>()
    );

    let sims = read_mod("sims_wu_2019");
    let i050 = diagnostics_for(archive_url("sims_wu_2019").as_str(), &sims);
    assert_thin_codes(&i050);
    let info = i050
        .iter()
        .find(|d| diag_code(d) == "I050")
        .expect("I050 on sims_wu_2019");
    assert_eq!(info.message, I050_MESSAGE);
    assert!(!info.message.contains("Compute Steady State"));
}

#[tokio::test]
async fn close_clears_diagnostics() {
    let mutated =
        read_mod("trend_rbc_gov_inv").replacen("log_n = log(n);\n\nend;", "log_n = log(n);\n", 1);
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), mutated, 1))
        .await;
    let open_items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri.clone()))
            .await
            .expect("pull after open"),
    );
    assert!(
        open_items.iter().any(|d| diag_code(d) == "E001"),
        "open should publish E001"
    );

    service.inner().did_close(close_params(uri.clone())).await;
    let closed = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri))
            .await
            .expect("pull after close"),
    );
    assert!(closed.is_empty(), "close must clear pull diagnostics");
}

#[tokio::test]
async fn full_change_reanalyzes() {
    let original = read_mod("trend_rbc_gov_inv");
    let mutated = original.replacen("log_n = log(n);\n\nend;", "log_n = log(n);\n", 1);
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), original, 1))
        .await;
    service
        .inner()
        .did_change(change_params(uri.clone(), mutated, 2))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri))
            .await
            .expect("pull after change"),
    );
    assert_thin_codes(&items);
    assert!(
        items.iter().any(|d| diag_code(d) == "E001"),
        "FULL didChange mutation should publish E001; got {:?}",
        items.iter().map(diag_code).collect::<Vec<_>>()
    );
    assert!(
        !items.iter().any(|d| is_p_digits(&diag_code(d))),
        "didChange must stay own-only; got {:?}",
        items.iter().map(diag_code).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn slice21_checks_follow_unsaved_full_changes() {
    let uri = file_url(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("slice21-unsaved.mod"));
    let text = "var y r; varexo e; parameters p; p=.5;\nmodel; y=p+e; end;\nsteady_state_model; y=0; end;\nplanner_objective y^2; ramsey_model(instruments=(r));\n";
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.into(), 1))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri.clone()))
            .await
            .unwrap(),
    );
    assert!(
        !items
            .iter()
            .any(|d| matches!(diag_code(d).as_str(), "W022" | "W042")),
        "{items:?}"
    );

    service
        .inner()
        .did_change(change_params(
            uri.clone(),
            text.replace("y=p+e", "y=0*p+e"),
            2,
        ))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri.clone()))
            .await
            .unwrap(),
    );
    let p = items
        .iter()
        .find(|d| diag_code(d) == "W022")
        .expect("unused p after edit");
    assert_eq!(
        p.message,
        "Parameter(s) p not used in model equations or steady_state_model"
    );
    assert_eq!(p.severity, Some(DiagnosticSeverity::WARNING));

    service
        .inner()
        .did_change(change_params(
            uri.clone(),
            text.replace("y=p+e", "y=p+0*e"),
            3,
        ))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri.clone()))
            .await
            .unwrap(),
    );
    assert!(
        items
            .iter()
            .any(|d| diag_code(d) == "E021" && d.severity == Some(DiagnosticSeverity::ERROR)),
        "{items:?}"
    );

    service
        .inner()
        .did_change(change_params(uri.clone(), format!("{text}resid(1);"), 4))
        .await;
    let items = pull_items(service.inner().diagnostic(pull_params(uri)).await.unwrap());
    assert!(
        items.iter().any(|d| diag_code(d) == "E001"
            && d.message == "syntax error, unexpected INT_NUMBER, expecting NON_ZERO"),
        "{items:?}"
    );
    assert!(!items.iter().any(|d| diag_code(d) == "E271"), "{items:?}");
}

#[tokio::test]
async fn watched_files_invalidates_overlay() {
    let dir = std::env::temp_dir().join(format!(
        "dygnosis-lsp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let helper = dir.join("helper.inc");
    let parent = dir.join("parent.mod");
    fs::write(&helper, "disk_only = 1;\n").unwrap();
    fs::write(&parent, "@#include \"helper.inc\"\nvar y;\n").unwrap();

    let mut ws = Workspace::new();
    ws.load_from_disk(&parent).unwrap();
    ws.update_document(helper.to_str().unwrap(), "overlay_only = 1;\n");
    let parent_key = parent.to_str().unwrap();
    let names = assignment_names(ws.get_effective_model(parent_key).unwrap());
    assert!(
        names.contains(&"overlay_only".to_string()),
        "overlay should splice, got {names:?}"
    );
    assert!(
        !names.contains(&"disk_only".to_string()),
        "disk helper must not win while overlay is set: {names:?}"
    );

    ws.remove_document(helper.to_str().unwrap());
    let names = assignment_names(ws.get_effective_model(parent_key).unwrap());
    assert!(
        names.contains(&"disk_only".to_string()),
        "remove_document should let disk win, got {names:?}"
    );
    assert!(
        !names.contains(&"overlay_only".to_string()),
        "overlay must not survive remove_document: {names:?}"
    );

    fs::write(&helper, "parameters helper_var;\nhelper_var = 1;\n").unwrap();
    let parent_src = "@#include \"helper.inc\"\nvar y;\nmodel;\ny = helper_var;\nend;\n";
    fs::write(&parent, parent_src).unwrap();
    let parent_uri = file_url(&parent);
    let helper_uri = file_url(&helper);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(parent_uri.clone(), parent_src.to_string(), 1))
        .await;
    let before = pull_items(
        service
            .inner()
            .diagnostic(pull_params(parent_uri.clone()))
            .await
            .expect("pull before watch"),
    );
    assert!(
        !before.iter().any(|d| diag_code(d) == "E020"),
        "included helper_var should not be E020: {:?}",
        before.iter().map(diag_code).collect::<Vec<_>>()
    );

    fs::write(&helper, "parameters other;\nother = 1;\n").unwrap();
    service
        .inner()
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent::new(helper_uri, FileChangeType::CHANGED)],
        })
        .await;
    let after = pull_items(
        service
            .inner()
            .diagnostic(pull_params(parent_uri))
            .await
            .expect("pull after watch"),
    );
    assert!(
        after.iter().any(|d| diag_code(d) == "E020"),
        "watched-file refresh should drop helper_var and emit E020; got {:?}",
        after.iter().map(diag_code).collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn open_sims_wu_2019_publishes_i050() {
    let text = read_mod("sims_wu_2019");
    let uri = archive_url("sims_wu_2019");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri))
            .await
            .expect("pull"),
    );
    let info = items
        .iter()
        .find(|d| diag_code(d) == "I050")
        .expect("I050 on sims_wu_2019");
    assert_eq!(info.message, I050_MESSAGE);
    assert!(!info.message.contains("Compute Steady State"));
}

#[tokio::test]
async fn did_save_reanalyzes() {
    let original = read_mod("trend_rbc_gov_inv");
    let mutated = original.replacen("log_n = log(n);\n\nend;", "log_n = log(n);\n", 1);
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), original, 1))
        .await;
    service
        .inner()
        .did_save(save_params(uri.clone(), mutated))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri))
            .await
            .expect("pull after save"),
    );
    assert_thin_codes(&items);
    assert!(
        items.iter().any(|d| diag_code(d) == "E001"),
        "didSave mutation should publish own E001 even when the binary is present; got {:?}",
        items.iter().map(diag_code).collect::<Vec<_>>()
    );
    assert!(
        !items.iter().any(|d| is_p_digits(&diag_code(d))),
        "didSave must stay own-only; got {:?}",
        items.iter().map(diag_code).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn workspace_diagnostic_lists_open_docs() {
    let trend = read_mod("trend_rbc_gov_inv");
    let sims = read_mod("sims_wu_2019");
    let trend_uri = archive_url("trend_rbc_gov_inv");
    let sims_uri = archive_url("sims_wu_2019");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(trend_uri.clone(), trend, 1))
        .await;
    service
        .inner()
        .did_open(open_params(sims_uri.clone(), sims, 1))
        .await;
    let items = workspace_items(
        service
            .inner()
            .workspace_diagnostic(workspace_pull_params())
            .await
            .expect("workspace pull"),
    );
    let uris: Vec<Url> = items.iter().map(|(u, _)| u.clone()).collect();
    assert!(uris.contains(&trend_uri), "missing trend: {uris:?}");
    assert!(uris.contains(&sims_uri), "missing sims: {uris:?}");
    let sims_diags = items
        .iter()
        .find(|(u, _)| u == &sims_uri)
        .map(|(_, d)| d)
        .expect("sims row");
    assert!(sims_diags.iter().any(|d| diag_code(d) == "I050"));
}

fn pos_at(text: &str, byte: usize) -> Position {
    let index = dygnosis::span::LineIndex::new(text);
    let p = index.position_utf16(text, byte as u32);
    Position::new(p.line, p.character)
}

fn tdp(uri: Url, text: &str, byte: usize) -> TextDocumentPositionParams {
    TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri },
        position: pos_at(text, byte),
    }
}

fn hover_markdown(h: Hover) -> String {
    match h.contents {
        HoverContents::Markup(m) => m.value,
        HoverContents::Scalar(MarkedString::String(s)) => s,
        other => panic!("unexpected hover contents: {other:?}"),
    }
}

fn completion_labels(resp: CompletionResponse) -> Vec<String> {
    match resp {
        CompletionResponse::Array(items) => items.into_iter().map(|i| i.label).collect(),
        CompletionResponse::List(list) => list.items.into_iter().map(|i| i.label).collect(),
    }
}

async fn completion_items_at(
    server: &dygnosis::server::Backend,
    uri: &Url,
    text: &str,
    byte: usize,
) -> Vec<CompletionItem> {
    match server
        .completion(CompletionParams {
            text_document_position: tdp(uri.clone(), text, byte),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .await
        .unwrap()
        .expect("completion")
    {
        CompletionResponse::Array(items) => items,
        CompletionResponse::List(list) => list.items,
    }
}

#[allow(deprecated)]
fn nested_symbols(resp: DocumentSymbolResponse) -> Vec<DocumentSymbol> {
    match resp {
        DocumentSymbolResponse::Nested(syms) => syms,
        DocumentSymbolResponse::Flat(_) => panic!("expected Nested document symbols, got Flat"),
    }
}

fn top_level_names(syms: &[DocumentSymbol]) -> Vec<&str> {
    syms.iter().map(|s| s.name.as_str()).collect()
}

fn child_names<'a>(syms: &'a [DocumentSymbol], parent: &str) -> Vec<&'a str> {
    let parent_sym = syms
        .iter()
        .find(|s| s.name == parent)
        .unwrap_or_else(|| panic!("missing outline parent {parent:?}"));
    parent_sym
        .children
        .as_ref()
        .map(|c| c.iter().map(|s| s.name.as_str()).collect())
        .unwrap_or_default()
}

fn assert_no_symbol_named(syms: &[DocumentSymbol], forbidden: &str) {
    for s in syms {
        assert_ne!(
            s.name.as_str(),
            forbidden,
            "outline still has {forbidden:?}"
        );
        if let Some(children) = &s.children {
            assert_no_symbol_named(children, forbidden);
        }
    }
}

fn fixture_mod(rel: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel);
    path.canonicalize()
        .unwrap_or_else(|e| panic!("canonicalize {}: {e}", path.display()))
}

fn read_fixture_mod(rel: &str) -> String {
    let path = fixture_mod(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn companion_open(rel: &str) -> (Url, String) {
    let path = fixture_mod(&format!("companions/{rel}"));
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", path.display()))
        .replace("\r\n", "\n");
    (file_url(&path), text)
}

fn link_params(uri: Url) -> DocumentLinkParams {
    DocumentLinkParams {
        text_document: TextDocumentIdentifier { uri },
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
    }
}

fn definition_params(uri: Url, text: &str, byte: usize) -> GotoDefinitionParams {
    GotoDefinitionParams {
        text_document_position_params: tdp(uri, text, byte),
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
    }
}

fn link_target_contains(link: &DocumentLink, needle: &str) -> bool {
    link.target
        .as_ref()
        .is_some_and(|u| u.as_str().contains(needle))
}

fn byte_on_trimmed_line(text: &str, trimmed: &str) -> usize {
    let mut off = 0usize;
    for line in text.lines() {
        if line.trim() == trimmed {
            return off + line.find(trimmed).expect("trimmed needle");
        }
        off += line.len() + 1;
    }
    panic!("missing line {trimmed:?}");
}

fn zero_start_range() -> Range {
    Range::new(Position::new(0, 0), Position::new(0, 0))
}

fn slice_range(text: &str, range: Range) -> String {
    let index = dygnosis::span::LineIndex::new(text);
    let start = index.offset_utf16(
        text,
        dygnosis::span::Position {
            line: range.start.line,
            character: range.start.character,
        },
    );
    let end = index.offset_utf16(
        text,
        dygnosis::span::Position {
            line: range.end.line,
            character: range.end.character,
        },
    );
    text[start as usize..end as usize].to_string()
}

fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut spans: Vec<(u32, u32, &str)> = edits
        .iter()
        .map(|e| {
            let index = dygnosis::span::LineIndex::new(text);
            let start = index.offset_utf16(
                text,
                dygnosis::span::Position {
                    line: e.range.start.line,
                    character: e.range.start.character,
                },
            );
            let end = index.offset_utf16(
                text,
                dygnosis::span::Position {
                    line: e.range.end.line,
                    character: e.range.end.character,
                },
            );
            (start, end, e.new_text.as_str())
        })
        .collect();
    spans.sort_by_key(|(s, _, _)| std::cmp::Reverse(*s));
    let mut out = text.to_string();
    for (start, end, new) in spans {
        out.replace_range(start as usize..end as usize, new);
    }
    out
}

fn rename_changes(edit: WorkspaceEdit) -> std::collections::HashMap<Url, Vec<TextEdit>> {
    let DocumentChanges::Edits(documents) = edit.document_changes.expect("versioned rename") else {
        panic!("text edits")
    };
    documents
        .into_iter()
        .map(|document| {
            (
                document.text_document.uri,
                document
                    .edits
                    .into_iter()
                    .map(|edit| match edit {
                        OneOf::Left(edit) => edit,
                        OneOf::Right(_) => panic!("plain rename edit"),
                    })
                    .collect(),
            )
        })
        .collect()
}

// W012 owns the native line, including comments. An end inside the CRLF
// made editor and agent ranges extend past the last addressable column.
#[tokio::test]
async fn helper_warning_ends_before_the_line_break_in_both_column_units() {
    let uri = file_url(&PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("helper.mod"));
    for newline in ["\n", "\r\n", "\r"] {
        for tail in ["", "// cases", " % λ🚲"] {
            let line = format!("helper=1;{tail}");
            let text = ["var y;", &line, "model; y=1; end;"].join(newline);
            let mcp = dygnosis::dynare_diagnose(&text, None, None);
            let warning = mcp.iter().find(|row| row.code == "W012").unwrap();
            assert_eq!(
                (
                    warning.line,
                    warning.column,
                    warning.end_line,
                    warning.end_column
                ),
                (2, 1, 2, line.chars().count() as u32 + 1),
                "{text:?}"
            );
            let (service, _socket) = new_service();
            service
                .inner()
                .did_open(open_params(uri.clone(), text.clone(), 1))
                .await;
            let items = pull_items(
                service
                    .inner()
                    .diagnostic(pull_params(uri.clone()))
                    .await
                    .unwrap(),
            );
            let editor = items.iter().find(|row| diag_code(row) == "W012").unwrap();
            assert_eq!(
                editor.range,
                Range::new(
                    Position::new(1, 0),
                    Position::new(1, line.encode_utf16().count() as u32)
                ),
                "{text:?}"
            );
        }
    }
}

#[tokio::test]
async fn utf16_emoji_diagnostic_and_rename() {
    let text = "var \u{1F600}\u{1F600}y;\n";
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("utf16-emoji.mod");
    let uri = Url::from_file_path(&path).expect("file url");
    let y = text.find('y').unwrap();

    let mcp = dygnosis::dynare_diagnose(text, None, None);
    let mcp_e001 = mcp
        .iter()
        .find(|d| d.code == "E001")
        .expect("MCP E001 on the emoji");
    assert_eq!(mcp_e001.line, 1);
    assert_eq!(mcp_e001.end_column, 7);

    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri.clone()))
            .await
            .expect("pull"),
    );
    let lsp_e001 = items
        .iter()
        .find(|d| diag_code(d) == "E001")
        .expect("LSP E001 on the emoji");
    assert_eq!(lsp_e001.range.end.line, 0);
    assert_eq!(lsp_e001.range.end.character, 8);
    assert_ne!(lsp_e001.range.end.character + 1, mcp_e001.end_column);

    let hover = service
        .inner()
        .hover(HoverParams {
            text_document_position_params: tdp(uri.clone(), text, y),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("hover rpc")
        .expect("hover");
    let hover_range = hover.range.expect("hover range");
    assert_eq!(hover_range.start.character, 8);
    assert_eq!(slice_range(text, hover_range), "y");

    let edit = service
        .inner()
        .rename(RenameParams {
            text_document_position: tdp(uri.clone(), text, y),
            new_name: "z".into(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("rename rpc")
        .expect("rename edit");
    let edits = rename_changes(edit).remove(&uri).expect("edits");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].range.start.character, 8);
    assert_eq!(edits[0].range.end.character, 9);
    assert_eq!(slice_range(text, edits[0].range), "y");
    assert_eq!(apply_edits(text, &edits), "var \u{1F600}\u{1F600}z;\n");
}

fn first_assignment_betta(text: &str) -> usize {
    text.find("betta   =")
        .or_else(|| text.find("betta ="))
        .expect("betta assignment")
}

fn copilot_file(archive_dir: &str, name: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".agents/skills/use-dynare/references/model-archive")
        .join(archive_dir)
        .join(name);
    path.canonicalize()
        .unwrap_or_else(|e| panic!("canonicalize {}: {e}", path.display()))
}

fn read_copilot_file(archive_dir: &str, name: &str) -> String {
    let path = copilot_file(archive_dir, name);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn initialize_capabilities_wave_b() {
    let result = initialize_result();
    assert!(result.capabilities.hover_provider.is_some());
    assert!(result.capabilities.completion_provider.is_some());
    assert!(result.capabilities.rename_provider.is_some());
    assert!(result.capabilities.code_action_provider.is_some());
    assert!(result.capabilities.document_symbol_provider.is_some());
    assert!(result.capabilities.workspace_symbol_provider.is_some());
    assert!(result.capabilities.definition_provider.is_some());
    assert!(result.capabilities.declaration_provider.is_some());
    assert!(result.capabilities.type_definition_provider.is_some());
    assert!(result.capabilities.references_provider.is_some());
    assert!(result.capabilities.document_highlight_provider.is_some());
    assert!(result.capabilities.linked_editing_range_provider.is_some());
    assert!(result.capabilities.signature_help_provider.is_some());
    assert_eq!(
        result.capabilities.text_document_sync,
        Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL))
    );

    let json = serde_json::to_string(&result).expect("serialize initialize result");
    for forbidden in [
        "dynare/computeSteadyState",
        "dynare/runDynare",
        "Compute Steady State",
    ] {
        assert!(
            !json.contains(forbidden),
            "initialize JSON contains {forbidden:?}: {json}"
        );
    }
}

#[tokio::test]
async fn hover_betta_is_parameter_no_ss_solve() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = first_assignment_betta(&text);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let hover = service
        .inner()
        .hover(HoverParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("hover rpc")
        .expect("hover");
    let md = hover_markdown(hover);
    assert!(md.contains("Parameter"), "hover: {md}");
    assert!(md.contains("0.99") || md.contains("Value:"), "hover: {md}");
    assert!(!md.contains("Computed steady state"));
    assert!(!md.contains("Compute Steady State"));
}

#[tokio::test]
async fn hover_endogenous_includes_timing() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = text.find("k(-1)^alppha").expect("k lag in production");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let hover = service
        .inner()
        .hover(HoverParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("hover rpc")
        .expect("hover");
    let md = hover_markdown(hover);
    assert!(md.contains("Endogenous"), "hover: {md}");
    assert!(md.contains("Timing:"), "hover: {md}");
    assert!(!md.contains("Computed steady state"));
}

#[tokio::test]
async fn hover_heterogeneous_endogenous_uses_its_model_timing() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/p_hank/accepted_family.mod")
        .canonicalize()
        .expect("HANK fixture");
    let text = fs::read_to_string(&path)
        .expect("HANK source")
        .replace("\r\n", "\n");
    let uri = file_url(&path);
    let byte = text.find("yh(-1)").expect("heterogeneous lag");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let hover = service
        .inner()
        .hover(HoverParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("hover rpc")
        .expect("hover");
    let md = hover_markdown(hover);
    assert!(md.contains("Timing: **predetermined**"), "hover: {md}");
    assert!(!md.to_ascii_lowercase().contains("unused"), "hover: {md}");
}

#[tokio::test]
async fn hover_heterogeneous_only_lag_is_not_unused() {
    let text = "heterogeneity_dimension d;\nvar y;\nvar(heterogeneity=d) a;\nmodel;\ny = 0;\nend;\nmodel(heterogeneity=d);\na = a(-1);\nend;\n";
    let uri = Url::parse("file:///tmp/het_only_lag.mod").unwrap();
    let byte = text.rfind("a(-1)").expect("lag");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;
    let md = hover_markdown(
        service
            .inner()
            .hover(HoverParams {
                text_document_position_params: tdp(uri, text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .expect("hover rpc")
            .expect("hover"),
    );
    assert!(md.contains("Endogenous"), "hover: {md}");
    assert!(md.contains("Timing: **predetermined**"), "hover: {md}");
    assert!(!md.to_ascii_lowercase().contains("unused"), "hover: {md}");
}

#[tokio::test]
async fn heterogeneity_names_reach_completion_and_hover() {
    let text = include_str!("fixtures/p_hank/accepted_family.mod").replace("\r\n", "\n");
    let uri = Url::parse("file:///tmp/het_names.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;

    for (name, help, kind) in [
        (
            "heterogeneity_dimension",
            "heterogeneity dimension names",
            CompletionItemKind::KEYWORD,
        ),
        (
            "heterogeneity_load_steady_state",
            "MAT file or a workspace variable",
            CompletionItemKind::KEYWORD,
        ),
        (
            "heterogeneity_compute_steady_state",
            "optionally calibrating",
            CompletionItemKind::KEYWORD,
        ),
        (
            "heterogeneity_solve",
            "linearized heterogeneous-agent",
            CompletionItemKind::KEYWORD,
        ),
        (
            "heterogeneity_simulate",
            "IRFs or a simulation",
            CompletionItemKind::KEYWORD,
        ),
        (
            "heterogeneity",
            "var, varexo, parameters, model, or shocks",
            CompletionItemKind::PROPERTY,
        ),
        (
            "SUM",
            "contemporaneous heterogeneous endogenous",
            CompletionItemKind::FUNCTION,
        ),
    ] {
        let needle = if name == "heterogeneity" {
            "var(heterogeneity"
        } else {
            name
        };
        let byte = text.find(needle).unwrap() + needle.len() - name.len();
        let items = completion_items_at(service.inner(), &uri, &text, byte).await;
        let item = items.iter().find(|item| item.label == name).unwrap();
        assert_eq!(item.kind, Some(kind), "{name} kind");
        let Some(Documentation::String(doc)) = &item.documentation else {
            panic!("{name} completion is missing text help");
        };
        assert!(doc.contains(help), "{name} completion: {doc}");
        let needle = if name == "heterogeneity" {
            "var(heterogeneity"
        } else {
            name
        };
        let byte = text.find(needle).unwrap() + needle.len() - name.len();
        let md = hover_markdown(
            service
                .inner()
                .hover(HoverParams {
                    text_document_position_params: tdp(uri.clone(), &text, byte),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .expect("hover rpc")
                .expect("name hover"),
        );
        let hover_help = if name == "heterogeneity" {
            "heterogeneity dimension"
        } else {
            help
        };
        assert!(md.contains(hover_help), "{name} hover: {md}");
    }

    let opener = "heterogeneity_simulate(";
    let start = text.find(opener).unwrap();
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri.clone(), &text, start + opener.len()),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("option completion"),
    );
    assert!(labels.iter().any(|label| label == "print"));
    assert!(labels.iter().any(|label| label == "noprint"));
    assert!(labels.iter().any(|label| label == "graph"));
    let print_byte = start + text[start..].find("irf").unwrap();
    let md = hover_markdown(
        service
            .inner()
            .hover(HoverParams {
                text_document_position_params: tdp(uri.clone(), &text, print_byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .expect("hover rpc")
            .expect("irf hover"),
    );
    assert!(md.contains("heterogeneity_simulate"), "hover: {md}");
    assert!(md.contains("IRFs"), "hover: {md}");

    let text = "var(heterogeneity=d) a;\nvarexo(heterogeneity=d) e;\nparameters(heterogeneity=d) p;\nmodel(heterogeneity=d);\na = a(-1);\nend;\nshocks(heterogeneity=d, overwrite);\nvar e; stderr 0.01;\nend;\nshocks(overwrite, heterogeneity=d);\nvar e; stderr 0.02;\nend;\n";
    let uri = Url::parse("file:///tmp/het_option_completion.mod").unwrap();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;
    for opener in [
        "var(",
        "varexo(",
        "parameters(",
        "model(",
        "shocks(",
        "shocks(overwrite, ",
    ] {
        let start = text.find(opener).unwrap() + opener.len();
        let items = match service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri.clone(), text, start),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("option completion")
        {
            CompletionResponse::Array(items) => items,
            CompletionResponse::List(list) => list.items,
        };
        let item = items
            .iter()
            .find(|item| item.label == "heterogeneity")
            .unwrap_or_else(|| panic!("{opener} missing heterogeneity: {items:?}"));
        assert_eq!(item.kind, Some(CompletionItemKind::PROPERTY), "{opener}");
        let Some(Documentation::String(doc)) = &item.documentation else {
            panic!("{opener} missing option help");
        };
        assert!(
            doc.to_ascii_lowercase().contains("heterogeneity dimension"),
            "{opener}: {doc}"
        );
    }
}

#[tokio::test]
async fn hover_stoch_simul_option() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = text.find("order=1").expect("order option");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let hover = service
        .inner()
        .hover(HoverParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("hover rpc")
        .expect("hover");
    let md = hover_markdown(hover);
    assert!(md.contains("stoch_simul"), "hover: {md}");
    assert!(md.contains("option"), "hover: {md}");
    assert_eq!(md.lines().next(), Some("**`stoch_simul` option**"), "{md}");
    assert!(md.contains("Order of Taylor approximation"), "{md}");
}

#[tokio::test]
async fn document_symbols_keep_written_declarations_with_metadata() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let resp = service
        .inner()
        .document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("symbols rpc")
        .expect("symbols");
    let nested = nested_symbols(resp);
    assert_eq!(
        child_names(&nested, "var"),
        [
            "y", "c", "k", "n", "invest", "ig", "kg", "z", "w", "rk", "log_y", "log_c", "log_k",
            "log_kg", "log_ig", "log_n"
        ]
    );
    let declarations = nested
        .iter()
        .find(|row| row.name == "var")
        .unwrap()
        .children
        .as_ref()
        .unwrap();
    // Written Outline rows retain declared metadata. Timing remains a model
    // fact shown by hover and does not become a written declaration detail.
    for (name, metadata) in [
        ("k", "private capital, detrended"),
        ("c", "consumption, detrended"),
        ("y", "output, detrended"),
    ] {
        let row = declarations.iter().find(|row| row.name == name).unwrap();
        assert!(row.detail.as_deref().unwrap().contains(metadata), "{row:?}");
    }
    for (name, class) in [
        ("k", "predetermined"),
        ("c", "forward-looking"),
        ("y", "static"),
    ] {
        let row = declarations.iter().find(|row| row.name == name).unwrap();
        let hover = service
            .inner()
            .hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: archive_url("trend_rbc_gov_inv"),
                    },
                    position: row.selection_range.start,
                },
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            hover_markdown(hover).contains(class),
            "{name} hover lost {class}"
        );
    }
    assert!(nested.iter().any(|row| row.name == "steady_state_model"));
    assert!(nested.iter().any(|row| row.name == "stoch_simul"));
    assert_no_symbol_named(&nested, "var (endogenous)");
}

#[tokio::test]
async fn document_symbols_show_blocks_commands_and_uncounted_rows() {
    let text = read_fixture_mod("lsp/outline_timing.mod");
    let path = fixture_mod("lsp/outline_timing.mod");
    let uri = file_url(&path);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let resp = service
        .inner()
        .document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("symbols rpc")
        .expect("symbols");
    let nested = nested_symbols(resp);
    assert_eq!(
        top_level_names(&nested),
        ["var", "varexo", "parameters", "model", "initval"]
    );
    // Parameter assignments have no Outline row; their declarations remain.
    assert_eq!(child_names(&nested, "parameters"), ["rho"]);
    assert_eq!(child_names(&nested, "var"), ["y", "k", "w", "a", "u"]);
    let declarations = nested
        .iter()
        .find(|row| row.name == "var")
        .unwrap()
        .children
        .as_ref()
        .unwrap();
    assert!(declarations.iter().all(|row| row.detail.is_none()));
    let mixed = declarations.iter().find(|row| row.name == "k").unwrap();
    let hover = service
        .inner()
        .hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: file_url(&path),
                },
                position: mixed.selection_range.start,
            },
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .unwrap();
    assert!(hover_markdown(hover).contains("mixed"));
    // The parent supplies the type; plain names must not repeat it as a detail.
    for category in ["varexo", "parameters"] {
        let declarations = nested
            .iter()
            .find(|row| row.name == category)
            .unwrap()
            .children
            .as_ref()
            .unwrap();
        assert!(declarations.iter().all(|row| row.detail.is_none()));
    }
    assert!(nested.iter().all(|row| row.name != "forward-looking"));
    let model = dygnosis::parse(&text);
    let model_children = nested
        .iter()
        .find(|s| s.name == "model")
        .and_then(|s| s.children.as_ref())
        .expect("model children");
    assert_eq!(model_children.len(), model.equations.len());
}

#[tokio::test]
async fn workspace_symbols_across_open_docs() {
    let trend = read_mod("trend_rbc_gov_inv");
    let sims = read_mod("sims_wu_2019");
    let trend_uri = archive_url("trend_rbc_gov_inv");
    let sims_uri = archive_url("sims_wu_2019");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(trend_uri.clone(), trend, 1))
        .await;
    service
        .inner()
        .did_open(open_params(sims_uri.clone(), sims, 1))
        .await;
    let symbols = service
        .inner()
        .symbol(WorkspaceSymbolParams {
            query: String::new(),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("workspace symbol rpc")
        .expect("workspace symbols");
    assert!(
        symbols.iter().any(|s| s.location.uri == trend_uri),
        "trend missing from workspace symbols"
    );
    assert!(
        symbols.iter().any(|s| s.location.uri == sims_uri),
        "sims missing from workspace symbols"
    );
}

#[tokio::test]
async fn definition_jumps_to_decl() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let use_byte = first_assignment_betta(&text);
    let decl_line = text
        .lines()
        .position(|l| {
            l.contains("parameters betta") || l.trim_start().starts_with("parameters betta")
        })
        .or_else(|| {
            text.lines()
                .position(|l| l.contains("parameters") && text.lines().any(|x| x.contains("betta")))
        })
        .expect("parameters line") as u32;
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let loc = match service
        .inner()
        .goto_definition(GotoDefinitionParams {
            text_document_position_params: tdp(uri.clone(), &text, use_byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("definition rpc")
        .expect("definition")
    {
        GotoDefinitionResponse::Scalar(loc) => loc,
        GotoDefinitionResponse::Array(mut locs) => locs.remove(0),
        other => panic!("unexpected definition: {other:?}"),
    };
    assert_eq!(loc.uri, uri);
    assert_eq!(
        loc.range.start.line, decl_line,
        "expected parameters-line decl, got line {}",
        loc.range.start.line
    );
}

#[tokio::test]
async fn declaration_and_type_definition_match_definition() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = first_assignment_betta(&text);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let params = GotoDefinitionParams {
        text_document_position_params: tdp(uri, &text, byte),
        work_done_progress_params: WorkDoneProgressParams::default(),
        partial_result_params: PartialResultParams::default(),
    };
    let definition = service
        .inner()
        .goto_definition(params.clone())
        .await
        .expect("definition rpc")
        .expect("definition");
    let declaration = service
        .inner()
        .goto_declaration(params.clone())
        .await
        .expect("declaration rpc")
        .expect("declaration");
    let type_definition = service
        .inner()
        .goto_type_definition(params)
        .await
        .expect("type definition rpc")
        .expect("type definition");
    assert_eq!(definition, declaration);
    assert_eq!(definition, type_definition);
}

#[tokio::test]
async fn references_skip_comment() {
    let mut text = read_mod("trend_rbc_gov_inv");
    text.insert_str(0, "// betta\n");
    let uri = archive_url("trend_rbc_gov_inv");
    let comment_byte = text.find("// betta").unwrap() + 3;
    let real_byte = first_assignment_betta(&text);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let refs = service
        .inner()
        .references(ReferenceParams {
            text_document_position: tdp(uri.clone(), &text, real_byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        })
        .await
        .expect("references rpc")
        .expect("references");
    assert!(!refs.is_empty(), "expected at least one real ident hit");
    let comment_range = {
        let start = pos_at(&text, comment_byte);
        let end = pos_at(&text, comment_byte + 5);
        Range::new(start, end)
    };
    for loc in &refs {
        assert_ne!(
            loc.range, comment_range,
            "comment span must not be a reference"
        );
        let slice = slice_range(&text, loc.range);
        assert_eq!(slice, "betta", "reference slice {slice:?}");
        assert!(
            loc.range.start != comment_range.start,
            "reference must not start at comment betta"
        );
    }
}

#[tokio::test]
async fn highlight_betta() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = first_assignment_betta(&text);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let hits = service
        .inner()
        .document_highlight(DocumentHighlightParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("highlight rpc")
        .expect("highlights");
    assert!(!hits.is_empty());
    for h in hits {
        assert_eq!(slice_range(&text, h.range), "betta");
    }
}

#[tokio::test]
async fn completion_stoch_simul_options() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = text.find("stoch_simul(").expect("stoch_simul") + "stoch_simul(".len();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri, &text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("completion"),
    );
    assert!(
        labels.iter().any(|l| l == "order" || l == "irf"),
        "stoch_simul options missing order/irf: {labels:?}"
    );
}

/// The six family names this slice added to `DYNARE_KEYWORDS`, so command-name
/// completion offers them: the list is hand-kept and does not read the catalog.
#[tokio::test]
async fn completion_offers_the_moment_family_keywords() {
    let text = "var y;\n\n".to_string();
    let uri = Url::parse("file:///tmp/moment_keywords_test.mod").unwrap();
    let byte = text.len() - 1;
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri, &text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("completion"),
    );
    for name in [
        "method_of_moments",
        "matched_moments",
        "matched_irfs",
        "matched_irfs_weights",
        "irf_calibration",
        "moment_calibration",
    ] {
        assert!(
            labels.iter().any(|l| l == name),
            "keyword {name} missing: {labels:?}"
        );
    }
}

#[tokio::test]
async fn semi_structural_options_reach_completion_and_hover() {
    let text = include_str!("fixtures/p_pac/accepted_family.mod");
    let uri = Url::parse("file:///tmp/semi_structural_options.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;

    for (command, option, help, expected) in [
        (
            "var_model",
            "structural",
            "Bare flag",
            vec!["eqtags", "model_name", "structural"],
        ),
        (
            "trend_component_model",
            "targets",
            "Subset of eqtags",
            vec!["eqtags", "model_name", "targets"],
        ),
        (
            "var_expectation_model",
            "discount",
            "Numeric literal or parameter",
            vec![
                "auxiliary_model_name",
                "discount",
                "expression",
                "horizon",
                "model_name",
                "time_shift",
                "variable",
            ],
        ),
        (
            "pac_model",
            "discount",
            "Declared parameter",
            vec![
                "auxiliary_model_name",
                "auxname",
                "discount",
                "growth",
                "kind",
                "model_name",
            ],
        ),
    ] {
        let opener = format!("{command}(");
        let start = text.find(&opener).unwrap();
        let option_byte = start + text[start..].find(option).unwrap();
        let md = hover_markdown(
            service
                .inner()
                .hover(HoverParams {
                    text_document_position_params: tdp(uri.clone(), text, option_byte),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .expect("hover rpc")
                .expect("option hover"),
        );
        assert!(md.contains(help), "{command}.{option} hover: {md}");
        let labels = completion_labels(
            service
                .inner()
                .completion(CompletionParams {
                    text_document_position: tdp(uri.clone(), text, start + opener.len()),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .expect("completion rpc")
                .expect("option completion"),
        );
        assert_eq!(labels, expected, "{command} options");
    }
}

#[tokio::test]
async fn semi_structural_names_reach_completion_and_hover() {
    let text = format!(
        "{}\ndeterministic_trends; x(0.1); end;\n",
        include_str!("fixtures/p_pac/accepted_family.mod")
    );
    let uri = Url::parse("file:///tmp/semi_structural_names.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;

    for (name, help, kind) in [
        (
            "var_model",
            "VAR auxiliary model",
            CompletionItemKind::KEYWORD,
        ),
        (
            "trend_component_model",
            "trend component auxiliary model",
            CompletionItemKind::KEYWORD,
        ),
        (
            "var_expectation_model",
            "named forecast",
            CompletionItemKind::KEYWORD,
        ),
        (
            "pac_model",
            "PAC expectation model",
            CompletionItemKind::KEYWORD,
        ),
        (
            "pac_target_info",
            "needs auxname and kind",
            CompletionItemKind::KEYWORD,
        ),
        (
            "deterministic_trends",
            "deterministic trends",
            CompletionItemKind::KEYWORD,
        ),
        (
            "var_expectation",
            "named var_expectation_model",
            CompletionItemKind::FUNCTION,
        ),
        (
            "pac_expectation",
            "named pac_model",
            CompletionItemKind::FUNCTION,
        ),
        (
            "pac_target_nonstationary",
            "nonstationary part",
            CompletionItemKind::FUNCTION,
        ),
    ] {
        let needle = if name == "deterministic_trends" {
            format!("{name};")
        } else {
            format!("{name}(")
        };
        let byte = text.find(&needle).unwrap();
        let items = completion_items_at(service.inner(), &uri, &text, byte).await;
        let item = items.iter().find(|item| item.label == name).unwrap();
        assert_eq!(item.kind, Some(kind), "{name} kind");
        let Some(Documentation::String(doc)) = &item.documentation else {
            panic!("{name} completion is missing text help");
        };
        assert!(doc.contains(help), "{name} completion: {doc}");
        let written_name = if name == "deterministic_trends" {
            "deterministic_trends;".to_string()
        } else {
            format!("{name}(")
        };
        let byte = text.find(&written_name).unwrap();
        let md = hover_markdown(
            service
                .inner()
                .hover(HoverParams {
                    text_document_position_params: tdp(uri.clone(), &text, byte),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .expect("hover rpc")
                .expect("name hover"),
        );
        assert!(md.contains(help), "{name} hover: {md}");
    }
}

/// The two IRF blocks the catalog gained: `overwrite` reaches hover and
/// completion through the command name before the parenthesis.
#[tokio::test]
async fn matched_irfs_overwrite_reaches_hover_and_completion() {
    let text = "var y c;\nvarexo e;\nparameters a;\na = 0.5;\nmodel;\ny = a*y(-1) + e;\nc = y;\nend;\n\nmatched_irfs(overwrite);\nvar y; varexo e; periods 1; values 1; end;\n";
    let uri = Url::parse("file:///tmp/matched_irfs_overwrite_test.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;

    let byte = text.find("overwrite").expect("overwrite word");
    let md = hover_markdown(
        service
            .inner()
            .hover(HoverParams {
                text_document_position_params: tdp(uri.clone(), text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .expect("hover rpc")
            .expect("hover"),
    );
    assert!(md.contains("matched_irfs"), "hover: {md}");
    assert_eq!(md.lines().next(), Some("**`matched_irfs` option**"), "{md}");
    assert!(
        md.contains("replaces the current matched_irfs block"),
        "{md}"
    );

    let byte = text.find("matched_irfs(").expect("matched_irfs opener") + "matched_irfs(".len();
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri, text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("completion"),
    );
    assert!(
        labels.iter().any(|l| l == "overwrite"),
        "matched_irfs option overwrite missing: {labels:?}"
    );
}

#[tokio::test]
async fn shock_overwrite_hover_uses_its_block_description() {
    const BASE: &str = "var y; varexo e; parameters p; p=.5; model; y=p*y(-1)+e; end;\n";
    for (command, option, body, expected, unrelated) in [
        (
            "shocks",
            "overwrite",
            "end;",
            "other skew rows remain",
            "earlier shock_paths blocks",
        ),
        (
            "shocks",
            "OVERWRITE",
            "end;",
            "other skew rows remain",
            "earlier shock_paths blocks",
        ),
        (
            "mshocks",
            "overwrite",
            "var e; periods 2; values 1.1; end;",
            "earlier deterministic shocks",
            "measurement-error settings",
        ),
        (
            "shock_paths",
            "overwrite",
            "var e; periods 2; values 1; end;",
            "perfect_foresight_controlled_paths entries",
            "measurement-error settings",
        ),
    ] {
        let text = format!("{BASE}{command}({option}); {body}\n");
        let uri = Url::parse(&format!("file:///tmp/{command}_{option}_catalog.mod")).unwrap();
        let (service, _socket) = new_service();
        service
            .inner()
            .did_open(open_params(uri.clone(), text.clone(), 1))
            .await;

        let option_byte = text.find(option).unwrap();
        let md = hover_markdown(
            service
                .inner()
                .hover(HoverParams {
                    text_document_position_params: tdp(uri.clone(), &text, option_byte),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .expect("hover rpc")
                .expect("hover"),
        );
        assert!(md.contains(expected), "{command} hover: {md}");
        assert!(!md.contains(unrelated), "{command} hover: {md}");
        assert_eq!(
            md.lines().next(),
            Some(format!("**`{command}` option**").as_str()),
            "{command} hover: {md}"
        );

        let labels = completion_labels(
            service
                .inner()
                .completion(CompletionParams {
                    text_document_position: tdp(uri, &text, option_byte),
                    work_done_progress_params: WorkDoneProgressParams::default(),
                    partial_result_params: PartialResultParams::default(),
                    context: None,
                })
                .await
                .expect("completion rpc")
                .expect("completion"),
        );
        assert!(
            labels.contains(&"overwrite".to_string()),
            "{command}: {labels:?}"
        );
        assert!(
            labels.contains(&"learnt_in".to_string()),
            "{command}: {labels:?}"
        );
    }
}

#[tokio::test]
async fn heterogeneous_shocks_overwrite_hover_names_that_dimension() {
    const HET: &str = "Clears earlier variance, standard-error, covariance, and correlation settings for this heterogeneity dimension.";
    // The option on either side of overwrite determines whether earlier
    // rows from the aggregate model or one dimension are affected.
    for gap in [" ", "\r\n\t", " /* 😀 */ "] {
        for name in ["d", "households"] {
            let dim = format!("heterogeneity={name}");
            for args in [
                format!("{dim},{gap}overwrite"),
                format!("overwrite,{gap}{dim}"),
            ] {
                let text = &format!(
                    "heterogeneity_dimension {name};\nvarexo({dim}) e;\nshocks({args});\nvar e; stderr 0.01;\nend;\n"
                );
                let uri = Url::parse("file:///tmp/het_shocks_overwrite.mod").unwrap();
                let (service, _socket) = new_service();
                service
                    .inner()
                    .did_open(open_params(uri.clone(), text.to_string(), 1))
                    .await;
                let option_byte = text.find("overwrite").unwrap();
                let md = hover_markdown(
                    service
                        .inner()
                        .hover(HoverParams {
                            text_document_position_params: tdp(uri, text, option_byte),
                            work_done_progress_params: WorkDoneProgressParams::default(),
                        })
                        .await
                        .expect("hover rpc")
                        .expect("hover"),
                );
                assert!(md.contains(HET), "hover: {md}");
                assert!(!md.contains("other skew rows remain"), "hover: {md}");
            }
        }
    }
}

#[tokio::test]
async fn completion_includes_exogenous() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = text.find("var ").expect("var decl");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri, &text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("completion"),
    );
    assert!(
        labels.iter().any(|l| l == "eps_z" || l.starts_with("eps_")),
        "default completion missing varexo: {labels:?}"
    );
}

#[tokio::test]
async fn completion_nsam_spelling() {
    let text = "sensitivity(\n".to_string();
    let uri = Url::parse("file:///tmp/nsam_test.mod").unwrap();
    let byte = text.find('(').unwrap() + 1;
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri, &text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("completion"),
    );
    assert!(
        labels.iter().any(|l| l == "Nsam"),
        "expected exact Nsam, got {labels:?}"
    );
}

/// The dotted `prior` statement: its head is a symbol, so the option list is
/// reached through the word after the dot, not through a command name.
#[tokio::test]
async fn dotted_prior_reaches_hover_and_completion() {
    let text = "var y; parameters alpha;\nalpha.prior(shape=beta, mean=0.5, stdev=0.1);\n";
    let uri = Url::parse("file:///tmp/dotted_prior_test.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;

    let byte = text.find("stdev=").expect("stdev option");
    let md = hover_markdown(
        service
            .inner()
            .hover(HoverParams {
                text_document_position_params: tdp(uri.clone(), text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
            })
            .await
            .expect("hover rpc")
            .expect("hover"),
    );
    assert!(md.contains("prior"), "hover: {md}");
    assert_eq!(md.lines().next(), Some("**`prior` option**"), "{md}");
    assert!(md.contains("NONNEGATIVE_NUMBER"), "{md}");

    let byte = text.find("mean=0.5").expect("mean option");
    let labels = completion_labels(
        service
            .inner()
            .completion(CompletionParams {
                text_document_position: tdp(uri, text, byte),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
                context: None,
            })
            .await
            .expect("completion rpc")
            .expect("completion"),
    );
    for name in ["shape", "domain", "variance"] {
        assert!(
            labels.iter().any(|l| l == name),
            "prior option {name} missing: {labels:?}"
        );
    }
}

#[tokio::test]
async fn prepare_rename_rejects_comment() {
    let mut text = read_mod("trend_rbc_gov_inv");
    text.insert_str(0, "// betta\n");
    let uri = archive_url("trend_rbc_gov_inv");
    let comment_byte = text.find("// betta").unwrap() + 3;
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let prep = service
        .inner()
        .prepare_rename(tdp(uri, &text, comment_byte))
        .await
        .expect_err("comment Rename must explain refusal");
    assert!(
        !prep.message.trim().is_empty(),
        "comment cursor must not be renameable: {prep:?}"
    );
}

// A line comment or directive ending at a bare CR must not swallow
// Rename or parameter hover targets, even before Outline has run.
#[tokio::test]
async fn rename_after_comment_or_directive_preserves_original_offsets() {
    for nl in ["\r", "\r\n", "\n"] {
        for header in ["% rho", "// rho", "@#define FLAG = 1"] {
            for outline in [false, true] {
                let text = format!(
                    "{header}{nl}/* 🚲 */ var y; parameters rho; rho=0.5; model; y=rho; end;"
                );
                let uri = Url::parse("file:///written/rename-lines.mod").unwrap();
                let (service, _socket) = new_service();
                let server = service.inner();
                server
                    .did_open(open_params(uri.clone(), text.clone(), 1))
                    .await;
                if outline {
                    server
                        .document_symbol(DocumentSymbolParams {
                            text_document: TextDocumentIdentifier { uri: uri.clone() },
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap();
                }
                let (_, body) = text.split_once(nl).unwrap();
                // Build UTF-16 positions independently of the server's line index.
                let position =
                    |at: usize| Position::new(1, body[..at].encode_utf16().count() as u32);
                let cursor = TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: position(body.rfind("rho").unwrap()),
                };
                let edit = server
                    .rename(RenameParams {
                        text_document_position: cursor,
                        new_name: "beta_disc".into(),
                        work_done_progress_params: Default::default(),
                    })
                    .await
                    .unwrap_or_else(|err| panic!("{header} {nl:?} {outline}: {err:?}"))
                    .unwrap();
                let changes = rename_changes(edit);
                let mut edits = changes[&uri].clone();
                edits.sort_by_key(|edit| edit.range.start);
                let expected: Vec<_> = body
                    .match_indices("rho")
                    .map(|(at, name)| TextEdit {
                        range: Range::new(position(at), position(at + name.len())),
                        new_text: "beta_disc".into(),
                    })
                    .collect();
                assert_eq!(edits, expected, "{header} {nl:?} {outline}");
                let range = expected[0].range;
                let hover = server
                    .hover(HoverParams {
                        text_document_position_params: TextDocumentPositionParams {
                            text_document: TextDocumentIdentifier { uri: uri.clone() },
                            position: range.start,
                        },
                        work_done_progress_params: Default::default(),
                    })
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("missing hover after {header} {nl:?} {outline}"));
                assert_eq!(hover.range, Some(range));
                let md = hover_markdown(hover);
                assert!(md.contains("Parameter") && md.contains("0.5"), "{md}");
            }
        }
    }
}

#[tokio::test]
async fn rename_betta_in_file() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = first_assignment_betta(&text);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let edit = service
        .inner()
        .rename(RenameParams {
            text_document_position: tdp(uri.clone(), &text, byte),
            new_name: "beta_disc".into(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("rename rpc")
        .expect("rename edit");
    let changes = rename_changes(edit);
    let edits = changes.get(&uri).expect("edits for trend");
    let new_text = apply_edits(&text, edits);
    assert!(new_text.contains("beta_disc"));
    assert!(
        !new_text.contains("betta =") && !new_text.contains("betta   ="),
        "leftover betta assignment in {new_text}"
    );
}

#[tokio::test]
async fn rename_swff_cross_file() {
    let mod_text = read_copilot_file("swff", "swff.mod");
    let inc_text = read_copilot_file("swff", "swff_params.inc");
    let mod_uri = file_url(&copilot_file("swff", "swff.mod"));
    let inc_uri = file_url(&copilot_file("swff", "swff_params.inc"));
    let shared = ["alppha", "rho", "gstar"]
        .into_iter()
        .find(|n| mod_text.contains(n) && inc_text.contains(n))
        .expect("shared ident");
    let byte = mod_text.find(shared).expect("ident in swff.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(mod_uri.clone(), mod_text.clone(), 1))
        .await;
    service
        .inner()
        .did_open(open_params(inc_uri.clone(), inc_text.clone(), 1))
        .await;
    let edit = service
        .inner()
        .rename(RenameParams {
            text_document_position: tdp(mod_uri.clone(), &mod_text, byte),
            new_name: format!("{shared}_renamed"),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("rename rpc")
        .expect("rename edit");
    let changes = rename_changes(edit);
    let mod_edits = changes.get(&mod_uri).map(|e| e.len()).unwrap_or(0);
    let inc_edits = changes.get(&inc_uri).map(|e| e.len()).unwrap_or(0);
    assert!(
        mod_edits > 0 && inc_edits > 0,
        "expected nonempty edits in both open buffers; mod={mod_edits} inc={inc_edits}"
    );
}

#[tokio::test]
async fn code_action_e001_fix() {
    let mutated =
        read_mod("trend_rbc_gov_inv").replacen("log_n = log(n);\n\nend;", "log_n = log(n);\n", 1);
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), mutated, 1))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri.clone()))
            .await
            .expect("pull"),
    );
    let e001 = items.iter().find(|d| diag_code(d) == "E001").expect("E001");
    let actions = service
        .inner()
        .code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range: e001.range,
            context: CodeActionContext {
                diagnostics: vec![e001.clone()],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("codeAction rpc")
        .expect("actions");
    let action = actions
        .iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) => Some(ca),
            CodeActionOrCommand::Command(_) => None,
        })
        .expect("code action");
    assert_eq!(action.kind.as_ref(), Some(&CodeActionKind::QUICKFIX));
    assert!(action.edit.is_some(), "expected WorkspaceEdit");
    assert!(
        !action.title.contains("Compute Steady State"),
        "title: {}",
        action.title
    );
}

#[tokio::test]
async fn linked_editing_betta() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = first_assignment_betta(&text);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let ranges = service
        .inner()
        .linked_editing_range(LinkedEditingRangeParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("linked rpc")
        .expect("linked ranges");
    assert!(
        ranges.ranges.len() >= 2,
        "expected ≥2 linked ranges, got {}",
        ranges.ranges.len()
    );
}

fn full_range(text: &str) -> Range {
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.last().copied().unwrap_or("");
    Range::new(
        Position::new(0, 0),
        Position::new(
            lines.len().saturating_sub(1) as u32,
            last.encode_utf16().count() as u32,
        ),
    )
}

fn fmt_opts() -> FormattingOptions {
    FormattingOptions {
        tab_size: 4,
        insert_spaces: false,
        properties: Default::default(),
        trim_trailing_whitespace: None,
        insert_final_newline: None,
        trim_final_newlines: None,
    }
}

fn assert_no_out_json(json: &str) {
    for forbidden in [
        "dynare/computeSteadyState",
        "dynare/runDynare",
        "Compute Steady State",
    ] {
        assert!(
            !json.contains(forbidden),
            "JSON contains {forbidden:?}: {json}"
        );
    }
}

#[test]
fn initialize_capabilities_wave_c() {
    let result = initialize_result();
    assert!(result.capabilities.inlay_hint_provider.is_some());
    assert!(result.capabilities.folding_range_provider.is_some());
    assert!(result.capabilities.selection_range_provider.is_some());
    assert!(result.capabilities.document_link_provider.is_some());
    assert!(result.capabilities.semantic_tokens_provider.is_some());
    assert!(result.capabilities.code_lens_provider.is_none());
    assert!(result.capabilities.call_hierarchy_provider.is_some());
    assert!(result.capabilities.document_formatting_provider.is_some());
    assert!(
        result
            .capabilities
            .document_range_formatting_provider
            .is_some()
    );
    assert!(result.capabilities.signature_help_provider.is_some());
    assert_eq!(
        result.capabilities.text_document_sync,
        Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL))
    );
    let mut commands = result
        .capabilities
        .execute_command_provider
        .as_ref()
        .expect("executeCommand")
        .commands
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    commands.sort_unstable();
    assert_eq!(
        commands,
        [
            "dynare/analysisContext",
            "dynare/cancelWorkspace",
            "dynare/captureRename",
            "dynare/compareModelSnapshots",
            "dynare/documentOwners",
            "dynare/explainDiagnostic",
            "dynare/explainIncludeResolution",
            "dynare/modelInfo",
            "dynare/recheckWorkspace",
            "dynare/setAnalysisConfiguration",
            "dynare/setDocumentContext",
            "dynare/showEffectiveModel",
            "dynare/sourceCandidates",
            "dynare/validateComparisonInputs",
            "dynare/workspaceCheckLocation",
            "dynare/workspaceStatus",
        ]
    );

    let json = serde_json::to_string(&result).expect("serialize initialize result");
    assert_no_out_json(&json);
    assert!(json.contains("inlayHintProvider"), "{json}");
    assert!(!json.contains("codeLensProvider"), "{json}");
}

#[tokio::test]
async fn inlay_hints_are_available_on_real_calibration_expressions() {
    let text = read_mod("trend_rbc_gov_inv").replacen("betta   = 0.99;", "betta   = 1-0.01;", 1);
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let rows = service
        .inner()
        .inlay_hint(InlayHintParams {
            text_document: TextDocumentIdentifier { uri },
            range: full_range(&text),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("inlay provider")
        .expect("hint list");
    assert_eq!(rows.len(), 1);
    assert!(matches!(&rows[0].label, InlayHintLabel::String(label) if label == "= 0.99"));
}

#[tokio::test]
async fn folding_includes_model_block() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let ranges = service
        .inner()
        .folding_range(FoldingRangeParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("folding rpc")
        .expect("ranges");
    assert!(
        ranges.iter().any(|r| {
            r.collapsed_text
                .as_deref()
                .is_some_and(|t| t.contains("model"))
                || r.kind == Some(FoldingRangeKind::Region)
        }),
        "folding: {ranges:?}"
    );
}

#[tokio::test]
async fn selection_range_at_betta_expands() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = first_assignment_betta(&text);
    let pos = pos_at(&text, byte);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let sels = service
        .inner()
        .selection_range(SelectionRangeParams {
            text_document: TextDocumentIdentifier { uri },
            positions: vec![pos],
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("selection rpc")
        .expect("selection");
    let first = sels.first().expect("one selection");
    let ident = slice_range(&text, first.range);
    assert!(ident.contains("betta"), "innermost range {ident:?}");
    assert!(first.parent.is_some(), "expected parent expansion");
}

#[tokio::test]
async fn document_links_swff_params() {
    let text = read_mod("swff");
    let uri = archive_url("swff");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let links = service
        .inner()
        .document_link(DocumentLinkParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("links rpc")
        .expect("links");
    assert!(
        links.iter().any(|l| {
            l.target
                .as_ref()
                .map(|u| u.as_str().contains("swff_params"))
                .unwrap_or(false)
        }),
        "links: {links:?}"
    );
}

#[tokio::test]
async fn document_links_swff_run_script() {
    let text = read_mod("swff");
    let uri = archive_url("swff");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let links = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links rpc")
        .expect("links");
    let run = links
        .iter()
        .find(|l| link_target_contains(l, "run_swff.m"))
        .unwrap_or_else(|| panic!("run_script link missing: {links:?}"));
    assert_eq!(run.tooltip.as_deref(), Some("run_script run_swff.m"));
    assert_eq!(run.range.start.line, 0);
    assert_eq!(
        slice_range(&text, run.range),
        text.lines().next().expect("first line")
    );
    assert!(
        links
            .iter()
            .all(|l| !link_target_contains(l, "swff_ff_coeffs")),
        "swff_ff_coeffs.m is not a companion of swff.mod: {links:?}"
    );
}

#[tokio::test]
async fn document_links_ss_present_on_steady() {
    let (uri, text) = companion_open("ss_present/ss_present.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let links = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links rpc")
        .expect("links");
    let ss = links
        .iter()
        .find(|l| link_target_contains(l, "ss_present_steadystate.m"))
        .unwrap_or_else(|| panic!("steady_state_file link missing: {links:?}"));
    assert_eq!(
        ss.tooltip.as_deref(),
        Some("steady_state_file ss_present_steadystate.m")
    );
    assert_eq!(slice_range(&text, ss.range), "steady");
    assert_ne!(
        ss.range.start.line, 0,
        "ss_present named_in is the steady command, not line 0"
    );
}

#[tokio::test]
async fn document_links_ident_helper() {
    let (uri, text) = companion_open("ident_helper/ident_helper.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let links = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links rpc")
        .expect("links");
    let helper = links
        .iter()
        .find(|l| link_target_contains(l, "my_ss_helper.m"))
        .unwrap_or_else(|| panic!("helper_m link missing: {links:?}"));
    assert_eq!(helper.tooltip.as_deref(), Some("helper_m my_ss_helper.m"));
    assert_eq!(slice_range(&text, helper.range), "my_ss_helper");
}

#[tokio::test]
async fn document_links_data_file() {
    let (uri, text) = companion_open("data_file.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let links = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links rpc")
        .expect("links");
    let data = links
        .iter()
        .find(|l| link_target_contains(l, "data_file.csv"))
        .unwrap_or_else(|| panic!("datafile link missing: {links:?}"));
    assert_eq!(data.tooltip.as_deref(), Some("datafile data_file.csv"));
    assert_eq!(slice_range(&text, data.range), "'data_file.csv'");
}

#[tokio::test]
async fn document_links_leftover_csv() {
    let (uri, text) = companion_open("leftover_csv.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let links = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links rpc")
        .expect("links");
    let leftover = links
        .iter()
        .find(|l| link_target_contains(l, "leftover.csv"))
        .unwrap_or_else(|| panic!("leftover datafile link missing: {links:?}"));
    assert_eq!(leftover.tooltip.as_deref(), Some("datafile leftover.csv"));
    assert_eq!(slice_range(&text, leftover.range), "'leftover.csv'");
}

#[tokio::test]
async fn document_links_named_missing_has_no_companion_links() {
    let (uri, text) = companion_open("named_missing.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let links = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links rpc")
        .unwrap_or_default();
    for banned in [
        "missing_data.csv",
        "missing_mode",
        "missing_data_file.csv",
        "missing_gsa.mat",
        "missing_initval.csv",
        "missing_histval.csv",
        "missing_ext",
        "missing_helper.m",
    ] {
        assert!(
            links.iter().all(|l| !link_target_contains(l, banned)),
            "unresolved {banned} must not be a document link: {links:?}"
        );
    }
}

#[tokio::test]
async fn definition_swff_first_line_jumps_to_run_script() {
    let text = read_mod("swff");
    let uri = archive_url("swff");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let loc = match service
        .inner()
        .goto_definition(definition_params(uri, &text, 0))
        .await
        .expect("definition rpc")
        .expect("definition")
    {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected Scalar run_script definition, got {other:?}"),
    };
    assert!(
        loc.uri.as_str().contains("run_swff.m"),
        "expected run_swff.m, got {}",
        loc.uri
    );
    assert_eq!(loc.range, zero_start_range());
}

#[tokio::test]
async fn definition_ss_present_steady_jumps_to_steadystate() {
    let (uri, text) = companion_open("ss_present/ss_present.mod");
    let byte = byte_on_trimmed_line(&text, "steady;");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let loc = match service
        .inner()
        .goto_definition(definition_params(uri, &text, byte))
        .await
        .expect("definition rpc")
        .expect("definition")
    {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected Scalar steady_state_file definition, got {other:?}"),
    };
    assert!(
        loc.uri.as_str().contains("ss_present_steadystate.m"),
        "expected ss_present_steadystate.m, got {}",
        loc.uri
    );
    assert_eq!(loc.range, zero_start_range());
}

#[tokio::test]
async fn definition_ident_helper_jumps_to_m() {
    let (uri, text) = companion_open("ident_helper/ident_helper.mod");
    let byte = text.find("my_ss_helper").expect("helper ident");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let loc = match service
        .inner()
        .goto_definition(definition_params(uri, &text, byte))
        .await
        .expect("definition rpc")
        .expect("definition")
    {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected Scalar helper_m definition, got {other:?}"),
    };
    assert!(
        loc.uri.as_str().contains("my_ss_helper.m"),
        "expected my_ss_helper.m, got {}",
        loc.uri
    );
    assert_eq!(loc.range, zero_start_range());
}

#[tokio::test]
async fn definition_data_file_and_leftover_csv() {
    let (uri, text) = companion_open("data_file.mod");
    let byte = text.find("'data_file.csv'").expect("datafile span") + 1;
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let loc = match service
        .inner()
        .goto_definition(definition_params(uri, &text, byte))
        .await
        .expect("definition rpc")
        .expect("definition")
    {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected Scalar datafile definition, got {other:?}"),
    };
    assert!(
        loc.uri.as_str().contains("data_file.csv"),
        "expected data_file.csv, got {}",
        loc.uri
    );
    assert_eq!(loc.range, zero_start_range());

    let (uri, text) = companion_open("leftover_csv.mod");
    let byte = text.find("'leftover.csv'").expect("leftover span") + 1;
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let loc = match service
        .inner()
        .goto_definition(definition_params(uri, &text, byte))
        .await
        .expect("definition rpc")
        .expect("definition")
    {
        GotoDefinitionResponse::Scalar(loc) => loc,
        other => panic!("expected Scalar leftover definition, got {other:?}"),
    };
    assert!(
        loc.uri.as_str().contains("leftover.csv"),
        "expected leftover.csv, got {}",
        loc.uri
    );
    assert_eq!(loc.range, zero_start_range());
}

#[tokio::test]
async fn definition_named_missing_is_none() {
    let (uri, text) = companion_open("named_missing.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    for needle in ["missing_mode", "missing_ext", "'missing_data.csv'"] {
        let byte = text
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle}"));
        let resp = service
            .inner()
            .goto_definition(definition_params(uri.clone(), &text, byte))
            .await
            .expect("definition rpc");
        assert!(
            resp.is_none(),
            "unresolved {needle} must not jump: {resp:?}"
        );
    }
}

#[tokio::test]
async fn watched_delete_drops_companion_link() {
    let dir = std::env::temp_dir().join(format!(
        "dygnosis-lsp-companion-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let src_mod = fixture_mod("companions/ss_present/ss_present.mod");
    let src_ss = fixture_mod("companions/ss_present/ss_present_steadystate.m");
    let dst_mod = dir.join("ss_present.mod");
    let dst_ss = dir.join("ss_present_steadystate.m");
    fs::copy(&src_mod, &dst_mod).unwrap();
    fs::copy(&src_ss, &dst_ss).unwrap();
    let dst_mod = dst_mod.canonicalize().unwrap();
    let dst_ss = dst_ss.canonicalize().unwrap();
    let text = fs::read_to_string(&dst_mod).unwrap().replace("\r\n", "\n");
    let uri = file_url(&dst_mod);
    let ss_uri = file_url(&dst_ss);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let before = service
        .inner()
        .document_link(link_params(uri.clone()))
        .await
        .expect("links before")
        .expect("companion link before delete");
    assert!(
        before
            .iter()
            .any(|l| link_target_contains(l, "ss_present_steadystate.m")),
        "expected steadystate link before delete: {before:?}"
    );

    fs::remove_file(&dst_ss).unwrap();
    service
        .inner()
        .did_change_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent::new(ss_uri, FileChangeType::DELETED)],
        })
        .await;
    let after = service
        .inner()
        .document_link(link_params(uri))
        .await
        .expect("links after")
        .unwrap_or_default();
    assert!(
        after
            .iter()
            .all(|l| !link_target_contains(l, "ss_present_steadystate.m")),
        "DELETE of companion must drop the document link: {after:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rename_skips_open_m_buffer() {
    let (mod_uri, mod_text) = companion_open("ident_helper/ident_helper.mod");
    let m_path = fixture_mod("companions/ident_helper/my_ss_helper.m");
    let m_text = fs::read_to_string(&m_path)
        .unwrap_or_else(|e| panic!("fixture missing at {}: {e}", m_path.display()))
        .replace("\r\n", "\n");
    let m_uri = file_url(&m_path);
    let byte = byte_on_trimmed_line(&mod_text, "var y;");
    let y_byte = mod_text[byte..]
        .find('y')
        .map(|i| byte + i)
        .expect("y in var y");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(mod_uri.clone(), mod_text.clone(), 1))
        .await;
    service
        .inner()
        .did_open(open_params(m_uri.clone(), m_text, 1))
        .await;
    let edit = service
        .inner()
        .rename(RenameParams {
            text_document_position: tdp(mod_uri.clone(), &mod_text, y_byte),
            new_name: "y_renamed".into(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("rename rpc")
        .expect("rename edit");
    let changes = rename_changes(edit);
    assert!(
        changes.get(&mod_uri).is_some_and(|e| !e.is_empty()),
        "expected edits in the .mod: {changes:?}"
    );
    assert!(
        !changes.contains_key(&m_uri),
        "rename must not put a .m URI in WorkspaceEdit: {changes:?}"
    );
}

#[tokio::test]
async fn semantic_tokens_full_classifies_betta_or_y() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let tokens = service
        .inner()
        .semantic_tokens_full(SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("semantic rpc")
        .expect("tokens");
    let data = match tokens {
        SemanticTokensResult::Tokens(t) => t.data,
        SemanticTokensResult::Partial(p) => p.data,
    };
    assert!(!data.is_empty(), "expected nonempty semantic tokens");
    let index = dygnosis::span::LineIndex::new(&text);
    let mut line = 0u32;
    let mut col = 0u32;
    let mut found = false;
    for tok in &data {
        if tok.delta_line == 0 {
            col += tok.delta_start;
        } else {
            line += tok.delta_line;
            col = tok.delta_start;
        }
        let start = index.offset_utf16(
            &text,
            dygnosis::span::Position {
                line,
                character: col,
            },
        );
        let end = index.offset_utf16(
            &text,
            dygnosis::span::Position {
                line,
                character: col + tok.length,
            },
        );
        let word = &text[start as usize..end as usize];
        if word == "betta" || word == "y" {
            found = true;
            break;
        }
    }
    assert!(found, "expected a betta or y token");
}

#[tokio::test]
async fn code_lens_is_not_provided() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let err = service
        .inner()
        .code_lens(CodeLensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect_err("code lens is not provided");
    assert_eq!(err.code, tower_lsp::jsonrpc::ErrorCode::MethodNotFound);
    let commands = initialize_result()
        .capabilities
        .execute_command_provider
        .expect("executeCommand")
        .commands;
    assert!(commands.iter().any(|c| c == "dynare/showEffectiveModel"));
    assert!(!commands.iter().any(|c| c == "dynare/runPreprocessor"));
}

#[tokio::test]
async fn formatting_tight_ops_matches_format_text() {
    let text = "y = exp(z) * k(-1);\n";
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;
    let edits = service
        .inner()
        .formatting(DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            options: fmt_opts(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("format rpc");
    let expected = dygnosis::format_text(text, "\t");
    match (edits, expected) {
        (None, None) => {}
        (Some(edits), None) => assert!(edits.is_empty(), "expected no edits, got {edits:?}"),
        (None, Some(formatted)) => panic!("LSP declined; library formatted to {formatted:?}"),
        (Some(edits), Some(formatted)) => {
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].new_text, formatted);
        }
    }
}

#[tokio::test]
async fn range_formatting_matches_format_range() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let edits = service
        .inner()
        .range_formatting(DocumentRangeFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 0), Position::new(3, 0)),
            options: fmt_opts(),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("range format rpc");
    let expected = dygnosis::format_range(&text, 0, 2, "\t");
    match (edits, expected) {
        (None, None) => {}
        (Some(edits), None) => assert!(edits.is_empty(), "expected no edits, got {edits:?}"),
        (None, Some((_, _, formatted))) => {
            panic!("LSP declined; library formatted to {formatted:?}")
        }
        (Some(edits), Some((_, _, formatted))) => {
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].new_text, formatted);
        }
    }
}

#[tokio::test]
async fn explain_diagnostic_w013_and_unknown_e040() {
    let (service, _socket) = new_service();
    let w013 = service
        .inner()
        .execute_command(ExecuteCommandParams {
            command: "dynare/explainDiagnostic".into(),
            arguments: vec![serde_json::json!({"code": "W013"})],
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("explain rpc")
        .expect("w013 value");
    let expected = dygnosis::explain::render_user_markdown("W013").expect("library W013");
    assert_eq!(w013, serde_json::Value::String(expected));

    let e040 = service
        .inner()
        .execute_command(ExecuteCommandParams {
            command: "dynare/explainDiagnostic".into(),
            arguments: vec![serde_json::json!({"code": "E040"})],
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("explain e040 rpc")
        .expect("e040 value");
    let s = e040.as_str().expect("unknown string");
    assert!(
        s.to_ascii_lowercase().contains("not")
            && (s.to_ascii_lowercase().contains("documented")
                || s.to_ascii_lowercase().contains("known")),
        "E040 body looks documented: {s}"
    );
    assert!(!s.contains("Equation count does not match"));
}

#[tokio::test]
async fn compare_models_trend_vs_sims_no_ss_fields() {
    let trend = read_mod("trend_rbc_gov_inv");
    let sims = read_mod("sims_wu_2019");
    let uri_a = archive_url("trend_rbc_gov_inv");
    let uri_b = archive_url("sims_wu_2019");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri_a.clone(), trend, 1))
        .await;
    service
        .inner()
        .did_open(open_params(uri_b.clone(), sims, 1))
        .await;
    let snapshot = compare_working(service.inner(), &uri_a, &uri_b).await;
    assert_eq!(snapshot["state"], "result", "{snapshot}");
    let diff = &snapshot["diff"];
    let rows = diff["semantic"]["rows"].as_array().expect("semantic rows");
    for family in ["symbols", "equations"] {
        assert!(
            rows.iter().any(|row| row["family"] == family
                && matches!(row["change"].as_str(), Some("added" | "removed"))),
            "{family} additions or removals"
        );
    }
    let obj = diff.as_object().expect("json object");
    for key in obj.keys() {
        let lower = key.to_ascii_lowercase();
        assert!(
            !lower.contains("steady_state")
                && !lower.contains("steadystate")
                && !lower.contains("computed"),
            "SS field in compareModelSnapshots: {key}"
        );
    }
}

#[tokio::test]
async fn compare_shock_locations_follow_open_document_edits() {
    let uri_a = archive_url("trend_rbc_gov_inv");
    let uri_b = archive_url("sims_wu_2019");
    let before = "varexo e;\nshocks;\nvar e; periods 2; values 1; end;\n";
    let after = "varexo e;\nshocks;\nvar e; periods 3; values 2; end;\n";
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri_a.clone(), before.into(), 1))
        .await;
    service
        .inner()
        .did_open(open_params(uri_b.clone(), after.into(), 1))
        .await;
    let edited = after.replacen("shocks;\n", "shocks;\n\n", 1);
    service
        .inner()
        .did_change(change_params(uri_b.clone(), edited, 2))
        .await;
    let snapshot = compare_working(service.inner(), &uri_a, &uri_b).await;
    assert_eq!(snapshot["state"], "result", "{snapshot}");
    let diff = &snapshot["diff"];
    let changes: Vec<_> = diff["semantic"]["rows"]
        .as_array()
        .expect("semantic rows")
        .iter()
        .filter(|row| row["family"] == "shocks" && row["name"] == "e")
        .collect();
    assert_eq!(changes.len(), 1, "{diff}");
    let navigation = &snapshot["navigation"];
    let target = navigation["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == changes[0]["pointer"])
        .expect("shock navigation");
    for (side, line) in [("before", 2), ("after", 3)] {
        let location = &target[side]["written_locations"][0];
        assert_eq!(location["range"]["start"]["line"], line, "{target}");
        assert_eq!(location["file_key"], navigation[side]["root_file"]);
        assert_eq!(location["input_id"], side);
    }
}

#[tokio::test]
async fn format_indent_request_uses_four_spaces() {
    let text = "var y;\nmodel;\ny=c;\nend;\n";
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;
    let edits = service
        .inner()
        .formatting(DocumentFormattingParams {
            text_document: TextDocumentIdentifier { uri },
            options: FormattingOptions {
                insert_spaces: true,
                ..fmt_opts()
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("format rpc")
        .expect("formatting edit");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].new_text, "var y;\nmodel;\n    y = c;\nend;\n");
}

#[tokio::test]
async fn call_hierarchy_prepare_on_endogenous() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let byte = text.find("k(-1)^alppha").expect("k lag");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let items = service
        .inner()
        .prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: tdp(uri, &text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("prepare rpc")
        .expect("items");
    assert!(
        items
            .iter()
            .any(|i| i.name == "k" || i.detail.as_deref() == Some("equation")),
        "items: {items:?}"
    );
    let variable = items
        .iter()
        .find(|i| i.name == "k")
        .cloned()
        .expect("variable item");
    let incoming = service
        .inner()
        .incoming_calls(CallHierarchyIncomingCallsParams {
            item: variable,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("incoming rpc")
        .expect("incoming");
    assert!(
        !incoming.is_empty(),
        "expected equations that use k via ident_refs"
    );
    let equation = items
        .iter()
        .find(|i| i.detail.as_deref() == Some("equation"))
        .cloned()
        .expect("equation item");
    let outgoing = service
        .inner()
        .outgoing_calls(CallHierarchyOutgoingCallsParams {
            item: equation,
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .await
        .expect("outgoing rpc")
        .expect("outgoing");
    assert!(
        outgoing.iter().any(|c| c.to.name == "k"),
        "outgoing missing k: {outgoing:?}"
    );
}

// Guards raw root parsing losing included declarations and repeated expanded equations.
#[tokio::test]
async fn call_hierarchy_maps_included_bindings_and_loop_equations() {
    for copies in [1, 2, 5] {
        for (prefix, newline) in [("", "\n"), ("/* λ🚀 */ ", "\r\n")] {
            check_included_hierarchy(copies, prefix, newline).await;
        }
    }
}

async fn check_included_hierarchy(copies: usize, prefix: &str, newline: &str) {
    let dir = std::env::temp_dir().join(format!(
        "dygnosis-hierarchy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let root_path = dir.join("root.mod");
    let decl_path = dir.join("decl.inc");
    let eq_path = dir.join("equations.inc");
    let root = format!("@#include \"decl.inc\"\nvar y;\nmodel;\n@#for k in 1:{copies}\n@#include \"equations.inc\"\n@#endfor\nend;\n").replace('\n',newline);
    let decl = format!("{prefix}parameters beta;{newline}");
    let eq = format!("{prefix}y = beta*y(-1);{newline}");
    let (root, decl, eq) = (root.as_str(), decl.as_str(), eq.as_str());
    fs::write(&root_path, root).unwrap();
    fs::write(&decl_path, decl).unwrap();
    fs::write(&eq_path, eq).unwrap();
    let root_uri = file_url(&root_path);
    let decl_uri = file_url(&decl_path);
    let eq_uri = file_url(&eq_path);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(root_uri, root.into(), 1))
        .await;
    service
        .inner()
        .did_open(open_params(decl_uri.clone(), decl.into(), 1))
        .await;
    service
        .inner()
        .did_open(open_params(eq_uri.clone(), eq.into(), 1))
        .await;
    let prepare = |uri: Url, text: &str, byte: usize| CallHierarchyPrepareParams {
        text_document_position_params: tdp(uri, text, byte),
        work_done_progress_params: Default::default(),
    };
    let declared = service
        .inner()
        .prepare_call_hierarchy(prepare(decl_uri.clone(), decl, decl.find("beta").unwrap()))
        .await
        .unwrap()
        .expect("declaration hierarchy");
    let beta = declared
        .into_iter()
        .find(|item| item.name == "beta")
        .expect("included parameter");
    assert_eq!(beta.uri, decl_uri);
    assert_eq!(slice_range(decl, beta.selection_range), "beta");
    let incoming = service
        .inner()
        .incoming_calls(CallHierarchyIncomingCallsParams {
            item: beta.clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap()
        .expect("incoming equations");
    assert_eq!(
        incoming.len(),
        copies,
        "each macro execution remains an equation occurrence: {incoming:?}"
    );
    for call in &incoming {
        assert_eq!(call.from.uri, eq_uri);
        assert!(slice_range(eq, call.from.range).contains("beta"));
        assert_eq!(slice_range(eq, call.from.selection_range), "y");
        assert!(
            call.from_ranges
                .iter()
                .any(|range| slice_range(eq, *range) == "beta")
        );
        let outgoing = service
            .inner()
            .outgoing_calls(CallHierarchyOutgoingCallsParams {
                item: call.from.clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("outgoing names");
        let beta_call = outgoing
            .iter()
            .find(|call| call.to.name == "beta")
            .expect("equation uses beta");
        assert_eq!(beta_call.to.uri, decl_uri);
        assert_eq!(slice_range(decl, beta_call.to.selection_range), "beta");
        assert!(
            beta_call
                .from_ranges
                .iter()
                .any(|range| slice_range(eq, *range) == "beta")
        );
    }
    for (i, call) in incoming.iter().enumerate() {
        assert!(
            incoming[..i]
                .iter()
                .all(|old| old.from.data != call.from.data),
            "macro copies must retain separate identities"
        );
    }
    // An equal-length edit in a child invalidates every item from the old
    // capture, even when none of the item's written ranges have moved.
    service
        .inner()
        .did_change(change_params(eq_uri, eq.replace('*', "+"), 2))
        .await;
    for call in incoming {
        let result = service
            .inner()
            .outgoing_calls(CallHierarchyOutgoingCallsParams {
                item: call.from,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await;
        assert!(
            result.is_err(),
            "stale equation after include edit: {result:?}"
        );
    }
}
// Guards split equations reporting occurrences outside the displayed source segment.
#[tokio::test]
async fn call_hierarchy_outgoing_ranges_stay_in_the_selected_equation_segment() {
    let dir = std::env::temp_dir().join(format!(
        "dygnosis-hierarchy-split-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let root_path = dir.join("root.mod");
    let part_path = dir.join("part.inc");
    let root = "parameters beta gamma;\nvar y;\nmodel;\ny = beta\n@#include \"part.inc\"\n + gamma;\nend;\n";
    let part = "+ beta\n";
    fs::write(&root_path, root).unwrap();
    fs::write(&part_path, part).unwrap();
    let root_uri = file_url(&root_path);
    let part_uri = file_url(&part_path);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(root_uri.clone(), root.into(), 1))
        .await;
    service
        .inner()
        .did_open(open_params(part_uri.clone(), part.into(), 1))
        .await;
    let mut equation_items = Vec::new();
    for (uri, text, needle) in [
        (root_uri.clone(), root, "y = beta"),
        (part_uri, part, "beta"),
        (root_uri, root, "+ gamma"),
    ] {
        let items = service
            .inner()
            .prepare_call_hierarchy(CallHierarchyPrepareParams {
                text_document_position_params: tdp(uri, text, text.find(needle).unwrap()),
                work_done_progress_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("equation segment");
        equation_items.push(
            items
                .into_iter()
                .find(|item| item.kind == SymbolKind::FUNCTION)
                .expect("equation item"),
        );
    }
    let identity = |item: &CallHierarchyItem| item.data.as_ref().unwrap()["equation"].clone();
    assert_eq!(
        identity(&equation_items[0]),
        identity(&equation_items[1]),
        "segments share one equation identity"
    );
    assert_eq!(
        identity(&equation_items[0]),
        identity(&equation_items[2]),
        "same-file segments share one equation identity"
    );
    for (item, expected) in
        equation_items
            .into_iter()
            .zip([vec!["beta", "y"], vec!["beta"], vec!["gamma"]])
    {
        let calls = service
            .inner()
            .outgoing_calls(CallHierarchyOutgoingCallsParams {
                item: item.clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap()
            .expect("outgoing calls");
        let names: Vec<_> = calls.iter().map(|call| call.to.name.as_str()).collect();
        assert_eq!(
            names, expected,
            "only the selected segment's uses can be reported"
        );
        for call in calls {
            assert!(
                !call.from_ranges.is_empty(),
                "every reported call has a written occurrence"
            );
            assert!(
                call.from_ranges
                    .iter()
                    .all(|range| item.range.start <= range.start && range.end <= item.range.end),
                "call ranges must lie inside the displayed equation segment: {item:?} {call:?}"
            );
        }
    }
}

// Guards reusing an equation identity after its analysis configuration changes.
#[tokio::test]
async fn call_hierarchy_rejects_items_after_configuration_changes() {
    let uri = Url::parse("file:///hierarchy-stale.mod").unwrap();
    let text = "parameters beta; var y; model; y=beta; end;\n";
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.into(), 1))
        .await;
    let items = service
        .inner()
        .prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: tdp(uri, text, text.find("y=beta").unwrap()),
            work_done_progress_params: Default::default(),
        })
        .await
        .unwrap()
        .expect("hierarchy items");
    let equation = items
        .into_iter()
        .find(|item| item.detail.as_deref() == Some("equation"))
        .expect("equation item");
    let initial = service
        .inner()
        .outgoing_calls(CallHierarchyOutgoingCallsParams {
            item: equation.clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
        .unwrap()
        .expect("current outgoing calls");
    assert!(
        initial.iter().any(|call| call.to.name == "beta"),
        "current item resolves beta: {initial:?}"
    );
    service
        .inner()
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"dynare":{"macroWorkLimit":1000000}}),
        })
        .await;
    let result = service
        .inner()
        .outgoing_calls(CallHierarchyOutgoingCallsParams {
            item: equation,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await;
    assert!(
        result.is_err(),
        "a stale hierarchy item must refuse rather than return old or unrelated calls: {result:?}"
    );
}

// Guards an exhausted macro budget looking like a complete hierarchy with no calls.
#[tokio::test]
async fn call_hierarchy_reports_incomplete_macro_expansion() {
    let uri = Url::parse("file:///hierarchy-incomplete.mod").unwrap();
    let text = "var y;\nmodel;\n@#for k in 1:100\ny=0;\n@#endfor\nend;\n";
    let (service, _socket) = new_service();
    service
        .inner()
        .did_change_configuration(DidChangeConfigurationParams {
            settings: serde_json::json!({"dynare":{"macroWorkLimit":1}}),
        })
        .await;
    service
        .inner()
        .did_open(open_params(uri.clone(), text.into(), 1))
        .await;
    let result = service
        .inner()
        .prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: tdp(uri, text, text.find("y;").unwrap()),
            work_done_progress_params: Default::default(),
        })
        .await;
    let error = result.expect_err("incomplete expansion must explain why hierarchy is unavailable");
    let explanation = format!("{error:?}").to_lowercase();
    assert!(
        explanation.contains("macro")
            && (explanation.contains("work") || explanation.contains("limit")),
        "missing macro work limit cause: {error:?}"
    );
}

#[tokio::test]
async fn did_save_clean_trend_has_no_e001() {
    let text = read_mod("trend_rbc_gov_inv");
    let uri = archive_url("trend_rbc_gov_inv");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    service
        .inner()
        .did_save(save_params(uri.clone(), text))
        .await;
    let items = pull_items(
        service
            .inner()
            .diagnostic(pull_params(uri))
            .await
            .expect("pull after clean save"),
    );
    assert!(
        !items.iter().any(|d| diag_code(d) == "E001"),
        "clean save must not keep dropped E001; got {:?}",
        items.iter().map(diag_code).collect::<Vec<_>>()
    );
    assert!(
        !items
            .iter()
            .any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
        "clean save must not keep own Error; got {:?}",
        items.iter().map(diag_code).collect::<Vec<_>>()
    );
}

async fn show_effective_payload(
    service: &tower_lsp::LspService<dygnosis::server::Backend>,
    uri: &Url,
) -> serde_json::Value {
    service
        .inner()
        .execute_command(ExecuteCommandParams {
            command: "dynare/showEffectiveModel".into(),
            arguments: vec![serde_json::json!({"uri": uri.as_str()})],
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await
        .expect("showEffectiveModel rpc")
        .expect("payload")
}

#[tokio::test]
async fn compare_snapshots_decline_incomplete_macro_in_root_and_include() {
    let (service, _socket) = new_service();
    let complete = Url::parse("file:///macro_compare_complete.mod").unwrap();
    let incomplete = Url::parse("file:///macro_compare_incomplete.mod").unwrap();
    let child = Url::parse("file:///macro_compare_child.inc").unwrap();
    let included_root = Url::parse("file:///macro_compare_included.mod").unwrap();
    service
        .inner()
        .did_open(open_params(
            complete.clone(),
            "var y; model; y=0; end;".into(),
            1,
        ))
        .await;
    service
        .inner()
        .did_open(open_params(
            incomplete.clone(),
            "@#define n=1:10001\nvar y; model; y=@{n}; end;".into(),
            1,
        ))
        .await;
    service
        .inner()
        .did_open(open_params(
            child,
            "@#define n=1:10001\nvar y; model; y=@{n}; end;".into(),
            1,
        ))
        .await;
    service
        .inner()
        .did_open(open_params(
            included_root.clone(),
            "@#include \"macro_compare_child.inc\"\n".into(),
            1,
        ))
        .await;
    for source in [incomplete, included_root] {
        let result = compare_working(service.inner(), &source, &complete).await;
        assert_eq!(result["state"], "failure", "{result}");
        assert_eq!(result["code"], "INCOMPLETE_INPUT", "{result}");
        assert!(result.get("diff").is_none(), "{result}");
    }
}

#[tokio::test]
async fn archive_command_round_trips_read_the_open_overlay() {
    // Archive paths with '..' used to miss the open document on a JSON URI
    // round trip. A disk fallback would return the archived model instead.
    for name in ["trend_rbc_gov_inv", "sims_wu_2019", "govt_rbc_irf_matching"] {
        let uri = archive_url(name);
        let source = copilot_file(name, &format!("{name}.mod"));
        let directory = source.parent().unwrap();
        let spelled = directory
            .join("..")
            .join(name)
            .join(source.file_name().unwrap());
        let (service, _socket) = new_service();
        for (i, path) in [source, spelled].into_iter().enumerate() {
            let marker = format!("overlay{i}");
            let text = format!("var {marker};\nmodel;\n{marker}=1;\nend;\n");
            if i == 0 {
                service
                    .inner()
                    .did_open(open_params(uri.clone(), text, 1))
                    .await;
            } else {
                service
                    .inner()
                    .did_change(change_params(uri.clone(), text, 2))
                    .await;
            }
            let round_trip = Url::parse(file_url(&path).as_str()).unwrap();
            let payload = show_effective_payload(&service, &round_trip).await;
            assert!(
                payload["effective_text"]
                    .as_str()
                    .is_some_and(|value| value.contains(&marker)),
                "{name} {round_trip}: {payload}"
            );
        }
    }
}

#[tokio::test]
async fn show_effective_model_evaluates_length() {
    let text = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/macro_action/unsupported_builtin.mod"),
    )
    .expect("macro fixture");
    let uri = Url::parse("file:///macro_incomplete.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let payload = show_effective_payload(&service, &uri).await;
    assert!(payload.get("status").is_none(), "{payload}");
    assert!(
        payload["effective_text"]
            .as_str()
            .unwrap()
            .contains("y = 2")
    );
    assert_ne!(payload["origins"], serde_json::json!([]));
    assert!(payload["macro_messages"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn show_effective_model_whole_eq_for() {
    let (uri, text) = expand_open("whole_eq_for.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let payload = show_effective_payload(&service, &uri).await;
    let payload_uri = payload.get("uri").and_then(|v| v.as_str()).expect("uri");
    assert_eq!(payload_uri, uri.as_str());
    assert!(
        !payload_uri.contains("dygnosis-effective") && !payload_uri.starts_with("untitled:"),
        "virtual scheme uri: {payload_uri}"
    );
    let effective = payload
        .get("effective_text")
        .and_then(|v| v.as_str())
        .expect("effective_text");
    assert!(effective.contains("y = 1"), "effective_text: {effective}");
    assert!(effective.contains("y = 2"), "effective_text: {effective}");
    assert!(effective.contains("y = 3"), "effective_text: {effective}");
    let origins = payload
        .get("origins")
        .and_then(|v| v.as_array())
        .expect("origins");
    assert_eq!(origins.len(), 3, "origins: {origins:?}");
    let indexes: Vec<u64> = origins
        .iter()
        .map(|o| o.get("index").and_then(|i| i.as_u64()).expect("index"))
        .collect();
    assert_eq!(indexes, vec![0, 1, 2]);
    let mut values = Vec::new();
    for origin in origins {
        let slice = slice_range(&text, json_range(origin));
        assert!(slice.contains("y = @{i}"), "origin slice {slice:?}");
        assert!(!slice.contains("@#define"), "origin slice {slice:?}");
        let frames = origin
            .get("origin_frames")
            .and_then(|v| v.as_array())
            .expect("origin_frames");
        assert_eq!(frames.len(), 1, "origin_frames: {frames:?}");
        assert_eq!(frames[0].get("kind").and_then(|k| k.as_str()), Some("for"));
        assert_eq!(
            frames[0].get("variable").and_then(|k| k.as_str()),
            Some("i")
        );
        values.push(
            frames[0]
                .get("value")
                .and_then(|k| k.as_str())
                .unwrap_or("")
                .to_string(),
        );
        let origin_uri = origin
            .get("origin_uri")
            .and_then(|v| v.as_str())
            .expect("origin_uri");
        assert!(
            origin_uri.contains("whole_eq_for.mod"),
            "origin_uri {origin_uri}"
        );
    }
    assert_eq!(values, ["1", "2", "3"]);
}

#[tokio::test]
async fn show_effective_model_hank_includes_heterogeneous_origins() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/p_hank/accepted_family.mod")
        .canonicalize()
        .expect("HANK fixture");
    let text = fs::read_to_string(&path)
        .expect("HANK source")
        .replace("\r\n", "\n");
    let uri = file_url(&path);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    let payload = show_effective_payload(&service, &uri).await;
    let origins = payload["origins"].as_array().expect("origins");
    assert_eq!(origins.len(), 3);
    assert_eq!(origins[0]["scope"], "aggregate");
    assert_eq!(origins[2]["scope"], "heterogeneous");
    assert_eq!(origins[2]["dimension"], "d");
    assert_eq!(origins[2]["index"], 2);
    assert!(
        payload["effective_text"]
            .as_str()
            .unwrap()
            .contains("model(heterogeneity = d)")
    );
}

#[tokio::test]
async fn show_effective_model_include_eq() {
    let (mod_uri, mod_text) = expand_open("include_eq.mod");
    let (inc_uri, inc_text) = expand_open("include_eq_body.inc");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(mod_uri.clone(), mod_text, 1))
        .await;
    service
        .inner()
        .did_open(open_params(inc_uri.clone(), inc_text.clone(), 1))
        .await;
    let payload = show_effective_payload(&service, &mod_uri).await;
    let effective = payload
        .get("effective_text")
        .and_then(|v| v.as_str())
        .expect("effective_text");
    assert!(effective.contains("z = 0"), "effective_text: {effective}");
    let origins = payload
        .get("origins")
        .and_then(|v| v.as_array())
        .expect("origins");
    assert!(origins.len() >= 2, "origins: {origins:?}");
    let row0_uri = origins[0]
        .get("origin_uri")
        .and_then(|v| v.as_str())
        .expect("origins[0].origin_uri");
    assert!(
        row0_uri.contains("include_eq.mod"),
        "origins[0].origin_uri {row0_uri}"
    );
    let row1_uri = origins[1]
        .get("origin_uri")
        .and_then(|v| v.as_str())
        .expect("origins[1].origin_uri");
    assert!(
        row1_uri.contains("include_eq_body.inc"),
        "origins[1].origin_uri {row1_uri}"
    );
    let slice = slice_range(&inc_text, json_range(&origins[1]));
    assert!(slice.contains("z = 0"), "include origin slice {slice:?}");
}

// Guards preview Outline ranges pointing into the root instead of expanded includes or loop copies.
#[tokio::test]
async fn effective_preview_outline_uses_display_ranges() {
    for fixture in ["include_eq.mod", "nested_for.mod"] {
        let (uri, text) = expand_open(fixture);
        let (service, _socket) = new_service();
        service
            .inner()
            .did_open(open_params(uri.clone(), text, 1))
            .await;
        for layout in ["source", "readable"] {
            let payload = service
                .inner()
                .execute_command(ExecuteCommandParams {
                    command: "dynare/showEffectiveModel".into(),
                    arguments: vec![serde_json::json!({"root_uri": uri, "layout": layout})],
                    work_done_progress_params: WorkDoneProgressParams::default(),
                })
                .await
                .unwrap()
                .unwrap();
            let symbols: Vec<DocumentSymbol> =
                serde_json::from_value(payload["document_symbols"].clone())
                    .expect("preview symbols");
            let models: Vec<_> = symbols.iter().filter(|row| row.name == "model").collect();
            let equations: Vec<_> = models
                .iter()
                .flat_map(|row| row.children.iter().flatten())
                .collect();
            let navigation = payload["navigation"].as_array().unwrap();
            assert_eq!(equations.len(), navigation.len(), "{fixture}, {layout}");
            assert!(equations.len() > 1);
            for (symbol, row) in equations.iter().zip(navigation) {
                let range: Range = serde_json::from_value(row["effective_range"].clone()).unwrap();
                assert_eq!(symbol.range, range, "{fixture}, {layout}");
                assert_eq!(symbol.selection_range.start, range.start);
                assert!(symbol.selection_range.end <= range.end);
                assert!(
                    !slice_range(payload["effective_text"].as_str().unwrap(), range)
                        .trim()
                        .is_empty()
                );
            }
            assert!(
                equations
                    .windows(2)
                    .all(|rows| rows[0].range.end < rows[1].range.start)
            );
        }
    }
}

// Guards expanded Outline bypassing the root's settings or inventing authoritative numbers after recovery.
#[tokio::test]
async fn effective_preview_outline_respects_settings_and_incomplete_input() {
    let (uri, text) = expand_open("include_eq.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text, 1))
        .await;
    service.inner().did_change_configuration(DidChangeConfigurationParams {
        settings: serde_json::json!({"dynare":{"outline":{"sections":["equations"],"equationNumbers":false}}}),
    }).await;
    let request = || ExecuteCommandParams {
        command: "dynare/showEffectiveModel".into(),
        arguments: vec![serde_json::json!({"root_uri": uri, "layout": "source"})],
        work_done_progress_params: WorkDoneProgressParams::default(),
    };
    let payload = service
        .inner()
        .execute_command(request())
        .await
        .unwrap()
        .unwrap();
    let symbols: Vec<DocumentSymbol> =
        serde_json::from_value(payload["document_symbols"].clone()).unwrap();
    assert_eq!(
        symbols
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["y", "z"]
    );
    service
        .inner()
        .did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: 2,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "var y;\nmodel;\ny=0;\n".into(),
            }],
        })
        .await;
    let partial = service
        .inner()
        .execute_command(request())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(partial["complete"], false);
    let symbols: Vec<DocumentSymbol> =
        serde_json::from_value(partial["document_symbols"].clone()).unwrap();
    assert!(symbols.iter().all(|row| !row.name.contains('·')));
}

#[tokio::test]
async fn show_effective_model_nested_for() {
    let (uri, text) = expand_open("nested_for.mod");
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let payload = show_effective_payload(&service, &uri).await;
    let origins = payload
        .get("origins")
        .and_then(|v| v.as_array())
        .expect("origins");
    assert_eq!(origins.len(), 4, "origins: {origins:?}");
    for origin in origins {
        let frames = origin
            .get("origin_frames")
            .and_then(|v| v.as_array())
            .expect("origin_frames");
        assert_eq!(frames.len(), 2, "origin_frames: {frames:?}");
        assert!(
            frames
                .iter()
                .all(|f| f.get("kind").and_then(|k| k.as_str()) == Some("for")),
            "origin_frames: {frames:?}"
        );
        let inner = frames.last().expect("innermost frame");
        let slice = slice_range(&text, json_range(inner));
        assert!(slice.contains("x = @{i}"), "inner frame slice {slice:?}");
        assert!(!slice.contains("@#for"), "inner frame slice {slice:?}");
    }
}

#[tokio::test]
async fn show_effective_model_us_re09() {
    let path = copilot_example("US_RE09_rep");
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n");
    let uri = file_url(&path);
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.clone(), 1))
        .await;
    let payload = show_effective_payload(&service, &uri).await;
    let effective = payload
        .get("effective_text")
        .and_then(|v| v.as_str())
        .expect("effective_text");
    assert!(
        effective.contains("EXPECTATION(-1)"),
        "effective_text missing EXPECTATION(-1)"
    );
    assert!(
        effective.contains("EXPECTATION(-16)"),
        "effective_text missing EXPECTATION(-16)"
    );
    let origins = payload
        .get("origins")
        .and_then(|v| v.as_array())
        .expect("origins");
    assert_eq!(origins.len(), 19, "origins: {origins:?}");
    let row = &origins[2];
    assert!(
        row.get("origin_frames").is_none(),
        "phillips origin_frames present: {row}"
    );
    let slice = slice_range(&text, json_range(row));
    assert!(slice.contains("p = lambda"), "phillips origin {slice:?}");
    assert!(
        slice.contains("@#for lag in lags"),
        "phillips origin {slice:?}"
    );
    assert!(slice.contains("@#endfor"), "phillips origin {slice:?}");
}

fn slice_signature_label(label: &str, start: u32, end: u32) -> String {
    let units: Vec<u16> = label.encode_utf16().collect();
    String::from_utf16(&units[start as usize..end as usize]).expect("parameter label")
}

fn signature_param_name(help: &SignatureHelp, index: usize) -> String {
    let sig = help.signatures.first().expect("signature");
    let params = sig.parameters.as_ref().expect("parameters");
    match &params[index].label {
        ParameterLabel::LabelOffsets([start, end]) => {
            slice_signature_label(&sig.label, *start, *end)
        }
        ParameterLabel::Simple(text) => text.clone(),
    }
}

fn signature_param_doc(help: &SignatureHelp, index: usize) -> String {
    let sig = help.signatures.first().expect("signature");
    let params = sig.parameters.as_ref().expect("parameters");
    match &params[index].documentation {
        Some(Documentation::String(text)) => text.clone(),
        Some(Documentation::MarkupContent(markup)) => markup.value.clone(),
        None => String::new(),
    }
}

fn active_signature_option(help: &SignatureHelp) -> Option<String> {
    let index = help.active_parameter? as usize;
    Some(signature_param_name(help, index))
}

async fn signature_at_byte(text: &str, byte: usize) -> Option<SignatureHelp> {
    let uri = Url::parse("file:///tmp/signature_help.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.to_string(), 1))
        .await;
    let response = service
        .inner()
        .signature_help(SignatureHelpParams {
            context: None,
            text_document_position_params: tdp(uri, text, byte),
            work_done_progress_params: WorkDoneProgressParams::default(),
        })
        .await;
    response.expect("signature rpc")
}

#[test]
fn signature_help_triggers_are_paren_comma_and_equal() {
    let opts = initialize_result()
        .capabilities
        .signature_help_provider
        .expect("signature help");
    assert_eq!(
        opts.trigger_characters,
        Some(vec!["(".into(), ",".into(), "=".into()])
    );
}

#[tokio::test]
async fn signature_help_nested_commas_stay_on_the_outer_option() {
    let paren = "stoch_simul(graph_format=(pdf, fig), order=1);";
    let paren_byte = paren.find("(pdf,").unwrap() + "(pdf,".len();
    let paren_help = signature_at_byte(paren, paren_byte)
        .await
        .expect("paren signature");
    assert_eq!(
        active_signature_option(&paren_help).as_deref(),
        Some("graph_format")
    );

    let bracket = "stoch_simul(conditional_variance_decomposition=[1, 2], irf=1);";
    let bracket_byte = bracket.find("[1,").unwrap() + "[1,".len();
    let bracket_help = signature_at_byte(bracket, bracket_byte)
        .await
        .expect("bracket signature");
    assert_eq!(
        active_signature_option(&bracket_help).as_deref(),
        Some("conditional_variance_decomposition")
    );

    let brace = "stoch_simul(order={1, 2}, irf=1);";
    let brace_byte = brace.find("{1,").unwrap() + "{1,".len();
    let brace_help = signature_at_byte(brace, brace_byte)
        .await
        .expect("brace signature");
    assert_eq!(
        active_signature_option(&brace_help).as_deref(),
        Some("order")
    );

    let advanced = "stoch_simul(order=1, irf";
    let advanced_byte = advanced.len();
    let advanced_help = signature_at_byte(advanced, advanced_byte)
        .await
        .expect("comma advances");
    assert_eq!(
        active_signature_option(&advanced_help).as_deref(),
        Some("irf")
    );
    assert_ne!(advanced_help.active_parameter, Some(1));
}

#[tokio::test]
async fn signature_help_incomplete_option_stays_active() {
    let open = "stoch_simul(";
    let open_help = signature_at_byte(open, open.len())
        .await
        .expect("open signature");
    let sig = open_help.signatures.first().expect("signature");
    let params = sig.parameters.as_ref().expect("parameters");
    assert_eq!(params.len(), dygnosis::command_options("stoch_simul").len());
    assert_eq!(signature_param_name(&open_help, 0), "aim_solver");
    assert!(sig.label.starts_with("stoch_simul("), "{}", sig.label);
    assert!(open_help.active_parameter.is_none());

    let partial = "stoch_simul(order";
    let partial_help = signature_at_byte(partial, partial.len())
        .await
        .expect("partial signature");
    assert_eq!(
        active_signature_option(&partial_help).as_deref(),
        Some("order")
    );
    let index = partial_help.active_parameter.expect("active order") as usize;
    assert!(signature_param_doc(&partial_help, index).contains("Taylor"));

    let equals = "stoch_simul(order=";
    let equals_help = signature_at_byte(equals, equals.len())
        .await
        .expect("equals signature");
    assert_eq!(
        active_signature_option(&equals_help).as_deref(),
        Some("order")
    );

    let prefix = "stoch_simul(ord";
    let prefix_help = signature_at_byte(prefix, prefix.len())
        .await
        .expect("prefix signature");
    assert_eq!(
        active_signature_option(&prefix_help).as_deref(),
        Some("order")
    );

    let ambiguous = "stoch_simul(ir";
    let ambiguous_help = signature_at_byte(ambiguous, ambiguous.len())
        .await
        .expect("ambiguous prefix signature");
    assert!(ambiguous_help.active_parameter.is_none());
}

#[tokio::test]
async fn signature_help_ignores_commas_in_strings_and_comments() {
    let string = "stoch_simul(order=\"1,2\");";
    let string_byte = string.find("\"1,").unwrap() + "\"1,".len();
    let string_help = signature_at_byte(string, string_byte)
        .await
        .expect("string signature");
    assert_eq!(
        active_signature_option(&string_help).as_deref(),
        Some("order")
    );

    let comment = "stoch_simul(order=1 /* , */)";
    let comment_byte = comment.find("*/").unwrap() + 2;
    let comment_help = signature_at_byte(comment, comment_byte)
        .await
        .expect("comment signature");
    assert_eq!(
        active_signature_option(&comment_help).as_deref(),
        Some("order")
    );
}

#[tokio::test]
async fn signature_help_heterogeneous_shocks_use_that_option_list() {
    let ordinary = "shocks(overwrite)";
    let ordinary_byte = ordinary.find("overwrite").unwrap() + "overwrite".len();
    let ordinary_help = signature_at_byte(ordinary, ordinary_byte)
        .await
        .expect("ordinary shocks");
    let ordinary_sig = ordinary_help.signatures.first().expect("signature");
    assert_eq!(
        ordinary_sig.label,
        "shocks(heterogeneity, learnt_in, overwrite, surprise)"
    );
    let ordinary_index = ordinary_help.active_parameter.expect("overwrite") as usize;
    let ordinary_doc = signature_param_doc(&ordinary_help, ordinary_index);
    assert!(ordinary_doc.contains("Regular shocks"), "{ordinary_doc}");
    assert!(
        !ordinary_doc.contains("this heterogeneity dimension"),
        "{ordinary_doc}"
    );

    let het = "shocks(heterogeneity=d, overwrite)";
    let het_byte = het.find("overwrite").unwrap() + "overwrite".len();
    let het_help = signature_at_byte(het, het_byte)
        .await
        .expect("heterogeneous shocks");
    let het_sig = het_help.signatures.first().expect("signature");
    assert_eq!(het_sig.label, "shocks(heterogeneity, overwrite)");
    assert_eq!(
        active_signature_option(&het_help).as_deref(),
        Some("overwrite")
    );
    let het_doc = signature_param_doc(&het_help, het_help.active_parameter.unwrap() as usize);
    assert!(
        het_doc.contains("this heterogeneity dimension"),
        "{het_doc}"
    );
    assert!(!het_doc.contains("Regular shocks"), "{het_doc}");

    let later = "shocks(overwrite, heterogeneity=d)";
    let later_byte = later.find("overwrite").unwrap() + "overwrite".len();
    let later_help = signature_at_byte(later, later_byte)
        .await
        .expect("heterogeneity after overwrite");
    assert_eq!(
        later_help.signatures[0].label,
        "shocks(heterogeneity, overwrite)"
    );
    assert_eq!(
        active_signature_option(&later_help).as_deref(),
        Some("overwrite")
    );
    let later_doc = signature_param_doc(&later_help, later_help.active_parameter.unwrap() as usize);
    assert!(
        later_doc.contains("this heterogeneity dimension"),
        "{later_doc}"
    );
}

#[tokio::test]
async fn signature_help_uses_known_calls_and_option_lists_only() {
    let equation = "model;\ny = log(y(-1));\nend;\n";
    let in_call = equation.find("log(").unwrap() + "log(".len();
    assert!(signature_at_byte(equation, in_call).await.is_some());
    let on_name = equation.find("y =").unwrap();
    assert!(signature_at_byte(equation, on_name).await.is_none());

    let bare = "stoch_simul;";
    assert!(signature_at_byte(bare, 0).await.is_none());

    let no_options = "set_time(2020Q1);";
    let inside = no_options.find('(').unwrap() + 1;
    assert!(signature_at_byte(no_options, inside).await.is_none());

    let declaration = "var(heterogeneity=d) a;";
    let option = declaration.find("heterogeneity").unwrap();
    assert!(signature_at_byte(declaration, option).await.is_some());

    let after_model = "var y; model; y = 0; end; stoch_simul(order";
    assert!(
        signature_at_byte(after_model, after_model.len())
            .await
            .is_some()
    );

    let shock_timing = "var shocks; model; shocks = shocks(-1); end;";
    let timing = shock_timing.find("shocks(-1)").unwrap() + "shocks(".len();
    assert!(signature_at_byte(shock_timing, timing).await.is_none());

    let assignment = "parameters p; p = stoch_simul(order=2);";
    let rhs = assignment.find("stoch_simul(").unwrap() + "stoch_simul(".len();
    assert!(signature_at_byte(assignment, rhs).await.is_none());

    let verbatim = "verbatim;\nstoch_simul(order=2);\nend;";
    let native = verbatim.find("stoch_simul(").unwrap() + "stoch_simul(".len();
    assert!(signature_at_byte(verbatim, native).await.is_none());
}

#[tokio::test]
async fn signature_help_emoji_on_the_line_does_not_shift_the_option() {
    let text = "stoch_simul(order/*😀*/,irf);";
    let comma = text.find(',').unwrap();
    let index = dygnosis::span::LineIndex::new(text);
    let utf16 = index.position_utf16(text, comma as u32);
    let scalar = index.position(text, comma as u32);
    assert!(
        utf16.character > scalar.character,
        "utf16 {} scalar {}",
        utf16.character,
        scalar.character
    );
    let help = signature_at_byte(text, comma)
        .await
        .expect("emoji signature");
    assert_eq!(active_signature_option(&help).as_deref(), Some("order"));
}

#[tokio::test]
async fn macro_messages_in_both_transports_point_to_the_written_directive() {
    // The echo line could be reported against a preceding comment after CR.
    // Loop copies must all name one directive, independent of the iteration.
    for ending in ["\n", "\r\n", "\r"] {
        for count in [1, 4] {
            let source = format!(
                "// 🧮\r\n@#for i in 1:{count}{ending}@#echo i{ending}@#endfor{ending}var y; model; y=1; end;{ending}"
            );
            let uri = Url::parse("untitled:echo-lines.mod").unwrap();
            let (service, _socket) = new_service();
            service
                .inner()
                .did_open(open_params(uri.clone(), source.clone(), 1))
                .await;
            let editor = show_effective_payload(&service, &uri).await;
            let agent = dygnosis::mcp::dynare_expand(&source, None, None);
            let editor = editor["macro_messages"].as_array().unwrap();
            let agent = agent["macro_messages"].as_array().unwrap();
            assert_eq!(editor.len(), count, "{source:?}");
            assert_eq!(agent.len(), count, "{source:?}");
            for (i, (left, right)) in editor.iter().zip(agent).enumerate() {
                assert_eq!(left["message"], right["message"]);
                assert_eq!(left["message"], (i + 1).to_string());
                assert_eq!(left["range"]["start"]["line"], 2, "{ending:?}");
                assert_eq!(right["location"]["line"], 3, "{ending:?}");
            }
        }
    }
}

#[tokio::test]
async fn show_effective_model_stops_after_a_missing_include() {
    let text = "\
@#echo \"before\"
@#include \"absent.inc\"
@#echo \"after missing\"
var y; model; y=0; end;
";
    let uri = Url::parse("file:///macro_fatal_stop.mod").unwrap();
    let (service, _socket) = new_service();
    service
        .inner()
        .did_open(open_params(uri.clone(), text.into(), 1))
        .await;
    let payload = show_effective_payload(&service, &uri).await;
    assert_eq!(payload["complete"], false, "{payload}");
    assert_eq!(payload["status"], "incomplete", "{payload}");
    let messages = payload["macro_messages"].as_array().unwrap();
    assert!(messages
        .iter()
        .any(|row| row["kind"] == "echo" && row["message"].as_str().unwrap().contains("before")));
    assert!(
        !messages
            .iter()
            .any(|row| row["message"].as_str().unwrap_or("").contains("after"))
    );
    assert!(messages[0].get("range").is_some(), "{messages:?}");
    let effective = payload["effective_text"].as_str().unwrap();
    assert!(!effective.contains("y = 0"), "{effective}");
    assert!(!effective.contains("after missing"), "{effective}");
}

#[tokio::test]
async fn each_advertised_command_reaches_its_handler_even_without_a_model() {
    // Keep the inventory with initialize_capabilities_wave_c. Missing inputs
    // can prevent the action but must not turn its command into an unknown one.
    for arguments in [Vec::new(), vec![serde_json::json!({})]] {
        let (service, _socket) = new_service();
        let initialized = service
            .inner()
            .initialize(init_params(ClientCapabilities::default()))
            .await
            .unwrap();
        let commands = initialized
            .capabilities
            .execute_command_provider
            .unwrap()
            .commands;
        let unknown = "dynare/notACommand";
        for command in commands.iter().map(String::as_str).chain([unknown]) {
            let result = service
                .inner()
                .execute_command(ExecuteCommandParams {
                    command: command.to_owned(),
                    arguments: arguments.clone(),
                    work_done_progress_params: Default::default(),
                })
                .await
                .unwrap_or_else(|error| panic!("{command} {arguments:?}: {error}"))
                .unwrap();
            assert_eq!(
                result["code"] == "UNKNOWN_COMMAND",
                command == unknown,
                "{command} {arguments:?}: {result}"
            );
        }
    }
}

#[tokio::test]
async fn nested_separators_cannot_advance_signature_help_but_the_outer_separator_does() {
    // Extra commas and non-BMP characters in an option value must not
    // select a later option, even in an unfinished statement.
    for newline in [" ", "\n", "\r\n"] {
        for count in [1, 3] {
            for value in [
                format!("({}fig)", "pdf,".repeat(count)),
                format!("[{}2]", "1,".repeat(count)),
                format!("{{{}2}}", "1,".repeat(count)),
                format!("\"{}x\"", "😀,".repeat(count)),
                format!("pdf /* {} */", "😀,)]".repeat(count)),
            ] {
                let start = format!("stoch_simul(order=1,{newline}graph_format=");
                let before = format!("{start}{value}");
                let after = format!("{before},{newline}irf=1");
                for (text, expected) in [(&before, "graph_format"), (&after, "irf")] {
                    let help = signature_at_byte(text, text.len()).await.expect(text);
                    assert_eq!(
                        active_signature_option(&help).as_deref(),
                        Some(expected),
                        "{text}"
                    );
                }
            }
        }
    }
}
