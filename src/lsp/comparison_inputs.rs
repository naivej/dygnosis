//! Retain pinned Git trees between include requests and revalidate a captured
//! comparison's source union without changing the live configuration.

use super::*;
use crate::engine::comparison::compare_snapshots::{
    GitTree, MAX_SNAPSHOT_FILES, MAX_SNAPSHOT_SOURCE_BYTES, SnapshotCompareRequest, SnapshotInput,
};
use crate::engine::workspace::InputGuard;
use crate::engine::workspace::include_resolver::normalize_uri;
use std::collections::BTreeMap;

// A second command argument opts into reusing just the pinned Git manifests.
// Keep no source bodies or live workspace state. Concurrent comparisons can
// evict this slot, in which case the client still has its original inputs.
#[derive(Default)]
pub(super) struct PendingTrees(Mutex<Option<(String, Trees)>>);

pub(super) struct Trees {
    before: Option<BoundTree>,
    after: Option<BoundTree>,
}

struct BoundTree {
    input_id: String,
    repository: String,
    commit: String,
    root: String,
    tree: GitTree,
}

impl BoundTree {
    fn take(input: &mut SnapshotInput) -> Option<Self> {
        let SnapshotInput::Git(input) = input else {
            return None;
        };
        Some(Self {
            input_id: input.input_id.clone(),
            repository: input.repository_uri.clone(),
            commit: input.commit.clone(),
            root: input.root_file.clone(),
            tree: GitTree::take(input),
        })
    }

    fn matches(saved: Option<&Self>, current: &SnapshotInput) -> bool {
        match (saved, current) {
            (None, SnapshotInput::Working { .. }) => true,
            (Some(saved), SnapshotInput::Git(input)) => {
                input.manifest.is_empty()
                    && saved.input_id == input.input_id
                    && saved.repository == input.repository_uri
                    && saved.commit == input.commit
                    && saved.root == input.root_file
            }
            _ => false,
        }
    }
}

impl Trees {
    pub(super) fn before(&self) -> Option<&GitTree> {
        self.before.as_ref().map(|saved| &saved.tree)
    }

    pub(super) fn after(&self) -> Option<&GitTree> {
        self.after.as_ref().map(|saved| &saved.tree)
    }
}

impl PendingTrees {
    pub(super) fn acquire(
        &self,
        request: &mut SnapshotCompareRequest,
        reuse: Option<&str>,
    ) -> Option<Trees> {
        let Some(id) = reuse else {
            return Some(Trees {
                before: BoundTree::take(&mut request.before),
                after: BoundTree::take(&mut request.after),
            });
        };
        let (_, trees) = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|(key, _)| key == id)?;
        (BoundTree::matches(trees.before.as_ref(), &request.before)
            && BoundTree::matches(trees.after.as_ref(), &request.after))
        .then_some(trees)
    }

    pub(super) fn retain(&self, trees: Trees) -> Option<String> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut bytes = 0usize;
        for saved in [&trees.before, &trees.after].into_iter().flatten() {
            bytes = bytes
                .saturating_add(saved.tree.retained_bytes()?)
                .saturating_add(saved.input_id.capacity())
                .saturating_add(saved.repository.capacity())
                .saturating_add(saved.commit.capacity())
                .saturating_add(saved.root.capacity());
        }
        if bytes > 16 * 1024 * 1024 {
            return None;
        }
        let id = format!("{:x}", NEXT.fetch_add(1, Ordering::Relaxed));
        let previous = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace((id.clone(), trees));
        drop(previous);
        Some(id)
    }
}

pub(super) fn validate(inner: &Inner, arguments: &[Value]) -> Value {
    let refusal = |code: &str, message: &str| json!({"code":code,"error":message});
    let Some(inputs) = arguments
        .first()
        .and_then(|arg| arg.get("inputs"))
        .and_then(Value::as_array)
        .filter(|inputs| inputs.len() == 2)
    else {
        return refusal(
            "INVALID_ARGUMENTS",
            "Provide both captured comparison inputs before using their source links.",
        );
    };
    let mut guards = BTreeMap::<String, InputGuard>::new();
    let mut bytes = 0usize;
    for input in inputs {
        if input["kind"] == "git" {
            continue;
        }
        if input["kind"] != "working" {
            return refusal(
                "INVALID_ARGUMENTS",
                "The comparison input kind is unsupported. Refresh Model Diff.",
            );
        }
        let Some(root) = input
            .get("root_uri")
            .and_then(Value::as_str)
            .and_then(|root| Url::parse(root).ok())
            .filter(is_model_root)
        else {
            return refusal(
                "INVALID_ARGUMENTS",
                "The captured Working input lacks its model root. Refresh Model Diff.",
            );
        };
        let Some(rows) = input
            .get("guards")
            .and_then(Value::as_array)
            .filter(|rows| !rows.is_empty() && rows.len() <= MAX_SNAPSHOT_FILES)
        else {
            return refusal(
                "CAPTURE_LIMIT",
                "The captured source guards are missing or exceed the comparison file allowance. Refresh Model Diff.",
            );
        };
        let root_key = normalize_uri(root.as_str());
        let mut root_guarded = false;
        for row in rows {
            let Ok(guard) = serde_json::from_value::<InputGuard>(row.clone()) else {
                return refusal(
                    "INVALID_ARGUMENTS",
                    "A captured source guard is invalid. Refresh Model Diff.",
                );
            };
            root_guarded |= guard.file == root_key;
            if let Some(previous) = guards.get(&guard.file) {
                if *previous != guard {
                    return json!({"schema_version":1,"current":false,"cause":{"code":"INPUT_CHANGED","message":"The comparison sides do not share the same captured source. Refresh Model Diff."}});
                }
                continue;
            }
            bytes = bytes
                .saturating_add(guard.file.len())
                .saturating_add(guard.length.unwrap_or(0).min(usize::MAX as u64) as usize);
            if guards.len() >= MAX_SNAPSHOT_FILES || bytes > MAX_SNAPSHOT_SOURCE_BYTES {
                return refusal(
                    "CAPTURE_LIMIT",
                    "The captured source union exceeds the comparison allowance. Refresh Model Diff with fewer or smaller sources.",
                );
            }
            guards.insert(guard.file.clone(), guard);
        }
        if !root_guarded {
            return refusal(
                "INVALID_ARGUMENTS",
                "The captured source guards do not include their model root. Refresh Model Diff.",
            );
        }
    }
    let current = inner
        .workspace
        .source_guards_are_current(&guards.into_values().collect::<Vec<_>>());
    if current {
        json!({"schema_version":1,"current":true})
    } else {
        json!({"schema_version":1,"current":false,"cause":{"code":"INPUT_CHANGED","message":"A captured source or include lookup changed. Refresh Model Diff before using its source links."}})
    }
}
