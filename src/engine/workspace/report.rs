//! A checked revision's expansion. Equal-width literal edits can share its
//! locations but never return another revision's text.
use super::{
    Workspace,
    model_map::{EquationOccurrence, SourceOccurrence, WrittenModelMap},
};
use crate::engine::language::expand::{DirectSources, EquationOrigin, ExpandReport, PreviewRow};
use crate::engine::language::macro_expand::MacroMessage;
use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Default)]
pub(crate) struct ReportSnapshot {
    layout: Arc<ExpandReport>,
    direct: Option<Arc<DirectSources>>,
    revised: Option<String>,
    full: OnceLock<Arc<ExpandReport>>,
}

impl ReportSnapshot {
    pub(crate) fn new(report: ExpandReport) -> Self {
        Self::captured(report, None)
    }

    pub(super) fn captured(report: ExpandReport, direct: Option<DirectSources>) -> Self {
        Self {
            layout: Arc::new(report),
            direct: direct.map(Arc::new),
            revised: None,
            full: OnceLock::new(),
        }
    }

    // The public Rust API and projections that require every source keep
    // their full owned shape. Other queries borrow the inspected rows.
    pub(crate) fn full(&self) -> &Arc<ExpandReport> {
        if self.revised.is_none() && self.direct.is_none() {
            return &self.layout;
        }
        self.full.get_or_init(|| {
            let mut report = self.layout.as_ref().clone();
            if let Some(edit) = &self.revised {
                report.effective_text.clone_from(edit);
            }
            if let Some(sources) = &self.direct {
                sources.fill(&mut report.model_map);
            }
            Arc::new(report)
        })
    }

    pub(crate) fn effective_text(&self) -> &str {
        self.revised
            .as_deref()
            .unwrap_or(&self.layout.effective_text)
    }

    pub(crate) fn model_map(&self) -> &WrittenModelMap {
        if self.direct.is_some() {
            &self.full().model_map
        } else {
            &self.layout.model_map
        }
    }

    pub(crate) fn equations(&self) -> &[EquationOccurrence] {
        &self.layout.model_map.equations
    }

    pub(crate) fn statement_count(&self) -> usize {
        self.direct
            .as_ref()
            .map_or(self.layout.model_map.statements.len(), |map| {
                map.statement_count()
            })
    }

    pub(crate) fn declaration_count(&self) -> usize {
        self.direct
            .as_ref()
            .map_or(self.layout.model_map.declarations.len(), |map| {
                map.declaration_count()
            })
    }

    pub(crate) fn statement(&self, index: usize) -> Option<Cow<'_, SourceOccurrence>> {
        if let Some(sources) = &self.direct
            && self.full.get().is_none()
        {
            return sources.statement(index).map(Cow::Owned);
        }
        self.model_map().statements.get(index).map(Cow::Borrowed)
    }

    pub(crate) fn declaration(&self, index: usize) -> Option<Cow<'_, SourceOccurrence>> {
        if let Some(sources) = &self.direct
            && self.full.get().is_none()
        {
            return sources.declaration(index).map(Cow::Owned);
        }
        self.model_map().declarations.get(index).map(Cow::Borrowed)
    }

    pub(crate) fn type_event(&self, index: usize) -> Option<Cow<'_, SourceOccurrence>> {
        if let Some(sources) = &self.direct
            && self.full.get().is_none()
        {
            return sources.type_event(index).map(Cow::Owned);
        }
        self.model_map()
            .type_events
            .iter()
            .find(|(id, _)| *id == index)
            .map(|(_, s)| Cow::Borrowed(s))
    }

    pub(crate) fn map_complete(&self) -> bool {
        self.layout.model_map.complete
    }

    pub(crate) fn complete(&self) -> bool {
        self.layout.complete
    }

    pub(crate) fn navigation_complete(&self) -> bool {
        self.layout.navigation_complete
    }

    pub(crate) fn navigation(&self) -> &[PreviewRow] {
        &self.layout.navigation
    }

    pub(crate) fn origins(&self) -> &[EquationOrigin] {
        &self.layout.origins
    }

    pub(crate) fn n_equations(&self) -> usize {
        self.layout.n_equations
    }

    pub(crate) fn aggregate_origins(&self) -> &[EquationOrigin] {
        &self.layout.aggregate_origins
    }

    pub(crate) fn heterogeneous_origins(&self) -> &[Vec<EquationOrigin>] {
        &self.layout.heterogeneous_origins
    }

    pub(crate) fn macro_messages(&self) -> &[MacroMessage] {
        &self.layout.macro_messages
    }
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn inspecting_equations_keeps_one_path_for_unselected_plain_rows() {
    // A first diagnosis copied the root twice per declaration, statement,
    // type event and assignment. A later full report still needs every span,
    // file, anchor, frame and row from the public expansion.
    use crate::retained_memory::{Owner, Scope};
    for n in [3, 83, 311] {
        let names = (0..n).map(|i| format!("p{i}")).collect::<Vec<_>>();
        for newline in ["\n", "\r\n", "\r"] {
            let data = names
                .iter()
                .map(|name| format!("{name}=1;{newline}"))
                .collect::<String>();
            let text = format!(
                "% π{newline}var y; parameters {};{newline}{data}model; [name='row'] y=p0; end;",
                names.join(" ")
            );
            let bytes = |prefix: &str| {
                let root = format!("{prefix}root.mod");
                let make = || {
                    Workspace::overlay_documents(&std::collections::BTreeMap::from([(
                        root.clone(),
                        text.clone(),
                    )]))
                };
                let mut direct = make();
                let _ = direct.effective_model_snapshot(&root).unwrap();
                let expected = direct.expand_report_snapshot(&root).unwrap();
                let mut current = make();
                let _ = current.effective_model_snapshot(&root).unwrap();
                let owner = Owner::new();
                let snapshot = {
                    let _scope = Scope::enter(owner.clone());
                    current.capture_report(&root).unwrap()
                };
                let retained = owner.bytes();
                assert!(snapshot.complete() && snapshot.navigation_complete());
                assert_eq!(snapshot.navigation(), expected.navigation);
                assert_eq!(snapshot.effective_text(), expected.effective_text);
                let map = &expected.model_map;
                assert_eq!(snapshot.equations(), map.equations);
                assert_eq!(snapshot.statement_count(), map.statements.len());
                assert_eq!(snapshot.declaration_count(), map.declarations.len());
                for (index, statement) in map.statements.iter().enumerate() {
                    assert_eq!(snapshot.statement(index).as_deref(), Some(statement));
                }
                for (index, declaration) in map.declarations.iter().enumerate() {
                    assert_eq!(snapshot.declaration(index).as_deref(), Some(declaration));
                }
                for (index, event) in &map.type_events {
                    assert_eq!(snapshot.type_event(*index).as_deref(), Some(event));
                }
                assert!(snapshot.full.get().is_none());
                assert_eq!(snapshot.full(), &expected);
                assert!(Arc::ptr_eq(
                    snapshot.full(),
                    &current.expand_report_snapshot(&root).unwrap()
                ));
                retained
            };
            let short = bytes("");
            let long = bytes(&"nested/".repeat(24));
            assert!(
                long <= short + 16384,
                "{n} declarations retained {} additional path bytes",
                long.saturating_sub(short)
            );
        }
    }
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn report_layout_must_come_from_the_actual_edit_predecessor() {
    // Equal length and a matching root cannot establish equation identity.
    // Never use another capture's tags, even when all offsets coincide.
    use crate::engine::language::expand::MODEL_MAP_BUILDS;
    let root = "models/./draft.mod";
    for newline in ["\n", "\r\n", "\r"] {
        let make = |value: &str, name: &str| {
            let source = format!(
                "% β{newline}var y; parameters p; p = {value};{newline}model; [name='{name}'] y=p; end;"
            );
            Workspace::overlay_documents(&std::collections::BTreeMap::from([(
                root.to_owned(),
                source,
            )]))
        };
        let load = |ws: &mut Workspace| {
            let _ = ws.input_revision(root).unwrap();
            let _ = ws.effective_model_snapshot(root).unwrap();
            ws.expand_report_snapshot(root).unwrap()
        };
        for inspect_first in [true, false] {
            let mut before = make("0.51", "base");
            let first = if inspect_first {
                let _ = before.input_revision(root).unwrap();
                let _ = before.effective_model_snapshot(root).unwrap();
                before
                    .capture_report(root)
                    .unwrap()
                    .effective_text()
                    .to_owned()
            } else {
                load(&mut before).effective_text.clone()
            };
            let prior = before.effective_model_snapshot(root).unwrap();
            let mut unrelated = make("0.51", "fake");
            let _ = load(&mut unrelated);
            let expected = load(&mut make("0.88", "base"));
            for same in [true, false] {
                let mut after = make("0.88", "base");
                let edit = after.reuse_literal_edit(root, &prior, || true).unwrap();
                let _ = after.input_revision(root).unwrap();
                let edited = after.effective_model_snapshot(root).unwrap();
                assert!(!edited.history.literal_edits.is_empty());
                MODEL_MAP_BUILDS.set(0);
                after.reuse_literal_report(root, if same { &before } else { &unrelated }, edit);
                let report = after.capture_report(root).unwrap();
                assert_eq!(report.effective_text(), expected.effective_text);
                assert_eq!(report.equations()[0].name, "base", "{newline:?}, {same}");
                for (i, source) in expected.model_map.statements.iter().enumerate() {
                    assert_eq!(report.statement(i).as_deref(), Some(source));
                }
                let materialized = after.expand_report_snapshot(root).unwrap();
                assert_eq!(materialized, expected);
                assert!(Arc::ptr_eq(report.full(), &materialized));
                assert_ne!(first, expected.effective_text);
                assert_eq!(MODEL_MAP_BUILDS.get(), usize::from(!same));
            }
        }
    }
}

impl Workspace {
    pub(crate) fn capture_report(&mut self, root: &str) -> Option<Arc<ReportSnapshot>> {
        let key = self.ensure_loaded(root)?;
        self.checked_analysis(&key).ok()?;
        self.checked_root_report(&key, true).cloned()
    }

    #[cfg(feature = "mcp-reuse")]
    fn plain_overlay(&self, key: &str) -> Option<(&Arc<crate::Model>, &str)> {
        let model = self.effective.get(key)?;
        let source = self.spliced.get(key)?;
        let original = model.macro_source.as_ref()?;
        (self.overlay_only
            && self.snapshot_lookup.is_none()
            && Arc::ptr_eq(model, self.docs.get(key)?.model.get()?)
            && source.is_root_segment(key)
            && source.includes_complete
            && source.navigation_available
            && source.execution_inputs.is_none()
            && source.plain_original(original))
        .then_some((model, &original.normalized))
    }

    /// Only called with the checked-out predecessor of this literal fork.
    /// Both owners stay charged together. The usual macro trace proof must
    /// succeed for this version, including its work limit and parser stream.
    #[cfg(feature = "mcp-reuse")]
    pub(crate) fn reuse_literal_report(
        &mut self,
        key: &str,
        previous: &Workspace,
        edit: super::LiteralEdit,
    ) {
        let Some(prior) = previous.expand.get(key) else {
            return;
        };
        let Some((model, source)) = self.plain_overlay(key) else {
            return;
        };
        if model.history.literal_edits.is_empty()
            || !prior.complete()
            || !prior.navigation_complete()
            || !prior.map_complete()
            || !previous
                .plain_overlay(key)
                .is_some_and(|(prior, _)| edit.before.ptr_eq(&Arc::downgrade(prior)))
            || !self
                .docs
                .get(key)
                .is_some_and(|doc| edit.after.ptr_eq(&Arc::downgrade(doc)))
            || self.expand.contains_key(key)
            || self.cancelled()
            || !self.pending_proves_completion(key, true)
        {
            return;
        }
        // Unchanged token kinds, widths, order and trivia imply equal output
        // spans. Render the checked stream once, without reconstructing the
        // written occurrences, origins, or navigation rows.
        let text = crate::engine::language::parser::join_lexemes(source, &model.expanded_tokens);
        if text.len() != prior.effective_text().len() || self.cancelled() {
            return;
        }
        self.macro_trace = None;
        self.expand.insert(
            key.to_owned(),
            Arc::new(ReportSnapshot {
                layout: Arc::clone(&prior.layout),
                direct: prior.direct.clone(),
                revised: Some(text),
                full: OnceLock::new(),
            }),
        );
    }
}
