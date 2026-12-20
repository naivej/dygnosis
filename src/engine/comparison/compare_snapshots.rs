//! Isolated comparison inputs shared by LSP and MCP. Source adapters acquire
//! bytes; this module and Workspace decide which includes execute.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::analysis_configuration::{
    AnalysisConfiguration, AnalysisMetadata, ConfigurationError,
};
use crate::engine::comparison::compare_navigation::{
    ComparisonInput, Coordinates, PreparedComparison, populate_source_comparison, semantic_wire,
};
use crate::engine::comparison::semantic_diff::{
    CaptureBoundary, SourceFilePair, SourceIdentityProof,
};
use crate::engine::comparison::{CompareSource, ComparisonModel, compare_captured_models};
use crate::engine::language::model::Model;
use crate::engine::workspace::Workspace;

pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;
pub const SNAPSHOT_NAVIGATION_SCHEMA_VERSION: u32 = 2;
pub const MAX_SNAPSHOT_FILES: usize = 100_000;
pub const MAX_SNAPSHOT_SOURCE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, Hash)]
#[serde(deny_unknown_fields)]
pub struct ManifestEntry {
    pub mode: String,
    pub object_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Hash)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceFact {
    Text { text: String },
    Failure { code: String, message: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitSnapshotInput {
    pub input_id: String,
    pub root_file: String,
    pub repository_uri: String,
    pub commit: String,
    #[serde(default)]
    pub requested_ref: Option<String>,
    #[serde(default)]
    pub analysis: Option<AnalysisConfiguration>,
    #[serde(default)]
    pub search_paths: Vec<String>,
    pub manifest: BTreeMap<String, ManifestEntry>,
    #[serde(default)]
    pub sources: BTreeMap<String, SourceFact>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SnapshotInput {
    Git(GitSnapshotInput),
    Working {
        input_id: String,
        root_uri: String,
        expected_revision: String,
        #[serde(default)]
        search_paths: Option<Vec<String>>,
        #[serde(default)]
        analysis: Option<AnalysisConfiguration>,
    },
}

impl SnapshotInput {
    pub fn analysis(&self) -> Option<&AnalysisConfiguration> {
        match self {
            Self::Git(input) => input.analysis.as_ref(),
            Self::Working { analysis, .. } => analysis.as_ref(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotCompareRequest {
    pub schema_version: u32,
    pub before: SnapshotInput,
    pub after: SnapshotInput,
}

#[derive(Clone, Debug, Serialize)]
pub struct SnapshotFailure {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    analysis_summary: Option<Box<Value>>,
    #[serde(skip)]
    work_limits: Vec<Value>,
}

impl SnapshotFailure {
    pub fn new(code: &str, message: impl Into<String>, file_key: Option<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            file_key,
            analysis_summary: None,
            work_limits: Vec::new(),
        }
    }

    fn with_analysis(mut self, analysis: &AnalysisMetadata) -> Self {
        self.analysis_summary = Some(Box::new(
            json!({"analysis":analysis,"complete":analysis.model_complete,"counts":null,
            "counts_cause":self.message,"cause":{"code":self.code,"message":self.message}}),
        ));
        self
    }

    pub fn response(&self, side: &str) -> Value {
        let mut value = serde_json::to_value(self).expect("snapshot failure");
        value["state"] = json!("failure");
        value["side"] = json!(side);
        if !self.work_limits.is_empty() {
            value["coverage"] = json!({side:{"complete":false,"work_limits":self.work_limits}});
        }
        value
    }
}

/// One immutable tree for a sequence of source requests. Its validation
/// applies only to these entries. Roots, configuration, and acquired bodies
/// are checked separately on every round.
pub(crate) struct GitTree {
    entries: Arc<BTreeMap<String, ManifestEntry>>,
    validation: std::sync::OnceLock<Option<usize>>,
}

impl GitTree {
    pub(crate) fn take(input: &mut GitSnapshotInput) -> Self {
        Self {
            entries: Arc::new(std::mem::take(&mut input.manifest)),
            validation: Default::default(),
        }
    }

    pub(crate) fn entry(&self, key: &str) -> Option<&ManifestEntry> {
        self.entries.get(key)
    }

    pub(crate) fn retained_bytes(&self) -> Option<usize> {
        self.validation.get().copied().flatten()
    }
}

fn validate_manifest(entries: &BTreeMap<String, ManifestEntry>) -> Option<usize> {
    // Include space for partially occupied B-tree nodes and all string
    // allocations. Bound the idle LSP slot even for unusually long keys.
    let mut bytes = 4096usize;
    for (key, entry) in entries {
        if key.is_empty()
            || tree_path("", key).as_deref() != Some(key)
            || !matches!(
                entry.mode.as_str(),
                "100644" | "100755" | "120000" | "160000"
            )
            || !matches!(entry.object_id.len(), 40 | 64)
            || !entry.object_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        bytes = bytes
            .saturating_add(256)
            .saturating_add(key.capacity())
            .saturating_add(entry.mode.capacity())
            .saturating_add(entry.object_id.capacity());
    }
    Some(bytes)
}

/// Historical lookup facts are separate from loaded texts. A regular manifest
/// entry wins candidate selection even when its body has not been acquired.
#[derive(Default)]
pub(crate) struct SnapshotLookup {
    pub repository_path: String,
    pub manifest: Arc<BTreeMap<String, ManifestEntry>>,
    pub failures: BTreeMap<String, SnapshotFailure>,
    pub requested: BTreeSet<String>,
    pub checked: BTreeSet<String>,
    pub checked_directories: BTreeSet<String>,
    pub failure: Option<SnapshotFailure>,
}

impl SnapshotLookup {
    pub fn path(&self, base: &str, name: &str) -> Option<String> {
        let absolute = |path: &str| path.starts_with('/') || path.as_bytes().get(1) == Some(&b':');
        let relative = |path: &str| {
            let prefix = format!("{}/", self.repository_path.trim_end_matches('/'));
            let matches = path.get(..prefix.len()).is_some_and(|value| {
                if cfg!(windows) || self.repository_path.as_bytes().get(1) == Some(&b':') {
                    value.eq_ignore_ascii_case(&prefix)
                } else {
                    value == prefix
                }
            });
            if path == self.repository_path {
                Some(String::new())
            } else if matches {
                Some(path[prefix.len()..].to_owned())
            } else {
                None
            }
        };
        let name = name.replace('\\', "/");
        let base = base.replace('\\', "/");
        if absolute(&name) {
            return tree_path("", &relative(&name)?);
        }
        let base = if absolute(&base) {
            relative(&base)?
        } else {
            base
        };
        tree_path(&base, &name)
    }

    pub fn contains(&mut self, key: &str) -> bool {
        self.checked.insert(key.to_owned());
        if let Some(entry) = self.manifest.get(key) {
            if !matches!(entry.mode.as_str(), "100644" | "100755") {
                self.refuse(
                    key,
                    if entry.mode == "120000" {
                        "Historical symlink sources are unsupported"
                    } else {
                        "Historical gitlink sources are unsupported"
                    },
                );
            }
            return true;
        }
        if key.match_indices('/').any(|(end, _)| {
            self.manifest
                .get(&key[..end])
                .is_some_and(|entry| matches!(entry.mode.as_str(), "120000" | "160000"))
        }) {
            self.refuse(key, "Historical include crosses a symlink or gitlink");
            return true;
        }
        false
    }

    pub fn refuse(&mut self, key: &str, message: &str) {
        if self.failure.is_none() {
            self.failure = Some(SnapshotFailure::new(
                "UNSUPPORTED_SOURCE",
                message,
                Some(key.to_owned()),
            ));
        }
    }

    pub fn request(&mut self, key: &str) {
        if self.failure.is_some() {
            return;
        }
        // Workspace already returned any acquired text at this exact key.
        if let Some(failure) = self.failures.remove(key) {
            self.failure = Some(failure);
        } else {
            self.requested.insert(key.to_owned());
        }
    }

    pub fn directory_exists(&mut self, directory: &str) -> bool {
        self.checked_directories.insert(directory.to_owned());
        self.has_directory(directory)
    }

    fn has_directory(&self, directory: &str) -> bool {
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        // The tree is in Git spelling order. Only the first entry at or
        // beyond the prefix can establish that this directory has a child.
        use std::ops::Bound::{Included, Unbounded};
        self.manifest
            .range::<str, _>((Included(prefix.as_str()), Unbounded))
            .next()
            .is_some_and(|(key, _)| key.starts_with(&prefix))
    }
}

/// Resolve tree paths without consulting the host filesystem or changing case.
/// `None` means an absolute path or traversal outside the selected repository.
pub fn tree_path(base: &str, name: &str) -> Option<String> {
    let base = base.replace('\\', "/");
    let name = name.replace('\\', "/");
    if base.starts_with('/')
        || base.contains(':')
        || base.contains('\0')
        || name.starts_with('/')
        || name.contains(':')
        || name.contains('\0')
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in base.split('/').chain(name.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            value => parts.push(value),
        }
    }
    Some(parts.join("/"))
}

pub(crate) fn tree_parent(key: &str) -> &str {
    key.rsplit_once('/').map(|(parent, _)| parent).unwrap_or("")
}

pub enum SnapshotCapture {
    Ready(Box<CapturedSnapshot>),
    NeedsSources(Vec<String>),
    Failure(SnapshotFailure),
}

impl SnapshotCapture {
    /// Read-only explanation survives a refused pair. Counts remain unavailable
    /// until the comparison's existing equation-row pass has produced them.
    pub fn analysis_summary(&self, requested: Option<&AnalysisConfiguration>) -> Value {
        match self {
            Self::Ready(input) => json!({"analysis":input.analysis.as_ref(),"complete":input.analysis.model_complete,
                "counts":input.inputs.get("counts"),"counts_cause":if input.inputs.get("counts").is_none() {Some("Model counts were not computed because the comparison stopped before comparing the models.")}else{None}}),
            Self::Failure(failure) => failure.analysis_summary.as_deref().cloned().unwrap_or_else(|| json!({"requested_analysis":requested,"complete":null,"counts":null,
                "counts_cause":failure.message,"cause":{"code":failure.code,"message":failure.message}})),
            Self::NeedsSources(_) => json!({"requested_analysis":requested,"complete":null,"counts":null,
                "counts_cause":"Source acquisition has not finished for this side."}),
        }
    }
}

/// This input owns its workspace. Historical text never enters the editor's
/// diagnostics, owners, scans, or ordinary analysis caches.
pub struct CapturedSnapshot {
    workspace: Workspace,
    root: String,
    model: Arc<Model>,
    pub analysis: Arc<AnalysisMetadata>,
    input_id: String,
    revision: String,
    pub inputs: Value,
    pub sources: BTreeMap<String, String>,
    historical: bool,
    guards: Vec<crate::engine::workspace::InputGuard>,
}

impl CapturedSnapshot {
    /// Reuse only source bodies permitted by the next side's own source policy.
    pub fn reuse_sources_for(&self, workspace: &mut Workspace) {
        if !self.historical {
            workspace.reuse_comparison_sources(&self.workspace, &self.root);
        }
    }

    /// Validate all current-source guards, including files reached only by this
    /// captured configuration, against live editor overlays when supplied.
    pub fn is_current_with(&self, live: &Workspace) -> bool {
        self.historical
            || self.workspace.comparison_inputs_match(&self.root, live)
                && self.large_content_guards_current(live)
    }

    fn large_content_guards_current(&self, workspace: &Workspace) -> bool {
        self.guards
            .iter()
            .filter(|guard| guard.exists && !guard.directory && guard.byte_sha256.is_none())
            .all(|guard| workspace.source_guards_are_current(std::slice::from_ref(guard)))
    }
    /// A transport can bind its content-based input identity before navigation
    /// is produced. Existing editor captures retain their native revision.
    pub(crate) fn rebind_revision(&mut self, revision: String) {
        self.inputs["revision"] = json!(revision);
        Arc::make_mut(&mut self.analysis).revision = revision.clone();
        self.inputs["analysis"] = json!(self.analysis.as_ref());
        self.revision = revision;
    }

    pub(crate) fn input_guards(&self) -> Vec<crate::engine::workspace::InputGuard> {
        if !self.guards.is_empty() {
            return self.guards.clone();
        }
        if let Some(lookup) = &self.workspace.snapshot_lookup {
            use sha2::{Digest, Sha256};
            let keys: BTreeSet<_> = lookup
                .checked
                .iter()
                .chain(lookup.checked_directories.iter())
                .chain(self.sources.keys())
                .chain(
                    self.analysis
                        .configuration
                        .overrides
                        .iter()
                        .filter_map(|operation| operation.target().file.as_ref()),
                )
                .cloned()
                .collect();
            return keys
                .into_iter()
                .map(|file| {
                    let entry = lookup.manifest.get(&file);
                    let directory =
                        lookup.checked_directories.contains(&file) && lookup.has_directory(&file);
                    let text = self.workspace.source_for_normalized_key(&file);
                    let digest = text.map(|text| format!("{:x}", Sha256::digest(text.as_bytes())));
                    crate::engine::workspace::InputGuard {
                        file,
                        exists: entry.is_some() || directory,
                        directory,
                        identity: entry.map(|entry| entry.object_id.clone()),
                        text_sha256: digest.clone(),
                        byte_sha256: digest,
                        length: text.map(|text| text.len() as u64),
                    }
                })
                .collect();
        }
        self.workspace.input_guards(&self.root)
    }
}

fn configuration_failure(error: ConfigurationError) -> SnapshotFailure {
    SnapshotFailure::new(
        error.code,
        error.message,
        error.target.and_then(|target| target.file),
    )
}

/// Establish one publishable current input from both sides' retained facts.
/// No retry can turn a changed overlap into two different accepted edits.
pub fn validate_working_pair(
    before: &CapturedSnapshot,
    after: &CapturedSnapshot,
    live: Option<&Workspace>,
) -> Result<(), SnapshotFailure> {
    let common_current = before.inputs["source_policy"] == after.inputs["source_policy"]
        && matches!(
            before.inputs["source_policy"].as_str(),
            Some("saved_files" | "editor_buffers_and_disk")
        );
    if !before.historical && !after.historical {
        before
            .workspace
            .validate_comparison_inputs(
                &before.root,
                &after.workspace,
                &after.root,
                common_current,
                (MAX_SNAPSHOT_FILES, MAX_SNAPSHOT_SOURCE_BYTES),
                None,
            )
            .map_err(configuration_failure)?;
    }
    for input in [before, after]
        .into_iter()
        .filter(|input| !input.historical)
    {
        let current = match live {
            Some(live) => input.is_current_with(live),
            None => {
                input.workspace.input_snapshot_is_current(&input.root)
                    && input.large_content_guards_current(&input.workspace)
            }
        };
        if !current {
            return Err(input_changed());
        }
    }
    Ok(())
}

pub fn capture_git_snapshot(input: &GitSnapshotInput) -> SnapshotCapture {
    capture_git_snapshot_controlled(input, None)
}

pub(crate) fn capture_git_snapshot_controlled(
    input: &GitSnapshotInput,
    cancellation: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> SnapshotCapture {
    capture_git_snapshot_with_limit(
        input,
        None,
        cancellation,
        crate::engine::macro_work::MacroWorkLimit::default(),
    )
}

pub(crate) fn capture_git_snapshot_with_limit(
    input: &GitSnapshotInput,
    tree: Option<&GitTree>,
    cancellation: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    macro_work_limit: crate::engine::macro_work::MacroWorkLimit,
) -> SnapshotCapture {
    let stopped = || {
        cancellation
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    };
    let cancelled = || {
        SnapshotCapture::Failure(SnapshotFailure::new(
            "CANCELLED",
            "Historical model capture was cancelled",
            None,
        ))
    };
    if stopped() {
        return cancelled();
    }
    let invalid = |message| {
        SnapshotCapture::Failure(SnapshotFailure::new("INVALID_ARGUMENTS", message, None))
    };
    if input.input_id.is_empty()
        || input.repository_uri.is_empty()
        || !matches!(input.commit.len(), 40 | 64)
        || !input.commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return invalid("Git snapshot needs an input ID, repository identity, and full commit ID");
    }
    if tree.is_some() && !input.manifest.is_empty() {
        return invalid("Provide either a full manifest or one retained tree");
    }
    let manifest = tree.map_or(&input.manifest, |tree| tree.entries.as_ref());
    if manifest.len() > MAX_SNAPSHOT_FILES
        || input
            .sources
            .values()
            .map(|fact| match fact {
                SourceFact::Text { text } => text.len(),
                SourceFact::Failure { .. } => 0,
            })
            .sum::<usize>()
            > MAX_SNAPSHOT_SOURCE_BYTES
    {
        return SnapshotCapture::Failure(SnapshotFailure::new(
            "CAPTURE_LIMIT",
            "Snapshot source limit reached",
            None,
        ));
    }
    if tree_path("", &input.root_file).as_deref() != Some(input.root_file.as_str())
        || input.root_file.is_empty()
        || !std::path::Path::new(&input.root_file)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("mod") || extension.eq_ignore_ascii_case("dyn")
            })
        || match tree {
            Some(tree) => tree
                .validation
                .get_or_init(|| validate_manifest(manifest))
                .is_none(),
            None => validate_manifest(manifest).is_none(),
        }
    {
        return invalid(
            "Snapshot manifest and source keys must be exact repository-relative paths with valid Git modes and object IDs",
        );
    }
    let Some(root_entry) = manifest.get(&input.root_file) else {
        return SnapshotCapture::Failure(SnapshotFailure::new(
            "ROOT_NOT_FOUND",
            "Model root is absent from the selected commit",
            Some(input.root_file.clone()),
        ));
    };
    if !matches!(root_entry.mode.as_str(), "100644" | "100755") {
        return SnapshotCapture::Failure(SnapshotFailure::new(
            "UNSUPPORTED_SOURCE",
            "Historical model root is a symlink or gitlink",
            Some(input.root_file.clone()),
        ));
    }
    if !input.sources.keys().all(|key| manifest.contains_key(key)) {
        return invalid("Snapshot source keys must belong to the manifest");
    }
    let mut needed = BTreeSet::new();
    if !input.sources.contains_key(&input.root_file) {
        needed.insert(input.root_file.clone());
    }
    if let Some(analysis) = &input.analysis {
        for operation in &analysis.overrides {
            let Some(file) = &operation.target().file else {
                return SnapshotCapture::Failure(SnapshotFailure::new(
                    "ANALYSIS_TARGET_MISSING",
                    "A historical override needs a named file in the selected tree",
                    None,
                ));
            };
            if tree_path("", file).as_deref() != Some(file) {
                return SnapshotCapture::Failure(SnapshotFailure::new(
                    "UNSUPPORTED_SOURCE",
                    "The historical override target is outside the selected tree",
                    Some(file.clone()),
                ));
            }
            let Some(entry) = manifest.get(file) else {
                return SnapshotCapture::Failure(SnapshotFailure::new(
                    "ANALYSIS_TARGET_MISSING",
                    "The override source file is absent from the selected commit",
                    Some(file.clone()),
                ));
            };
            if !matches!(entry.mode.as_str(), "100644" | "100755") {
                return SnapshotCapture::Failure(SnapshotFailure::new(
                    "UNSUPPORTED_SOURCE",
                    "Historical override targets cannot be symlinks or gitlinks",
                    Some(file.clone()),
                ));
            }
            if let Some(SourceFact::Failure { code, message }) = input.sources.get(file) {
                return SnapshotCapture::Failure(SnapshotFailure::new(
                    code,
                    message,
                    Some(file.clone()),
                ));
            }
            if !input.sources.contains_key(file) {
                needed.insert(file.clone());
            }
        }
    }
    if !needed.is_empty() {
        return SnapshotCapture::NeedsSources(needed.into_iter().collect());
    }
    match input.sources.get(&input.root_file) {
        None => return SnapshotCapture::NeedsSources(vec![input.root_file.clone()]),
        Some(SourceFact::Failure { code, message }) => {
            return SnapshotCapture::Failure(SnapshotFailure::new(
                code,
                message,
                Some(input.root_file.clone()),
            ));
        }
        _ => {}
    }
    let mut workspace = Workspace::snapshot_documents_with_limit(
        input,
        tree.map_or_else(
            || Arc::new(manifest.clone()),
            |tree| Arc::clone(&tree.entries),
        ),
        macro_work_limit,
    );
    if let Some(flag) = &cancellation {
        workspace.set_cancellation(std::sync::Arc::clone(flag));
    }
    if let Some(analysis) = &input.analysis
        && let Err(error) =
            workspace.set_root_analysis_configuration(&input.root_file, analysis.clone())
    {
        return SnapshotCapture::Failure(configuration_failure(error));
    }
    let model = workspace.effective_model_snapshot(&input.root_file);
    if stopped() {
        return cancelled();
    }
    let Some(model) = model else {
        return invalid("Snapshot root could not be read");
    };
    let lookup = workspace
        .snapshot_lookup
        .as_ref()
        .expect("historical lookup");
    if let Some(failure) = &lookup.failure {
        return SnapshotCapture::Failure(failure.clone());
    }
    if !lookup.requested.is_empty() {
        return SnapshotCapture::NeedsSources(lookup.requested.iter().cloned().collect());
    }
    let mut analysis = match workspace.analysis_metadata(&input.root_file) {
        Ok(metadata) => metadata,
        Err(error) => return SnapshotCapture::Failure(configuration_failure(error)),
    };
    if let Some(failure) = incomplete(&mut workspace, &input.root_file, &model) {
        return SnapshotCapture::Failure(failure.with_analysis(&analysis));
    }
    let sources = workspace.snapshot_sources(&input.root_file);
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    input.repository_uri.hash(&mut hash);
    input.commit.hash(&mut hash);
    input.root_file.hash(&mut hash);
    input.search_paths.hash(&mut hash);
    macro_work_limit.hash(&mut hash);
    analysis.revision.hash(&mut hash);
    analysis.selection.configuration_id.hash(&mut hash);
    sources.hash(&mut hash);
    for key in sources.keys() {
        manifest.get(key).hash(&mut hash);
    }
    let revision = format!("{:016x}", hash.finish());
    Arc::get_mut(&mut analysis)
        .expect("new metadata capture")
        .revision = revision.clone();
    let inputs = json!({"kind":"git", "input_id":input.input_id, "root_file":input.root_file,
        "repository_uri":input.repository_uri, "commit":input.commit, "requested_ref":input.requested_ref,
        "revision":revision, "search_paths":input.search_paths, "macro_work_limit":macro_work_limit, "complete":true,
        "source_policy":"git_tree", "analysis":analysis.as_ref(), "file_keys":sources.keys().collect::<Vec<_>>(), "dependency_candidates":[]});
    let mut captured = CapturedSnapshot {
        workspace,
        root: input.root_file.clone(),
        model,
        analysis,
        input_id: input.input_id.clone(),
        revision,
        inputs,
        sources,
        historical: true,
        guards: Vec::new(),
    };
    captured.guards = captured.input_guards();
    captured.inputs["guards"] = json!(captured.guards);
    SnapshotCapture::Ready(Box::new(captured))
}

/// Capture a caller-owned Working workspace. MCP supplies saved files; LSP
/// supplies an isolated overlay/disk workspace and checks its live revision.
pub fn capture_working_snapshot(
    workspace: Workspace,
    root_uri: &str,
    input_id: &str,
    source_policy: &str,
) -> SnapshotCapture {
    capture_working_snapshot_configured(workspace, root_uri, input_id, source_policy, None)
}

pub fn capture_working_snapshot_configured(
    mut workspace: Workspace,
    root_uri: &str,
    input_id: &str,
    source_policy: &str,
    choices: Option<AnalysisConfiguration>,
) -> SnapshotCapture {
    if let Some(choices) = choices
        && let Err(error) = workspace.set_root_analysis_configuration(root_uri, choices)
    {
        return SnapshotCapture::Failure(configuration_failure(error));
    }
    let analysis = match workspace.analysis_metadata(root_uri) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.code != "ROOT_NOT_FOUND" => {
            return SnapshotCapture::Failure(configuration_failure(error));
        }
        Err(_) => None,
    };
    let Some(analysis) = analysis else {
        if !crate::engine::workspace::include_resolver::is_virtual_uri(root_uri)
            && crate::engine::workspace::include_resolver::uri_to_path(root_uri).is_file()
        {
            return SnapshotCapture::Failure(SnapshotFailure::new(
                "SOURCE_READ_FAILED",
                "Working model root could not be read",
                Some(root_uri.to_owned()),
            ));
        }
        return SnapshotCapture::Failure(SnapshotFailure::new(
            "ROOT_NOT_FOUND",
            "Working model root is unavailable",
            Some(root_uri.to_owned()),
        ));
    };
    let revision = analysis.revision.clone();
    let Some(model) = workspace.effective_model_snapshot(root_uri) else {
        return SnapshotCapture::Failure(SnapshotFailure::new(
            "ROOT_NOT_FOUND",
            "Working model root could not be read",
            Some(root_uri.to_owned()),
        ));
    };
    if let Some(failure) = incomplete(&mut workspace, root_uri, &model) {
        return SnapshotCapture::Failure(failure.with_analysis(&analysis));
    }
    if !workspace.input_snapshot_is_current(root_uri) {
        return SnapshotCapture::Failure(input_changed());
    }
    let sources = workspace.snapshot_sources(root_uri);
    let guards = workspace.input_guards(root_uri);
    let inputs = json!({"kind":"working", "input_id":input_id, "root_uri":root_uri,
        "root_file":crate::engine::workspace::include_resolver::normalize_uri(root_uri), "revision":revision,
        "search_paths":workspace.snapshot_search_paths(root_uri), "macro_work_limit":workspace.root_macro_work_limit(root_uri), "complete":true, "source_policy":source_policy,
        "analysis":analysis.as_ref(), "guards":guards, "file_keys":sources.keys().collect::<Vec<_>>(),
        "dependency_candidates":workspace.input_candidate_paths(root_uri).iter().filter_map(|path| tower_lsp::lsp_types::Url::from_file_path(path).ok()).collect::<Vec<_>>()});
    SnapshotCapture::Ready(Box::new(CapturedSnapshot {
        workspace,
        root: root_uri.to_owned(),
        model,
        analysis,
        input_id: input_id.to_owned(),
        revision,
        inputs,
        sources,
        historical: false,
        guards,
    }))
}

fn incomplete(workspace: &mut Workspace, root: &str, model: &Model) -> Option<SnapshotFailure> {
    crate::engine::analysis::model_info::incomplete_model_status(
        model,
        workspace.includes_complete(root),
    )?;
    let miss = workspace.find_unresolved_includes(root).first().cloned();
    let includes = workspace.include_records(root).cloned();
    let reasons =
        crate::engine::analysis::model_info::incomplete_reason_records(model, includes.as_ref());
    let mut failure = SnapshotFailure::new(
        "INCOMPLETE_INPUT",
        match &miss {
            Some(miss) => format!("Active include {} is absent or unreadable", miss.filename),
            None if !reasons.is_empty() => format!(
                "Comparison was withheld: {}",
                reasons
                    .iter()
                    .map(|(_, code, message)| format!("{code}: {message}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            None => {
                "Model parsing or macro expansion is incomplete; comparison changes were withheld"
                    .to_owned()
            }
        },
        miss.map(|miss| miss.filename),
    );
    failure.work_limits = crate::engine::analysis::model_info::macro_work_limits(model, Some(root));
    Some(failure)
}

fn input_changed() -> SnapshotFailure {
    SnapshotFailure::new(
        "INPUT_CHANGED",
        "Comparison inputs changed while reading them; refresh the comparison",
        None,
    )
}

#[cfg(test)]
mod configured_capture_tests {
    use super::*;
    use crate::engine::analysis_configuration::{
        AnalysisOverride, InitialDefinition, SourceStructureQuery,
    };

    fn captured(
        workspace: Workspace,
        id: &str,
        choices: Option<AnalysisConfiguration>,
    ) -> CapturedSnapshot {
        match capture_working_snapshot_configured(
            workspace,
            "root.mod",
            id,
            "editor_buffers_and_disk",
            choices,
        ) {
            SnapshotCapture::Ready(input) => *input,
            SnapshotCapture::Failure(error) => panic!("{}: {}", error.code, error.message),
            _ => panic!("working capture cannot request historical text"),
        }
    }

    #[test]
    fn working_capture_inherits_or_resets_only_its_own_selection() {
        // Guards a comparison resetting the live editor root, or an explicit
        // Source side silently inheriting a preview from that root.
        let source = "@#define N = 0\nvar y;model;y=@{N};end;\n";
        let mut live =
            Workspace::overlay_documents(&BTreeMap::from([("root.mod".into(), source.into())]));
        let target = live
            .source_structure("root.mod", &SourceStructureQuery::default())
            .unwrap()
            .files[0]
            .sites[0]
            .target
            .clone();
        let preview = AnalysisConfiguration {
            overrides: vec![AnalysisOverride::Definition {
                target,
                expression: "1".into(),
            }],
            ..Default::default()
        };
        live.set_root_analysis_configuration("root.mod", preview.clone())
            .unwrap();
        let original = live.effective_model_snapshot("root.mod").unwrap();
        let before = captured(live.snapshot_with_root_settings("root.mod"), "before", None);
        let after = captured(
            live.snapshot_with_root_settings("root.mod"),
            "after",
            Some(AnalysisConfiguration::default()),
        );
        assert!(before.analysis.selection.preview);
        assert!(!after.analysis.selection.preview);
        assert_eq!(before.analysis.configuration, preview);
        assert!(after.analysis.configuration.is_source());
        let result = compare_captured_snapshots(before, after, SnapshotCoordinates::Lsp);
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
        assert_eq!(*live.root_analysis_configuration("root.mod"), preview);
        assert!(Arc::ptr_eq(
            &original,
            &live.effective_model_snapshot("root.mod").unwrap()
        ));
    }

    #[test]
    fn comparison_reuses_original_macro_source_and_bounds_the_union() {
        // Guards a second configuration rescanning the same original source,
        // and union validation overlooking its own finite input allowance.
        let files = BTreeMap::from([("root.mod".into(), "var y;model;y=@{N};end;\n".into())]);
        let choices = |expression: &str| AnalysisConfiguration {
            defines: vec![InitialDefinition {
                name: "N".into(),
                expression: expression.into(),
            }],
            ..Default::default()
        };
        let before = captured(
            Workspace::overlay_documents(&files),
            "before",
            Some(choices("1")),
        );
        let original = before
            .workspace
            .source_document("root.mod", "root.mod")
            .unwrap()
            .macro_source()
            .unwrap();
        let mut next = Workspace::overlay_documents(&files);
        before.reuse_sources_for(&mut next);
        let after = captured(next, "after", Some(choices("2")));
        let reused = after
            .workspace
            .source_document("root.mod", "root.mod")
            .unwrap()
            .macro_source()
            .unwrap();
        assert!(Arc::ptr_eq(&original, &reused));
        assert_eq!(
            before
                .workspace
                .validate_comparison_inputs(
                    "root.mod",
                    &after.workspace,
                    "root.mod",
                    true,
                    (0, MAX_SNAPSHOT_SOURCE_BYTES),
                    None,
                )
                .unwrap_err()
                .code,
            "CAPTURE_LIMIT"
        );
        let mut after = after;
        after
            .workspace
            .set_cancellation(Arc::new(std::sync::atomic::AtomicBool::new(true)));
        assert_eq!(
            validate_working_pair(&before, &after, None)
                .unwrap_err()
                .code,
            "CANCELLED"
        );
    }

    #[test]
    fn live_union_checks_second_side_only_overlay_and_distinct_supplied_sources() {
        // Guards final editor validation checking only the live Source root's
        // dependencies, and treating intentionally distinct supplied texts as
        // accidental edits of one current source snapshot.
        let root = "@#if ON\n@#include \"body.inc\"\n@#else\nvar y;model;y=0;end;\n@#endif\n";
        let files = BTreeMap::from([
            ("root.mod".into(), root.into()),
            ("body.inc".into(), "var y;model;y=1;end;\n".into()),
        ]);
        let choices = |expression: &str| AnalysisConfiguration {
            defines: vec![InitialDefinition {
                name: "ON".into(),
                expression: expression.into(),
            }],
            ..Default::default()
        };
        for left in ["true", "false"] {
            for right in ["true", "false"] {
                let before = captured(
                    Workspace::overlay_documents(&files),
                    "before",
                    Some(choices(left)),
                );
                let after = captured(
                    Workspace::overlay_documents(&files),
                    "after",
                    Some(choices(right)),
                );
                for file in ["body.inc", "root.mod", "unused.inc"] {
                    let mut live = Workspace::overlay_documents(&files);
                    validate_working_pair(&before, &after, Some(&live)).unwrap();
                    live.update_document(file, "var y;model;y=2;end;\n");
                    let used = file == "root.mod"
                        || (file == "body.inc" && (left == "true" || right == "true"));
                    let result = validate_working_pair(&before, &after, Some(&live));
                    if used {
                        assert_eq!(
                            result.unwrap_err().code,
                            "INPUT_CHANGED",
                            "{left} {right} {file}"
                        );
                    } else {
                        result.unwrap_or_else(|e| panic!("{left} {right} {file}: {}", e.code));
                    }
                }
            }
        }
        let mut a = captured(
            Workspace::overlay_documents(&BTreeMap::from([(
                "root.mod".into(),
                "var y;model;y=1;end;".into(),
            )])),
            "before",
            None,
        );
        let mut b = captured(
            Workspace::overlay_documents(&BTreeMap::from([(
                "root.mod".into(),
                "var y;model;y=2;end;".into(),
            )])),
            "after",
            None,
        );
        assert_eq!(
            validate_working_pair(&a, &b, None).unwrap_err().code,
            "INPUT_CHANGED"
        );
        a.inputs["source_policy"] = json!("supplied_files");
        b.inputs["source_policy"] = json!("supplied_files");
        assert_eq!(
            compare_captured_snapshots(a, b, SnapshotCoordinates::Mcp)["state"],
            "result"
        );
    }
}

#[derive(Clone, Copy)]
pub enum SnapshotCoordinates {
    Lsp,
    Mcp,
}

/// Captured identities alone establish these aliases. Historical paths must
/// never be canonicalized through the current host's filesystem.
fn source_pairs<'a>(
    before: &'a CapturedSnapshot,
    after: &'a CapturedSnapshot,
) -> Vec<SourceFilePair<'a>> {
    let old_root = before.inputs["root_file"].as_str().unwrap_or(&before.root);
    let new_root = after.inputs["root_file"].as_str().unwrap_or(&after.root);
    let includes = |snapshot: &'a CapturedSnapshot, root: &str| {
        snapshot
            .sources
            .keys()
            .filter(move |key| key.as_str() != root)
            .collect::<Vec<_>>()
    };
    let old = includes(before, old_root);
    let new = includes(after, new_root);
    if before.historical == after.historical {
        if before.historical && before.inputs["repository_uri"] != after.inputs["repository_uri"] {
            return Vec::new();
        }
        let new: BTreeSet<_> = new.into_iter().collect();
        return old
            .into_iter()
            .filter(|key| new.contains(key))
            .map(|key| SourceFilePair {
                before_key: key,
                after_key: key,
                proof: if before.historical {
                    SourceIdentityProof::SameRepositoryKey
                } else {
                    SourceIdentityProof::SameWrittenFileIdentity
                },
            })
            .collect();
    }
    let aliases = |snapshot: &'a CapturedSnapshot, keys: Vec<&'a String>| {
        let mut aliases: BTreeMap<String, Vec<&'a String>> = BTreeMap::new();
        for key in keys {
            let path = if let Some(lookup) = &snapshot.workspace.snapshot_lookup {
                format!("{}/{}", lookup.repository_path.trim_end_matches('/'), key)
            } else {
                key.clone()
            };
            if let Some(alias) = lexical_captured_path(&path) {
                aliases.entry(alias).or_default().push(key);
            }
        }
        aliases
    };
    // Roots participate in alias uniqueness, although root correspondence is
    // selected explicitly and must never be emitted as an include pair.
    let old = aliases(before, before.sources.keys().collect());
    let new = aliases(after, after.sources.keys().collect());
    old.iter()
        .filter_map(|(alias, keys)| {
            let candidates = new.get(alias)?;
            (keys.len() == 1
                && candidates.len() == 1
                && keys[0] != old_root
                && candidates[0] != new_root)
                .then_some(SourceFilePair {
                    before_key: keys[0],
                    after_key: candidates[0],
                    proof: SourceIdentityProof::SameWrittenFileIdentity,
                })
        })
        .collect()
}

fn lexical_captured_path(path: &str) -> Option<String> {
    if crate::engine::workspace::include_resolver::is_virtual_uri(path) || path.contains('\0') {
        return None;
    }
    let path = crate::engine::workspace::include_resolver::uri_to_path(path)
        .to_string_lossy()
        .replace('\\', "/");
    let drive = path.as_bytes().get(1) == Some(&b':');
    if !drive && !path.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.len() > usize::from(drive) => {
                parts.pop();
            }
            ".." => return None,
            value => parts.push(value),
        }
    }
    let prefix = if path.starts_with("//") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let identity = format!("{prefix}{}", parts.join("/"));
    Some(if cfg!(windows) {
        identity.to_lowercase()
    } else {
        identity
    })
}

pub fn compare_captured_snapshots(
    mut before: CapturedSnapshot,
    mut after: CapturedSnapshot,
    coordinates: SnapshotCoordinates,
) -> Value {
    compare_captured_snapshots_ref(&mut before, &mut after, coordinates)
}

/// Keep the immutable input guards available for a transport's final live
/// overlay check after the comparison's derived work has completed.
pub fn compare_captured_snapshots_ref(
    before: &mut CapturedSnapshot,
    after: &mut CapturedSnapshot,
    coordinates: SnapshotCoordinates,
) -> Value {
    let prepared = match prepare_captured_comparison(before, after) {
        Ok(prepared) => prepared,
        Err(error) => return error,
    };
    let (wire, navigation) = semantic_wire(
        &prepared.diff,
        &prepared.before,
        &prepared.after,
        match coordinates {
            SnapshotCoordinates::Lsp => Coordinates::SnapshotLsp,
            SnapshotCoordinates::Mcp => Coordinates::SnapshotMcp,
        },
    );
    json!({"state":"result", "inputs":{"schema_version":SNAPSHOT_SCHEMA_VERSION, "before":before.inputs, "after":after.inputs},
        "diff":wire, "navigation":navigation,
        "sources":{"before":before.sources, "after":after.sources}})
}

pub(crate) fn prepare_captured_comparison(
    before: &mut CapturedSnapshot,
    after: &mut CapturedSnapshot,
) -> Result<PreparedComparison, Value> {
    if before.input_id == after.input_id {
        return Err(SnapshotFailure::new(
            "INVALID_ARGUMENTS",
            "Before and After need distinct input IDs",
            None,
        )
        .response("before"));
    }
    if let Err(failure) = validate_working_pair(before, after, None) {
        return Err(failure.response("after"));
    }
    let mut diff = compare_captured_models(
        ComparisonModel::new(&before.model, None),
        ComparisonModel::new(&after.model, None),
        before
            .workspace
            .get_source(&before.root)
            .map(|text| CompareSource {
                text,
                origin_uri: Some(&before.root),
            }),
        after
            .workspace
            .get_source(&after.root)
            .map(|text| CompareSource {
                text,
                origin_uri: Some(&after.root),
            }),
    );
    before.inputs["counts"] = json!(diff.input_counts.0);
    after.inputs["counts"] = json!(diff.input_counts.1);
    let old = ComparisonInput::capture(
        &mut before.workspace,
        &before.root,
        Some(&before.root),
        Some(before.revision.clone()),
        &before.model,
        diff.shock_setup_changes
            .iter()
            .map(|change| change.before.as_ref()),
    )
    .with_written_facts(
        &mut before.workspace,
        &before.root,
        &before.model,
        &diff,
        crate::engine::comparison::semantic_diff::Side::Before,
    )
    .with_snapshot_identity(&before.input_id, before.inputs["commit"].as_str());
    let new = ComparisonInput::capture(
        &mut after.workspace,
        &after.root,
        Some(&after.root),
        Some(after.revision.clone()),
        &after.model,
        diff.shock_setup_changes
            .iter()
            .map(|change| change.after.as_ref()),
    )
    .with_written_facts(
        &mut after.workspace,
        &after.root,
        &after.model,
        &diff,
        crate::engine::comparison::semantic_diff::Side::After,
    )
    .with_snapshot_identity(&after.input_id, after.inputs["commit"].as_str());
    let include_pairs = source_pairs(before, after);
    populate_source_comparison(
        &mut diff,
        &old,
        &new,
        CaptureBoundary::RootAndExecutedIncludes,
        &include_pairs,
    );
    for (side, input) in [("before", &before), ("after", &after)] {
        if !input.historical && !input.workspace.input_snapshot_is_current(&input.root) {
            return Err(input_changed().response(side));
        }
    }
    if let Err(failure) = validate_working_pair(before, after, None) {
        return Err(failure.response("after"));
    }
    Ok(PreparedComparison {
        diff,
        before: old,
        after: new,
    })
}

#[cfg(test)]
mod source_identity_tests {
    use super::*;

    fn captured(historical: bool, repository: &str, root: &str, keys: &[&str]) -> CapturedSnapshot {
        let mut workspace = Workspace::new();
        if historical {
            workspace.snapshot_lookup = Some(SnapshotLookup {
                repository_path: repository.into(),
                ..Default::default()
            });
        }
        CapturedSnapshot {
            workspace,
            root: root.into(),
            model: Arc::new(crate::parse("")),
            analysis: Arc::new(AnalysisMetadata {
                selection: crate::parse("").analysis_selection().clone(),
                configuration: AnalysisConfiguration::default(),
                revision: String::new(),
                macro_complete: true,
                model_complete: true,
                overrides: Vec::new(),
            }),
            input_id: if historical { "old" } else { "new" }.into(),
            revision: String::new(),
            inputs: json!({"root_file":root,"repository_uri":repository}),
            sources: keys
                .iter()
                .chain(std::iter::once(&root))
                .map(|key| ((*key).into(), String::new()))
                .collect(),
            historical,
            guards: Vec::new(),
        }
    }

    #[test]
    fn alias_proof_is_unique_and_uses_lexical_paths_only() {
        let old = captured(true, "/repo", "root.mod", &["shared/a", "shared/./a"]);
        let new = captured(false, "", "/repo/root.mod", &["/repo/shared/a"]);
        assert!(
            source_pairs(&old, &new).is_empty(),
            "two captured aliases cannot select one occurrence"
        );
        let old = captured(true, "/repo", "root.mod", &["shared/a"]);
        let new = captured(
            false,
            "",
            "/repo/root.mod",
            &["/repo/shared/a", "/repo/shared/./a"],
        );
        assert!(
            source_pairs(&old, &new).is_empty(),
            "one alias cannot select among two captured occurrences"
        );
        let new = captured(
            false,
            "",
            "/repo/root.mod",
            &["/repo/shared/../shared/a", "/other/shared/a"],
        );
        let pairs = source_pairs(&old, &new);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].after_key, "/repo/shared/../shared/a");
        assert_eq!(
            lexical_captured_path("/repo/../repo/shared/a"),
            lexical_captured_path("/repo/shared/a")
        );
        assert!(lexical_captured_path("/../repo/shared/a").is_none());
        assert!(lexical_captured_path("shared/a").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn root_alias_collision_prevents_include_correspondence() {
        let old = captured(true, "C:/repo", "Root.mod", &["root.mod"]);
        let new = captured(false, "", "C:/repo/other.mod", &["C:/repo/root.mod"]);
        assert!(source_pairs(&old, &new).is_empty());
        assert!(source_pairs(&new, &old).is_empty());
    }
}
