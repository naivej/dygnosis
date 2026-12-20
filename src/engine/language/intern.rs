//! Interned identifiers. Diagnostics and lookups share `Name` handles.

use indexmap::IndexSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Name(u32);

impl Name {
    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Debug, Default)]
pub struct Interner {
    // Append-only, so the insertion index is the stable Name. A copied
    // model can share all existing spellings until a new one is interned.
    names: Arc<IndexSet<Box<str>>>,
}

impl Interner {
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub fn intern(&mut self, name: &str) -> Name {
        if let Some(id) = self.lookup(name) {
            return id;
        }
        let (id, _) = Arc::make_mut(&mut self.names).insert_full(name.into());
        Name(id as u32)
    }

    pub fn get(&self, name: Name) -> &str {
        &self.names[name.index()]
    }

    /// The `Name` of an already-interned spelling, or `None`.
    pub fn lookup(&self, name: &str) -> Option<Name> {
        self.names.get_index_of(name).map(|id| Name(id as u32))
    }
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn repeated_identifiers_have_stable_handles_and_one_owned_spelling() {
    // Storing the same text as a map key and as the resolved value doubles
    // the bytes of every long identifier and of every model that copies it.
    use crate::retained_memory::{Owner, Scope};
    for n in [1, 7, 179] {
        let bytes = |suffix: &str| {
            let names: Vec<_> = (0..n).map(|i| format!("v{i}{suffix}")).collect();
            let owner = Owner::new();
            let mut table = Interner::default();
            {
                let _scope = Scope::enter(owner.clone());
                for (index, name) in names.iter().enumerate() {
                    assert_eq!(table.intern(name).index(), index);
                }
                for (index, name) in names.iter().enumerate().rev() {
                    let key = table.intern(name);
                    assert_eq!(key.index(), index);
                    assert_eq!(table.lookup(name), Some(key));
                    assert_eq!(table.get(key), name);
                }
            }
            assert_eq!(table.len(), n);
            let copy_owner = Owner::new();
            let empty = copy_owner.bytes();
            let mut fork = {
                let _scope = Scope::enter(copy_owner.clone());
                let mut fork = table.clone();
                assert_eq!(fork.intern(&names[0]), table.lookup(&names[0]).unwrap());
                fork
            };
            let copied = copy_owner.bytes() - empty;
            assert_eq!(fork.intern("V0").index(), n);
            assert_eq!(table.lookup("V0"), None);
            assert_eq!(fork.get(table.lookup(&names[0]).unwrap()), names[0]);
            (owner.bytes(), copied)
        };
        let tail = "x".repeat(2048);
        let (long, copied) = bytes(&tail);
        let extra = long - bytes("").0;
        assert!(
            copied < tail.len(),
            "{copied} bytes copied without a new name"
        );
        assert!(
            extra <= n * (tail.len() + 64),
            "{extra} more live bytes for {n} suffixes"
        );
    }
}
