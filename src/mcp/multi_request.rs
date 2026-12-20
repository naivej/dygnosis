//! Bounded batch diagnosis and comparison over independent input snapshots.

use rmcp::model::CallToolResult;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::result::{Pages, ResultOptions, ToolResult};
use super::source::{self, RequestControl, SourceInput, SourceSnapshot};
use crate::engine::analysis_configuration::AnalysisConfiguration;

#[derive(Debug, Deserialize, JsonSchema)]
struct BatchParams {
    analysis: Option<AnalysisConfiguration>,
    /// Finite macro work units applied separately to each checked root, from 1 to 100000000. Omission uses the default; source and batch limits are independent.
    #[serde(default)]
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    /// Nonempty exact supplied file-key to UTF-8 text map, exclusive with paths.
    files: Option<BTreeMap<String, String>>,
    /// Nonempty exact root keys in files. Checked roots keep their input spelling.
    roots: Option<Vec<String>>,
    /// Absolute server-host model files or directories. Directory discovery skips + folders and applies exclusions before reading model text.
    paths: Option<Vec<String>>,
    #[serde(default)]
    include_dirs: Vec<String>,
    /// Exact keys or directory prefixes to omit from root discovery.
    #[serde(default)]
    exclude_paths: Vec<String>,
    /// Diagnostic code filter; totals still describe unfiltered diagnostics.
    code: Option<String>,
    severity: Option<String>,
    /// Exact source-file diagnostic filter.
    file: Option<String>,
    /// Exact root filter, applied before model analysis.
    root: Option<String>,
    /// Expected input revisions keyed by exact returned root identity.
    #[serde(default)]
    expected_revisions: BTreeMap<String, String>,
    #[serde(flatten)]
    output: ResultOptions,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CompareParams {
    analysis_before: Option<AnalysisConfiguration>,
    analysis_after: Option<AnalysisConfiguration>,
    /// Finite macro work units applied separately to Before and After, from 1 to 100000000. Omission uses the default; source and comparison limits are independent.
    #[serde(default)]
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    #[serde(flatten)]
    base: super::CompareModelsParams,
    /// Expected Before source revision returned by the preceding comparison.
    expected_revision_a: Option<String>,
    /// Expected After source revision returned by the preceding comparison.
    expected_revision_b: Option<String>,
    /// Semantic family filters. Source and coverage retain separate selection.
    #[serde(default)]
    families: Vec<String>,
    /// Semantic change-kind filters.
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(flatten)]
    output: ResultOptions,
}

// Exercise decoded worker inputs in unit tests; public schemas live in canonical.rs.
#[cfg(test)]
fn dispatch(
    tool: &str,
    arguments: Value,
    control: RequestControl,
) -> Result<CallToolResult, rmcp::ErrorData> {
    match tool {
        "dynare_workspace_diagnose" => dispatch_batch(arguments, control, None),
        "dynare_compare_models" => comparison_canonical(arguments, control),
        _ => Err(invalid("Unknown worker")),
    }
}

fn invalid(message: impl Into<String>) -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params(message.into(), None)
}
fn source_error(error: source::SourceError) -> rmcp::ErrorData {
    if error.invalid_arguments {
        invalid(error.message)
    } else {
        rmcp::ErrorData::internal_error(format!("{}: {}", error.code, error.message), None)
    }
}

pub(super) fn dispatch_batch(
    mut arguments: Value,
    mut control: RequestControl,
    batch: Option<super::canonical::BatchInput>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    use super::canonical::BatchInput;

    // Only filters participate in page identity. Acquisition consumes the
    // original typed bodies, including the single-source form of diagnose.
    let (explicit, configured, files) = match batch {
        Some(BatchInput::Sources { sources }) => (Some(sources), None, None),
        Some(BatchInput::ConfiguredSources { jobs }) => (None, Some(jobs), None),
        Some(BatchInput::Map {
            files,
            roots,
            include_dirs,
            exclude_paths,
        }) => {
            arguments["roots"] = json!(roots);
            arguments["include_dirs"] = json!(include_dirs);
            arguments["exclude_paths"] = json!(exclude_paths);
            (None, None, Some(files))
        }
        Some(BatchInput::Paths {
            paths,
            include_dirs,
            exclude_paths,
        }) => {
            arguments["paths"] = json!(paths);
            arguments["include_dirs"] = json!(include_dirs);
            arguments["exclude_paths"] = json!(exclude_paths);
            (None, None, None)
        }
        None => (None, None, None),
    };
    if configured.as_ref().is_some_and(Vec::is_empty) {
        return Err(invalid("configured_sources.jobs must be nonempty"));
    }
    if explicit.as_ref().is_some_and(Vec::is_empty) {
        return Err(invalid("sources must be nonempty"));
    }
    let mut explicit_inputs = BTreeMap::new();
    let mut job_analyses = BTreeMap::new();
    let mut job_roots = BTreeMap::new();
    let mut job_order = Vec::new();
    let configured_mode = configured.is_some();
    if let Some(jobs) = configured {
        for (index, job) in jobs.into_iter().enumerate() {
            let identity = format!("job:{}", index + 1);
            let root = match &job.source {
                SourceInput::Text { .. } => format!("input:{}", index + 1),
                SourceInput::Map { root, .. } | SourceInput::Disk { root, .. } => root.clone(),
            };
            job_order.push(identity.clone());
            job_roots.insert(identity.clone(), root);
            job_analyses.insert(identity.clone(), job.analysis);
            explicit_inputs.insert(identity, job.source);
        }
    }
    if let Some(sources) = explicit {
        for (index, input) in sources.into_iter().enumerate() {
            let identity = match &input {
                SourceInput::Text { .. } => format!("input:{}", index + 1),
                SourceInput::Map { root, .. } | SourceInput::Disk { root, .. } => root.clone(),
            };
            if explicit_inputs.insert(identity, input).is_some() {
                return Err(invalid("Batch sources must have distinct root identities"));
            }
        }
    }
    let mut params: BatchParams =
        serde_json::from_value(arguments.clone()).map_err(|error| invalid(error.to_string()))?;
    if files.is_some() {
        params.files = files;
    }
    control.macro_work_limit = params.macro_work_limit;
    if configured_mode && params.analysis.is_some() {
        return Err(invalid(
            "Configured jobs carry their own analysis choices; omit shared analysis",
        ));
    }
    if params.output.continuation.is_some() && params.expected_revisions.is_empty() {
        return Err(invalid(
            "A batch continuation requires expected_revisions for its checked roots",
        ));
    }
    validate_severity(params.severity.as_deref())?;
    let map_mode = params.files.is_some()
        || arguments.get("files").is_some()
        || arguments.get("roots").is_some();
    if map_mode && arguments.get("paths").is_some() {
        return Err(invalid(
            "Choose files with roots or paths; do not combine them",
        ));
    }
    if !map_mode && explicit_inputs.is_empty() && params.paths.as_ref().is_none_or(Vec::is_empty) {
        return Err(invalid(
            "Supply nonempty files with roots, or nonempty paths",
        ));
    }
    let exclusions: Vec<_> = params
        .exclude_paths
        .iter()
        .map(|path| {
            if map_mode {
                crate::engine::workspace::include_resolver::supplied_path_key(path)
            } else {
                crate::engine::workspace::include_resolver::normalize_uri(path)
            }
        })
        .collect();
    let (mut roots, discovery_complete, discovery_limits) = if configured_mode {
        (job_order, true, Vec::new())
    } else if !explicit_inputs.is_empty() {
        (explicit_inputs.keys().cloned().collect(), true, Vec::new())
    } else if map_mode {
        let files = params
            .files
            .as_ref()
            .filter(|files| !files.is_empty())
            .ok_or_else(|| invalid("files must be nonempty in map mode"))?;
        let roots = params
            .roots
            .as_ref()
            .filter(|roots| !roots.is_empty())
            .ok_or_else(|| invalid("roots must be nonempty in map mode"))?;
        let mut aliases = BTreeSet::new();
        for key in files.keys() {
            if !aliases.insert(crate::engine::workspace::include_resolver::supplied_path_key(key)) {
                return Err(invalid(
                    "Two supplied file keys resolve to the same lookup identity",
                ));
            }
        }
        (
            roots
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>(),
            true,
            Vec::new(),
        )
    } else {
        discover_paths(params.paths.as_ref().unwrap(), &exclusions, &control)?
    };
    roots.retain(|root| {
        params
            .root
            .as_ref()
            .is_none_or(|filter| filter == root || job_roots.get(root) == Some(filter))
            && !excluded(root, &exclusions)
    });
    if roots.is_empty()
        && discovery_complete
        && params.root.is_none()
        && params.exclude_paths.is_empty()
    {
        return Err(invalid("No root files match the selected paths"));
    }
    let mut result = ToolResult::new(Value::Null);
    result.limits = discovery_limits;
    let coverage_for_job = |job: &str, mut coverage: Value| {
        if configured_mode {
            coverage["job_id"] = json!(job);
            coverage["root"] = json!(job_roots.get(job));
        }
        coverage
    };
    let mut reports = Vec::new();
    let mut coverages = Vec::new();
    let mut snapshots = BTreeMap::<usize, CheckedRoot>::new();
    let mut revisions = BTreeMap::new();
    let mut captured_sources = BTreeMap::new();
    let mut batch_map = params
        .files
        .take()
        .map(|files| source::BatchMap::new(files, params.include_dirs.clone()));
    let mut checked_keys = BTreeSet::new();
    let mut bytes = 0usize;
    let mut stop = false;
    for (index, root) in roots.iter().enumerate() {
        control.check().map_err(source_error)?;
        if stop || index >= control.limits.max_roots {
            reports.push(json!({"root":root,"status":"unfinished","diagnostics":[],"failure":"Batch root or source limit reached before this root was checked","code":"WORK_LIMIT"}));
            coverages.push(coverage_for_job(root, json!({"root":root,"complete":false,"reasons":[{"code":"WORK_LIMIT","message":"This root was not checked"}]})));
            continue;
        }
        // An earlier source can still prove an exact input for the next
        // configured job. No later job needs the last source.
        let last = index + 1 == roots.len();
        let explicit = if last {
            explicit_inputs.remove(root)
        } else {
            explicit_inputs.get(root).cloned()
        };
        let expected = params.expected_revisions.get(root).map(String::as_str);
        let analysis = job_analyses.get(root).or(params.analysis.as_ref());
        let previous = snapshots.last_key_value();
        let acquired = if let Some(map) = batch_map.as_mut().filter(|_| explicit.is_none()) {
            if !map.contains(root) {
                reports.push(json!({"root":root,"status":"failed","diagnostics":[],"failure":"The exact root key is absent from the supplied file map","code":"ROOT_NOT_FOUND"}));
                coverages.push(coverage_for_job(root, json!({"root":root,"complete":false,"reasons":[{"code":"ROOT_NOT_FOUND","message":"The exact root key is absent from the supplied file map"}]})));
                continue;
            }
            map.resolve(root, expected, &control, analysis)
        } else {
            let input = explicit.unwrap_or_else(|| SourceInput::Disk {
                root: root.clone(),
                include_dirs: params.include_dirs.clone(),
                owner_roots: Vec::new(),
            });
            let previous = previous.map(|(report, checked)| {
                let previous_input = reports[*report]["root"]
                    .as_str()
                    .and_then(|root| explicit_inputs.get(root));
                (&checked.snapshot, previous_input == Some(&input))
            });
            source::resolve_source_configured_reusing(
                input, expected, &control, analysis, None, previous,
            )
        };
        match acquired {
            Ok(mut snapshot) => {
                if params.output.continuation.is_some()
                    && !params.expected_revisions.contains_key(root)
                {
                    return Err(invalid(
                        "A batch continuation requires expected_revisions for every available checked root",
                    ));
                }
                let new_bytes: usize = snapshot
                    .sources
                    .iter()
                    .filter(|(file, text)| captured_sources.get(*file) != Some(*text))
                    .map(|(_, text)| text.len())
                    .sum();
                // No later root runs after a source limit, so the accumulated
                // set never needs a copy for rollback.
                checked_keys.extend(snapshot.guards.iter().map(|guard| guard.file.clone()));
                checked_keys.extend(snapshot.sources.keys().cloned());
                if bytes.saturating_add(new_bytes) > control.limits.max_source_bytes
                    || checked_keys.len() > control.limits.max_files
                {
                    stop = true;
                    reports.push(json!({"root":root,"status":"unfinished","diagnostics":[],"failure":"The request source-byte or checked-file and lookup-candidate limit was reached. Source capture finished for this root; its diagnostic checks were withheld.","code":"SOURCE_LIMIT","completed":["source capture"],"omitted":["diagnostic checks"]}));
                    coverages.push(coverage_for_job(root, json!({"root":root,"complete":false,"reasons":[{"code":"SOURCE_LIMIT","message":"This root was not checked"}]})));
                    continue;
                }
                bytes += new_bytes;
                captured_sources.extend(
                    snapshot
                        .sources
                        .iter()
                        .map(|(file, text)| (file.clone(), text.clone())),
                );
                revisions.insert(root.clone(), snapshot.revision.clone());
                if configured_mode {
                    snapshot.inputs["job_id"] = json!(root);
                }
                result.inputs.push(snapshot.inputs.clone());
                coverages.push(coverage_for_job(root, snapshot.coverage.clone()));
                let include_failure=snapshot.workspace.include_records(&snapshot.root).and_then(|records| {
                    if !records.unresolved.is_empty() {Some(("MISSING_INCLUDE","A required include is unresolved; this root has no diagnostic result"))}
                    else {None}
                });
                let diagnostics = if let Some((code, failure)) = include_failure {
                    reports.push(json!({"root":root,"status":"failed","diagnostics":[],"failure":failure,"code":code}));
                    None
                } else {
                    let set = snapshot.diagnostics(&control.cancelled).map_err(|_| {
                        rmcp::ErrorData::internal_error(
                            "CANCELLED: Diagnostic checks were cancelled",
                            None,
                        )
                    })?;
                    control.check().map_err(source_error)?;
                    if snapshot.coverage["complete"] == true {
                        reports.push(
                            json!({"root":root,"status":"ok","diagnostics":[],"failure":null}),
                        );
                    } else {
                        let mut reasons = snapshot.coverage["reasons"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        if reasons.is_empty() {
                            reasons.push(json!({"code":"INCOMPLETE_INPUT","message":"Model parsing, macro expansion or source mapping is incomplete"}));
                        }
                        reports.push(json!({"root":root,"status":"partial","diagnostics":[],"failure":"Available diagnostics were checked. Checks that require complete parsing, macro expansion or source mapping were withheld.","code":"INCOMPLETE_INPUT","reasons":reasons,"completed":["source capture","available diagnostic checks"],"omitted":["checks that require complete model analysis"]}));
                    }
                    Some(set)
                };
                let report = reports.last_mut().expect("captured source report");
                report["analysis"] = snapshot.inputs["analysis"].clone();
                let mut application = ToolResult::new(Value::Null);
                super::source_views::outcomes(&snapshot, &mut application);
                if !application.outcome.reasons.is_empty() {
                    report["analysis_outcome"] = json!(application.outcome);
                    if report["status"] == "ok" {
                        report["status"] = json!("partial");
                        report["completed"] =
                            json!(["configured model analysis", "diagnostic checks"]);
                        report["omitted"] = json!([
                            "requested override execution; see analysis_outcome and application receipts"
                        ]);
                    }
                    for reason in application.outcome.reasons {
                        result.cause("partial", &reason.code, reason.message);
                    }
                }
                snapshots.insert(
                    reports.len() - 1,
                    CheckedRoot {
                        snapshot,
                        diagnostics,
                    },
                );
                control.complete_phase("Diagnose root");
            }
            Err(error) if error.invalid_arguments => return Err(invalid(error.message)),
            Err(error) if error.code == "CANCELLED" => return Err(source_error(error)),
            Err(error) => {
                if configured_mode {
                    for mut input in error.inputs {
                        input["job_id"] = json!(root);
                        result.inputs.push(input);
                    }
                }
                stop |= error.code == "SOURCE_LIMIT" || error.code == "ROOT_LIMIT";
                if error.code == "INPUT_CHANGED" {
                    result.cause("refused", "INPUT_CHANGED", error.message.clone());
                }
                reports.push(json!({"root":root,"status":if stop {"unfinished"} else {"failed"},"diagnostics":[],"failure":error.message,"code":error.code}));
                coverages.push(coverage_for_job(root, json!({"root":root,"complete":false,"reasons":[{"code":error.code,"message":error.message}]})));
            }
        }
    }
    for (index, checked) in &mut snapshots {
        let snapshot = &checked.snapshot;
        control.check().map_err(source_error)?;
        if !snapshot.workspace.input_snapshot_is_current(&snapshot.root) {
            checked.diagnostics = None;
            reports[*index] = json!({"root":reports[*index]["root"],"status":"failed","diagnostics":[],"failure":"Inputs changed while checking this batch root; repeat the request","code":"INPUT_CHANGED"});
            coverages[*index] = coverage_for_job(
                reports[*index]["root"].as_str().unwrap(),
                json!({"root":reports[*index]["root"],"complete":false,"reasons":[{"code":"INPUT_CHANGED","message":"Inputs changed while checking this batch root"}]}),
            );
        }
    }
    let mut summary = json!({"checked":0,"partial":0,"failed":0,"unfinished":0,"errors":0,"warnings":0,"information":0,"discovery_complete":discovery_complete,"diagnostic_totals_complete":coverages.iter().all(|coverage|coverage["complete"]==true)});
    if configured_mode {
        summary["jobs"] = json!(roots.len());
        summary["distinct_roots"] = json!(
            roots
                .iter()
                .filter_map(|job| job_roots.get(job))
                .collect::<BTreeSet<_>>()
                .len()
        );
    }
    for root in &reports {
        let field = match root["status"].as_str() {
            Some("ok") => "checked",
            Some("partial") => "partial",
            Some("failed") => "failed",
            _ => "unfinished",
        };
        summary[field] = json!(summary[field].as_u64().unwrap() + 1);
    }
    if reports
        .iter()
        .any(|root| root["status"] != "ok" && root["analysis_outcome"].is_null())
        || coverages
            .iter()
            .any(|coverage| coverage["complete"] != true)
        || !discovery_complete
    {
        let available = reports
            .iter()
            .any(|root| root["status"] == "ok" || root["status"] == "partial");
        result.cause(if available {"partial"} else {"refused"}, "BATCH_INCOMPLETE", "The result retains completed and partially checked roots. Each partial, failed or unfinished root states its cause and unavailable work.");
    }
    if roots.len() > control.limits.max_roots || stop {
        result.limits.push(json!({"code":"WORK_LIMIT","root_ceiling":control.limits.max_roots,"source_byte_ceiling":control.limits.max_source_bytes,"checked_file_and_candidate_ceiling":control.limits.max_files,"omitted":"unfinished root analysis"}));
    }
    let revision = source::sha256(serde_json::to_vec(&json!({"inputs":result.inputs,"roots":roots,"discovery_complete":discovery_complete,"revisions":revisions,"limits":control.limits})).expect("batch identity"));
    let mut pages = match Pages::new("v3:dynare_diagnose", &revision, &arguments, &params.output) {
        Ok(pages) => pages,
        Err(message) if message.starts_with("INPUT_CHANGED") => {
            return Ok(ToolResult::refused("INPUT_CHANGED", message).wire());
        }
        Err(message) => return Err(invalid(message)),
    };
    pages.share_budget();
    let mut totals = DiagnosticTotals::default();
    for (index, root) in reports.iter_mut().enumerate() {
        let collection = format!("diagnostics:{}", root["root"].as_str().unwrap_or(""));
        let complete = root["status"] == "ok";
        if let Some(CheckedRoot {
            snapshot,
            diagnostics: Some(set),
        }) = snapshots.get(&index)
        {
            let mut view = super::DiagnosticView::for_snapshot(snapshot, set);
            let mut selected = Vec::new();
            for (i, diagnostic) in set.diagnostics.iter().enumerate() {
                control.check().map_err(source_error)?;
                if super::is_dropped_code(&diagnostic.code) {
                    continue;
                }
                // Summary is for all available checks, before filters or paging.
                totals.add(diagnostic.severity);
                if params
                    .code
                    .as_ref()
                    .is_some_and(|code| code != &diagnostic.code)
                    || params.severity.as_deref().is_some_and(|severity| {
                        !super::mcp_severity(diagnostic.severity).eq_ignore_ascii_case(severity)
                    })
                    || params
                        .file
                        .as_deref()
                        .is_some_and(|file| view.file(i) != Some(file))
                {
                    continue;
                }
                selected.push(i);
            }
            let range = pages.projection_range(&collection, selected.len(), complete);
            let mut rows = Vec::with_capacity(range.len());
            for &i in &selected[range] {
                control.check().map_err(source_error)?;
                rows.push(canonical_diagnostic(
                    &snapshot.revision,
                    view.project(i),
                    set.diagnostics[i].fix.is_some(),
                ));
            }
            root["diagnostics"] = Value::Array(rows);
        } else {
            pages.projection_range(&collection, 0, complete);
        }
    }
    summary["errors"] = json!(totals.errors);
    summary["warnings"] = json!(totals.warnings);
    summary["information"] = json!(totals.information);
    result.selection = pages.finish(&params.output);
    if configured_mode {
        for row in &mut reports {
            let job = row["root"].as_str().unwrap_or("").to_owned();
            row["job_id"] = json!(job);
            row["root"] = json!(job_roots.get(&job));
        }
    }
    result.coverage = Some(json!({"roots":coverages,"discovery_complete":discovery_complete}));
    result.data =
        json!({"summary":summary,"roots":reports,"revision":revision,"root_revisions":revisions});
    control.check().map_err(source_error)?;
    Ok(result.wire())
}

#[cfg(test)]
thread_local! {
    static DIAGNOSTICS_PROJECTED: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

struct CheckedRoot {
    snapshot: SourceSnapshot,
    diagnostics: Option<std::sync::Arc<crate::engine::diagnostics::DiagnosticSet>>,
}

#[derive(Default)]
struct DiagnosticTotals {
    errors: usize,
    warnings: usize,
    information: usize,
}
impl DiagnosticTotals {
    fn add(&mut self, severity: crate::engine::diagnostics::Severity) {
        use crate::engine::diagnostics::Severity;
        match severity {
            Severity::Error => self.errors += 1,
            Severity::Warning => self.warnings += 1,
            Severity::Information | Severity::Hint => self.information += 1,
        }
    }
}

fn canonical_diagnostic(revision: &str, diagnostic: super::McpDiagnostic, has_fix: bool) -> Value {
    #[cfg(test)]
    DIAGNOSTICS_PROJECTED.update(|n| n + 1);
    let mut row = serde_json::to_value(diagnostic).expect("diagnostic JSON");
    row["diagnostic_id"] = json!(format!(
        "{revision}:diagnostic:{}",
        source::sha256(row.to_string())
    ));
    row["stored_fix_count"] = json!(usize::from(has_fix));
    if has_fix {
        row["fix_selector"] = json!({"fixes":true,"diagnostic_ids":[row["diagnostic_id"]],"expected_revision":revision});
    }
    row
}
fn validate_severity(value: Option<&str>) -> Result<(), rmcp::ErrorData> {
    if value.is_some_and(|value| {
        !["ERROR", "WARNING", "INFORMATION", "HINT"]
            .iter()
            .any(|expected| value.eq_ignore_ascii_case(expected))
    }) {
        Err(invalid(
            "severity must be ERROR, WARNING, INFORMATION or HINT",
        ))
    } else {
        Ok(())
    }
}

fn excluded(key: &str, exclusions: &[String]) -> bool {
    let key = key.replace('\\', "/");
    exclusions.iter().any(|exclude| {
        let exclude = exclude.replace('\\', "/");
        let exclude = exclude.trim_end_matches('/');
        key == exclude
            || key
                .strip_prefix(exclude)
                .is_some_and(|tail| tail.starts_with('/'))
    })
}

fn discover_paths(
    paths: &[String],
    exclusions: &[String],
    control: &RequestControl,
) -> Result<(Vec<String>, bool, Vec<Value>), rmcp::ErrorData> {
    let mut pending = BTreeSet::new();
    for path in paths {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err(invalid("Every path must be absolute on the server host"));
        }
        pending.insert(path.to_path_buf());
    }
    let mut seen = BTreeSet::new();
    let mut roots = BTreeSet::new();
    let mut visited = 0usize;
    while let Some(path) = pending.pop_first() {
        control.check().map_err(source_error)?;
        let key =
            crate::engine::workspace::include_resolver::normalize_uri(&path.to_string_lossy());
        if !seen.insert(key.clone()) || excluded(&key, exclusions) {
            continue;
        }
        visited += 1;
        if visited > control.limits.max_files || roots.len() >= control.limits.max_roots {
            return Ok((
                roots.into_iter().collect(),
                false,
                vec![
                    json!({"code":"DISCOVERY_LIMIT","omitted":"remaining path discovery; exact root count is unknown","directory_or_file":key}),
                ],
            ));
        }
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('+'))
                {
                    continue;
                }
                match std::fs::read_dir(&path) {
                    Ok(entries) => {
                        for entry in entries {
                            control.check().map_err(source_error)?;
                            let Ok(entry) = entry else {
                                roots.insert(key.clone());
                                break;
                            };
                            if pending.len().saturating_add(visited) > control.limits.max_files {
                                return Ok((
                                    roots.into_iter().collect(),
                                    false,
                                    vec![
                                        json!({"code":"DISCOVERY_LIMIT","omitted":"remaining directory entries; exact root count is unknown","directory_or_file":key}),
                                    ],
                                ));
                            }
                            pending.insert(entry.path());
                        }
                    }
                    Err(_) => {
                        roots.insert(key);
                    }
                }
            }
            Ok(_)
                if matches!(
                    path.extension().and_then(|value| value.to_str()),
                    Some("mod" | "dyn")
                ) =>
            {
                roots.insert(key);
            }
            Err(_) => {
                roots.insert(key);
            }
            _ => {}
        }
    }
    Ok((roots.into_iter().collect(), true, Vec::new()))
}

pub(super) fn comparison_canonical(
    arguments: Value,
    control: RequestControl,
) -> Result<CallToolResult, rmcp::ErrorData> {
    comparison_mode(arguments, control, None)
}

pub(super) fn comparison_sources(
    mut arguments: Value,
    control: RequestControl,
    before: SourceInput,
    after: SourceInput,
) -> Result<CallToolResult, rmcp::ErrorData> {
    // The common comparison parameter reader still validates the retained
    // repository/text adapter. Source acquisition below owns these inputs.
    arguments["file_content_a"] = json!("");
    arguments["file_content_b"] = json!("");
    comparison_mode(arguments, control, Some((before, after)))
}

fn comparison_mode(
    arguments: Value,
    mut control: RequestControl,
    sources: Option<(SourceInput, SourceInput)>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let params: CompareParams =
        serde_json::from_value(arguments.clone()).map_err(|error| invalid(error.to_string()))?;
    control.macro_work_limit = params.macro_work_limit;
    params.base.validate().map_err(invalid)?;
    if params.output.continuation.is_some()
        && (params.expected_revision_a.is_none() || params.expected_revision_b.is_none())
    {
        return Err(invalid(
            "Comparison continuation requires expected_revision_a and expected_revision_b",
        ));
    }
    for kind in &params.kinds {
        if !matches!(kind.as_str(), "added" | "removed" | "changed") {
            return Err(invalid("kinds contains an unsupported change kind"));
        }
    }
    #[cfg(feature = "mcp-reuse")]
    let comparison_cache = control.retention.as_ref().filter(|_| {
        // A continuation re-acquires both supplied inputs and verifies their
        // revisions and guards before using any prepared rows or locations.
        // Repository comparisons have a separate commit and manifest contract.
        sources.is_some()
            && (params.output.sections.is_empty()
                || params
                    .output
                    .sections
                    .iter()
                    .any(|section| section != "summary"))
    });
    #[cfg(feature = "mcp-reuse")]
    let mut comparison_after = None;
    let (mut data, inputs, coverage, prepared, repository_sources) = if let Some(repository_path) =
        &params.base.repository_path
    {
        let expected = [
            params.expected_revision_a.as_deref(),
            params.expected_revision_b.as_deref(),
        ];
        let repository = super::repository_compare::prepare_repository(
            super::repository_compare::RepositoryComparison {
                repository_path: repository_path.clone(),
                before: params.base.before.as_ref().unwrap().clone(),
                after: params.base.after.as_ref().unwrap().clone(),
                search_paths: params.base.search_paths.clone().unwrap_or_default(),
                analysis_before: params.analysis_before.clone(),
                analysis_after: params.analysis_after.clone(),
            },
            &control,
            expected,
        );
        control.check().map_err(source_error)?;
        let (data, prepared, sources) = match repository {
            Ok(ready) => (
                json!({"state":"result","inputs":ready.inputs}),
                Some(ready.comparison),
                Some(ready.sources),
            ),
            Err(error) => (error, None, None),
        };
        let inputs = vec![
            data["inputs"]["before"].clone(),
            data["inputs"]["after"].clone(),
        ];
        for (input, expected) in inputs.iter().zip(expected) {
            if expected.is_some_and(|expected| input["revision"].as_str() != Some(expected)) {
                let message = comparison_recovery(
                    "INPUT_CHANGED",
                    "Comparison inputs no longer match their expected revisions.".into(),
                );
                let mut summaries = data["analysis_summaries"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                for (index, side) in ["before", "after"].into_iter().enumerate() {
                    let requested = if index == 0 {
                        params.analysis_before.as_ref()
                    } else {
                        params.analysis_after.as_ref()
                    };
                    let summary = summaries
                        .entry(side.to_owned())
                        .or_insert_with(|| json!({"requested_analysis":requested}));
                    if inputs[index]["analysis"].is_object() {
                        summary["analysis"] = inputs[index]["analysis"].clone();
                    }
                    summary["complete"] = Value::Null;
                    summary["counts"] = Value::Null;
                    summary["counts_cause"] = json!(message);
                    summary["cause"] = json!({"code":"INPUT_CHANGED","message":message});
                }
                let mut refused = ToolResult::refused("INPUT_CHANGED", message);
                refused.data = json!({"analysis_summaries":summaries});
                return Ok(refused.wire());
            }
        }
        let coverage = json!({"before":{"complete":inputs[0]["complete"]},"after":{"complete":inputs[1]["complete"]}});
        (data, inputs, coverage, prepared, sources)
    } else {
        #[cfg(feature = "mcp-reuse")]
        let acquisition = super::retention::measure(super::retention::Phase::ComparisonInput);
        let acquire = |before: bool, expected: Option<&str>, previous: Option<&SourceSnapshot>| {
            if let Some((a, b)) = &sources {
                source::resolve_source_configured_reusing(
                    if before { a.clone() } else { b.clone() },
                    expected,
                    &control,
                    if before {
                        params.analysis_before.as_ref()
                    } else {
                        params.analysis_after.as_ref()
                    },
                    None,
                    previous.map(|previous| (previous, a == b)),
                )
            } else {
                comparison_source(
                    &params.base,
                    before,
                    expected,
                    &control,
                    if before {
                        params.analysis_before.as_ref()
                    } else {
                        params.analysis_after.as_ref()
                    },
                    previous,
                )
            }
        };
        let mut before = match acquire(true, params.expected_revision_a.as_deref(), None) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return failed_comparison_source(error, "before", &control.limits, None, &params);
            }
        };
        // A continuation can avoid both a distinct After execution and the
        // comparison itself. Before already has its own admission policy.
        let expected = params.expected_revision_b.as_deref();
        let acquire_after = || acquire(false, expected, Some(&before));
        #[cfg(feature = "mcp-reuse")]
        let mut after_seed = None;
        #[cfg(feature = "mcp-reuse")]
        let mut checked_after = false;
        #[cfg(feature = "mcp-reuse")]
        let mut acquire_after = || {
            if let (Some(cache), Some((_, b)), Some(expected)) =
                (comparison_cache, &sources, expected)
                && params.output.continuation.is_some()
                && let Some(seed) = cache.take_comparison_after(
                    [&before.revision, expected],
                    b,
                    &control,
                    params.analysis_after.as_ref(),
                )
            {
                let result = seed.source.reacquire(
                    b.clone(),
                    Some(expected),
                    &control,
                    params.analysis_after.as_ref(),
                );
                after_seed = Some(seed);
                return result;
            }
            if let (Some(session), Some((_, b))) = (&control.retention, &sources)
                && let Some(result) =
                    session.checked_after(b, expected, &control, params.analysis_after.as_ref())
            {
                checked_after = true;
                return result;
            }
            acquire_after()
        };
        let mut after = match acquire_after() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return failed_comparison_source(
                    error,
                    "after",
                    &control.limits,
                    Some(&before),
                    &params,
                );
            }
        };
        let common_current =
            before.inputs["source_policy"] == "disk" && after.inputs["source_policy"] == "disk";
        if let Err(error) = before.workspace.validate_comparison_inputs(
            &before.root,
            &after.workspace,
            &after.root,
            common_current,
            (control.limits.max_files, control.limits.max_source_bytes),
            Some((&before.guards, &after.guards)),
        ) {
            let code = if error.code == "CAPTURE_LIMIT" {
                "SOURCE_LIMIT"
            } else {
                error.code
            };
            let summaries = supplied_analysis_summaries(
                Some(&before),
                Some(&after),
                &params,
                Some((code, &error.message)),
                Some((code, &error.message)),
            );
            let mut refused = ToolResult::refused(code, comparison_recovery(code, error.message));
            refused.data = json!({"analysis_summaries":summaries});
            if code == "SOURCE_LIMIT" {
                refused.limits.push(json!({"code":"SOURCE_LIMIT","ceilings":control.limits,"affected":"comparison input capture","omitted":"comparison model facts and navigation"}));
            }
            return Ok(refused.wire());
        }
        // Current saved files have one validated positive/negative union above.
        // Deliberately distinct supplied inputs retain additive acquisition caps.
        if !common_current
            && (before
                .sources
                .values()
                .chain(after.sources.values())
                .map(|text| text.len())
                .sum::<usize>()
                > control.limits.max_source_bytes
                || before
                    .guards
                    .iter()
                    .map(|guard| guard.file.as_str())
                    .chain(before.sources.keys().map(String::as_str))
                    .collect::<BTreeSet<_>>()
                    .len()
                    + after
                        .guards
                        .iter()
                        .map(|guard| guard.file.as_str())
                        .chain(after.sources.keys().map(String::as_str))
                        .collect::<BTreeSet<_>>()
                        .len()
                    > control.limits.max_files)
        {
            let mut result = ToolResult::refused(
                "SOURCE_LIMIT",
                "The two comparison inputs exceed the request source-byte or checked-file and lookup-candidate limit. No comparison facts were produced.",
            );
            result.data = json!({"analysis_summaries":supplied_analysis_summaries(Some(&before),Some(&after),&params,Some(("SOURCE_LIMIT","The pair exceeds the request source limit.")),Some(("SOURCE_LIMIT","The pair exceeds the request source limit.")))});
            result.limits.push(json!({"code":"SOURCE_LIMIT","ceilings":control.limits,"affected":"comparison input capture","omitted":"comparison model facts and navigation"}));
            return Ok(result.wire());
        }
        let inputs = vec![before.inputs.clone(), after.inputs.clone()];
        let coverage = json!({"before":before.coverage,"after":after.coverage});
        #[cfg(feature = "mcp-reuse")]
        drop(acquisition);
        let (mut data, prepared) = if before.coverage["complete"] != true
            || after.coverage["complete"] != true
        {
            (
                json!({"status":"incomplete","message":"Comparison inputs are incomplete; model changes and source navigation are unavailable.","inputs":coverage}),
                None,
            )
        } else {
            control.check().map_err(source_error)?;
            #[cfg(feature = "mcp-reuse")]
            let cached = comparison_cache
                .filter(|_| params.output.continuation.is_some())
                .and_then(|cache| cache.take_comparison([&before.revision, &after.revision]));
            #[cfg(not(feature = "mcp-reuse"))]
            let cached = None;
            let prepared = if let Some(prepared) = cached {
                prepared
            } else {
                prepare_supplied(&mut before, &mut after, &control)?
            };
            match validate_supplied_comparison(&before, &after, &control)? {
                Ok(()) => (json!({}), Some(prepared)),
                Err(error) => (error, None),
            }
        };
        if data["status"] == "incomplete" || data["error"].is_string() {
            let cause = data["code"].as_str().zip(data["error"].as_str());
            let summaries =
                supplied_analysis_summaries(Some(&before), Some(&after), &params, cause, cause);
            data["analysis_summaries"] = summaries;
        }
        #[cfg(feature = "mcp-reuse")]
        if comparison_cache.is_some()
            && !checked_after
            && let Some((_, b)) = &sources
            && !std::sync::Arc::ptr_eq(&before.model, &after.model)
        {
            // One file with different macro choices can have two executions.
            comparison_after = Some((b, after, after_seed));
        }
        (data, inputs, coverage, prepared, None)
    };
    control.check().map_err(source_error)?;
    let mut result = ToolResult::new(Value::Null);
    control.complete_phase("Compare models");
    result.inputs = inputs;
    result.coverage = Some(
        json!({"inputs":coverage,"comparison":prepared.as_ref().map(|prepared| &prepared.diff.coverage)}),
    );
    let Some(prepared) = prepared else {
        let code = data["code"]
            .as_str()
            .unwrap_or("INCOMPLETE_INPUT")
            .to_owned();
        let message = data["message"]
            .as_str()
            .or_else(|| data["error"].as_str())
            .unwrap_or("Comparison inputs are incomplete; model changes and source navigation are unavailable.")
            .to_owned();
        result.cause("refused", &code, comparison_recovery(&code, message));
        if code == "CAPTURE_LIMIT" {
            result.limits.push(json!({"code":code,"source_ceilings":control.limits,"affected":"repository input capture","omitted":"comparison model facts and navigation"}));
        }
        result.data = data;
        return Ok(result.wire());
    };
    data["comparison_versions"] = json!({"semantic":3,"source_changes":2,"coverage":1});
    data["summary"] =
        crate::engine::comparison::compare_navigation::comparison_summary(&prepared.diff);
    let mut reported = std::collections::BTreeSet::new();
    for issue in data["summary"]["issues"].as_array().into_iter().flatten() {
        let (Some(code), Some(reason)) = (issue["code"].as_str(), issue["reason"].as_str()) else {
            continue;
        };
        if reported.insert((code, issue["family"].as_str(), issue["file"].as_str())) {
            result.cause_for(
                "partial", code, reason,
                json!({"effect":issue["effect"],"family":issue["family"],"file":issue["file"],"owner":issue["owner"],"omitted":issue["omitted"]}),
            );
        }
    }
    let revision =
        source::sha256(serde_json::to_vec(&result.inputs).expect("comparison identities"));
    #[cfg(feature = "mcp-reuse")]
    let projection = super::retention::measure(super::retention::Phase::ComparisonProjection);
    if let Err(message) = super::comparison_projection::project(
        &mut data,
        &prepared,
        repository_sources.as_ref(),
        super::comparison_projection::Query {
            output: &params.output,
            families: &params.families,
            kinds: &params.kinds,
        },
        &arguments,
        &revision,
        &mut result,
    ) {
        if message.starts_with("INPUT_CHANGED") {
            return Ok(ToolResult::refused(
                "INPUT_CHANGED",
                comparison_recovery("INPUT_CHANGED", message),
            )
            .wire());
        }
        return Err(invalid(message));
    }
    #[cfg(feature = "mcp-reuse")]
    drop(projection);
    result.data = data;
    control.check().map_err(source_error)?;
    let wire = {
        #[cfg(feature = "mcp-reuse")]
        let _wire = super::retention::measure(super::retention::Phase::ComparisonWire);
        result.wire()
    };
    #[cfg(feature = "mcp-reuse")]
    if let Some(cache) = comparison_cache
        && let Some(value) = wire.structured_content.as_ref()
        && value["selection"]["continuation"].is_string()
        && let (Some(before), Some(after)) = (
            value.pointer("/inputs/0/revision").and_then(Value::as_str),
            value.pointer("/inputs/1/revision").and_then(Value::as_str),
        )
    {
        cache.retain_comparison(
            [before, after],
            prepared,
            comparison_after,
            &control,
            params.analysis_after.as_ref(),
        );
    }
    Ok(wire)
}

fn comparison_recovery(code: &str, mut message: String) -> String {
    if code == "INPUT_CHANGED" {
        if !message.ends_with('.') {
            message.push('.');
        }
        message.push_str(" Call dynare_compare_models with the current inputs and omit continuation, expected_revision_a, and expected_revision_b.");
    }
    message
}

fn comparison_source(
    params: &super::CompareModelsParams,
    before: bool,
    expected: Option<&str>,
    control: &RequestControl,
    analysis: Option<&AnalysisConfiguration>,
    previous: Option<&SourceSnapshot>,
) -> Result<SourceSnapshot, source::SourceError> {
    let (text, active, preferred, side) = if before {
        (
            params.file_content_a.as_deref().unwrap(),
            params.active_file_a.as_deref(),
            params.files_a.as_ref(),
            "before",
        )
    } else {
        (
            params.file_content_b.as_deref().unwrap(),
            params.active_file_b.as_deref(),
            params.files_b.as_ref(),
            "after",
        )
    };
    let files = super::first_nonempty_files(preferred, params.files.as_ref());
    let input = if let Some(files) = files {
        let mut files: BTreeMap<_, _> = files
            .iter()
            .map(|(file, text)| (file.clone(), text.clone()))
            .collect();
        let root = if let Some(active) = active {
            active.to_owned()
        } else {
            let mut serial = 0usize;
            loop {
                let root = format!("__dygnosis_compare_{side}_{serial}.mod");
                if !files.keys().any(|key| {
                    crate::engine::workspace::include_resolver::supplied_path_key(key) == root
                }) {
                    break root;
                }
                serial += 1;
            }
        };
        files.insert(root.clone(), text.into());
        SourceInput::Map {
            root,
            files,
            root_text: None,
            include_dirs: Vec::new(),
            owner_roots: Vec::new(),
        }
    } else {
        SourceInput::Text { text: text.into() }
    };
    let mut snapshot = source::resolve_source_configured_reusing(
        input,
        expected,
        control,
        analysis,
        None,
        previous.map(|previous| (previous, false)),
    )?;
    snapshot.inputs["side"] = json!(side);
    if active.is_none() {
        snapshot.root_file = None;
        snapshot.inputs["root"] = Value::Null;
        snapshot.inputs["synthetic_root"] = json!(true);
        snapshot.inputs["checked_owners"] = json!([]);
    }
    Ok(snapshot)
}

fn failed_comparison_source(
    error: source::SourceError,
    side: &str,
    ceilings: &source::SourceLimits,
    before: Option<&SourceSnapshot>,
    params: &CompareParams,
) -> Result<CallToolResult, rmcp::ErrorData> {
    if error.invalid_arguments || error.code == "CANCELLED" {
        return Err(source_error(error));
    }
    let summaries = supplied_analysis_summaries(
        before,
        None,
        params,
        (side == "before").then_some((error.code, error.message.as_str())),
        (side == "after").then_some((error.code, error.message.as_str())),
    );
    let mut result =
        ToolResult::refused(error.code, comparison_recovery(error.code, error.message));
    if let Some(before) = before {
        result.inputs.push(before.inputs.clone());
    }
    for mut input in error.inputs {
        input["side"] = json!(side);
        result.inputs.push(input);
    }
    result.data = json!({"analysis_summaries":summaries});
    if matches!(error.code, "SOURCE_LIMIT" | "ROOT_LIMIT") {
        result.limits.push(json!({"code":error.code,"ceilings":ceilings,"side":side,"affected":"comparison input capture","omitted":"comparison model facts and navigation"}));
    }
    result.coverage = Some(json!({"side":side,"complete":false}));
    Ok(result.wire())
}

/// Explain retained captures without running model counts or another analysis.
fn supplied_analysis_summaries(
    before: Option<&SourceSnapshot>,
    after: Option<&SourceSnapshot>,
    params: &CompareParams,
    before_cause: Option<(&str, &str)>,
    after_cause: Option<(&str, &str)>,
) -> Value {
    let summary = |snapshot: Option<&SourceSnapshot>,
                   requested: Option<&AnalysisConfiguration>,
                   cause: Option<(&str, &str)>| {
        let mut value = json!({"requested_analysis":requested,"complete":null,"counts":null,
            "counts_cause":"Model counts are unavailable because the comparison stopped before publishing model facts."});
        if let Some(snapshot) = snapshot {
            value["analysis"] = snapshot.inputs["analysis"].clone();
            value["complete"] = snapshot.inputs["analysis"]["model_complete"].clone();
            if snapshot.coverage["complete"] != true {
                let reason = &snapshot.coverage["reasons"][0];
                value["cause"] = json!({"code":reason["code"].as_str().unwrap_or("INCOMPLETE_INPUT"),"message":reason["message"].as_str().unwrap_or("This side has incomplete model analysis.")});
                value["counts_cause"] = value["cause"]["message"].clone();
            }
        }
        if let Some((code, message)) = cause {
            value["cause"] = json!({"code":code,"message":message});
            value["counts_cause"] = json!(message);
        } else if snapshot.is_none() {
            value["counts_cause"] = json!(
                "Source acquisition did not finish for this side because the comparison stopped."
            );
        }
        value
    };
    json!({"before":summary(before,params.analysis_before.as_ref(),before_cause),
        "after":summary(after,params.analysis_after.as_ref(),after_cause)})
}

pub(super) fn validate_supplied_comparison(
    before: &SourceSnapshot,
    after: &SourceSnapshot,
    control: &RequestControl,
) -> Result<Result<(), Value>, rmcp::ErrorData> {
    #[cfg(feature = "mcp-reuse")]
    let _validation = super::retention::measure(super::retention::Phase::ComparisonInput);
    control.check().map_err(source_error)?;
    // The workspace already verifies both selected snapshots and any
    // additional owner guards as part of this same post-comparison check.
    if let Err(error) = before.workspace.validate_comparison_inputs(
        &before.root,
        &after.workspace,
        &after.root,
        before.inputs["source_policy"] == "disk" && after.inputs["source_policy"] == "disk",
        (control.limits.max_files, control.limits.max_source_bytes),
        Some((&before.guards, &after.guards)),
    ) {
        let message = error.message.trim_end_matches(" Refresh the comparison.");
        return Ok(Err(
            json!({"error":message,"code":if error.code=="CAPTURE_LIMIT"{"SOURCE_LIMIT"}else{error.code}}),
        ));
    }
    Ok(Ok(()))
}

fn prepare_supplied(
    before: &mut SourceSnapshot,
    after: &mut SourceSnapshot,
    control: &RequestControl,
) -> Result<crate::engine::comparison::compare_navigation::PreparedComparison, rmcp::ErrorData> {
    use crate::engine::comparison::compare_navigation::{
        self, ComparisonInput, PreparedComparison,
    };
    use crate::engine::comparison::semantic_diff::{CaptureBoundary, Side};
    use crate::engine::comparison::{CompareSource, compare_captured_models};
    #[cfg(feature = "mcp-reuse")]
    let _comparison = super::retention::measure(super::retention::Phase::Comparison);
    let mut diff = compare_captured_models(
        before.comparison_model(),
        after.comparison_model(),
        Some(CompareSource {
            text: &before.raw,
            origin_uri: before.root_file.as_deref(),
        }),
        Some(CompareSource {
            text: &after.raw,
            origin_uri: after.root_file.as_deref(),
        }),
    );
    control.check().map_err(source_error)?;
    let old = ComparisonInput::for_semantic_diff(
        &mut before.workspace,
        &before.root,
        before.root_file.as_deref(),
        Some(before.revision.clone()),
        &before.model,
        &diff,
        Side::Before,
    )
    .with_file_names(before.sources.keys());
    let new = ComparisonInput::for_semantic_diff(
        &mut after.workspace,
        &after.root,
        after.root_file.as_deref(),
        Some(after.revision.clone()),
        &after.model,
        &diff,
        Side::After,
    )
    .with_file_names(after.sources.keys());
    let pairs = old.same_file_pairs(&new);
    compare_navigation::populate_source_comparison(
        &mut diff,
        &old,
        &new,
        CaptureBoundary::SuppliedRootAndExecutedIncludes,
        &pairs,
    );
    Ok(PreparedComparison {
        diff,
        before: old,
        after: new,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn run(tool: &str, arguments: Value, control: RequestControl) -> Value {
        dispatch(tool, arguments, control)
            .unwrap()
            .structured_content
            .unwrap()
    }

    // Failure of one exact root does not discard complete roots or their causes.
    #[test]
    fn batch_preserves_exact_keys_filters_and_per_root_failures() {
        let arguments = json!({"files":{"Models\\Root.mod":"var y;model;y=1;end;", "Models\\Other.mod":"var y;model;y=unknown;end;"},"roots":["Models\\Root.mod","Models\\Other.mod","missing.mod"],"code":"E020","detail":"compact"});
        let result = run(
            "dynare_workspace_diagnose",
            arguments,
            RequestControl::default(),
        );
        assert_eq!(result["outcome"]["status"], "partial");
        let roots = result["data"]["roots"].as_array().unwrap();
        assert!(
            roots
                .iter()
                .any(|root| root["root"] == "Models\\Root.mod" && root["status"] == "ok")
        );
        assert!(roots.iter().any(|root| root["root"] == "missing.mod"
            && root["status"] == "failed"
            && root["code"] == "ROOT_NOT_FOUND"));
        assert_eq!(result["data"]["summary"]["checked"], 1);
        assert_eq!(result["data"]["summary"]["partial"], 1);
        assert!(roots.iter().any(|root| root["root"] == "Models\\Other.mod"
            && root["status"] == "partial"
            && root["code"] == "INCOMPLETE_INPUT"));
        assert_eq!(result["data"]["summary"]["failed"], 1);
        assert!(
            roots
                .iter()
                .any(|root| !root["diagnostics"].as_array().unwrap().is_empty()),
            "the code filter must retain a real matching diagnostic"
        );
        assert_eq!(result["inputs"][0]["revision"].as_str().unwrap().len(), 64);
        for root in roots {
            assert!(
                root["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["code"] == "E020")
            );
        }
    }

    #[test]
    fn root_limit_retains_completed_and_unfinished_accounting() {
        let mut control = RequestControl::default();
        control.limits.max_roots = 1;
        let result = run(
            "dynare_workspace_diagnose",
            json!({"files":{"a.mod":"var y;model;y=1;end;","b.mod":"var y;model;y=2;end;"},"roots":["a.mod","b.mod"],"detail":"compact"}),
            control,
        );
        assert_eq!(result["outcome"]["status"], "partial");
        assert_eq!(result["data"]["summary"]["checked"], 1);
        assert_eq!(result["data"]["summary"]["unfinished"], 1);
        assert_eq!(result["data"]["roots"][1]["root"], "b.mod");
        assert_eq!(result["data"]["roots"][1]["status"], "unfinished");
        assert!(
            result["limits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|limit| limit["code"] == "WORK_LIMIT")
        );
    }

    // Per-root input guards reject a changed dependency, including unedited text.
    #[test]
    fn batch_reused_revision_rejects_changed_include() {
        let arguments = json!({"files":{"root.mod":"var y;model;\n@#include \"eq.inc\"\nend;","eq.inc":"y=1;"},"roots":["root.mod"],"detail":"compact"});
        let first = run(
            "dynare_workspace_diagnose",
            arguments.clone(),
            RequestControl::default(),
        );
        let mut next = arguments;
        next["files"]["eq.inc"] = json!("y=2;");
        next["expected_revisions"] = first["data"]["root_revisions"].clone();
        let second = run("dynare_workspace_diagnose", next, RequestControl::default());
        assert_eq!(second["outcome"]["status"], "refused");
        assert_eq!(second["data"]["roots"][0]["code"], "INPUT_CHANGED");
        assert!(
            second["data"]["roots"][0]["diagnostics"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    // Compact comparison keeps selected row targets while dropping supporting
    // full source and highlighted-expression detail from its response.
    #[test]
    fn compact_comparison_preserves_counts_and_rebases_selected_navigation() {
        let arguments = json!({"file_content_a":"var y;parameters p;p=1;model;[name='eq'] y=p;end;", "file_content_b":"var y;parameters p;p=2;model;[name='eq'] y=p+1;end;"});
        let full = dispatch(
            "dynare_compare_models",
            arguments.clone(),
            RequestControl::default(),
        )
        .unwrap();
        let full_value = full.structured_content.as_ref().unwrap();
        let mut compact_arguments = arguments.clone();
        compact_arguments["detail"] = json!("compact");
        compact_arguments["families"] = json!(["parameters"]);
        compact_arguments["sections"] = json!(["summary", "semantic", "navigation"]);
        let compact = dispatch(
            "dynare_compare_models",
            compact_arguments,
            RequestControl::default(),
        )
        .unwrap();
        assert!(
            serde_json::to_vec(&compact).unwrap().len() < serde_json::to_vec(&full).unwrap().len()
        );
        let value = compact.structured_content.unwrap();
        assert_eq!(value["outcome"]["status"], full_value["outcome"]["status"]);
        assert_eq!(
            value["data"]["summary"]["available_semantic_rows"]
                .as_u64()
                .unwrap() as usize,
            1
        );
        assert!(value["data"].get("sources").is_none());
        for row in value["data"]["semantic"]["rows"].as_array().unwrap() {
            assert_eq!(row["family"], "parameters");
            let pointer = row["pointer"].as_str().unwrap();
            assert!(
                value["data"].pointer(pointer).is_some(),
                "selected row pointer must resolve"
            );
            assert!(
                value["data"]["navigation"]["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|target| target["id"] == pointer)
            );
        }
    }

    // Before and After revisions are independent and a mismatch returns no rows.
    #[test]
    fn comparison_checks_both_expected_source_revisions() {
        let arguments = json!({"file_content_a":"var y;model;y=1;end;", "file_content_b":"var y;model;y=2;end;","detail":"compact"});
        let first = run(
            "dynare_compare_models",
            arguments.clone(),
            RequestControl::default(),
        );
        let mut next = arguments;
        next["expected_revision_a"] = first["inputs"][0]["revision"].clone();
        next["expected_revision_b"] = first["inputs"][1]["revision"].clone();
        next["file_content_b"] = json!("var y;model;y=3;end;");
        let second = run("dynare_compare_models", next, RequestControl::default());
        assert_eq!(second["outcome"]["status"], "refused");
        assert_eq!(second["outcome"]["reasons"][0]["code"], "INPUT_CHANGED");
        assert!(second["data"].get("navigation").is_none());
        assert!(second["data"].get("semantic").is_none());
        assert_eq!(
            second["data"]["analysis_summaries"]["after"]["cause"]["code"],
            "INPUT_CHANGED"
        );
        assert!(second["data"]["analysis_summaries"]["after"]["counts"].is_null());
    }

    // An already-cancelled request starts no roots and records no late progress.
    #[test]
    fn cancellation_stops_before_batch_or_comparison_work() {
        let control = RequestControl::default();
        control
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let error = dispatch(
            "dynare_workspace_diagnose",
            json!({"files":{"a.mod":"var y;"},"roots":["a.mod"]}),
            control.clone(),
        )
        .unwrap_err();
        assert!(error.message.contains("CANCELLED"));
        assert_eq!(
            control
                .progress
                .completed
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    // Guards later roots losing diagnostics after an earlier root consumes the shared page.
    #[test]
    fn batch_pages_preserve_each_root_collection() {
        let arguments = json!({"files":{"a.mod":"var y;model;y=one+two;end;","b.mod":"var y;model;y=three+four;end;"},"roots":["a.mod","b.mod"],"code":"E020","detail":"compact","page_size":1});
        let mut next = arguments.clone();
        let mut seen = BTreeSet::new();
        loop {
            let result = run(
                "dynare_workspace_diagnose",
                next.clone(),
                RequestControl::default(),
            );
            let mut returned = 0;
            for root in result["data"]["roots"].as_array().unwrap() {
                for row in root["diagnostics"].as_array().unwrap() {
                    returned += 1;
                    assert_eq!(row["code"], "E020");
                    assert!(seen.insert((
                        root["root"].as_str().unwrap().to_string(),
                        row["column"].as_u64().unwrap()
                    )));
                }
            }
            assert_eq!(returned, 1);
            if result["selection"]["continuation"].is_null() {
                break;
            }
            next = arguments.clone();
            next["continuation"] = result["selection"]["continuation"].clone();
            next["expected_revisions"] = result["data"]["root_revisions"].clone();
        }
        assert_eq!(seen.len(), 4);
        assert!(seen.iter().any(|(root, _)| root == "a.mod"));
        assert!(seen.iter().any(|(root, _)| root == "b.mod"));
    }

    #[test]
    fn diagnostic_projection_is_bounded_by_the_shared_page_after_filtering() {
        // Excluded diagnostics must still contribute to summary totals but
        // never consume a projection slot, including on the last page.
        let source = "var y; parameters p1 p2 p3 p4 p5; model; y=1; end;";
        for size in [1, 3, 7] {
            let arguments = json!({"files":{"a.mod":source,"b.mod":source},"roots":["a.mod","b.mod"],"code":"W022","severity":"warning","page_size":size});
            let mut next = arguments.clone();
            let mut returned = 0;
            while returned < 10 {
                DIAGNOSTICS_PROJECTED.set(0);
                let page = run(
                    "dynare_workspace_diagnose",
                    next.clone(),
                    RequestControl::default(),
                );
                let rows = page["data"]["roots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|report| report["diagnostics"].as_array().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(rows.len(), size.min(10 - returned), "{page}");
                assert!(rows.iter().all(|d| d["code"] == "W022"));
                assert_eq!(DIAGNOSTICS_PROJECTED.get(), rows.len());
                assert!(page["data"]["summary"]["warnings"].as_u64().unwrap() > 10);
                returned += rows.len();
                next["continuation"] = page["selection"]["continuation"].clone();
                next["expected_revisions"] = page["data"]["root_revisions"].clone();
                assert_eq!(next["continuation"].is_null(), returned == 10);
            }
        }
    }

    // Comparison pagination remains bound to both source sides, after adding
    // expected revisions that were absent on the first request.
    #[test]
    fn comparison_pages_require_unchanged_sides_and_keep_valid_targets() {
        let arguments = json!({"file_content_a":"var y;parameters p;p=1;model;[name='eq'] y=p;end;", "file_content_b":"var y;parameters p;p=2;model;[name='eq'] y=p+1;end;","detail":"compact","sections":["semantic","navigation"],"page_size":1});
        let first = run(
            "dynare_compare_models",
            arguments.clone(),
            RequestControl::default(),
        );
        let mut next = arguments;
        next["continuation"] = first["selection"]["continuation"].clone();
        next["expected_revision_a"] = first["inputs"][0]["revision"].clone();
        next["expected_revision_b"] = first["inputs"][1]["revision"].clone();
        let second = run("dynare_compare_models", next, RequestControl::default());
        assert_ne!(
            first["data"]["semantic"]["rows"][0]["snapshot_pointer"],
            second["data"]["semantic"]["rows"][0]["snapshot_pointer"]
        );
        let pointer = second["data"]["semantic"]["rows"][0]["pointer"]
            .as_str()
            .unwrap();
        assert!(second["data"].pointer(pointer).is_some());
        assert!(
            second["data"]["navigation"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == pointer)
        );
    }

    // A continued query cannot change its diagnostic filter and return stale
    // rows, even when both source snapshots still match their guards.
    #[test]
    fn changed_batch_filter_returns_refusal_without_stale_data() {
        let arguments = json!({"files":{"a.mod":"var y;model;y=one+two;end;"},"roots":["a.mod"],"code":"E020","detail":"compact","page_size":1});
        let first = run(
            "dynare_workspace_diagnose",
            arguments.clone(),
            RequestControl::default(),
        );
        let mut next = arguments;
        next["continuation"] = first["selection"]["continuation"].clone();
        next["expected_revisions"] = first["data"]["root_revisions"].clone();
        next["code"] = json!("E025");
        let refused = run("dynare_workspace_diagnose", next, RequestControl::default());
        assert_eq!(refused["outcome"]["status"], "refused");
        assert_eq!(refused["outcome"]["reasons"][0]["code"], "INPUT_CHANGED");
        assert!(refused["data"].is_null());
    }

    // Guards JSON text escaping the same filtering/paging as structured results.
    #[test]
    fn batch_text_and_structured_results_share_the_selected_page() {
        let arguments = json!({"files":{"a.mod":"var y;model;y=one+two;end;"},"roots":["a.mod"],"code":"E020","page_size":1});
        let result = dispatch(
            "dynare_workspace_diagnose",
            arguments,
            RequestControl::default(),
        )
        .unwrap();
        let text = result.content[0].as_text().unwrap();
        let value: Value = serde_json::from_str(&text.text).unwrap();
        assert_eq!(value, result.structured_content.unwrap());
        assert_eq!(
            value["data"]["roots"][0]["diagnostics"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    // An unnamed supplied comparison root still resolves sibling supplied
    // includes and retains its synthetic identity without host-disk access.
    #[test]
    fn synthetic_comparison_roots_resolve_relative_supplied_includes() {
        let source = "var y;model;\n@#include \"eq.inc\"\nend;";
        let result = run(
            "dynare_compare_models",
            json!({"file_content_a":source,"file_content_b":source,"files_a":{"eq.inc":"y=1;"},"files_b":{"eq.inc":"y=2;"},"detail":"compact"}),
            RequestControl::default(),
        );
        assert_ne!(result["outcome"]["status"], "refused");
        assert!(
            result["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|input| input["synthetic_root"] == true
                    && input["root"].is_null()
                    && input["source_policy"] == "map")
        );
        assert!(
            !result["data"]["semantic"]["rows"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    // Two individually valid snapshots must still obey one request file cap.
    #[test]
    fn comparison_enforces_combined_checked_file_cap() {
        let mut control = RequestControl::default();
        control.limits.max_files = 1;
        let result = run(
            "dynare_compare_models",
            json!({"file_content_a":"var y;model;y=1;end;","file_content_b":"var y;model;y=2;end;","detail":"compact"}),
            control,
        );
        assert_eq!(result["outcome"]["status"], "refused");
        assert_eq!(result["outcome"]["reasons"][0]["code"], "SOURCE_LIMIT");
        assert_eq!(result["limits"][0]["code"], "SOURCE_LIMIT");
        assert_eq!(result["limits"][0]["ceilings"]["max_files"], 1);
        for side in ["before", "after"] {
            let summary = &result["data"]["analysis_summaries"][side];
            assert!(summary["counts"].is_null());
            assert_eq!(summary["cause"]["code"], "SOURCE_LIMIT");
        }
        assert!(result["data"].get("navigation").is_none());
        assert!(result["data"].get("changed_equations").is_none());
        assert!(result["proposal"].is_null());
    }

    // Missing search candidates from several roots share one request budget.
    // A later root cannot make earlier complete roots disappear at that limit.
    #[test]
    fn batch_enforces_combined_lookup_candidate_cap() {
        let files = BTreeMap::from([
            (
                "a/root.mod".into(),
                "var y;model;\n@#include \"eq.inc\"\nend;".into(),
            ),
            (
                "b/root.mod".into(),
                "var y;model;\n@#include \"eq.inc\"\nend;".into(),
            ),
            ("shared/eq.inc".into(), "y=1;".into()),
        ]);
        let mut key_sets = Vec::new();
        for root in ["a/root.mod", "b/root.mod"] {
            let snapshot = source::resolve_source(
                SourceInput::Map {
                    root: root.into(),
                    files: files.clone(),
                    root_text: None,
                    include_dirs: vec!["shared".into()],
                    owner_roots: Vec::new(),
                },
                None,
                &RequestControl::default(),
            )
            .unwrap();
            key_sets.push(
                snapshot
                    .guards
                    .iter()
                    .map(|guard| guard.file.clone())
                    .chain(snapshot.sources.keys().cloned())
                    .collect::<BTreeSet<_>>(),
            );
        }
        let limit = key_sets
            .iter()
            .map(BTreeSet::len)
            .max()
            .unwrap()
            .max(files.len());
        assert!(
            key_sets[0].union(&key_sets[1]).count() > limit,
            "the fixture must exceed only the request-wide key limit"
        );
        let mut control = RequestControl::default();
        control.limits.max_files = limit;
        let result = run(
            "dynare_workspace_diagnose",
            json!({"files":files,"roots":["a/root.mod","b/root.mod"],"include_dirs":["shared"],"detail":"compact"}),
            control,
        );
        assert_eq!(result["data"]["summary"]["checked"], 1);
        assert_eq!(result["data"]["summary"]["unfinished"], 1);
        assert_eq!(result["data"]["roots"][1]["code"], "SOURCE_LIMIT");
    }

    // Incomplete Parse can retain diagnostics, but it cannot claim a complete
    // root or an exact total for the diagnostics that were not checked.
    #[test]
    fn incomplete_batch_roots_report_partial_work_and_unknown_totals() {
        let result = run(
            "dynare_workspace_diagnose",
            json!({"files":{"a.mod":"var y;\n@#if 1\nmodel;y=1;end;"},"roots":["a.mod"],"detail":"compact"}),
            RequestControl::default(),
        );
        assert_eq!(result["outcome"]["status"], "partial");
        assert_eq!(result["data"]["roots"][0]["status"], "partial");
        assert_eq!(result["data"]["summary"]["partial"], 1);
        assert!(
            !result["data"]["roots"][0]["reasons"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(result["selection"]["collections"]["diagnostics:a.mod"]["total_matches"].is_null());
    }

    // A small source can spend the real expansion budget through nested loops.
    // Batch and comparison outcomes must retain that typed stop receipt.
    #[test]
    fn actual_macro_work_stop_survives_batch_and_comparison_results() {
        let source = "var y;\nmodel;\n@#for i in 1:1000\n@#for j in 1:1000\ny=0;\n@#endfor\n@#endfor\nend;\n";
        let batch = run(
            "dynare_workspace_diagnose",
            json!({"files":{"root.mod":source},"roots":["root.mod"],"detail":"compact"}),
            RequestControl::default(),
        );
        let comparison = run(
            "dynare_compare_models",
            json!({"file_content_a":source,"file_content_b":"var y;model;y=2;end;","detail":"compact"}),
            RequestControl::default(),
        );
        assert_eq!(batch["data"]["roots"][0]["status"], "partial", "{batch}");
        assert_eq!(batch["data"]["roots"][0]["code"], "INCOMPLETE_INPUT");
        assert!(
            batch["data"]["roots"][0]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["code"] == "I211")
        );
        assert!(
            !batch["data"]["roots"][0]["failure"]
                .as_str()
                .unwrap()
                .contains("include is unresolved")
        );
        for result in [&batch, &comparison] {
            assert_ne!(result["outcome"]["status"], "ok", "{result}");
            let receipt = result["limits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|limit| limit["code"] == "MACRO_LIMIT" && limit["limit"] == "iteration work")
                .unwrap_or_else(|| {
                    panic!("an applied macro work stop must be a canonical limit receipt: {result}")
                });
            assert_eq!(
                receipt["ceiling"],
                crate::engine::macro_work::MacroWorkLimit::DEFAULT
            );
            assert_eq!(receipt["unit"], "work units");
            assert!(receipt["omitted"].is_string());
        }
        assert_eq!(comparison["outcome"]["status"], "refused");
        assert!(comparison["data"].get("semantic").is_none());
    }
}
