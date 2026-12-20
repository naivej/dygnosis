//! Shared facts derived from the retained model.

use std::sync::{Arc, Mutex};

use crate::engine::language::model::Model;

pub mod assignment_values;
pub(crate) mod equation_selection;
pub mod equations;
pub(crate) mod folding;
pub mod model_info;
pub mod model_locals;
pub(crate) mod named_callbacks;
pub(crate) mod source_inventory;
pub(crate) mod symbols;
pub mod timing;

/// Standalone models are mutable. Only the workspace's immutable Arc may
/// retain analysis, and even a clone made through Arc::make_mut starts empty.
#[derive(Debug)]
pub(crate) struct SnapshotCache<T>(Option<Mutex<Option<Arc<T>>>>);

impl<T> Default for SnapshotCache<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> Clone for SnapshotCache<T> {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl<T> SnapshotCache<T> {
    pub(crate) fn enable(&mut self) {
        self.0.get_or_insert_default();
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.0.is_some()
    }

    /// An editor undo can keep an already completed check. Never wait here
    /// for a worker still checking the previous document generation.
    pub(crate) fn completed(&self) -> Option<Self> {
        let ready = self.0.as_ref()?.try_lock().ok()?;
        Some(Self(Some(Mutex::new(Some(Arc::clone(ready.as_ref()?))))))
    }

    /// Only the exclusive owner of a transferred syntax tree can keep a
    /// subset of its answers after an edit.
    pub(crate) fn retain_if(&mut self, keep: impl FnOnce(&T) -> bool) {
        if let Some(cache) = &mut self.0 {
            let result = cache.get_mut().unwrap_or_else(|error| error.into_inner());
            if let Some(value) = result
                && !keep(value)
            {
                *result = None;
            }
        }
    }

    pub(crate) fn get_or_compute(&self, compute: impl FnOnce() -> T) -> Arc<T> {
        self.get_or_compute_if(compute, |_| true)
    }

    pub(crate) fn get_or_compute_if(
        &self,
        compute: impl FnOnce() -> T,
        retain: impl FnOnce(&T) -> bool,
    ) -> Arc<T> {
        let Some(cache) = &self.0 else {
            return Arc::new(compute());
        };
        let mut state = cache.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(result) = &*state {
            return Arc::clone(result);
        }
        let result = Arc::new(compute());
        // A cancelled check may return empty receipts. Let another request retry.
        if !crate::engine::control::cancelled() && retain(&result) {
            *state = Some(Arc::clone(&result));
        }
        result
    }
}

pub(crate) fn snapshot(mut model: Model) -> Arc<Model> {
    // A fresh parse or clone starts without cached answers. The parser
    // can also transfer an exclusive tree with a subset still valid.
    model.direct_declarations.enable();
    model.callbacks.enable();
    model.parse_diagnostics.enable();
    model.timing_analysis.enable();
    model.companion_sites.enable();
    Arc::new(model)
}
