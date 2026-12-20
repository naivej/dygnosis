//! Read server-host Git objects and saved Working files for MCP comparison.
//! Git bodies are acquired only when the shared snapshot engine requests them.

mod blob_reader;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::comparison::compare_navigation::PreparedComparison;
#[cfg(test)]
use crate::engine::comparison::compare_navigation::{Coordinates, semantic_wire};
use crate::engine::comparison::compare_snapshots::{
    CapturedSnapshot, GitSnapshotInput, MAX_SNAPSHOT_FILES, MAX_SNAPSHOT_SOURCE_BYTES,
    ManifestEntry, SnapshotCapture, SnapshotFailure, SourceFact, capture_git_snapshot_with_limit,
    capture_working_snapshot_configured, prepare_captured_comparison, tree_path,
};
#[cfg(test)]
use crate::engine::comparison::compare_snapshots::{
    SnapshotCoordinates, compare_captured_snapshots,
};
use crate::engine::workspace::Workspace;

const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 8 * 1024 * 1024;
const MAX_CAPTURE_ROUNDS: usize = 256;
const MAX_SOURCE_READS: usize = 512;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RepositorySelector {
    Git {
        /// Repository-relative .mod or .dyn root at this revision.
        root_file: String,
        /// Locally available commit, branch, tag, or revision expression. Resolved once before reading any model text. No automatic fetch.
        #[serde(rename = "ref")]
        requested_ref: String,
    },
    Working {
        /// Repository-relative .mod or .dyn root. Reads saved files on this server host, including saved active includes and untracked files.
        root_file: String,
    },
}

impl RepositorySelector {
    pub(crate) fn root_file(&self) -> &str {
        match self {
            Self::Git { root_file, .. } | Self::Working { root_file } => root_file,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let root = self.root_file();
        if root.is_empty()
            || tree_path("", root).as_deref() != Some(root)
            || !matches!(
                Path::new(root).extension().and_then(|s| s.to_str()),
                Some("mod" | "dyn")
            )
        {
            return Err(
                "Each root_file must be an exact repository-relative .mod or .dyn path".into(),
            );
        }
        if let Self::Git { requested_ref, .. } = self
            && (requested_ref.is_empty() || requested_ref.contains('\0'))
        {
            return Err(
                "A Git selector requires a nonempty local ref without NUL characters".into(),
            );
        }
        Ok(())
    }
}

pub(crate) struct RepositoryComparison {
    pub repository_path: String,
    pub before: RepositorySelector,
    pub after: RepositorySelector,
    pub search_paths: Vec<String>,
    pub analysis_before: Option<crate::engine::analysis_configuration::AnalysisConfiguration>,
    pub analysis_after: Option<crate::engine::analysis_configuration::AnalysisConfiguration>,
}

#[cfg(test)]
thread_local! {
    static BLOB_READERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Acquisition<'a> {
    repository: PathBuf,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    started: Instant,
    reads: usize,
    bytes: usize,
    limits: super::source::SourceLimits,
    cancellation: Option<Arc<AtomicBool>>,
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
    checked_keys: BTreeSet<(String, String)>,
    blobs: Option<blob_reader::Reader>,
}

impl Acquisition<'_> {
    fn check(&self) -> Result<(), SnapshotFailure> {
        if (self.cancelled)() {
            Err(SnapshotFailure::new(
                "CANCELLED",
                "Repository comparison was cancelled",
                None,
            ))
        } else if self.started.elapsed() >= CAPTURE_TIMEOUT {
            Err(SnapshotFailure::new(
                "CAPTURE_LIMIT",
                "Repository comparison exceeded its capture time limit",
                None,
            ))
        } else {
            Ok(())
        }
    }

    fn start_git(
        &self,
        args: &[&str],
        stdin: Stdio,
    ) -> Result<std::process::Child, SnapshotFailure> {
        self.check()?;
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(&self.repository)
            .args(args)
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A server can have its own Git environment. Explicit repository_path
        // must still select the repository on disk rather than that environment.
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
        ] {
            command.env_remove(name);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        #[cfg(test)]
        if args.first() == Some(&"cat-file") {
            BLOB_READERS.update(|n| n + 1);
        }
        command.spawn().map_err(|error| {
            SnapshotFailure::new(
                "GIT_UNAVAILABLE",
                format!("Cannot start Git on this server host: {error}"),
                None,
            )
        })
    }

    fn object_guard(&self, started: Instant, overflow: &AtomicBool) -> Result<(), SnapshotFailure> {
        self.check()?;
        if overflow.load(Ordering::Relaxed) {
            return Err(SnapshotFailure::new(
                "CAPTURE_LIMIT",
                "Git output exceeded its acquisition limit",
                None,
            ));
        }
        if started.elapsed() >= COMMAND_TIMEOUT {
            return Err(SnapshotFailure::new(
                "CAPTURE_LIMIT",
                "Git object read exceeded its time limit",
                None,
            ));
        }
        Ok(())
    }

    fn git(&self, args: &[&str], limit: usize) -> Result<Vec<u8>, SnapshotFailure> {
        let mut child = self.start_git(args, Stdio::null())?;
        let overflow = Arc::new(AtomicBool::new(false));
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let out_flag = Arc::clone(&overflow);
        let err_flag = Arc::clone(&overflow);
        let out = std::thread::spawn(move || bounded_read(stdout, limit, out_flag));
        let err = std::thread::spawn(move || bounded_read(stderr, 64 * 1024, err_flag));
        let started = Instant::now();
        let status = loop {
            if let Err(failure) = self.object_guard(started, &overflow) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out.join();
                let _ = err.join();
                return Err(failure);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out.join();
                    let _ = err.join();
                    return Err(SnapshotFailure::new(
                        "GIT_READ_FAILED",
                        format!("Cannot wait for Git: {error}"),
                        None,
                    ));
                }
            }
        };
        let bytes = out
            .join()
            .map_err(|_| SnapshotFailure::new("GIT_READ_FAILED", "Git output reader failed", None))?
            .map_err(|e| {
                SnapshotFailure::new(
                    "GIT_READ_FAILED",
                    format!("Cannot read Git output: {e}"),
                    None,
                )
            })?;
        let stderr = err
            .join()
            .map_err(|_| SnapshotFailure::new("GIT_READ_FAILED", "Git error reader failed", None))?
            .map_err(|e| {
                SnapshotFailure::new(
                    "GIT_READ_FAILED",
                    format!("Cannot read Git errors: {e}"),
                    None,
                )
            })?;
        self.check()?;
        if overflow.load(Ordering::Relaxed) {
            return Err(SnapshotFailure::new(
                "CAPTURE_LIMIT",
                "Git output exceeded its acquisition limit",
                None,
            ));
        }
        if !status.success() {
            return Err(SnapshotFailure::new(
                "GIT_OBJECT_UNAVAILABLE",
                format!(
                    "Git cannot read this local revision or object: {}",
                    String::from_utf8_lossy(&stderr).trim()
                ),
                None,
            ));
        }
        Ok(bytes)
    }

    fn resolve(&self, selector: &RepositorySelector) -> Result<Option<String>, SnapshotFailure> {
        let RepositorySelector::Git { requested_ref, .. } = selector else {
            return Ok(None);
        };
        let expression = format!("{requested_ref}^{{commit}}");
        let bytes = self.git(
            &["rev-parse", "--verify", "--end-of-options", &expression],
            1024,
        )?;
        let commit = String::from_utf8_lossy(&bytes).trim().to_owned();
        if !valid_oid(&commit) {
            return Err(SnapshotFailure::new(
                "GIT_OBJECT_UNAVAILABLE",
                "Git did not resolve this ref to a full commit ID",
                None,
            ));
        }
        Ok(Some(commit))
    }

    fn capture(
        &mut self,
        selector: &RepositorySelector,
        commit: Option<String>,
        side: &str,
        search_paths: &[String],
        analysis: Option<&crate::engine::analysis_configuration::AnalysisConfiguration>,
        reuse: Option<&CapturedSnapshot>,
    ) -> Result<CapturedSnapshot, SnapshotFailure> {
        self.check()?;
        let root_file = selector.root_file();
        let repository_uri = tower_lsp::lsp_types::Url::from_directory_path(&self.repository)
            .map_err(|_| {
                SnapshotFailure::new(
                    "REPOSITORY_UNAVAILABLE",
                    "Repository path cannot form a file URI",
                    None,
                )
            })?
            .to_string();
        let captured = if let Some(commit) = commit {
            let manifest = parse_manifest(&self.git(
                &["ls-tree", "-r", "-z", "--full-tree", &commit],
                MAX_MANIFEST_BYTES,
            )?)?;
            let mut input = GitSnapshotInput {
                input_id: side.to_owned(),
                root_file: root_file.to_owned(),
                repository_uri,
                commit,
                requested_ref: match selector {
                    RepositorySelector::Git { requested_ref, .. } => Some(requested_ref.clone()),
                    _ => None,
                },
                analysis: analysis.cloned(),
                search_paths: search_paths
                    .iter()
                    .map(|path| historical_search_path(&self.repository, path))
                    .collect(),
                manifest,
                sources: BTreeMap::new(),
            };
            let tree = crate::engine::comparison::compare_snapshots::GitTree::take(&mut input);
            let mut ready = None;
            for _ in 0..MAX_CAPTURE_ROUNDS {
                self.check()?;
                match capture_git_snapshot_with_limit(
                    &input,
                    Some(&tree),
                    self.cancellation.clone(),
                    self.macro_work_limit,
                ) {
                    SnapshotCapture::Ready(value) => {
                        ready = Some(*value);
                        break;
                    }
                    SnapshotCapture::Failure(failure) => return Err(failure),
                    SnapshotCapture::NeedsSources(keys) => {
                        let mut progress = false;
                        for key in keys {
                            if input.sources.contains_key(&key) {
                                continue;
                            }
                            let entry = tree.entry(&key).ok_or_else(|| {
                                SnapshotFailure::new(
                                    "GIT_READ_FAILED",
                                    "Engine requested a source outside the selected tree",
                                    Some(key.clone()),
                                )
                            })?;
                            self.reads += 1;
                            if self.reads > MAX_SOURCE_READS.min(self.limits.max_files) {
                                return Err(SnapshotFailure::new(
                                    "CAPTURE_LIMIT",
                                    "Repository source-read limit reached",
                                    Some(key),
                                ));
                            }
                            let fact = match self.blob(&entry.object_id) {
                                Ok(bytes) => {
                                    self.bytes += bytes.len();
                                    if self.bytes
                                        > MAX_SNAPSHOT_SOURCE_BYTES
                                            .min(self.limits.max_source_bytes)
                                    {
                                        return Err(SnapshotFailure::new(
                                            "CAPTURE_LIMIT",
                                            "Repository source-byte limit reached",
                                            Some(key),
                                        ));
                                    }
                                    SourceFact::Text {
                                        text: decode_source(bytes),
                                    }
                                }
                                Err(failure)
                                    if matches!(
                                        failure.code.as_str(),
                                        "CANCELLED" | "CAPTURE_LIMIT"
                                    ) =>
                                {
                                    return Err(failure);
                                }
                                Err(failure) => SourceFact::Failure {
                                    code: failure.code,
                                    message: failure.message,
                                },
                            };
                            input.sources.insert(key, fact);
                            progress = true;
                        }
                        if !progress {
                            return Err(SnapshotFailure::new(
                                "CAPTURE_NO_PROGRESS",
                                "Repository source capture made no progress",
                                None,
                            ));
                        }
                    }
                }
            }
            ready.ok_or_else(|| {
                SnapshotFailure::new(
                    "CAPTURE_LIMIT",
                    "Repository capture-round limit reached",
                    None,
                )
            })?
        } else {
            let root = self.repository.join(root_file);
            let metadata = match std::fs::metadata(&root) {
                Ok(metadata) => metadata,
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    return Err(SnapshotFailure::new(
                        "ROOT_NOT_FOUND",
                        "Saved model root is absent on this server host",
                        Some(root_file.to_owned()),
                    ));
                }
                Err(error) => {
                    return Err(SnapshotFailure::new(
                        "SOURCE_READ_FAILED",
                        format!("Cannot inspect saved model root: {error}"),
                        Some(root_file.to_owned()),
                    ));
                }
            };
            if !metadata.is_file() {
                return Err(SnapshotFailure::new(
                    "ROOT_NOT_FOUND",
                    "Saved model root must be a regular file",
                    Some(root_file.to_owned()),
                ));
            }
            if metadata.len() > MAX_BLOB_BYTES.min(self.limits.max_file_bytes) as u64 {
                return Err(SnapshotFailure::new(
                    "CAPTURE_LIMIT",
                    "Saved model root exceeds the source-byte limit",
                    Some(root_file.to_owned()),
                ));
            }
            let root_uri = tower_lsp::lsp_types::Url::from_file_path(&root)
                .map_err(|_| {
                    SnapshotFailure::new(
                        "ROOT_NOT_FOUND",
                        "Model root cannot form a file URI",
                        Some(root_file.to_owned()),
                    )
                })?
                .to_string();
            let mut workspace = Workspace::with_search_paths(
                search_paths
                    .iter()
                    .map(|path| self.repository.join(path))
                    .collect(),
            );
            workspace.set_default_macro_work_limit(self.macro_work_limit);
            workspace.set_source_limits(
                self.limits.max_file_bytes,
                self.limits.max_source_bytes,
                self.limits.max_files,
            );
            if let Some(cancellation) = &self.cancellation {
                workspace.set_cancellation(Arc::clone(cancellation));
            }
            if let Some(previous) = reuse {
                previous.reuse_sources_for(&mut workspace);
            }
            match capture_working_snapshot_configured(
                workspace,
                &root_uri,
                side,
                "saved_files",
                analysis.cloned(),
            ) {
                SnapshotCapture::Ready(value) => *value,
                SnapshotCapture::Failure(failure) => return Err(failure),
                SnapshotCapture::NeedsSources(_) => {
                    return Err(SnapshotFailure::new(
                        "SOURCE_READ_FAILED",
                        "Saved model capture requested deferred sources",
                        None,
                    ));
                }
            }
        };
        self.check()?;
        let mut captured = captured;
        if matches!(selector, RepositorySelector::Working { .. }) {
            self.bytes = self
                .bytes
                .saturating_add(captured.sources.values().map(String::len).sum::<usize>());
            self.reads = self.reads.saturating_add(captured.sources.len());
            if self.bytes > self.limits.max_source_bytes || self.reads > self.limits.max_files {
                return Err(SnapshotFailure::new(
                    "CAPTURE_LIMIT",
                    "The two saved comparison inputs exceed the request source-byte or file limit",
                    None,
                ));
            }
        }
        captured.inputs["repository_uri"] = json!(repository_uri_for(&self.repository));
        captured.inputs["repository_path"] = json!(self.repository.to_string_lossy());
        captured.inputs["root_file"] = json!(root_file);
        captured.inputs["search_paths"] = json!(search_paths);
        captured.inputs["macro_work_limit"] = json!(self.macro_work_limit);
        captured.inputs["resolved_search_paths"] = json!(
            search_paths
                .iter()
                .map(|path| self.repository.join(path).to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        );
        let guards = captured.input_guards();
        self.checked_keys.extend(
            guards
                .iter()
                .map(|guard| (side.to_owned(), guard.file.clone())),
        );
        self.checked_keys.extend(
            captured
                .sources
                .keys()
                .map(|file| (side.to_owned(), file.clone())),
        );
        if self.checked_keys.len() > self.limits.max_files {
            return Err(SnapshotFailure::new(
                "SOURCE_LIMIT",
                "The two comparison inputs exceed the request checked-file and lookup-candidate limit. No comparison facts were produced.",
                None,
            ));
        }
        let mut identity = captured.inputs.clone();
        identity
            .as_object_mut()
            .expect("snapshot identity")
            .remove("revision");
        // Display names label retained choices without changing their input
        // identity or invalidating semantic continuations.
        for field in ["selection", "configuration"] {
            if let Some(value) = identity["analysis"][field].as_object_mut() {
                value.remove("name");
            }
        }
        identity["guards"] = json!(guards);
        identity["source_digests"] = json!(
            captured
                .sources
                .iter()
                .map(|(file, text)| (file.clone(), super::source::sha256(text.as_bytes())))
                .collect::<BTreeMap<_, _>>()
        );
        let revision =
            super::source::sha256(serde_json::to_vec(&identity).expect("snapshot identity"));
        captured.inputs["guards"] = json!(guards);
        captured.rebind_revision(revision);
        Ok(captured)
    }
}

fn repository_uri_for(path: &Path) -> String {
    tower_lsp::lsp_types::Url::from_directory_path(path)
        .map(|uri| uri.to_string())
        .unwrap_or_default()
}

fn historical_search_path(repository: &Path, path: &str) -> String {
    if let Some(relative) = tree_path("", path) {
        return relative;
    }
    // Working folders can lie outside the repository. Normalize the absolute
    // candidate lexically, so historical lookup can refuse that folder only
    // when an executed include reaches it, without consulting current disk.
    let repository =
        crate::engine::workspace::include_resolver::uri_to_path(&repository_uri_for(repository));
    let host_path = repository.join(path);
    let mut normalized = PathBuf::new();
    for component in host_path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            value => normalized.push(value.as_os_str()),
        }
    }
    let lookup = crate::engine::comparison::compare_snapshots::SnapshotLookup {
        repository_path: repository.to_string_lossy().replace('\\', "/"),
        ..Default::default()
    };
    let absolute = normalized.to_string_lossy().replace('\\', "/");
    lookup.path("", &absolute).unwrap_or(absolute)
}

fn bounded_read(
    mut reader: impl Read,
    limit: usize,
    overflow: Arc<AtomicBool>,
) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let keep = count.min(limit.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&buffer[..keep]);
        if keep != count {
            overflow.store(true, Ordering::Relaxed);
        }
    }
    Ok(bytes)
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_manifest(bytes: &[u8]) -> Result<BTreeMap<String, ManifestEntry>, SnapshotFailure> {
    let invalid = || {
        SnapshotFailure::new(
            "GIT_READ_FAILED",
            "Git tree manifest has an unsupported path or entry",
            None,
        )
    };
    let mut manifest = BTreeMap::new();
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err(invalid());
    }
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(invalid)?;
        let header = std::str::from_utf8(&record[..tab]).map_err(|_| invalid())?;
        let key = std::str::from_utf8(&record[tab + 1..]).map_err(|_| invalid())?;
        let fields: Vec<_> = header.split(' ').collect();
        if fields.len() != 3
            || !valid_oid(fields[2])
            || tree_path("", key).as_deref() != Some(key)
            || key.is_empty()
            || !matches!(
                (fields[0], fields[1]),
                ("100644" | "100755" | "120000", "blob") | ("160000", "commit")
            )
        {
            return Err(invalid());
        }
        if manifest
            .insert(
                key.to_owned(),
                ManifestEntry {
                    mode: fields[0].to_owned(),
                    object_id: fields[2].to_owned(),
                },
            )
            .is_some()
        {
            return Err(invalid());
        }
        if manifest.len() > MAX_SNAPSHOT_FILES {
            return Err(SnapshotFailure::new(
                "CAPTURE_LIMIT",
                "Repository manifest-entry limit reached",
                None,
            ));
        }
    }
    Ok(manifest)
}

// Keep the existing Workspace decoding rule for non-UTF-8 source files.
fn decode_source(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|error| {
        error
            .into_bytes()
            .iter()
            .map(|byte| *byte as char)
            .collect()
    })
}

#[cfg(test)]
pub(crate) fn compare_repository(
    params: RepositoryComparison,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Value {
    full_repository_result(compare_repository_control(
        params, cancelled, None, [None; 2],
    ))
}

#[cfg(test)]
pub(crate) fn compare_repository_bounded(
    params: RepositoryComparison,
    control: &super::source::RequestControl,
) -> Value {
    full_repository_result(prepare_repository(params, control, [None; 2]))
}

pub(super) struct RepositoryDiff {
    pub inputs: Value,
    pub comparison: PreparedComparison,
    pub sources: [BTreeMap<String, String>; 2],
}

pub(super) fn prepare_repository(
    params: RepositoryComparison,
    control: &super::source::RequestControl,
    expected: [Option<&str>; 2],
) -> Result<RepositoryDiff, Value> {
    compare_repository_control(
        params,
        &|| control.cancelled.load(Ordering::Relaxed),
        Some(control),
        expected,
    )
}

#[cfg(test)]
fn full_repository_result(result: Result<RepositoryDiff, Value>) -> Value {
    let RepositoryDiff {
        inputs,
        comparison,
        sources,
    } = match result {
        Ok(ready) => ready,
        Err(failure) => return failure,
    };
    let (mut data, navigation) = semantic_wire(
        &comparison.diff,
        &comparison.before,
        &comparison.after,
        Coordinates::SnapshotMcp,
    );
    data["state"] = json!("result");
    data["inputs"] = inputs;
    data["navigation"] = navigation;
    data["sources"] = json!({"before":sources[0],"after":sources[1]});
    data
}

fn compare_repository_control(
    params: RepositoryComparison,
    cancelled: &(dyn Fn() -> bool + Sync),
    control: Option<&super::source::RequestControl>,
    expected: [Option<&str>; 2],
) -> Result<RepositoryDiff, Value> {
    let identify = |side: &str, selector: &RepositorySelector| {
        let mut identity = json!({"input_id":side, "root_file":selector.root_file(),
            "repository_path":params.repository_path, "repository_uri":repository_uri_for(Path::new(&params.repository_path)),
            "search_paths":params.search_paths, "resolved_search_paths":params.search_paths.iter().map(|path| Path::new(&params.repository_path).join(path).to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "macro_work_limit":control.map(|control|control.macro_work_limit).unwrap_or_default(),
            "complete":false, "revision":null});
        let requested = if side == "before" {
            &params.analysis_before
        } else {
            &params.analysis_after
        };
        identity["analysis_requested"] = json!(requested.clone().unwrap_or_default());
        match selector {
            RepositorySelector::Git { requested_ref, .. } => {
                identity["kind"] = json!("git");
                identity["source_policy"] = json!("git_tree");
                identity["requested_ref"] = json!(requested_ref);
                identity["commit"] = Value::Null;
            }
            RepositorySelector::Working { .. } => {
                identity["kind"] = json!("working");
                identity["source_policy"] = json!("saved_files");
            }
        }
        identity
    };
    let mut inputs = json!({"schema_version":crate::engine::comparison::compare_snapshots::SNAPSHOT_SCHEMA_VERSION,
        "before":identify("before", &params.before), "after":identify("after", &params.after)});
    compare_repository_inner(params, cancelled, &mut inputs, control, expected).map_err(|mut result| {
        let mut summaries = json!({});
        for side in ["before", "after"] {
            summaries[side] = if result["side"] == side && result["analysis_summary"].is_object() {
                result["analysis_summary"].clone()
            } else if inputs[side]["analysis"].is_object() {
                json!({"analysis":inputs[side]["analysis"],"complete":inputs[side]["complete"],"counts":null,
                    "counts_cause":"Model counts were not computed because the comparison stopped before comparing the models."})
            } else {
                json!({"requested_analysis":inputs[side]["analysis_requested"],"complete":null,"counts":null,
                    "counts_cause":result["message"],"cause":{"code":result["code"],"message":result["message"]}})
            };
            if matches!(result["code"].as_str(), Some("INPUT_CHANGED" | "CANCELLED")) {
                summaries[side]["complete"] = Value::Null;
                summaries[side]["counts"] = Value::Null;
                summaries[side]["counts_cause"] = result["message"].clone();
            }
        }
        result["analysis_summaries"] = summaries;
        if let Some(result) = result.as_object_mut() {
            result.remove("analysis_summary");
        }
        if let Some(side) = result["side"].as_str() {
            inputs[side]["complete"] = json!(false);
        }
        result["inputs"] = inputs;
        result
    })
}

fn compare_repository_inner(
    params: RepositoryComparison,
    cancelled: &(dyn Fn() -> bool + Sync),
    inputs: &mut Value,
    control: Option<&super::source::RequestControl>,
    expected: [Option<&str>; 2],
) -> Result<RepositoryDiff, Value> {
    #[cfg(feature = "mcp-reuse")]
    let acquisition_timing = super::retention::measure(super::retention::Phase::ComparisonInput);
    let repository = match std::fs::canonicalize(&params.repository_path) {
        Ok(path) if path.is_dir() => path,
        _ => {
            return Err(SnapshotFailure::new(
                "REPOSITORY_UNAVAILABLE",
                "repository_path is not an accessible directory on this server host",
                None,
            )
            .response("before"));
        }
    };
    let mut acquisition = Acquisition {
        repository,
        cancelled,
        started: Instant::now(),
        reads: 0,
        bytes: 0,
        limits: control.map(|control| control.limits.clone()).unwrap_or(
            super::source::SourceLimits {
                max_file_bytes: MAX_BLOB_BYTES,
                max_source_bytes: MAX_SNAPSHOT_SOURCE_BYTES,
                max_files: MAX_SOURCE_READS,
                max_roots: 2,
            },
        ),
        cancellation: control.map(|control| Arc::clone(&control.cancelled)),
        macro_work_limit: control
            .map(|control| control.macro_work_limit)
            .unwrap_or_default(),
        checked_keys: BTreeSet::new(),
        blobs: None,
    };
    let resolved_root = match acquisition.git(&["rev-parse", "--show-toplevel"], 32 * 1024) {
        Ok(bytes) => PathBuf::from(String::from_utf8_lossy(&bytes).trim()),
        Err(failure) => return Err(failure.response("before")),
    };
    match std::fs::canonicalize(resolved_root) {
        Ok(path) if path == acquisition.repository => {}
        _ => return Err(SnapshotFailure::new("REPOSITORY_UNAVAILABLE", "repository_path must name the repository root; use root_file for a model in a subfolder", None).response("before")),
    }
    // Pin every revision before acquiring the first root or include body.
    let before_commit = match acquisition.resolve(&params.before) {
        Ok(commit) => commit,
        Err(failure) => return Err(failure.response("before")),
    };
    if let Some(commit) = &before_commit {
        inputs["before"]["commit"] = json!(commit);
    }
    let after_commit = match acquisition.resolve(&params.after) {
        Ok(commit) => commit,
        Err(failure) => return Err(failure.response("after")),
    };
    if let Some(commit) = &after_commit {
        inputs["after"]["commit"] = json!(commit);
    }
    let mut before = match acquisition.capture(
        &params.before,
        before_commit,
        "before",
        &params.search_paths,
        params.analysis_before.as_ref(),
        None,
    ) {
        Ok(value) => value,
        Err(failure) => return Err(failure.response("before")),
    };
    inputs["before"] = before.inputs.clone();
    let mut after = match acquisition.capture(
        &params.after,
        after_commit,
        "after",
        &params.search_paths,
        params.analysis_after.as_ref(),
        Some(&before),
    ) {
        Ok(value) => value,
        Err(failure) => return Err(failure.response("after")),
    };
    // The pinned snapshots own all the text needed for comparison.
    drop(acquisition.blobs.take());
    inputs["after"] = after.inputs.clone();
    acquisition
        .check()
        .map_err(|failure| failure.response("after"))?;
    for (side, expected) in ["before", "after"].into_iter().zip(expected) {
        if expected.is_some_and(|expected| inputs[side]["revision"].as_str() != Some(expected)) {
            return Err(SnapshotFailure::new(
                "INPUT_CHANGED",
                "Comparison inputs no longer match their expected revisions.",
                None,
            )
            .response(side));
        }
    }
    #[cfg(feature = "mcp-reuse")]
    drop(acquisition_timing);
    #[cfg(feature = "mcp-reuse")]
    let _comparison_timing = super::retention::measure(super::retention::Phase::Comparison);
    let comparison = prepare_captured_comparison(&mut before, &mut after);
    acquisition
        .check()
        .map_err(|failure| failure.response("after"))?;
    Ok(RepositoryDiff {
        comparison: comparison?,
        inputs: json!({"schema_version":crate::engine::comparison::compare_snapshots::SNAPSHOT_SCHEMA_VERSION,
            "before":before.inputs,"after":after.inputs}),
        sources: [before.sources, after.sources],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_REPO: AtomicU64 = AtomicU64::new(0);

    struct TestRepository(PathBuf);

    impl TestRepository {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "dygnosis mcp history {} {}",
                std::process::id(),
                NEXT_REPO.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).expect("unique temporary repository");
            // Absolute historical paths must use the repository's real spelling.
            let repo = Self(crate::engine::workspace::include_resolver::make_absolute(
                &path,
            ));
            repo.git(&["init", "--quiet"]);
            repo.git(&["config", "user.name", "Dygnosis test"]);
            repo.git(&["config", "user.email", "test@example.invalid"]);
            repo.git(&["config", "core.autocrlf", "false"]);
            repo
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .output()
                .expect("Git installed for repository test");
            assert!(
                output.status.success(),
                "{:?}: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        fn write(&self, key: &str, text: &str) {
            let path = self.0.join(key);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn commit(&self) -> String {
            self.git(&["add", "."]);
            self.git(&["commit", "--quiet", "-m", "model"]);
            self.git(&["rev-parse", "HEAD"])
        }

        fn compare(
            &self,
            before: RepositorySelector,
            after: RepositorySelector,
            search_paths: &[&str],
        ) -> Value {
            compare_repository(
                RepositoryComparison {
                    repository_path: self.0.to_string_lossy().into_owned(),
                    before,
                    after,
                    analysis_before: None,
                    analysis_after: None,
                    search_paths: search_paths.iter().map(|path| (*path).to_owned()).collect(),
                },
                &|| false,
            )
        }
    }

    impl Drop for TestRepository {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(root: &str, reference: &str) -> RepositorySelector {
        RepositorySelector::Git {
            root_file: root.into(),
            requested_ref: reference.into(),
        }
    }

    fn working(root: &str) -> RepositorySelector {
        RepositorySelector::Working {
            root_file: root.into(),
        }
    }

    const ROOT: &str = "var y;\nmodel;\n@#include \"equations.inc\"\nend;\n";

    #[test]
    fn incomplete_repository_pair_retains_both_analysis_summaries_without_counts() {
        // Guards losing the ready historical side when the configured Working
        // side reaches a missing include. No comparison row pass ran.
        let repo = TestRepository::new();
        repo.write("main.mod", "var y;model;y=0;end;\n");
        let commit = repo.commit();
        repo.write(
            "main.mod",
            "var y;model;\n@#if ON\n@#include \"missing.inc\"\n@#endif\nend;\n",
        );
        let result = compare_repository(
            RepositoryComparison {
                repository_path: repo.0.to_string_lossy().into_owned(),
                before: git("main.mod", &commit),
                after: working("main.mod"),
                search_paths: vec![],
                analysis_before: None,
                analysis_after: Some(
                    crate::engine::analysis_configuration::AnalysisConfiguration {
                        name: Some("Policy B".into()),
                        defines: vec![crate::engine::analysis_configuration::InitialDefinition {
                            name: "ON".into(),
                            expression: "true".into(),
                        }],
                        ..Default::default()
                    },
                ),
            },
            &|| false,
        );
        assert_eq!(result["state"], "failure", "{result}");
        assert_eq!(result["code"], "INCOMPLETE_INPUT");
        assert_eq!(result["analysis_summaries"]["before"]["complete"], true);
        assert_eq!(result["analysis_summaries"]["after"]["complete"], false);
        assert_eq!(
            result["analysis_summaries"]["after"]["analysis"]["configuration"]["name"],
            "Policy B"
        );
        for side in ["before", "after"] {
            assert!(result["analysis_summaries"][side]["counts"].is_null());
            assert!(
                !result["analysis_summaries"][side]["counts_cause"]
                    .as_str()
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(
            result.get("changed_equations").is_none()
                && result.get("navigation").is_none()
                && result.get("sources").is_none()
        );
    }

    // Two sides must count their exact failed search candidates as well as
    // loaded bodies. The same tree path belongs to each side's own namespace.
    #[test]
    fn historical_comparison_limits_combined_lookup_candidates() {
        let repo = TestRepository::new();
        repo.write("models/main.mod", ROOT);
        repo.write("common/equations.inc", "y=1;\n");
        let commit = repo.commit();
        let params = || RepositoryComparison {
            repository_path: repo.0.to_string_lossy().into_owned(),
            before: git("models/main.mod", &commit),
            after: git("models/main.mod", &commit),
            search_paths: vec!["missing".into(), "common".into()],
            analysis_before: None,
            analysis_after: None,
        };
        let first =
            compare_repository_bounded(params(), &super::super::source::RequestControl::default());
        assert_eq!(first["state"], "result", "{first}");
        let guards = first["inputs"]["before"]["guards"].as_array().unwrap();
        assert!(
            guards.iter().any(|guard| {
                guard["file"] == "models/equations.inc" && guard["exists"] == false
            })
        );
        assert!(
            guards.iter().any(|guard| {
                guard["file"] == "missing/equations.inc" && guard["exists"] == false
            })
        );
        let mut control = super::super::source::RequestControl::default();
        // Four source bodies still fit; the two guarded candidate sets do not.
        control.limits.max_files = guards.len().max(4);
        assert!(guards.len() * 2 > control.limits.max_files);
        let limited = compare_repository_bounded(params(), &control);
        assert_eq!(limited["state"], "failure", "{limited}");
        assert_eq!(limited["code"], "SOURCE_LIMIT");
        assert_eq!(limited["side"], "after");
        assert!(limited.get("changed_equations").is_none());
        assert!(limited.get("semantic").is_none());
    }

    // Historical capture refuses incomplete expansion before a snapshot exists,
    // so the refusal itself must carry the real macro-budget receipt.
    #[test]
    fn historical_macro_work_stop_retains_side_coverage_receipt() {
        let repo = TestRepository::new();
        repo.write(
            "main.mod",
            "var y;\nmodel;\n@#for i in 1:1000\n@#for j in 1:1000\ny=0;\n@#endfor\n@#endfor\nend;\n",
        );
        let commit = repo.commit();
        repo.write("main.mod", "var y;model;y=2;end;");
        let result = repo.compare(git("main.mod", &commit), working("main.mod"), &[]);
        assert_eq!(result["state"], "failure", "{result}");
        assert_eq!(result["code"], "INCOMPLETE_INPUT");
        let receipt = result["coverage"]["before"]["work_limits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|limit| limit["limit"] == "iteration work")
            .unwrap();
        assert_eq!(receipt["code"], "MACRO_LIMIT");
        assert_eq!(
            receipt["ceiling"],
            crate::engine::macro_work::MacroWorkLimit::DEFAULT
        );
        assert_eq!(receipt["root"], "main.mod");
        assert!(result.get("semantic").is_none());
    }

    #[test]
    fn history_reads_each_commits_executed_include_and_mcp_source_identity() {
        let repo = TestRepository::new();
        repo.write("main.mod", ROOT);
        repo.write("equations.inc", "[name='eq'] y = 1;\n");
        let first = repo.commit();
        repo.write("equations.inc", "[name='eq'] y = 2;\n");
        let second = repo.commit();
        repo.write("equations.inc", "[name='eq'] y = 9;\n");
        let result = repo.compare(git("main.mod", &first), git("main.mod", &second), &[]);
        assert_eq!(result["state"], "result", "{result}");
        assert_eq!(
            result["semantic"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["family"] == "equations" && row["change"] == "changed")
                .count(),
            1,
            "{result}"
        );
        assert_eq!(result["inputs"]["before"]["commit"], first);
        assert_eq!(result["inputs"]["after"]["commit"], second);
        assert_eq!(result["inputs"]["after"]["source_policy"], "git_tree");
        assert_eq!(result["inputs"]["after"]["search_paths"], json!([]));
        assert_eq!(result["navigation"]["schema_version"], 2, "{result}");
        let result_text = result.to_string();
        assert!(result_text.contains("equations.inc"), "{result}");
        assert!(!result_text.contains("y = 9"), "{result}");
        let saved = repo.compare(git("main.mod", "HEAD"), working("main.mod"), &[]);
        assert_eq!(saved["state"], "result", "{saved}");
        assert_eq!(saved["inputs"]["after"]["source_policy"], "saved_files");
        assert!(saved.to_string().contains("y = 9"), "{saved}");
    }

    #[test]
    fn repository_comparison_reads_only_pinned_bodies_through_one_local_process() {
        // An active include used to start a separate process for each file
        // and each side. A single reader must keep exact binary boundaries
        // between distinct files and commits, even across capture rounds.
        let repo = TestRepository::new();
        for (count, nested, sep) in [(1, false, "\n"), (6, false, "\r\n"), (9, true, "\n")] {
            let includes = (0..if nested { 1 } else { count })
                .map(|i| format!("@#include \"part{i}.inc\"{sep}"))
                .collect::<String>();
            repo.write(
                "main.mod",
                &format!("var y;{sep}model;{sep}{includes}end;{sep}"),
            );
            for i in 0..count - 1 {
                let next = if nested {
                    format!("@#include \"part{}.inc\"{sep}", i + 1)
                } else {
                    String::new()
                };
                repo.write(&format!("part{i}.inc"), &format!("// 😀 {i}{sep}{next}"));
            }
            let last = format!("part{}.inc", count - 1);
            repo.write(&last, "[name='law'] y=1;");
            let first = repo.commit();
            repo.write(&last, "[name='law'] y=2;\r\n");
            let second = repo.commit();
            repo.write(&last, "bad overlay");
            BLOB_READERS.set(0);
            let result = repo.compare(git("main.mod", &first), git("main.mod", &second), &[]);
            assert_eq!(result["state"], "result", "{result}");
            let changes = result["semantic"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["family"] == "equations" && row["change"] == "changed")
                .count();
            assert_eq!(changes, 1, "{count} {nested}: {result}");
            let serialized = result.to_string();
            assert!(serialized.contains(&last) && !serialized.contains("bad overlay"));
            assert_eq!(BLOB_READERS.get(), 1, "{count} files, nested={nested}");
        }
    }

    #[test]
    fn historical_missing_include_never_uses_saved_or_untracked_files() {
        let repo = TestRepository::new();
        repo.write("main.mod", ROOT);
        let missing = repo.commit();
        repo.write("equations.inc", "[name='eq'] y = 9;\n");
        let result = repo.compare(git("main.mod", &missing), working("main.mod"), &[]);
        assert_eq!(result["state"], "failure", "{result}");
        assert_eq!(result["side"], "before");
        assert_eq!(result["code"], "INCOMPLETE_INPUT");
        assert!(result.get("changed_equations").is_none());
        let saved = repo.compare(working("main.mod"), working("main.mod"), &[]);
        assert_eq!(saved["state"], "result", "{saved}");
    }

    #[test]
    fn renamed_roots_refs_and_configured_search_paths_use_selected_trees() {
        let repo = TestRepository::new();
        repo.write("old.mod", ROOT);
        repo.write("common/equations.inc", "[name='eq'] y = 1;\n");
        let first = repo.commit();
        repo.git(&["tag", "baseline"]);
        repo.git(&["mv", "old.mod", "new.dyn"]);
        repo.write("common/equations.inc", "[name='eq'] y = 2;\n");
        let second = repo.commit();
        let result = repo.compare(
            git("old.mod", "baseline"),
            git("new.dyn", "HEAD"),
            &["common"],
        );
        assert_eq!(result["state"], "result", "{result}");
        assert_eq!(result["inputs"]["before"]["commit"], first);
        assert_eq!(result["inputs"]["after"]["commit"], second);
        assert_eq!(result["inputs"]["before"]["requested_ref"], "baseline");
        assert_eq!(
            result["inputs"]["before"]["search_paths"],
            json!(["common"])
        );
        let missing = repo.compare(
            git("new.dyn", "baseline"),
            git("new.dyn", "HEAD"),
            &["common"],
        );
        assert_eq!(missing["code"], "ROOT_NOT_FOUND");
        assert_eq!(missing["side"], "before");
        let mut acquisition = Acquisition {
            repository: std::fs::canonicalize(&repo.0).unwrap(),
            cancelled: &|| false,
            started: Instant::now(),
            reads: 0,
            bytes: 0,
            limits: super::super::source::SourceLimits::default(),
            cancellation: None,
            macro_work_limit: Default::default(),
            checked_keys: BTreeSet::new(),
            blobs: None,
        };
        let selector = git("old.mod", "baseline");
        let pinned = acquisition.resolve(&selector).unwrap();
        repo.git(&["tag", "--force", "baseline", "HEAD"]);
        let captured = acquisition
            .capture(&selector, pinned, "before", &["common".into()], None, None)
            .unwrap_or_else(|failure| panic!("{}", failure.message));
        assert_eq!(
            captured.inputs["commit"], first,
            "Moving a ref cannot replace its pinned commit"
        );
    }

    #[test]
    fn unavailable_roots_and_oversized_sources_do_not_publish_rows() {
        let repo = TestRepository::new();
        repo.write("main.mod", "var y; model; [name='eq'] y=1; end;\n");
        let commit = repo.commit();
        let blob = repo.git(&["rev-parse", "HEAD:main.mod"]);
        std::fs::remove_file(
            repo.0
                .join(".git/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .unwrap();
        let missing = repo.compare(git("main.mod", &commit), working("main.mod"), &[]);
        assert_eq!(missing["code"], "GIT_OBJECT_UNAVAILABLE", "{missing}");
        assert_eq!(missing["inputs"]["before"]["commit"], commit);
        assert_eq!(missing["inputs"]["before"]["complete"], false);
        assert!(missing.get("changed_equations").is_none());
        std::fs::create_dir(repo.0.join("directory.mod")).unwrap();
        for (root, cause) in [
            ("absent.mod", "absent"),
            ("directory.mod", "must be a regular file"),
            ("main.mod/nested.mod", "absent"),
        ] {
            let missing = repo.compare(working("main.mod"), working(root), &[]);
            assert_eq!(missing["code"], "ROOT_NOT_FOUND", "{missing}");
            assert_eq!(missing["side"], "after");
            assert!(
                missing["message"].as_str().unwrap().contains(cause),
                "{missing}"
            );
            assert!(missing.get("changed_equations").is_none());
        }
        // A filesystem error must retain its cause instead of looking like an absent root.
        let long_name = format!("{}.mod", "x".repeat(1024));
        let error = std::fs::metadata(repo.0.join(&long_name)).unwrap_err();
        let unreadable = repo.compare(working("main.mod"), working(&long_name), &[]);
        assert_eq!(unreadable["code"], "SOURCE_READ_FAILED", "{unreadable}");
        assert_eq!(unreadable["side"], "after");
        assert_eq!(unreadable["file_key"], long_name);
        assert_eq!(
            unreadable["message"],
            format!("Cannot inspect saved model root: {error}")
        );
        repo.write("main.mod", &"x".repeat(MAX_BLOB_BYTES + 1));
        let oversized = repo.compare(working("main.mod"), working("main.mod"), &[]);
        assert_eq!(oversized["code"], "CAPTURE_LIMIT", "{oversized}");
        assert!(oversized.get("changed_equations").is_none());
    }

    #[test]
    fn acquisition_reads_active_blobs_only_and_saved_changes_reject_publish() {
        let repo = TestRepository::new();
        repo.write(
            "main.mod",
            "var y;\nmodel;\n@#if 0\n@#include \"inactive.inc\"\n@#endif\n[name='eq'] y=1;\nend;\n",
        );
        repo.write("inactive.inc", &"x".repeat(MAX_BLOB_BYTES + 1));
        let commit = repo.commit();
        let mut acquisition = Acquisition {
            repository: std::fs::canonicalize(&repo.0).unwrap(),
            cancelled: &|| false,
            started: Instant::now(),
            reads: 0,
            bytes: 0,
            limits: super::super::source::SourceLimits::default(),
            cancellation: None,
            macro_work_limit: Default::default(),
            checked_keys: BTreeSet::new(),
            blobs: None,
        };
        let before = acquisition
            .capture(
                &git("main.mod", &commit),
                Some(commit),
                "before",
                &[],
                None,
                None,
            )
            .unwrap_or_else(|f| panic!("{}", f.message));
        assert_eq!(
            acquisition.reads, 1,
            "Inactive include bodies must not be read"
        );
        let after = acquisition
            .capture(&working("main.mod"), None, "after", &[], None, None)
            .unwrap_or_else(|f| panic!("{}", f.message));
        repo.write("main.mod", "var y;\nmodel;\n[name='eq'] y=2;\nend;\n");
        let result = compare_captured_snapshots(before, after, SnapshotCoordinates::Mcp);
        assert_eq!(result["code"], "INPUT_CHANGED", "{result}");
        assert_eq!(result["side"], "after");
        assert!(result.get("diff").is_none());
    }

    #[test]
    fn absolute_in_repository_folders_and_written_includes_use_historical_sources() {
        let repo = TestRepository::new();
        let folder = repo.0.join("common").to_string_lossy().replace('\\', "/");
        repo.write("main.mod", ROOT);
        repo.write("common/equations.inc", "[name='eq'] y=1;\n");
        let first = repo.commit();
        repo.write("common/equations.inc", "[name='eq'] y=9;\n");
        let result = repo.compare(git("main.mod", &first), working("main.mod"), &[&folder]);
        assert_eq!(result["state"], "result", "{result}");
        assert_eq!(
            result["semantic"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["family"] == "equations" && row["change"] == "changed")
                .count(),
            1
        );
        repo.write(
            "absolute.mod",
            &format!("var y;\nmodel;\n@#include \"{folder}/equations.inc\"\nend;\n"),
        );
        let absolute = repo.commit();
        let written = repo.compare(
            git("absolute.mod", &absolute),
            git("absolute.mod", &absolute),
            &[],
        );
        assert_eq!(written["state"], "result", "{written}");
        let outside = repo
            .0
            .parent()
            .unwrap()
            .join("outside.inc")
            .to_string_lossy()
            .replace('\\', "/");
        repo.write(
            "external.mod",
            &format!("var y;\nmodel;\n@#include \"{outside}\"\nend;\n"),
        );
        let external = repo.commit();
        let failure = repo.compare(git("external.mod", &external), working("main.mod"), &[]);
        assert_eq!(failure["code"], "UNSUPPORTED_SOURCE", "{failure}");
        assert_eq!(failure["side"], "before");
        assert!(failure.get("changed_equations").is_none());
    }

    #[test]
    fn sibling_search_folders_work_for_saved_inputs_and_fail_only_when_history_reaches_them() {
        let container = TestRepository::new();
        let repo = TestRepository(container.0.join("workspace"));
        std::fs::create_dir(&repo.0).unwrap();
        repo.git(&["init", "--quiet"]);
        repo.git(&["config", "user.name", "Dygnosis test"]);
        repo.git(&["config", "user.email", "test@example.invalid"]);
        container.write("common/equations.inc", "[name='eq'] y=1;\n");
        repo.write("main.mod", ROOT);
        repo.write(
            "other.mod",
            "var y;\nmodel;\n@#include \"other.inc\"\nend;\n",
        );
        repo.write("other.inc", "[name='eq'] y=2;\n");
        repo.write("inactive.mod", "var y;\nmodel;\n@#if 0\n@#include \"equations.inc\"\n@#endif\n[name='eq'] y=1;\nend;\n");
        repo.commit();
        let saved = repo.compare(working("main.mod"), working("other.mod"), &["../common"]);
        assert_eq!(saved["state"], "result", "{saved}");
        assert_eq!(
            saved["semantic"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["family"] == "equations" && row["change"] == "changed")
                .count(),
            1
        );
        assert_eq!(
            saved["inputs"]["before"]["search_paths"],
            json!(["../common"])
        );
        let failure = repo.compare(
            git("main.mod", "HEAD"),
            working("other.mod"),
            &["../common"],
        );
        assert_eq!(failure["code"], "UNSUPPORTED_SOURCE", "{failure}");
        assert_eq!(failure["side"], "before");
        assert!(failure.get("changed_equations").is_none());
        let local = repo.compare(
            git("other.mod", "HEAD"),
            working("other.mod"),
            &["../common"],
        );
        assert_eq!(
            local["state"], "result",
            "An unused external search folder must not reject history: {local}"
        );
        let inactive = repo.compare(
            git("inactive.mod", "HEAD"),
            git("inactive.mod", "HEAD"),
            &["../common"],
        );
        assert_eq!(
            inactive["state"], "result",
            "An inactive include must not consult external folders: {inactive}"
        );
    }

    #[test]
    fn both_refs_resolve_before_sources_and_capture_honors_cancellation() {
        let repo = TestRepository::new();
        repo.write("main.mod", "var y; model; y=1; end;\n");
        repo.commit();
        let invalid_after = repo.compare(
            git("absent.mod", "HEAD"),
            git("main.mod", "not-a-local-ref"),
            &[],
        );
        assert_eq!(
            invalid_after["side"], "after",
            "Ref failure must precede body acquisition: {invalid_after}"
        );
        assert_eq!(invalid_after["code"], "GIT_OBJECT_UNAVAILABLE");
        let result = compare_repository(
            RepositoryComparison {
                repository_path: repo.0.to_string_lossy().into_owned(),
                before: git("main.mod", "HEAD"),
                after: working("main.mod"),
                search_paths: Vec::new(),
                analysis_before: None,
                analysis_after: None,
            },
            &|| true,
        );
        assert_eq!(result["code"], "CANCELLED");
        assert!(result.get("changed_equations").is_none());
    }

    #[test]
    fn interrupted_blob_reads_cannot_supply_a_later_file_or_outlive_the_request() {
        use std::sync::atomic::AtomicUsize;
        let repo = TestRepository::new();
        let bytes = (0..=255).cycle().take(96 * 1024).collect::<Vec<u8>>();
        std::fs::write(repo.0.join("data.inc"), &bytes).unwrap();
        repo.write("next.inc", "var next;");
        repo.commit();
        let id = repo.git(&["rev-parse", "HEAD:data.inc"]);
        let next = repo.git(&["rev-parse", "HEAD:next.inc"]);
        let polls = AtomicUsize::new(0);
        let cancelled = || polls.fetch_add(1, Ordering::Relaxed) == 1;
        let mut acquisition = Acquisition {
            repository: std::fs::canonicalize(&repo.0).unwrap(),
            cancelled: &|| false,
            started: Instant::now(),
            reads: 0,
            bytes: 0,
            limits: super::super::source::SourceLimits::default(),
            cancellation: None,
            macro_work_limit: Default::default(),
            checked_keys: BTreeSet::new(),
            blobs: None,
        };
        for _ in 0..3 {
            assert_eq!(acquisition.blob(&next).unwrap(), b"var next;");
            polls.store(0, Ordering::Relaxed);
            acquisition.cancelled = &cancelled;
            assert_eq!(acquisition.blob(&id).unwrap_err().code, "CANCELLED");
            assert!(acquisition.blobs.is_none());
            acquisition.cancelled = &|| false;
            assert_eq!(acquisition.blob(&next).unwrap(), b"var next;");
            assert_eq!(acquisition.blob(&id).unwrap(), bytes);
        }
    }

    #[test]
    fn historical_symlink_and_gitlink_dependencies_are_explicit_failures() {
        let repo = TestRepository::new();
        repo.write("main.mod", ROOT);
        let oid = repo.git(&["hash-object", "-w", "--stdin"]);
        repo.git(&["add", "main.mod"]);
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{oid},equations.inc"),
        ]);
        repo.git(&["commit", "--quiet", "-m", "symlink"]);
        let result = repo.compare(git("main.mod", "HEAD"), git("main.mod", "HEAD"), &[]);
        assert_eq!(result["code"], "UNSUPPORTED_SOURCE", "{result}");
        assert_eq!(result["side"], "before");
        let commit = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&[
            "update-index",
            "--cacheinfo",
            &format!("160000,{commit},equations.inc"),
        ]);
        repo.git(&["commit", "--quiet", "-m", "gitlink"]);
        let result = repo.compare(git("main.mod", "HEAD"), git("main.mod", "HEAD"), &[]);
        assert_eq!(result["code"], "UNSUPPORTED_SOURCE", "{result}");
    }

    #[test]
    fn nul_manifest_keeps_tabs_spaces_and_case_and_refuses_invalid_entries() {
        let oid = "a".repeat(40);
        let bytes = format!("100644 blob {oid}\tFolder/a\tb c.inc\0");
        let manifest = parse_manifest(bytes.as_bytes()).unwrap();
        assert!(manifest.contains_key("Folder/a\tb c.inc"));
        assert!(!manifest.contains_key("folder/a\tb c.inc"));
        for invalid in [
            format!("100644 blob {oid}\t../outside.mod\0"),
            "100644 blob short\tmain.mod\0".to_owned(),
            format!("100644 blob {oid}\tmain.mod"),
        ] {
            assert!(parse_manifest(invalid.as_bytes()).is_err());
        }
    }
}
