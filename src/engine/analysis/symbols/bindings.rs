//! Keep accepted identities in execution order. A single lookup only needs
//! to copy paths, names and revision-bound IDs for possible matches.
use super::*;
use crate::engine::language::model::SymbolKind;

type Value = OnceLock<Box<Binding>>;

/// The declaration index can outlive a single revision. Its slot numbers
/// also index these values, which always belong to this view.
pub(super) struct Inventory {
    values: Box<[Value]>,
    extra: Vec<Slot>,
}

enum Source<'a> {
    Symbol(Name, &'a Value),
    Extra(&'a Slot),
}

enum Key {
    Tag(usize),
    Local(LocalIdentity),
    Builtin(String),
    Named(usize),
}

struct Slot {
    key: Key,
    value: Value,
}

impl Slot {
    fn new(key: Key) -> Self {
        Self {
            key,
            value: OnceLock::new(),
        }
    }

    fn describe<'a>(&'a self, view: &'a SemanticModel) -> Entry<'a> {
        let (name, kind) = match &self.key {
            Key::Tag(index) => (view.tags[*index].name.as_str(), "var"),
            Key::Local(local) => (view.model.name(local.name), "model_local_variable"),
            Key::Builtin(spelling) => (spelling.as_str(), "builtin_function"),
            Key::Named(id) => (view.named[*id].name.as_str(), view.named[*id].kind),
        };
        Entry {
            name,
            kind,
            source: Source::Extra(self),
            view,
        }
    }

    fn get<'a>(&'a self, view: &SemanticModel) -> Option<&'a Binding> {
        if self.value.get().is_none() {
            let binding = match &self.key {
                Key::Tag(index) => {
                    let tag = &view.tags[*index];
                    Binding {
                        id: format!("{}:{}:ordinary:{}", view.revision, view.root, tag.name),
                        name: tag.name.clone(),
                        kind: "var".into(),
                        namespace: None,
                        dimension: None,
                        declaration: tag.written.clone(),
                        definition: None,
                        identity: Identity::Ordinary,
                    }
                }
                Key::Local(local) => view.local_binding(*local),
                Key::Builtin(name) => Binding {
                    id: format!("{}:{}:builtin:{name}", view.revision, view.root),
                    name: name.clone(),
                    kind: "builtin_function".into(),
                    namespace: None,
                    dimension: None,
                    declaration: None,
                    definition: None,
                    identity: Identity::Builtin,
                },
                Key::Named(id) => named::binding(view, *id),
            };
            // An enclosing source mapping can be interrupted. A later
            // request on this snapshot must be able to finish the lookup.
            check_cancelled().ok()?;
            let _ = self.value.set(Box::new(binding));
        }
        self.value.get().map(Box::as_ref)
    }
}

/// Filters such as name coloring can read the accepted type without
/// allocating a binding for every declaration in the model.
pub(crate) struct Entry<'a> {
    pub name: &'a str,
    pub kind: &'static str,
    source: Source<'a>,
    view: &'a SemanticModel,
}

impl<'a> Entry<'a> {
    pub fn binding(&self) -> Option<&'a Binding> {
        let (symbol, value) = match self.source {
            Source::Extra(slot) => return slot.get(self.view),
            Source::Symbol(symbol, value) => (symbol, value),
        };
        let view = self.view;
        let name = self.name;
        if value.get().is_none() {
            let declarations = view.ordinary_declarations()?;
            let declaration = declarations
                .declaration(view, name)
                .ok()
                .map(|(target, _)| target)
                .filter(|(file, span)| {
                    view.sources
                        .get(file)
                        .and_then(|source| source.get(span.start as usize..span.end as usize))
                        == Some(name)
                });
            let binding = Binding {
                id: format!("{}:{}:ordinary:{name}", view.revision, view.root),
                name: name.into(),
                kind: self.kind.into(),
                namespace: None,
                dimension: declarations
                    .dimension(symbol)
                    .map(|dimension| view.model.name(dimension).into()),
                declaration,
                definition: None,
                identity: Identity::Ordinary,
            };
            check_cancelled().ok()?;
            let _ = value.set(Box::new(binding));
        }
        value.get().map(Box::as_ref)
    }

    pub fn is_ordinary(&self) -> bool {
        matches!(
            self.source,
            Source::Symbol(..)
                | Source::Extra(Slot {
                    key: Key::Tag(_),
                    ..
                })
        ) && ordinary::ordinary(self.kind)
    }
}

impl SemanticModel {
    #[cfg(test)]
    pub fn bindings(&self) -> Vec<Binding> {
        self.binding_candidates(None, false).cloned().collect()
    }

    pub(crate) fn binding_inventory(&self) -> impl Iterator<Item = Entry<'_>> {
        self.entries(None, false)
    }

    fn entries(&self, name: Option<&str>, by_position: bool) -> impl Iterator<Item = Entry<'_>> {
        let mut ordinary = &[][..];
        let mut values = &[][..];
        let mut extra = &[][..];
        if let Some(declarations) = self.ordinary_declarations()
            && let Some(inventory) = self.binding_slots(declarations)
        {
            ordinary = &declarations.accepted;
            values = &inventory.values;
            extra = &inventory.extra;
            // A quoted external declaration can own a target with different
            // token text. Preserve its place among the ordinary candidates.
            if let Some(name) = name
                && !(by_position && declarations.has_external)
            {
                let range = self
                    .model
                    .intern
                    .lookup(name)
                    .and_then(|id| declarations.accepted_index(id))
                    .map_or(0..0, |i| i..i + 1);
                ordinary = &ordinary[range.clone()];
                values = &values[range];
            }
        }
        ordinary
            .iter()
            .zip(values)
            .filter(|((_, kind), _)| *kind != SymbolKind::ModelLocalVariable)
            .map(|(&(name, kind), value)| Entry {
                name: self.model.name(name),
                kind: kind.as_str(),
                source: Source::Symbol(name, value),
                view: self,
            })
            .chain(extra.iter().map(|slot| slot.describe(self)))
            .take_while(|_| !crate::engine::control::cancelled())
    }

    pub(super) fn binding_candidates(
        &self,
        name: Option<&str>,
        by_position: bool,
    ) -> impl Iterator<Item = &Binding> {
        self.entries(name, by_position)
            .filter(move |entry| {
                name.is_none_or(|name| {
                    entry.name == name
                        || by_position && entry.kind == "external_function"
                        || matches!(
                            entry.source,
                            Source::Extra(Slot {
                                key: Key::Builtin(_),
                                ..
                            })
                        ) && entry.name.eq_ignore_ascii_case(name)
                })
            })
            .filter_map(|entry| entry.binding())
    }

    fn binding_slots(&self, declarations: &ordinary::DeclarationFacts) -> Option<&Inventory> {
        check_cancelled().ok()?;
        if self.bindings.get().is_none() {
            let extra = self.collect_bindings(declarations);
            check_cancelled().ok()?;
            let values = std::iter::repeat_with(OnceLock::new)
                .take(declarations.accepted.len())
                .collect();
            let _ = self.bindings.set(Inventory { values, extra });
        }
        self.bindings.get()
    }

    fn collect_bindings(&self, declarations: &ordinary::DeclarationFacts) -> Vec<Slot> {
        let mut result = Vec::new();
        let mut names = HashSet::new();
        for (index, tag) in self.tags.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if tag.declaration
                && !self
                    .model
                    .intern
                    .lookup(&tag.name)
                    .is_some_and(|id| declarations.accepted_kind(id).is_some())
                && names.insert(tag.name.as_str())
            {
                result.push(Slot::new(Key::Tag(index)));
            }
        }
        let mut local_keys = HashSet::new();
        let mut defined_names = HashSet::new();
        for (id, definition) in self.facts.definitions.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            defined_names.insert(definition.name);
            let key = LocalIdentity {
                name: definition.name,
                dimension: definition.dimension,
                declaration: definition.declaration,
                definition: Some(id),
            };
            local_keys.insert(key);
            result.push(Slot::new(Key::Local(key)));
        }
        for (id, declaration) in self.facts.declarations.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if !defined_names.contains(&declaration.name) {
                let key = LocalIdentity {
                    name: declaration.name,
                    dimension: None,
                    declaration: Some(id),
                    definition: None,
                };
                local_keys.insert(key);
                result.push(Slot::new(Key::Local(key)));
            }
        }
        for usage in &self.facts.uses {
            if crate::engine::control::cancelled() {
                break;
            }
            let key = LocalIdentity {
                name: usage.name,
                dimension: usage.dimension,
                declaration: usage.declaration,
                definition: usage.definition,
            };
            if local_keys.insert(key) {
                result.push(Slot::new(Key::Local(key)));
            }
        }
        // Calls are retained expression facts, including valid built-in names.
        let mut builtin_names = HashSet::new();
        for &(id, _) in &self.accepted_calls {
            if crate::engine::control::cancelled() {
                break;
            }
            #[cfg(test)]
            BINDING_NODES.update(|n| n + 1);
            let name = match self.model.exprs.get(id).kind {
                crate::engine::language::expr::ExprKind::Call { callee, .. }
                    if declarations.accepted_kind(callee).is_none() =>
                {
                    Some(self.model.name(callee))
                }
                crate::engine::language::expr::ExprKind::Expectation { .. } => Some("EXPECTATION"),
                crate::engine::language::expr::ExprKind::SteadyState { .. } => Some("STEADY_STATE"),
                _ => None,
            };
            if let Some(name) = name {
                let name = match name.to_ascii_lowercase().as_str() {
                    "expectation" => "EXPECTATION".to_string(),
                    "steady_state" => "STEADY_STATE".to_string(),
                    "sum" => "SUM".to_string(),
                    _ => name.to_ascii_lowercase(),
                };
                if !builtin_names.insert(name.clone()) {
                    continue;
                }
                result.push(Slot::new(Key::Builtin(name)));
            }
        }
        result.extend((0..self.named.len()).map(|id| Slot::new(Key::Named(id))));
        result
    }
}
