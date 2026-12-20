//! Folder discovery and bounded background checks with one publication coordinator.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower_lsp::Client;
use tower_lsp::lsp_types::{Diagnostic, Url, notification};

use super::{
    Backend, Inner, RootReport, WorkspaceCause, file_url_from_path_key, is_model_root,
    prepare_root_report,
};
use crate::Workspace;
use crate::engine::diagnostics::workspace_check;
#[cfg(test)]
use crate::engine::workspace::InputStamps;
use crate::engine::workspace::check_walk::{collect_workspace_files, is_include_path};
use crate::engine::workspace::include_resolver::{
    normalize_uri, observe_editor_uris, path_key, read_verified_keys,
};
use crate::lsp::settings::SettingsStore;

pub(super) const SCHEMA_VERSION: u32 = 2;
pub(super) const CHECK_LOCATION_COMMAND: &str = "dynare/workspaceCheckLocation";
pub(super) const DEPENDENCY_NOTIFICATION: &str = "dynare/workspaceDependenciesChanged";
const TYPING_PAUSE: Duration = Duration::from_millis(250);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const PUBLICATION_INTERVAL: Duration = Duration::from_millis(50);
pub(super) const RETAINED_REQUEST_ROOTS: usize = 8;

#[derive(Default)]
pub(super) struct WorkspaceCheckState {
    roots: BTreeMap<Url, RootEntry>,
    include_files: BTreeSet<Url>,
    pub notifications: bool,
    pub dependency_notifications: bool,
    pub(super) parallel: bool,
    pub worker_running: bool,
    pub(super) pending_publication: Option<tokio::sync::watch::Sender<()>>,
    pub(super) initialized: bool,
    pub shutdown: bool,
    pub cancelled: bool,
    pub discovery_requested: bool,
    discovery: &'static str,
    discovery_failures: Vec<Value>,
    pub(super) epoch: u64,
    pass_revision: u64,
    pub(super) active: Option<Url>,
    explicit_active: Option<Url>,
    started: Option<Instant>,
    discovery_ms: f64,
    analysis_ms: f64,
    completed_jobs: u64,
    reused_jobs: u64,
    request_roots: Vec<Url>,
}

struct RootEntry {
    selected: bool,
    state: &'static str,
    generation: u64,
    due: Option<Instant>,
    dependencies: HashSet<String>,
    /// Native candidate identities observed for the last committed report.
    dependency_uris: BTreeSet<Url>,
    owner_files: HashSet<String>,
    proven: bool,
    /// Path identity from discovery, a committed check, or an edit of this
    /// root. Foreground scans compare the string. Merge still resolves
    /// routing identities from the filesystem once per operation.
    identity: String,
    revision: Option<String>,
    errors: usize,
    warnings: usize,
    failure: Option<String>,
    cause: Option<WorkspaceCause>,
    force: bool,
    cached_report: Option<CachedReport>,
    cancellation: Option<Arc<AtomicBool>>,
}

impl RootEntry {
    fn pending() -> Self {
        Self {
            selected: true,
            state: "pending",
            generation: 0,
            due: Some(Instant::now()),
            dependencies: HashSet::new(),
            dependency_uris: BTreeSet::new(),
            owner_files: HashSet::new(),
            proven: false,
            identity: String::new(),
            revision: None,
            errors: 0,
            warnings: 0,
            failure: None,
            cause: None,
            force: true,
            cached_report: None,
            cancellation: None,
        }
    }

    fn cancel_work(&mut self) {
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.store(true, Ordering::Relaxed);
        }
    }

    fn queue(&mut self, delay: Duration) {
        self.cancel_work();
        if self.force {
            // Recheck must compute afresh. Keep dependency and owner
            // identities for edits, but release the unusable report.
            self.cached_report = None;
        }
        self.generation += 1;
        self.state = "pending";
        self.due = Some(Instant::now() + delay);
        self.failure = None;
        self.cause = None;
        self.revision = None;
        self.errors = 0;
        self.warnings = 0;
    }
}

impl Drop for RootEntry {
    fn drop(&mut self) {
        self.cancel_work();
    }
}

impl WorkspaceCheckState {
    pub(super) fn cancel_workers(&mut self) {
        for entry in self.roots.values_mut() {
            entry.cancel_work();
        }
    }
    fn update_include_files(
        &mut self,
        found: BTreeSet<Url>,
        folders: &[Url],
        failed_folders: &[Url],
    ) {
        self.include_files
            .retain(|uri| failed_owner(uri, folders, failed_folders));
        self.include_files.extend(found);
    }

    pub fn is_selected(&self, root: &Url) -> bool {
        if let Some(entry) = self.roots.get(root) {
            return entry.selected;
        }
        let key = normalize_uri(root.as_str());
        self.roots
            .values()
            .any(|entry| entry.selected && entry.identity == key)
    }

    /// Stored root identity. One fresh resolution when this URI is absent or the stored string is empty.
    pub(super) fn observed_identity(&self, uri: &Url) -> String {
        self.roots
            .get(uri)
            .map(|entry| entry.identity.clone())
            .filter(|identity| !identity.is_empty())
            .unwrap_or_else(|| normalize_uri(uri.as_str()))
    }

    pub(super) fn owners_for_key(&self, key: &str) -> Vec<Url> {
        self.roots
            .iter()
            .filter(|(_, entry)| {
                entry.identity != key
                    && entry.selected
                    && entry.revision.is_some()
                    && entry.owner_files.contains(key)
            })
            .map(|(root, _)| root.clone())
            .collect()
    }

    fn begin_pass(&mut self) {
        self.pass_revision += 1;
        self.cancelled = false;
        self.started = Some(Instant::now());
        self.analysis_ms = 0.0;
        self.completed_jobs = 0;
        self.reused_jobs = 0;
    }

    fn status(&self, enabled: bool, workspace: &Workspace) -> Value {
        let mut counts = BTreeMap::from([
            ("pending", 0),
            ("checking", 0),
            ("checked", 0),
            ("incomplete", 0),
            ("failed", 0),
            ("excluded", 0),
        ]);
        let mut non_default_roots = 0;
        let roots: Vec<_> = self.roots.iter().map(|(uri, entry)| {
            *counts.entry(entry.state).or_default() += 1;
            let analysis = workspace.root_analysis_configuration(uri.as_str());
            if entry.selected && !analysis.is_source() { non_default_roots += 1; }
            let reason = match entry.state {
                "incomplete" => json!({
                    "message": entry.cause.as_ref().map_or("The workspace check could not finish for this model.", |cause| &cause.message),
                    "location": entry.cause.as_ref().and_then(|cause| cause.target.as_ref()).map(|target| &target.location)
                }),
                "failed" => json!({"message": entry.failure, "location": null}),
                _ => Value::Null,
            };
            json!({"root_uri": uri, "state": entry.state, "revision": entry.revision, "errors": entry.errors, "warnings": entry.warnings, "reason": reason,
                "analysis":{"name":analysis.name,"label":analysis.display_label(),"preview":analysis.is_preview(),"source":analysis.is_source()},
                "dependency_candidates": entry.dependency_uris})
        }).collect();
        let complete = enabled
            && !self.cancelled
            && !self.discovery_requested
            && self.discovery == "complete"
            && counts["pending"] == 0
            && counts["checking"] == 0;
        json!({"schema_version": SCHEMA_VERSION, "pass_revision": self.pass_revision, "enabled": enabled, "discovery": if enabled { self.discovery } else { "disabled" },
            "cancelled": self.cancelled, "complete": complete, "coverage_complete": complete && self.discovery_failures.is_empty() && counts["failed"] == 0 && counts["incomplete"] == 0,
            "counts": counts, "roots": roots, "non_default_roots": non_default_roots, "include_files": self.include_files, "discovery_failures": self.discovery_failures,
            "metrics": {"discovery_ms": self.discovery_ms, "analysis_ms": self.analysis_ms, "completed_jobs": self.completed_jobs, "reused_jobs": self.reused_jobs, "elapsed_ms": self.started.map(|at| at.elapsed().as_secs_f64() * 1000.0)}})
    }

    fn finished(&self) -> bool {
        !self.discovery_requested
            && self.discovery == "complete"
            && !self
                .roots
                .values()
                .any(|entry| entry.due.is_some() || entry.state == "checking")
    }
}

impl Inner {
    pub(super) fn overlay_versions(&self) -> HashMap<String, i32> {
        self.docs
            .iter()
            .map(|(uri, doc)| (normalize_uri(uri.as_str()), doc.version))
            .collect()
    }

    /// Compare effective analysis inputs once per known root. Presentation and
    /// formatting settings do not affect checked reports or dependency evidence.
    pub(super) fn workspace_settings_changed(&mut self, previous: &SettingsStore) -> bool {
        let mut roots: HashSet<Url> = self.workspace_checks.roots.keys().cloned().collect();
        roots.extend(self.docs.keys().cloned());
        roots.extend(self.tracked_roots.keys().cloned());
        roots.extend(self.document_contexts.values().cloned());
        let changed: Vec<_> = roots
            .into_iter()
            .filter(|root| {
                self.settings.analysis_changed(
                    previous,
                    root,
                    self.analysis_configuration.paths_for(root).is_some(),
                )
            })
            .collect();
        let discovery_changed = self.settings.discovery_changed(previous);
        if !self.workspace_checks.initialized || discovery_changed {
            self.workspace_reconfigure(false);
        }
        for root in &changed {
            self.prepare_root(root);
            self.semantic_views.remove(root);
            self.reports.remove(root);
            self.workspace_analysis_changed(root);
        }
        !changed.is_empty() || discovery_changed
    }

    pub(super) fn workspace_analysis_changed(&mut self, root: &Url) {
        if self.workspace_checks.cancelled || self.workspace_checks.finished() {
            self.workspace_checks.begin_pass();
        }
        let key = normalize_uri(root.as_str());
        for (uri, entry) in &mut self.workspace_checks.roots {
            if entry.selected && (*uri == *root || entry.identity == key) {
                entry.force = true;
                entry.proven = false;
                entry.queue(Duration::ZERO);
            }
        }
        self.workspace_checks.cancelled = false;
    }

    pub(super) fn align_workspace_root(&mut self, uri: &Url, key: &str) {
        if uri.scheme() != "file" || !is_model_root(uri) {
            return;
        }
        // One fresh identity for the opened URI. Other roots keep the identity
        // stored at discovery, check, or their own edit.
        let alias = self
            .workspace_checks
            .roots
            .iter()
            .find(|(root, entry)| *root != uri && entry.identity == key)
            .map(|(root, _)| root.clone());
        if let Some(alias) = alias {
            let mut entry = self.workspace_checks.roots.remove(&alias).unwrap();
            if entry.selected {
                entry.queue(TYPING_PAUSE);
            }
            key.clone_into(&mut entry.identity);
            self.workspace_checks.roots.insert(uri.clone(), entry);
        } else if let Some(entry) = self.workspace_checks.roots.get_mut(uri) {
            key.clone_into(&mut entry.identity);
        }
        let report_roots: Vec<Url> = self.reports.keys().cloned().collect();
        for root in report_roots {
            if root == *uri {
                continue;
            }
            let same = self
                .workspace_checks
                .roots
                .get(&root)
                .map(|entry| entry.identity == key)
                .unwrap_or_else(|| normalize_uri(root.as_str()) == key);
            if same {
                self.reports.remove(&root);
            }
        }
    }

    pub(super) fn workspace_reconfigure(&mut self, force: bool) {
        self.workspace_checks.epoch += 1;
        self.workspace_checks.begin_pass();
        self.workspace_checks.discovery_requested = self.settings.workspace_diagnostics;
        self.workspace_checks.discovery = if self.settings.workspace_diagnostics {
            "pending"
        } else {
            "disabled"
        };
        self.workspace_checks.discovery_failures.clear();
        let settings = &self.settings;
        for (root, entry) in &mut self.workspace_checks.roots {
            let selected =
                settings.workspace_diagnostics && selection(settings, root) == Some(true);
            let was_selected = std::mem::replace(&mut entry.selected, selected);
            if selected {
                if force || !was_selected || entry.state == "checking" || entry.state == "pending" {
                    entry.force |= force;
                    if force {
                        entry.proven = false;
                    }
                    entry.queue(Duration::ZERO);
                    self.reports.remove(root);
                }
            } else {
                entry.cancel_work();
                entry.generation += 1;
                entry.due = None;
                entry.state = "excluded";
                entry.cached_report = None;
            }
        }
        if !settings.workspace_diagnostics {
            self.workspace_checks.roots.clear();
            self.workspace_checks.include_files.clear();
        }
        self.reports.retain(|root, _| {
            self.docs.contains_key(root) || self.workspace_checks.is_selected(root)
        });
        self.bound_workspace_cache();
    }

    pub(super) fn workspace_changed(&mut self, changed: &Url, deleted: bool) {
        self.workspace_changed_at(changed, deleted, None);
    }

    pub(super) fn workspace_changed_at(
        &mut self,
        changed: &Url,
        deleted: bool,
        previous: Option<String>,
    ) {
        if changed.scheme() != "file"
            || !self.settings.workspace_diagnostics
            || self.workspace_checks.shutdown
        {
            return;
        }
        let resuming = self.workspace_checks.cancelled;
        if resuming || self.workspace_checks.finished() {
            self.workspace_checks.begin_pass();
        }
        if resuming && self.workspace_checks.discovery == "cancelled" {
            self.workspace_checks.discovery_requested = true;
            self.workspace_checks.discovery = "pending";
        }
        let key = previous.unwrap_or_else(|| normalize_uri(changed.as_str()));
        if !deleted && let Some(entry) = self.workspace_checks.roots.get_mut(changed) {
            entry.identity = key.clone();
        }
        let roots: Vec<Url> = self.workspace_checks.roots.keys().cloned().collect();
        for root in roots {
            // Drop the root borrow before touching reports. A delete
            // canonicalizes only after the stored identity misses. Typing
            // compares the stored string and does not stat every root.
            let open = self.docs.contains_key(&root);
            let remove_report = {
                let Some(entry) = self.workspace_checks.roots.get_mut(&root) else {
                    continue;
                };
                if !entry.selected {
                    continue;
                }
                let same_root = root == *changed
                    || entry.identity == key
                    || (deleted && normalize_uri(root.as_str()) == key);
                if same_root && deleted {
                    entry.cancel_work();
                    entry.selected = false;
                    entry.generation += 1;
                    entry.due = None;
                    entry.state = "excluded";
                    entry.cached_report = None;
                    !open
                } else if same_root
                    || !entry.proven
                    || entry.dependencies.contains(&key)
                    || (resuming && entry.state == "pending")
                {
                    entry.queue(TYPING_PAUSE);
                    entry.proven = false;
                    true
                } else {
                    false
                }
            };
            if remove_report {
                self.reports.remove(&root);
            }
        }
        if is_model_root(changed)
            && (deleted
                || !self
                    .workspace_checks
                    .roots
                    .values()
                    .any(|entry| entry.identity == key))
            || is_include_path(Path::new(changed.path()))
                && (deleted || !self.workspace_checks.include_files.contains(changed))
        {
            self.workspace_checks.discovery_requested = true;
            self.workspace_checks.discovery = "pending";
        }
        // A cancellation is lifted by an edit, even when dependency provenance
        // proves that none of the already checked roots needs another check.
        self.workspace_checks.cancelled = false;
    }

    pub(super) fn bound_workspace_cache(&mut self) {
        self.workspace_checks
            .request_roots
            .retain(|root| self.tracked_roots.contains_key(root));
        // Eviction retains the identities that actually received overlays.
        // A fresh read still resolves the URI and proves its current inputs.
        let mut roots: HashSet<_> = self
            .docs
            .values()
            .map(|doc| doc.overlay_key.clone())
            .collect();
        roots.extend(
            self.workspace_checks
                .request_roots
                .iter()
                .rev()
                .take(RETAINED_REQUEST_ROOTS)
                .map(|root| self.workspace_checks.observed_identity(root)),
        );
        roots.extend(
            self.document_contexts
                .values()
                .map(|root| normalize_uri(root.as_str())),
        );
        self.workspace.retain_analysis_roots(&roots);
        self.semantic_views.retain(|root, _| {
            self.docs.contains_key(root) || roots.contains(&normalize_uri(root.as_str()))
        });
        // Workspace dependency provenance lives in WorkspaceCheckState, independently
        // of this bounded cache and model-info subscription bookkeeping.
    }

    pub(super) fn remember_request_root(&mut self, root: &Url) {
        self.workspace_checks
            .request_roots
            .retain(|uri| uri != root);
        self.workspace_checks.request_roots.push(root.clone());
        if self.workspace_checks.request_roots.len() > RETAINED_REQUEST_ROOTS {
            self.workspace_checks.request_roots.remove(0);
        }
    }
}

impl Backend {
    pub(super) fn document_owners(&self, arguments: &[Value]) -> Value {
        let Some(document) = arguments
            .first()
            .and_then(|value| value.get("document_uri"))
            .and_then(Value::as_str)
            .and_then(|value| Url::parse(value).ok())
            .filter(|uri| matches!(uri.scheme(), "file" | "untitled"))
        else {
            return json!({"error":"Provide a file or untitled document URI to look up model owners.", "code":"INVALID_ARGUMENTS"});
        };
        let inner = self.lock_inner();
        let checks = &inner.workspace_checks;
        let coverage = if !inner.settings.workspace_diagnostics || inner.settings.folders.is_empty()
        {
            "unavailable"
        } else if checks.cancelled {
            "incomplete"
        } else if !checks.finished() {
            "pending"
        } else if !checks.discovery_failures.is_empty()
            || checks
                .roots
                .values()
                .any(|entry| matches!(entry.state, "incomplete" | "failed"))
        {
            "incomplete"
        } else {
            "complete"
        };
        json!({
            "schema_version": 1,
            "document_uri": document,
            "document_version": inner.document(&document).map(|doc| doc.version),
            "owner_roots": inner.known_owner_roots(&document),
            "workspace_coverage": coverage,
        })
    }

    pub fn workspace_status(&self) -> Value {
        let inner = self.lock_inner();
        inner
            .workspace_checks
            .status(inner.settings.workspace_diagnostics, &inner.workspace)
    }

    pub(super) fn workspace_check_location(&self, arguments: &[Value]) -> Value {
        let [request] = arguments else {
            return json!({"status":"unavailable","message":"Choose a reason in Dynare Workspace."});
        };
        let Some((root, revision)) = request["root_uri"]
            .as_str()
            .and_then(|uri| Url::parse(uri).ok())
            .zip(request["revision"].as_str())
        else {
            return json!({"status":"unavailable","message":"Choose a reason in Dynare Workspace."});
        };
        let target = {
            let inner = self.lock_inner();
            let current = inner.settings.workspace_diagnostics
                && inner
                    .workspace_checks
                    .roots
                    .get(&root)
                    .is_some_and(|entry| {
                        entry.selected
                            && entry.state == "incomplete"
                            && entry.revision.as_deref() == Some(revision)
                    });
            if !current {
                return json!({"status":"unavailable","message":"The workspace check result changed."});
            }
            inner
                .reports
                .get(&root)
                .filter(|report| report.revision == revision)
                .and_then(|report| report.incomplete_cause.as_ref()?.target.clone())
        };
        let Some(target) = target else {
            return json!({"status":"unavailable","message":"The written source location is unavailable."});
        };
        // VS Code can normalize line endings when it loads a document.
        // Hash the retained text only for the selected report, outside the lock.
        let mut text = target.source.as_ref();
        let mut hash = Sha256::new();
        while let Some((line, rest)) = text.split_once('\r') {
            hash.update(line);
            hash.update(b"\n");
            text = rest.strip_prefix('\n').unwrap_or(rest);
        }
        hash.update(text);
        let digest = format!("{:x}", hash.finalize());
        json!({"status":"ready","location":target.location,"text_sha256":digest})
    }

    pub async fn active_model_changed(&self, params: Value) {
        super::ordering::ready().await;
        let uri = match params.get("root_uri") {
            Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let Some(uri) = Url::parse(raw).ok().filter(|uri| {
                    is_model_root(uri) && matches!(uri.scheme(), "file" | "untitled")
                }) else {
                    return;
                };
                Some(uri)
            }
            _ => return,
        };
        self.lock_inner().workspace_checks.explicit_active = uri;
        super::ordering::committed();
        self.kick_workspace();
    }

    pub(super) fn kick_workspace(&self) {
        self.workspace_wake.notify_one();
        let mut inner = self.lock_inner();
        if !inner.workspace_checks.initialized
            || inner.workspace_checks.worker_running
            || inner.workspace_checks.shutdown
            || !inner.settings.workspace_diagnostics
            || inner.workspace_checks.cancelled
        {
            return;
        }
        if !inner.workspace_checks.discovery_requested
            && !inner
                .workspace_checks
                .roots
                .values()
                .any(|entry| entry.selected && entry.due.is_some())
        {
            return;
        }
        inner.workspace_checks.worker_running = true;
        let backend = self.clone();
        tokio::spawn(async move {
            run_worker(backend).await;
        });
    }

    // Only completed reports are coalesced. One timer per batch, independent
    // of the next root's latency. An ordinary merge supersedes the timer by
    // dropping the sender under the same lock that updates published rows.
    fn workspace_publications(
        &self,
        inner: &mut Inner,
        root: &Url,
        immediate: bool,
    ) -> Vec<(Url, Option<i32>, Vec<Diagnostic>)> {
        if immediate {
            return inner.merge_diagnostics(Some(root));
        }
        if inner.workspace_checks.pending_publication.is_none() {
            let (flush, mut batch) = tokio::sync::watch::channel(());
            inner.workspace_checks.pending_publication = Some(flush);
            let due = tokio::time::Instant::now() + PUBLICATION_INTERVAL;
            let state = Arc::downgrade(&self.inner);
            let output = Arc::clone(&self.output_gate);
            let client = self.client.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = tokio::time::sleep_until(due) => {},
                    request = batch.changed() => if request.is_err() { return; },
                }
                let Some(state) = state.upgrade() else { return };
                let _output = output.lock().await;
                let updates = {
                    let mut inner = state.lock().unwrap_or_else(|e| e.into_inner());
                    if batch.has_changed().is_err() || inner.workspace_checks.shutdown {
                        return;
                    }
                    let _keys = observe_editor_uris();
                    inner.merge_diagnostics(None)
                };
                publish(&client, updates).await;
            });
        }
        Vec::new()
    }

    // Pull and fix requests need the latest committed rows. The timer task
    // owns push delivery even if the requesting client cancels its read.
    pub(super) async fn flush_workspace_publication(&self) {
        let mut batch = {
            let inner = self.lock_inner();
            let Some(flush) = &inner.workspace_checks.pending_publication else {
                return;
            };
            flush.send_replace(());
            flush.subscribe()
        };
        // Other readers can request the same flush. Only closing the
        // channel proves the merge has taken this batch.
        while batch.changed().await.is_ok() {}
    }

    pub(super) async fn workspace_command(&self, command: &str) -> Value {
        if command == "dynare/workspaceStatus" {
            return self.workspace_status();
        }
        let _output = self.output_gate.lock().await;
        let publications = {
            let mut inner = self.lock_inner();
            if command == "dynare/recheckWorkspace" {
                inner.workspace_reconfigure(true);
            } else if command == "dynare/cancelWorkspace" {
                inner.workspace_checks.cancel_workers();
                inner.workspace_checks.epoch += 1;
                inner.workspace_checks.cancelled = true;
                inner.workspace_checks.discovery_requested = false;
                if inner.workspace_checks.discovery == "pending"
                    || inner.workspace_checks.discovery == "discovering"
                {
                    inner.workspace_checks.discovery = "cancelled";
                }
                for entry in inner.workspace_checks.roots.values_mut() {
                    entry.generation += 1;
                    entry.due = None;
                    if entry.state == "checking" {
                        entry.state = "pending";
                    }
                }
            }
            inner.merge_diagnostics(None)
        };
        super::ordering::committed();
        publish(&self.client, publications).await;
        self.kick_workspace();
        send_status(&self.client, &self.inner).await;
        self.workspace_status()
    }
}

// A job holds only the revision it was issued for. Only the coordinator
// can accept a result, update workspace state or publish diagnostics.
struct CheckKey {
    epoch: u64,
    generation: u64,
    root: Url,
    overlays: HashMap<String, i32>,
}

struct RunningCheck {
    key: CheckKey,
    task: tokio::task::JoinHandle<Result<Checked, String>>,
}

enum Work {
    Discover { epoch: u64, settings: SettingsStore },
    Started(u64),
    Finished(CheckKey, Result<Box<Checked>, String>),
    Delay(Duration),
    Idle,
}

// Poll only the small set of running roots. A later root may finish
// first. Losing a race with a wake-up leaves all handles in the set.
async fn next_result(running: &mut Vec<RunningCheck>) -> Work {
    use std::task::Poll;
    let (index, result) = std::future::poll_fn(|cx| {
        for (index, job) in running.iter_mut().enumerate() {
            if let Poll::Ready(result) = std::pin::Pin::new(&mut job.task).poll(cx) {
                return Poll::Ready((index, result));
            }
        }
        Poll::Pending
    })
    .await;
    // Preserve the relative priority of ready roots when refilling a slot.
    let key = running.remove(index).key;
    let result = match result {
        Ok(checked) => checked.map(Box::new),
        Err(error) => Err(format!("Check worker failed: {error}")),
    };
    Work::Finished(key, result)
}

async fn run_worker(backend: Backend) {
    let client = backend.client.clone();
    let state = Arc::clone(&backend.inner);
    let wake = Arc::clone(&backend.workspace_wake);
    let output_gate = Arc::clone(&backend.output_gate);
    let mut last_progress = None;
    let mut announced_check_pass = None;
    let mut published_check_pass = None;
    let mut announce = false;
    // Keep room for foreground requests and bound simultaneous root snapshots.
    let slots = if backend.lock_inner().workspace_checks.parallel {
        std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).clamp(1, 3))
    } else {
        1
    };
    let mut running = Vec::with_capacity(slots);
    loop {
        let work = {
            let mut inner = state.lock().unwrap_or_else(|e| e.into_inner());
            if running.len() == slots
                || !inner.settings.workspace_diagnostics
                || inner.workspace_checks.cancelled
                || inner.workspace_checks.shutdown
                || (!running.is_empty() && inner.workspace_checks.discovery_requested)
            {
                Work::Idle
            } else if inner.workspace_checks.discovery_requested {
                inner.workspace_checks.discovery_requested = false;
                inner.workspace_checks.discovery = "discovering";
                Work::Discover {
                    epoch: inner.workspace_checks.epoch,
                    settings: inner.settings.clone(),
                }
            } else {
                let now = Instant::now();
                let active_uri = inner
                    .workspace_checks
                    .explicit_active
                    .clone()
                    .or_else(|| inner.workspace_checks.active.clone());
                let active = active_uri
                    .as_ref()
                    .map(|root| inner.workspace_checks.observed_identity(root));
                let next = inner
                    .workspace_checks
                    .roots
                    .iter()
                    .filter(|(root, entry)| {
                        entry.selected
                            && !inner.document_analysis.has_pending(root)
                            && entry.due.is_some_and(|due| due <= now)
                    })
                    .min_by_key(|(_, entry)| {
                        (
                            Some(entry.identity.as_str()) != active.as_deref(),
                            entry.due,
                        )
                    })
                    .map(|(root, _)| root.clone());
                if let Some(root) = next {
                    let _keys = observe_editor_uris();
                    let settings = inner.prepare_root(&root);
                    let epoch = inner.workspace_checks.epoch;
                    let prior = inner
                        .workspace_checks
                        .roots
                        .get(&root)
                        .filter(|entry| !entry.force)
                        .and_then(|entry| entry.cached_report.clone());
                    let entry = inner.workspace_checks.roots.get_mut(&root).unwrap();
                    entry.due = None;
                    entry.state = "checking";
                    let generation = entry.generation;
                    let overlays = inner.overlay_versions();
                    let mut workspace = Box::new(inner.workspace.snapshot_for_root_with_limit(
                        root.as_str(),
                        settings.search_paths,
                        settings.macro_work_limit,
                    ));
                    let cancellation = Arc::new(AtomicBool::new(false));
                    workspace.set_cancellation(Arc::clone(&cancellation));
                    inner
                        .workspace_checks
                        .roots
                        .get_mut(&root)
                        .unwrap()
                        .cancellation = Some(cancellation);
                    let check_root = root.clone();
                    let task = tokio::task::spawn_blocking(move || {
                        compute(&check_root, *workspace, prior)
                    });
                    running.push(RunningCheck {
                        key: CheckKey {
                            epoch,
                            generation,
                            root,
                            overlays,
                        },
                        task,
                    });
                    Work::Started(inner.workspace_checks.pass_revision)
                } else if let Some(due) = inner
                    .workspace_checks
                    .roots
                    .iter()
                    .filter(|(root, entry)| {
                        entry.selected && !inner.document_analysis.has_pending(root)
                    })
                    .filter_map(|(_, entry)| entry.due)
                    .min()
                {
                    Work::Delay(due.saturating_duration_since(now))
                } else if inner.workspace_checks.roots.iter().any(|(root, entry)| {
                    entry.selected
                        && entry.due.is_some()
                        && inner.document_analysis.has_pending(root)
                }) {
                    Work::Delay(Duration::from_secs(60))
                } else {
                    Work::Idle
                }
            }
        };
        if let Work::Started(pass) = work {
            announce |= announced_check_pass.replace(pass) != Some(pass);
            continue;
        }
        if std::mem::take(&mut announce)
            || matches!(work, Work::Discover { .. })
            || !running.is_empty() && progress_due(last_progress)
        {
            let _output = output_gate.lock().await;
            send_status(&client, &state).await;
            last_progress = Some(Instant::now());
        }
        // Drain all issued checks before new discovery or retiring this
        // coordinator. A queued edit can become due while a check runs.
        let work = match work {
            Work::Idle if !running.is_empty() => tokio::select! {
                work = next_result(&mut running) => work,
                _ = wake.notified(), if running.len() < slots => continue,
            },
            Work::Delay(delay) => tokio::select! {
                work = next_result(&mut running), if !running.is_empty() => work,
                _ = tokio::time::sleep(delay) => continue,
                _ = wake.notified() => continue,
            },
            work => work,
        };
        if matches!(work, Work::Idle) {
            let _output = output_gate.lock().await;
            // Decide and release worker ownership in one critical section, so
            // an event cannot queue work between the decision and this release.
            let runnable = {
                let mut inner = state.lock().unwrap_or_else(|e| e.into_inner());
                let runnable = inner.settings.workspace_diagnostics
                    && !inner.workspace_checks.cancelled
                    && !inner.workspace_checks.shutdown
                    && (inner.workspace_checks.discovery_requested
                        || inner
                            .workspace_checks
                            .roots
                            .values()
                            .any(|entry| entry.selected && entry.due.is_some()));
                if !runnable {
                    inner.workspace_checks.worker_running = false;
                }
                runnable
            };
            if runnable {
                continue;
            }
            send_status(&client, &state).await;
            return;
        }
        let full_dependency_update = match work {
            Work::Discover { epoch, settings } => {
                let started = Instant::now();
                let folder_uris: Vec<_> = settings
                    .folders
                    .iter()
                    .map(|folder| folder.uri.clone())
                    .collect();
                let result = tokio::task::spawn_blocking(move || discover(&settings)).await;
                let _output = output_gate.lock().await;
                let publications = {
                    let mut inner = state.lock().unwrap_or_else(|e| e.into_inner());
                    if inner.workspace_checks.epoch != epoch
                        || !inner.settings.workspace_diagnostics
                        || inner.workspace_checks.cancelled
                        || inner.workspace_checks.shutdown
                    {
                        continue;
                    }
                    inner.workspace_checks.discovery_ms = started.elapsed().as_secs_f64() * 1000.0;
                    inner.workspace_checks.discovery = "complete";
                    match result {
                        Ok(discovered) => {
                            // Resolve each open document once. A stored root
                            // identity that is not in this walk is resolved
                            // once, so a changed canonical target still binds
                            // to the existing root.
                            let mut open_identities = HashMap::new();
                            for uri in inner.docs.keys() {
                                open_identities
                                    .entry(normalize_uri(uri.as_str()))
                                    .or_insert_with(|| uri.clone());
                            }
                            let roots = bind_discovered_roots(
                                &inner.workspace_checks.roots,
                                &open_identities,
                                discovered.roots,
                            );
                            inner.workspace_checks.discovery_failures = discovered.failures;
                            // A failed folder walk cannot prove prior roots gone.
                            // Keep them pending/incomplete rather than clear coverage.
                            let failed_folders: Vec<_> = inner
                                .workspace_checks
                                .discovery_failures
                                .iter()
                                .filter_map(|item| {
                                    item["folder_uri"].as_str().and_then(|s| Url::parse(s).ok())
                                })
                                .collect();
                            let current_folders: Vec<_> = inner
                                .settings
                                .folders
                                .iter()
                                .map(|folder| folder.uri.clone())
                                .collect();
                            inner.workspace_checks.update_include_files(
                                discovered.includes,
                                &current_folders,
                                &failed_folders,
                            );
                            inner.workspace_checks.roots.retain(|root, _| {
                                roots.contains_key(root)
                                    || failed_owner(root, &current_folders, &failed_folders)
                            });
                            for (root, (key, selected)) in roots {
                                let checked = inner
                                    .reports
                                    .get(&root)
                                    .cloned()
                                    .and_then(CachedReport::capture);
                                let entry = inner
                                    .workspace_checks
                                    .roots
                                    .entry(root)
                                    .or_insert_with(RootEntry::pending);
                                if entry.cached_report.is_none()
                                    && let Some(checked) = checked
                                {
                                    entry.owner_files = checked.report.owner_files.clone();
                                    if selected && !entry.force {
                                        entry.cached_report = Some(checked);
                                    }
                                }
                                let previous = std::mem::replace(&mut entry.identity, key);
                                if !selected {
                                    entry.cancel_work();
                                    entry.selected = false;
                                    entry.state = "excluded";
                                    entry.due = None;
                                    entry.generation += 1;
                                } else if !entry.selected {
                                    entry.selected = true;
                                    entry.queue(Duration::ZERO);
                                } else if !previous.is_empty() && previous != entry.identity {
                                    entry.proven = false;
                                    entry.queue(Duration::ZERO);
                                }
                            }
                        }
                        Err(error) => {
                            inner.workspace_checks.discovery_failures = folder_uris.into_iter().map(|uri|
                                json!({"folder_uri": uri, "failure": format!("Cannot list workspace models and include files: discovery worker failed: {error}")})
                            ).collect();
                        }
                    }
                    let docs: HashSet<_> = inner.docs.keys().cloned().collect();
                    let selected: HashSet<_> = inner
                        .workspace_checks
                        .roots
                        .iter()
                        .filter(|(_, entry)| entry.selected)
                        .map(|(root, _)| root.clone())
                        .collect();
                    inner
                        .reports
                        .retain(|root, _| docs.contains(root) || selected.contains(root));
                    inner.merge_diagnostics(None)
                };
                publish(&client, publications).await;
                false
            }
            Work::Finished(
                CheckKey {
                    epoch,
                    generation,
                    root,
                    overlays,
                },
                result,
            ) => {
                let _output = output_gate.lock().await;
                let (publications, dependencies_changed, dependency_update) = {
                    let mut inner = state.lock().unwrap_or_else(|e| e.into_inner());
                    let _keys = observe_editor_uris();
                    if inner.workspace_checks.epoch != epoch
                        || inner.workspace_checks.cancelled
                        || inner.workspace_checks.shutdown
                        || !inner.settings.workspace_diagnostics
                        || !inner
                            .workspace_checks
                            .roots
                            .get(&root)
                            .is_some_and(|entry| entry.selected && entry.generation == generation)
                    {
                        continue;
                    }
                    let mut dependencies_changed = false;
                    let mut dependency_update = None;
                    let mut immediate = true;
                    match result {
                        Ok(mut checked) => {
                            let current = checked.overlays_match(&inner, &overlays);
                            if !checked.current || !current {
                                inner
                                    .workspace_checks
                                    .roots
                                    .get_mut(&root)
                                    .unwrap()
                                    .queue(TYPING_PAUSE);
                                continue;
                            }
                            let contexts = inner.document_context_snapshot();
                            if let Some(workspace) = checked.workspace.take() {
                                inner
                                    .workspace
                                    .adopt_root_analysis(root.as_str(), workspace);
                                inner.bound_workspace_cache();
                            }
                            inner.workspace_checks.analysis_ms += checked.elapsed_ms;
                            inner.workspace_checks.completed_jobs += 1;
                            inner.workspace_checks.reused_jobs += u64::from(checked.reused);
                            let pass = inner.workspace_checks.pass_revision;
                            let notify_dependencies = inner.workspace_checks.notifications
                                && inner.workspace_checks.dependency_notifications;
                            let entry = inner.workspace_checks.roots.get_mut(&root).unwrap();
                            // Include both the old and new owners. Dropping
                            // an open include needs an immediate clear too.
                            immediate = published_check_pass.replace(pass) != Some(pass)
                                || entry
                                    .dependencies
                                    .iter()
                                    .chain(&checked.dependencies)
                                    .any(|key| overlays.contains_key(key));
                            let added: Vec<_> = checked
                                .dependency_uris
                                .difference(&entry.dependency_uris)
                                .collect();
                            dependencies_changed = !added.is_empty();
                            if dependencies_changed && notify_dependencies {
                                dependency_update = Some(json!({"pass_revision":pass,
                                    "root_uri":root, "dependency_candidates":added}));
                            }
                            entry.cancellation = None;
                            entry.identity = normalize_uri(root.as_str());
                            entry.state = if checked.complete {
                                "checked"
                            } else {
                                "incomplete"
                            };
                            entry.dependencies = checked.dependencies;
                            entry.dependency_uris = checked.dependency_uris;
                            entry.owner_files = checked.report.owner_files.clone();
                            entry.force = false;
                            entry.proven = checked.complete;
                            entry.revision = Some(checked.report.revision.clone());
                            entry.errors = checked.report.errors;
                            entry.warnings = checked.report.warnings;
                            entry.cause = checked.report.incomplete_cause.clone();
                            entry.cached_report =
                                CachedReport::capture(Arc::clone(&checked.report));
                            inner.reports.insert(root.clone(), checked.report);
                            inner.queue_document_context_changes(&root, contexts);
                            // A fragment opened before discovery no longer owns
                            // an independent compilation-unit report once known.
                            let fragments: Vec<_> = inner
                                .docs
                                .keys()
                                .filter(|uri| {
                                    !is_model_root(uri) && !inner.known_owner_roots(uri).is_empty()
                                })
                                .cloned()
                                .collect();
                            for fragment in fragments {
                                inner.reports.remove(&fragment);
                            }
                        }
                        Err(message) => {
                            let entry = inner.workspace_checks.roots.get_mut(&root).unwrap();
                            entry.state = "failed";
                            entry.failure = Some(message);
                            entry.proven = false;
                            entry.cached_report = None;
                            if !inner.docs.contains_key(&root) {
                                inner.reports.remove(&root);
                            }
                        }
                    }
                    let active = inner
                        .workspace_checks
                        .explicit_active
                        .as_ref()
                        .or(inner.workspace_checks.active.as_ref());
                    immediate |= active == Some(&root)
                        || inner.docs.contains_key(&root)
                        || inner.workspace_checks.finished();
                    (
                        backend.workspace_publications(&mut inner, &root, immediate),
                        dependencies_changed,
                        dependency_update,
                    )
                };
                let full_update = dependencies_changed && dependency_update.is_none();
                if let Some(update) = dependency_update {
                    client
                        .send_notification::<WorkspaceDependenciesChanged>(update)
                        .await;
                }
                publish(&client, publications).await;
                backend.kick_document_analysis();
                full_update
            }
            Work::Started(_) | Work::Delay(_) | Work::Idle => unreachable!(),
        };
        if full_dependency_update || progress_due(last_progress) {
            let _output = output_gate.lock().await;
            let finished = state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .workspace_checks
                .finished();
            if !finished {
                send_status(&client, &state).await;
                last_progress = Some(Instant::now());
            }
        }
    }
}

fn progress_due(last: Option<Instant>) -> bool {
    last.is_none_or(|last| last.elapsed() >= PROGRESS_INTERVAL)
}

pub(super) struct Checked {
    pub(super) report: Arc<RootReport>,
    dependencies: HashSet<String>,
    dependency_uris: BTreeSet<Url>,
    pub(super) current: bool,
    complete: bool,
    elapsed_ms: f64,
    reused: bool,
    workspace: Option<Workspace>,
}

impl Checked {
    pub(super) fn overlays_match(&self, inner: &Inner, captured: &HashMap<String, i32>) -> bool {
        let current = inner.overlay_versions();
        self.dependencies
            .iter()
            .all(|key| current.get(key) == captured.get(key))
    }
}

#[derive(Clone)]
pub(super) struct CachedReport {
    report: Arc<RootReport>,
}

impl CachedReport {
    pub(super) fn capture(report: Arc<RootReport>) -> Option<Self> {
        report.reusable.then_some(Self { report })
    }
}

pub(super) fn compute(
    root: &Url,
    workspace: Workspace,
    prior: Option<CachedReport>,
) -> std::result::Result<Checked, String> {
    read_verified_keys(
        || compute_root(root, workspace, prior),
        |mut stale| {
            // Both the foreground and folder queues retry a stale check
            // with fresh overlays, paths and analysis settings.
            if let Ok(checked) = &mut stale {
                checked.current = false;
            }
            stale
        },
    )
}

fn compute_root(
    root: &Url,
    mut workspace: Workspace,
    prior: Option<CachedReport>,
) -> std::result::Result<Checked, String> {
    let started = Instant::now();
    if let Some(prior) = prior
        .filter(|prior| prior.report.root == *root && workspace.inputs_match(&prior.report.stamps))
    {
        let dependencies: HashSet<_> = prior.report.stamps.keys().cloned().collect();
        let dependency_uris = dependencies
            .iter()
            .filter_map(|path| file_url_from_path_key(path))
            .collect();
        return Ok(Checked {
            report: prior.report,
            dependencies,
            dependency_uris,
            reused: true,
            current: true,
            complete: true,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            workspace: Some(workspace),
        });
    }
    let read = workspace.begin_input_read();
    let revision = workspace.input_revision(root.as_str()).ok_or_else(|| {
        match workspace.analysis_selection(root.as_str()) {
            crate::engine::analysis_configuration::AnalysisSelectionState::Stale {
                cause, ..
            } => format!(
                "{}: {} Reset or select an analysis configuration before checking this model.",
                cause.code, cause.message
            ),
            _ => format!("Cannot read root model: {root}"),
        }
    })?;
    let check = workspace_check(&mut workspace, root.as_str());
    let complete = workspace.includes_complete(root.as_str())
        && workspace
            .expansion_complete(root.as_str(), false)
            .unwrap_or(false);
    let text = Arc::from(
        workspace
            .get_source(root.as_str())
            .ok_or_else(|| format!("Cannot read root model: {root}"))?,
    );
    let dependencies: HashSet<_> = workspace
        .input_candidate_paths(root.as_str())
        .iter()
        .map(|path| path_key(path))
        .collect();
    // Resolve native identities once on the worker. Status reads describe
    // these committed inputs and must not inspect a later filesystem state.
    let dependency_uris = dependencies
        .iter()
        .filter_map(|path| file_url_from_path_key(path))
        .collect();
    let owner_files: HashSet<String> = workspace
        .include_records(root.as_str())
        .into_iter()
        .flat_map(|records| records.resolved.iter())
        .map(|record| path_key(&record.path))
        .collect();
    let mut report = prepare_root_report(
        &workspace,
        root,
        check,
        text,
        revision,
        &workspace.root_analysis_configuration(root.as_str()),
    );
    report.reusable = complete;
    report.stamps = workspace.input_stamps(root.as_str());
    report.owner_files = owner_files;
    let current = read.is_current(&workspace);
    Ok(Checked {
        report: Arc::new(report),
        dependencies,
        dependency_uris,
        current,
        complete,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        reused: false,
        workspace: Some(workspace),
    })
}

impl Inner {
    pub(super) fn commit_document_check(&mut self, root: &Url, mut checked: Checked) {
        if let Some(workspace) = checked.workspace.take() {
            self.workspace.adopt_root_analysis(root.as_str(), workspace);
        }
        if let Some(entry) = self
            .workspace_checks
            .roots
            .get_mut(root)
            // An older save can finish by report reuse after an explicit
            // Recheck. Keep that forced job queued for an actual check.
            .filter(|entry| entry.selected && !(entry.force && checked.reused))
        {
            self.workspace_checks.completed_jobs += 1;
            self.workspace_checks.analysis_ms += checked.elapsed_ms;
            self.workspace_checks.reused_jobs += u64::from(checked.reused);
            entry.cancel_work();
            entry.generation += 1;
            entry.due = None;
            entry.identity = normalize_uri(root.as_str());
            entry.state = if checked.complete {
                "checked"
            } else {
                "incomplete"
            };
            entry.dependencies = checked.dependencies;
            entry.dependency_uris = checked.dependency_uris;
            entry.owner_files = checked.report.owner_files.clone();
            entry.proven = checked.complete;
            entry.force = false;
            entry.revision = Some(checked.report.revision.clone());
            entry.errors = checked.report.errors;
            entry.warnings = checked.report.warnings;
            entry.cause = checked.report.incomplete_cause.clone();
            entry.failure = None;
            entry.cached_report = CachedReport::capture(Arc::clone(&checked.report));
        }
        self.reports.insert(root.clone(), checked.report);
        self.bound_workspace_cache();
    }
}

/// Bind walked roots to open documents or existing roots.
/// A stored identity that is already in this walk is reused. Any other
/// existing root is resolved once and kept when that resolution is in the walk.
fn bind_discovered_roots(
    existing: &BTreeMap<Url, RootEntry>,
    open_identities: &HashMap<String, Url>,
    found: Vec<(Url, String, bool)>,
) -> BTreeMap<Url, (String, bool)> {
    let fresh_keys: HashSet<String> = found.iter().map(|(_, key, _)| key.clone()).collect();
    let mut stored_identities = HashMap::new();
    for (uri, entry) in existing {
        if !entry.identity.is_empty() && fresh_keys.contains(&entry.identity) {
            stored_identities
                .entry(entry.identity.clone())
                .or_insert_with(|| uri.clone());
        } else if let Some(key) = fresh_canonical(uri, &fresh_keys) {
            stored_identities.entry(key).or_insert_with(|| uri.clone());
        }
    }
    found
        .into_iter()
        .map(|(root, key, selected)| {
            let identity = open_identities
                .get(&key)
                .cloned()
                .or_else(|| stored_identities.get(&key).cloned())
                .unwrap_or(root);
            (identity, (key, selected))
        })
        .collect()
}

fn fresh_canonical(uri: &Url, fresh_keys: &HashSet<String>) -> Option<String> {
    let key = normalize_uri(uri.as_str());
    fresh_keys.contains(&key).then_some(key)
}

#[derive(Default)]
struct Discovery {
    roots: Vec<(Url, String, bool)>,
    includes: BTreeSet<Url>,
    failures: Vec<Value>,
}

fn discover(settings: &SettingsStore) -> Discovery {
    let mut found = Discovery::default();
    let mut seen = HashSet::new();
    for folder in &settings.folders {
        let Ok(path) = folder.uri.to_file_path() else {
            continue;
        };
        match collect_workspace_files(&path) {
            Ok(paths) => {
                for path in paths.models {
                    if let Ok(uri) = Url::from_file_path(path) {
                        let key = normalize_uri(uri.as_str());
                        if seen.insert(key.clone()) {
                            found.roots.push((uri.clone(), key, selection(settings, &uri) == Some(true)));
                        }
                    }
                }
                for path in paths.includes {
                    if let Ok(uri) = Url::from_file_path(path)
                        && seen.insert(normalize_uri(uri.as_str()))
                    {
                        found.includes.insert(uri);
                    }
                }
            }
            Err(error) => found.failures.push(
                json!({"folder_uri": folder.uri, "failure": format!("Cannot list workspace models and include files: {error}")}),
            ),
        }
    }
    found
}

fn in_folder(root: &Url, folder: &Url) -> bool {
    root.to_file_path()
        .ok()
        .zip(folder.to_file_path().ok())
        .is_some_and(|(root, folder)| Path::new(&path_key(&root)).starts_with(path_key(&folder)))
}

fn failed_owner(uri: &Url, folders: &[Url], failed_folders: &[Url]) -> bool {
    folders
        .iter()
        .filter(|folder| in_folder(uri, folder))
        .max_by_key(|folder| folder.path().len())
        .is_some_and(|owner| failed_folders.contains(owner))
}

fn selection(settings: &SettingsStore, root: &Url) -> Option<bool> {
    let folder = settings
        .folders
        .iter()
        .filter(|folder| in_folder(root, &folder.uri))
        .max_by_key(|folder| folder.uri.path().len())?;
    let root_path = root.to_file_path().ok()?;
    let folder_path = folder.uri.to_file_path().ok()?;
    let root_key = path_key(&root_path);
    let folder_key = path_key(&folder_path);
    let relative = Path::new(&root_key)
        .strip_prefix(&folder_key)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    Some(
        !settings
            .resolve(root)
            .workspace_exclude_paths
            .iter()
            .any(|pattern| {
                if cfg!(windows) {
                    glob_matches(&pattern.to_lowercase(), &relative)
                } else {
                    glob_matches(pattern, &relative)
                }
            }),
    )
}

/// Folder-relative globs: `*`/`?` stay in one component and `**` crosses it.
/// A trailing slash denotes the directory and its descendants.
fn glob_matches(pattern: &str, relative: &str) -> bool {
    let mut pattern = pattern.replace('\\', "/");
    if pattern.ends_with('/') {
        pattern.push_str("**");
    }
    let pattern: Vec<_> = pattern.chars().collect();
    let relative: Vec<_> = relative.chars().collect();
    fn matches(
        pattern: &[char],
        path: &[char],
        i: usize,
        j: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(found) = memo.get(&(i, j)) {
            return *found;
        }
        let found = match pattern.get(i) {
            None => j == path.len(),
            Some('*') if pattern.get(i + 1) == Some(&'*') => {
                if pattern.get(i + 2) == Some(&'/') {
                    matches(pattern, path, i + 3, j, memo)
                        || (j..path.len()).any(|end| {
                            path[end] == '/' && matches(pattern, path, i + 3, end + 1, memo)
                        })
                } else {
                    matches(pattern, path, i + 2, j, memo)
                        || (j < path.len() && matches(pattern, path, i, j + 1, memo))
                }
            }
            Some('*') => {
                matches(pattern, path, i + 1, j, memo)
                    || (path.get(j).is_some_and(|ch| *ch != '/')
                        && matches(pattern, path, i, j + 1, memo))
            }
            Some('?') => {
                path.get(j).is_some_and(|ch| *ch != '/')
                    && matches(pattern, path, i + 1, j + 1, memo)
            }
            Some(ch) => path.get(j) == Some(ch) && matches(pattern, path, i + 1, j + 1, memo),
        };
        memo.insert((i, j), found);
        found
    }
    matches(&pattern, &relative, 0, 0, &mut HashMap::new())
}

async fn publish(client: &Client, publications: Vec<(Url, Option<i32>, Vec<Diagnostic>)>) {
    for (uri, version, diagnostics) in publications {
        client.publish_diagnostics(uri, diagnostics, version).await;
    }
}

enum WorkspaceStatusChanged {}
impl notification::Notification for WorkspaceStatusChanged {
    type Params = Value;
    const METHOD: &'static str = "dynare/workspaceStatusChanged";
}

enum WorkspaceDependenciesChanged {}
impl notification::Notification for WorkspaceDependenciesChanged {
    type Params = Value;
    const METHOD: &'static str = DEPENDENCY_NOTIFICATION;
}

async fn send_status(client: &Client, state: &Mutex<Inner>) {
    let status = {
        let inner = state.lock().unwrap_or_else(|e| e.into_inner());
        inner.workspace_checks.notifications.then(|| {
            inner
                .workspace_checks
                .status(inner.settings.workspace_diagnostics, &inner.workspace)
        })
    };
    if let Some(status) = status {
        client
            .send_notification::<WorkspaceStatusChanged>(status)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A slow root must not block a ready sibling. If several are ready,
    // an older check must not wait behind each newly filled slot.
    #[tokio::test]
    async fn ready_checks_keep_their_original_priority_and_root() {
        for slow in [None, Some(0), Some(1), Some(2)] {
            let (resume, wait) = tokio::sync::watch::channel(false);
            let mut running = Vec::new();
            for i in 0..3 {
                let mut gate = wait.clone();
                let task = tokio::spawn(async move {
                    if slow == Some(i) {
                        gate.changed().await.unwrap();
                    }
                    Err(format!("root {i}"))
                });
                let key = CheckKey {
                    epoch: 0,
                    generation: i,
                    root: Url::parse(&format!("untitled:{i}.mod")).unwrap(),
                    overlays: HashMap::new(),
                };
                running.push(RunningCheck { key, task });
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                while running
                    .iter()
                    .any(|job| Some(job.key.generation) != slow && !job.task.is_finished())
                {
                    tokio::task::yield_now().await;
                }
                for expected in (0..3).filter(|&i| Some(i) != slow).chain(slow) {
                    if Some(expected) == slow {
                        resume.send(true).unwrap();
                    }
                    let Work::Finished(key, Err(message)) = next_result(&mut running).await else {
                        panic!("missing check result");
                    };
                    assert_eq!(key.generation, expected);
                    assert_eq!(message, format!("root {expected}"));
                }
            })
            .await
            .expect("a slower root blocked a ready result");
            assert!(running.is_empty());
        }
    }

    // All jobs can finish while publication is blocked. Replacing one
    // generation must retire only its result, even if others finish first.
    #[tokio::test]
    async fn requeued_workspace_checks_cannot_publish_a_superseded_generation() {
        for mask in [1, 2, 5, 7] {
            let (service, _socket) = super::super::new_service();
            let server = service.inner();
            let output = server.output_gate.lock().await;
            let roots: Vec<_> = (0..3)
                .map(|i| Url::parse(&format!("untitled:parallel-{i}.mod")).unwrap())
                .collect();
            {
                let mut inner = server.lock_inner();
                inner.workspace_checks.parallel = true;
                inner.workspace_checks.initialized = true;
                inner.workspace_checks.discovery = "complete";
                for root in &roots {
                    inner
                        .workspace
                        .update_document(root.as_str(), "var y; model; y=missing; end;");
                    inner
                        .workspace_checks
                        .roots
                        .insert(root.clone(), RootEntry::pending());
                }
            }
            server.kick_workspace();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !server
                    .lock_inner()
                    .workspace_checks
                    .roots
                    .values()
                    .any(|e| e.state == "checking")
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("checks started");
            {
                let mut inner = server.lock_inner();
                for (i, root) in roots.iter().enumerate() {
                    if mask & (1 << i) != 0 {
                        inner
                            .workspace
                            .update_document(root.as_str(), "var y; model; y=0; end;");
                        let entry = inner.workspace_checks.roots.get_mut(root).unwrap();
                        let old = entry.cancellation.clone();
                        entry.queue(Duration::ZERO);
                        assert!(old.is_none_or(|flag| flag.load(Ordering::Relaxed)));
                    }
                }
            }
            drop(output);
            tokio::time::timeout(Duration::from_secs(5), async {
                while server.lock_inner().workspace_checks.worker_running {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("checks retired");
            let inner = server.lock_inner();
            assert!(inner.workspace_checks.finished());
            assert_eq!(inner.workspace_checks.completed_jobs, roots.len() as u64);
            for (i, root) in roots.iter().enumerate() {
                let entry = &inner.workspace_checks.roots[root];
                assert_eq!(entry.state, "checked", "{root} {:?}", entry.failure);
                assert_eq!(entry.errors == 0, mask & (1 << i) != 0, "{mask} {root}");
            }
        }
    }

    // A closed-root batch must expose its current diagnostics to every
    // reader even if the next check stalls. A newer result supersedes an
    // earlier one before either is pushed to the client.
    #[tokio::test]
    async fn closed_reports_share_publication_until_a_reader_or_deadline() {
        use tower_lsp::LanguageServer;
        use tower_lsp::lsp_types::*;
        for reader in ["document", "workspace", "fix", "timer", "cancel"] {
            let (service, _socket) = super::super::new_service();
            let server = service.inner();
            let path = std::env::temp_dir().join(format!(
                "dygnosis-routing-{}-{reader}.mod",
                std::process::id()
            ));
            let root = Url::from_file_path(&path).unwrap();
            let mut note = None;
            for suffix in ["", "end;\n", "% still missing end\n"] {
                std::fs::write(&path, format!("var y;\nmodel;\ny=0;\n{suffix}")).unwrap();
                let mut checked = compute(&root, Workspace::new(), None).unwrap();
                note = checked.report.routes.get(&root).and_then(|rows| {
                    rows.iter()
                        .find(|row| row.diagnostic.fix.is_some())
                        .map(|row| row.lsp_diagnostic.clone())
                });
                let mut inner = server.lock_inner();
                inner
                    .workspace
                    .adopt_root_analysis(root.as_str(), checked.workspace.take().unwrap());
                inner.reports.insert(root.clone(), checked.report);
                let sent = server.workspace_publications(&mut inner, &root, false);
                assert!(
                    sent.is_empty(),
                    "published an intermediate result for {reader}"
                );
                assert!(!inner.published.contains_key(&root));
            }
            let note = note.expect("the missing end must still have a fix");
            let document = TextDocumentIdentifier { uri: root.clone() };
            match reader {
                "document" => {
                    let response = server
                        .diagnostic(DocumentDiagnosticParams {
                            text_document: document,
                            identifier: None,
                            previous_result_id: None,
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap();
                    let response = serde_json::to_value(response).unwrap();
                    assert!(response["items"].as_array().unwrap().contains(&json!(note)));
                }
                "workspace" => {
                    let response = server
                        .workspace_diagnostic(WorkspaceDiagnosticParams {
                            identifier: None,
                            previous_result_ids: vec![],
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap();
                    let response = serde_json::to_value(response).unwrap();
                    assert!(
                        response["items"][0]["items"]
                            .as_array()
                            .unwrap()
                            .contains(&json!(note))
                    );
                }
                "fix" => {
                    let actions = server
                        .code_action(CodeActionParams {
                            text_document: document,
                            range: note.range,
                            context: CodeActionContext {
                                diagnostics: vec![note.clone()],
                                only: Some(vec![CodeActionKind::QUICKFIX]),
                                trigger_kind: Some(CodeActionTriggerKind::AUTOMATIC),
                            },
                            work_done_progress_params: Default::default(),
                            partial_result_params: Default::default(),
                        })
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(actions.iter().any(|a| matches!(a,
                        CodeActionOrCommand::CodeAction(action) if action.edit.is_some())));
                }
                "cancel" => {
                    server.workspace_command("dynare/cancelWorkspace").await;
                }
                _ => {
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while !server.lock_inner().published.contains_key(&root) {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    })
                    .await
                    .expect("no publication while next check is busy");
                }
            }
            assert!(
                server.lock_inner().published[&root]
                    .visible()
                    .any(|row| row == &note)
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    // A timer already waiting on output must not restore a superseded
    // error or delay a waiting reader once another merge has cleared it.
    #[tokio::test]
    async fn immediate_clear_retires_a_waiting_closed_root_batch() {
        let root = Url::parse("untitled:repair.mod").unwrap();
        let check = |text: &str| {
            let mut workspace = Workspace::new();
            workspace.update_document(root.as_str(), text);
            compute(&root, workspace, None).unwrap().report
        };
        let error = check("var y; model; y=unknown; end;");
        let repaired = check("var y; model; y=1; end;");
        let mut fresh = Inner::default();
        fresh.reports.insert(root.clone(), Arc::clone(&repaired));
        let expected = fresh.merge_diagnostics(Some(&root));
        let has_unknown = |note: &Diagnostic| {
            note.code == Some(tower_lsp::lsp_types::NumberOrString::String("E020".into()))
        };
        assert!(!fresh.published[&root].visible().any(has_unknown));
        let (service, _socket) = super::super::new_service();
        let server = service.inner();
        for count in [1, 4, 11] {
            let gate = server.output_gate.lock().await;
            {
                let mut inner = server.lock_inner();
                inner.reports.insert(root.clone(), Arc::clone(&error));
                let pushed = server.workspace_publications(&mut inner, &root, true);
                assert!(
                    pushed
                        .iter()
                        .any(|(_, _, rows)| rows.iter().any(has_unknown))
                );
                for _ in 0..count {
                    assert!(
                        server
                            .workspace_publications(&mut inner, &root, false)
                            .is_empty()
                    );
                }
            }
            let read = server.flush_workspace_publication();
            tokio::pin!(read);
            tokio::select! {
                biased;
                _ = &mut read => panic!("reader did not wait for the closed reports"),
                _ = tokio::task::yield_now() => {}
            }
            {
                let mut inner = server.lock_inner();
                inner.reports.insert(root.clone(), Arc::clone(&repaired));
                let updates = server.workspace_publications(&mut inner, &root, true);
                assert_eq!(updates, expected);
            }
            tokio::time::timeout(Duration::from_secs(1), read)
                .await
                .unwrap();
            drop(gate);
            let _after_timer = server.output_gate.lock().await;
            assert_eq!(
                server.pull_items(&root),
                fresh.published[&root].diagnostics()
            );
        }
    }

    #[test]
    fn polling_status_without_choices_never_opens_every_model_path() {
        // Frequent status requests used to block editor work on one native
        // path resolution per model even without a single configuration.
        use crate::engine::analysis_configuration::AnalysisConfiguration;
        use crate::engine::workspace::include_resolver::PATH_LOOKUPS;

        let mut state = WorkspaceCheckState::default();
        let mut workspace = Workspace::new();
        for (index, name) in ["a.mod", "β #1.mod", "sub dir/z.mod"].iter().enumerate() {
            let uri = Url::from_file_path(std::env::temp_dir().join("status").join(name)).unwrap();
            state.roots.insert(uri.clone(), RootEntry::pending());
            workspace.update_document(uri.as_str(), "var y; model; y=0; end;");
            for label in [None, Some("Scenario"), Some("Renamed"), None] {
                let choices = AnalysisConfiguration {
                    name: label.map(str::to_owned),
                    ..Default::default()
                };
                workspace
                    .set_root_analysis_configuration(uri.as_str(), choices)
                    .unwrap();
                PATH_LOOKUPS.with(|count| count.set(0));
                let status = state.status(true, &workspace);
                if label.is_none() {
                    assert_eq!(PATH_LOOKUPS.with(std::cell::Cell::get), 0);
                }
                let roots = status["roots"].as_array().unwrap();
                assert_eq!(roots.len(), index + 1);
                for root in roots {
                    let expected = label.filter(|_| root["root_uri"] == uri.as_str());
                    assert_eq!(root["analysis"]["name"].as_str(), expected);
                }
            }
        }
    }

    #[test]
    fn newer_discovery_request_keeps_the_previous_completed_walk_pending() {
        // Guards a watched-file event arriving during a walk: committing that
        // older walk cannot announce completion before the queued walk runs.
        let state = WorkspaceCheckState {
            discovery: "complete",
            discovery_requested: true,
            ..Default::default()
        };
        assert_eq!(state.status(true, &Workspace::new())["complete"], false);
        assert!(!state.finished());
    }

    // Recheck never consumes a previous report. Keeping every old report
    // until its own replacement arrives holds a second archive in memory.
    #[test]
    fn forced_workspace_pass_releases_reports_that_cannot_be_reused() {
        let folder = std::env::temp_dir().join("dygnosis-recheck-storage");
        let mut inner = Inner::default();
        inner
            .settings
            .set_folders(vec![tower_lsp::lsp_types::WorkspaceFolder {
                uri: Url::from_directory_path(&folder).unwrap(),
                name: "archive".into(),
            }]);
        let mut earlier = Vec::new();
        for name in ["a.mod", "space #2.mod", "β.mod"] {
            let root = Url::from_file_path(folder.join(name)).unwrap();
            let mut workspace = Workspace::new();
            workspace.update_document(root.as_str(), "var y; model; y=unknown; end;");
            let check = compute(&root, workspace, None).unwrap();
            assert!(check.complete);
            earlier.push(Arc::downgrade(&check.report));
            inner
                .workspace_checks
                .roots
                .insert(root.clone(), RootEntry::pending());
            inner.commit_document_check(&root, check);
            let entry = inner.workspace_checks.roots.get_mut(&root).unwrap();
            entry.queue(TYPING_PAUSE);
            inner.reports.remove(&root);
            assert!(
                earlier.last().unwrap().upgrade().is_some(),
                "lost ordinary reuse"
            );
        }
        inner.workspace_reconfigure(true);
        for entry in inner.workspace_checks.roots.values() {
            assert!(entry.selected && entry.force && entry.due.is_some());
            assert!(!entry.dependencies.is_empty(), "lost input watches");
        }
        assert!(
            earlier.iter().all(|report| report.upgrade().is_none()),
            "kept reports for forced checks"
        );
    }

    #[test]
    fn reused_document_report_does_not_consume_explicit_workspace_recheck() {
        // Guards a save job captured before Recheck satisfying that forced
        // request entirely from a cached diagnostic report.
        let root = Url::parse("untitled:forced-recheck.mod").unwrap();
        let mut workspace = Workspace::new();
        workspace.update_document(root.as_str(), "var y; model; y=0; end;");
        let first = compute(&root, workspace, None).unwrap();
        let prior = CachedReport::capture(Arc::clone(&first.report)).unwrap();
        let workspace = first.workspace.unwrap();
        let reused = compute(&root, workspace, Some(prior)).unwrap();
        assert!(reused.reused);
        let mut inner = Inner::default();
        inner
            .workspace_checks
            .roots
            .insert(root.clone(), RootEntry::pending());
        inner.commit_document_check(&root, reused);
        let entry = &inner.workspace_checks.roots[&root];
        assert!(entry.force && entry.due.is_some());
        assert_eq!(inner.workspace_checks.completed_jobs, 0);
        assert!(inner.reports.contains_key(&root));
    }

    #[test]
    fn successful_nested_discovery_removes_deleted_includes_despite_parent_failure() {
        let folder = Url::from_file_path(std::env::temp_dir().join("workspace-parent")).unwrap();
        let nested =
            Url::from_file_path(std::env::temp_dir().join("workspace-parent/models")).unwrap();
        let old = Url::from_file_path(std::env::temp_dir().join("workspace-parent/models/old.inc"))
            .unwrap();
        let retained =
            Url::from_file_path(std::env::temp_dir().join("workspace-parent/sibling/kept.inc"))
                .unwrap();
        let current =
            Url::from_file_path(std::env::temp_dir().join("workspace-parent/models/current.inc"))
                .unwrap();
        let mut state = WorkspaceCheckState::default();
        state.include_files.extend([old.clone(), retained.clone()]);
        state.update_include_files(
            BTreeSet::from([current.clone()]),
            &[folder.clone(), nested],
            &[folder],
        );
        assert_eq!(state.include_files, BTreeSet::from([retained, current]));
        assert!(!state.include_files.contains(&old));
    }

    #[test]
    fn folder_relative_globs() {
        assert!(glob_matches("**/*.mod", "root.mod"));
        assert!(glob_matches("**/*.mod", "a/b/root.mod"));
        assert!(glob_matches("generated/", "generated/sub/root.mod"));
        assert!(glob_matches("a/?oo.mod", "a/foo.mod"));
        assert!(!glob_matches("*.mod", "a/root.mod"));
        assert!(!glob_matches("archive/**", "archives/root.mod"));
        assert!(!glob_matches("**/foo.mod", "notfoo.mod"));
        assert!(glob_matches("a/?oo.mod", "a/žoo.mod"));
    }

    #[test]
    fn proven_dependency_selection_and_unknown_fallback_survive_cache_clear() {
        let mut inner = Inner::default();
        inner.workspace_checks.discovery = "complete";
        let changed = Url::from_file_path(std::env::temp_dir().join("dependency.any")).unwrap();
        let dependent = Url::from_file_path(std::env::temp_dir().join("dependent.mod")).unwrap();
        let unrelated = Url::from_file_path(std::env::temp_dir().join("unrelated.mod")).unwrap();
        let unknown = Url::from_file_path(std::env::temp_dir().join("unknown.mod")).unwrap();
        for root in [&dependent, &unrelated, &unknown] {
            let mut entry = RootEntry::pending();
            entry.due = None;
            entry.state = "checked";
            entry.proven = *root != unknown;
            inner.workspace_checks.roots.insert(root.clone(), entry);
        }
        inner
            .workspace_checks
            .roots
            .get_mut(&dependent)
            .unwrap()
            .dependencies
            .insert(normalize_uri(changed.as_str()));
        inner.bound_workspace_cache();
        inner.workspace_changed(&changed, false);
        assert!(inner.workspace_checks.roots[&dependent].due.is_some());
        assert!(inner.workspace_checks.roots[&unknown].due.is_some());
        assert!(inner.workspace_checks.roots[&unrelated].due.is_none());
        assert!(
            inner
                .workspace_checks
                .owners_for_key(&normalize_uri(changed.as_str()))
                .is_empty(),
            "search candidates do not imply include ownership"
        );
    }

    #[test]
    fn an_edit_matches_the_stored_root_identity() {
        let mut inner = Inner::default();
        inner.workspace_checks.discovery = "complete";
        let edited = Url::from_file_path(std::env::temp_dir().join("edited-root.mod")).unwrap();
        let other = Url::from_file_path(std::env::temp_dir().join("quiet-root.mod")).unwrap();
        for root in [&edited, &other] {
            let mut entry = RootEntry::pending();
            entry.due = None;
            entry.state = "checked";
            entry.proven = true;
            entry.identity = normalize_uri(root.as_str());
            inner.workspace_checks.roots.insert(root.clone(), entry);
        }
        inner.workspace_changed(&edited, false);
        assert!(inner.workspace_checks.roots[&edited].due.is_some());
        assert!(inner.workspace_checks.roots[&other].due.is_none());
        assert_eq!(
            inner.workspace_checks.roots[&edited].identity,
            normalize_uri(edited.as_str())
        );
    }

    #[test]
    fn stored_identity_selects_include_owners_and_skips_the_file_itself() {
        let mut inner = Inner::default();
        let owner = Url::from_file_path(std::env::temp_dir().join("owner-root.mod")).unwrap();
        let include = Url::from_file_path(std::env::temp_dir().join("shared.inc")).unwrap();
        let key = normalize_uri(include.as_str());
        let mut owner_entry = RootEntry::pending();
        owner_entry.due = None;
        owner_entry.state = "checked";
        owner_entry.revision = Some("checked-owner".into());
        owner_entry.identity = normalize_uri(owner.as_str());
        owner_entry.owner_files.insert(key.clone());
        let mut self_entry = RootEntry::pending();
        self_entry.due = None;
        self_entry.state = "checked";
        self_entry.revision = Some("checked-include".into());
        self_entry.identity = key;
        self_entry
            .owner_files
            .insert(normalize_uri(include.as_str()));
        inner
            .workspace_checks
            .roots
            .insert(owner.clone(), owner_entry);
        inner
            .workspace_checks
            .roots
            .insert(include.clone(), self_entry);
        assert_eq!(
            inner
                .workspace_checks
                .owners_for_key(&normalize_uri(include.as_str())),
            vec![owner]
        );
    }

    #[test]
    fn a_matching_stored_identity_keeps_the_existing_root() {
        let root = Url::from_file_path(std::env::temp_dir().join("kept-root.mod")).unwrap();
        let walked = Url::from_file_path(std::env::temp_dir().join("walked-root.mod")).unwrap();
        let mut entry = RootEntry::pending();
        entry.identity = "stored-key".to_string();
        let mut existing = BTreeMap::new();
        existing.insert(root.clone(), entry);
        let bound = bind_discovered_roots(
            &existing,
            &HashMap::new(),
            vec![(walked.clone(), "stored-key".to_string(), true)],
        );
        assert_eq!(bound.len(), 1);
        assert!(bound.contains_key(&root));
        assert_eq!(bound[&root].0, "stored-key");
    }

    #[cfg(windows)]
    #[test]
    fn a_stale_root_identity_stays_bound_to_its_case_alias() {
        let path =
            std::env::temp_dir().join(format!("dygnosis-stale-{}-root.mod", std::process::id()));
        let alias_path =
            path.with_file_name(format!("dygnosis-stale-{}-ROOT.mod", std::process::id()));
        let root = Url::from_file_path(&path).unwrap();
        let alias = Url::from_file_path(&alias_path).unwrap();
        let key = normalize_uri(root.as_str());
        assert_eq!(key, normalize_uri(alias.as_str()));
        let mut entry = RootEntry::pending();
        entry.identity = "stale-root-identity".to_string();
        entry.proven = true;
        entry.due = None;
        entry.state = "checked";
        let mut existing = BTreeMap::new();
        existing.insert(alias.clone(), entry);
        let bound =
            bind_discovered_roots(&existing, &HashMap::new(), vec![(root, key.clone(), true)]);
        assert_eq!(bound.len(), 1);
        assert!(bound.contains_key(&alias));
        assert_eq!(bound[&alias].0, key);
    }

    #[cfg(windows)]
    #[test]
    fn a_case_alias_reuses_the_stored_root_identity() {
        let mut inner = Inner::default();
        let path =
            std::env::temp_dir().join(format!("dygnosis-identity-{}-root.mod", std::process::id()));
        let alias_path =
            path.with_file_name(format!("dygnosis-identity-{}-ROOT.mod", std::process::id()));
        let root = Url::from_file_path(&path).unwrap();
        let alias = Url::from_file_path(&alias_path).unwrap();
        let key = normalize_uri(root.as_str());
        assert_eq!(key, normalize_uri(alias.as_str()));
        let mut entry = RootEntry::pending();
        entry.due = None;
        entry.state = "checked";
        entry.proven = true;
        entry.identity = key.clone();
        inner.workspace_checks.roots.insert(root.clone(), entry);
        inner.reports.insert(
            root.clone(),
            Arc::new(RootReport {
                root: root.clone(),
                routes: HashMap::new(),
                revision: String::new(),
                errors: 0,
                warnings: 0,
                incomplete_cause: None,
                reusable: false,
                stamps: InputStamps::new(),
                owner_files: HashSet::new(),
            }),
        );
        inner.align_workspace_root(&alias, &normalize_uri(alias.as_str()));
        assert_eq!(inner.workspace_checks.roots.len(), 1);
        assert!(inner.workspace_checks.roots.contains_key(&alias));
        assert!(!inner.reports.contains_key(&root));
        assert!(inner.workspace_checks.is_selected(&alias));
        assert!(inner.workspace_checks.is_selected(&root));
        assert!(inner.workspace_checks.roots[&alias].due.is_some());
        inner.workspace_checks.roots.get_mut(&alias).unwrap().due = None;
        inner.workspace_checks.roots.get_mut(&alias).unwrap().proven = true;
        inner.workspace_checks.roots.get_mut(&alias).unwrap().state = "checked";
        inner.workspace_changed(&alias, false);
        assert!(inner.workspace_checks.roots[&alias].due.is_some());
    }

    #[test]
    fn editor_uses_one_fresh_identity_per_context_and_settings_lookup() {
        use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
        // A common case is an open model without any owner. Neither a
        // tracked root nor an unrelated open document needs resolving then.
        for name in ["simple.mod", "two #.mod", "目录/λ %.mod"] {
            let path = std::env::temp_dir()
                .join("dygnosis editor paths")
                .join(name);
            let root = Url::from_file_path(path).unwrap();
            let mut inner = Inner::default();
            inner.tracked_roots.insert(root.clone(), "root".into());
            for i in 0..8 {
                let other = root.join(&format!("other{i}.mod")).unwrap();
                inner.tracked_roots.insert(other, format!("other{i}"));
            }
            for _ in 0..2 {
                PATH_LOOKUPS.set(0);
                assert_eq!(inner.context_roots(&root), std::slice::from_ref(&root));
                let context = PATH_LOOKUPS.get();
                PATH_LOOKUPS.set(0);
                let settings = inner.prepare_root(&root);
                let settings_lookups = PATH_LOOKUPS.get();
                assert!(settings.search_paths.is_empty());
                assert_eq!((context, settings_lookups), (1, 1), "{root}");
            }
        }
    }

    #[test]
    fn worker_checks_one_revision_and_revalidates_each_input_at_publication() {
        use crate::engine::workspace::include_resolver::PATH_LOOKUPS;
        use crate::engine::workspace::{INPUT_FILE_READS, INPUT_REVISION_CHECKS};
        // The worker used to repeat acquisition inside the diagnostic pass.
        // Its receipts cannot survive a later edit, including a helper edit.
        for name in ["main.mod", "main #2.mod", "目录/λ %.mod"] {
            let path = std::env::temp_dir().join("dygnosis check paths").join(name);
            let root = Url::from_file_path(&path).unwrap();
            let child = Url::from_file_path(path.with_file_name("piece.inc")).unwrap();
            let mut workspace = Workspace::new();
            workspace.update_document(
                root.as_str(),
                "var y;\nmodel;\n@#include \"piece.inc\"\nend;",
            );
            workspace.update_document(child.as_str(), "y=1;\n");
            workspace.set_root_search_paths(root.as_str(), Vec::new());
            INPUT_REVISION_CHECKS.set(0);
            INPUT_FILE_READS.set(0);
            PATH_LOOKUPS.set(0);
            let checked = compute(&root, workspace, None).unwrap();
            let reads = INPUT_FILE_READS.get();
            let aliases = PATH_LOOKUPS.get();
            assert!(checked.current && checked.complete);
            assert_eq!(
                INPUT_REVISION_CHECKS.get(),
                1,
                "{root}, {reads} reads and {aliases} path lookups"
            );
            assert_eq!(reads, 2 * checked.report.stamps.keys().count(), "{root}");
            assert!(aliases <= 8, "{root} needed {aliases} independent lookups");
            let mut workspace = checked.workspace.unwrap();
            workspace.update_document(child.as_str(), "y=2;\n");
            let updated = compute(
                &root,
                workspace,
                CachedReport::capture(checked.report.clone()),
            )
            .unwrap();
            assert!(updated.current && !updated.reused);
            assert_ne!(updated.report.revision, checked.report.revision);
        }
    }

    #[test]
    fn a_missing_root_is_an_infrastructure_failure() {
        let uri = Url::from_file_path(
            std::env::temp_dir().join(format!("dygnosis-absent-{}-root.mod", std::process::id())),
        )
        .unwrap();
        assert!(
            compute(&uri, Workspace::new(), None)
                .err()
                .expect("failure")
                .contains("Cannot read root model")
        );
    }
}
