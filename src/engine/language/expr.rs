//! Index-based expression arena. Identifier refs come from walking this tree.

use crate::engine::language::intern::Name;
use crate::engine::language::span::Span;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExprId(u32);

impl ExprId {
    /// Relative order inside a single arena, including nested calls.
    pub(crate) fn allocation_order(self) -> u32 {
        self.0
    }
}

/// Parallel storage for dense arena facts. A binding target still owns
/// its expression id, so leave a vacant slot instead of shifting later rows.
#[derive(Clone, Debug)]
pub(crate) struct ExprTable<T> {
    entries: Vec<Option<T>>,
    len: usize,
}

impl<T> Default for ExprTable<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            len: 0,
        }
    }
}

impl<T> ExprTable<T> {
    pub(super) fn reserve_slots(&mut self, target: usize) {
        self.entries
            .reserve_exact(target.saturating_sub(self.entries.len()));
    }

    pub(crate) fn insert(&mut self, id: ExprId, value: T) {
        let index = id.0 as usize;
        if index >= self.entries.len() {
            if index > self.entries.len() {
                self.entries.resize_with(index, || None);
            }
            self.entries.push(Some(value));
            self.len += 1;
        } else if self.entries[index].replace(value).is_none() {
            self.len += 1;
        }
    }

    pub(crate) fn get(&self, id: &ExprId) -> Option<&T> {
        self.entries.get(id.0 as usize)?.as_ref()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (ExprId, &T)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.as_ref().map(|value| (ExprId(i as u32), value)))
    }
}

impl<T> std::ops::Index<&ExprId> for ExprTable<T> {
    type Output = T;
    fn index(&self, id: &ExprId) -> &T {
        self.get(id).expect("constructor child already visited")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Pos,
    Neg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Lt,
    Gt,
    Le,
    Ge,
    EqEq,
    Ne,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Ident {
        name: Name,
        timing: i32,
        /// Identifier lexeme only (not whitespace or lead/lag).
        ident_span: Span,
        /// `(+1)` including parens, when a lead/lag was parsed.
        timing_span: Option<Span>,
    },
    Number,
    String,
    Unary {
        op: UnOp,
        arg: ExprId,
    },
    Binary {
        op: BinOp,
        lhs: ExprId,
        rhs: ExprId,
    },
    Call {
        callee: Name,
        args: Vec<ExprId>,
    },
    /// A written shock_paths namespace read. Its lag child is constructed
    /// before the namespace action; it is not a model timing reference.
    PathNamespace {
        reference: Box<crate::engine::language::model::PathReference>,
        lag: Option<ExprId>,
    },
    SteadyState {
        arg: ExprId,
    },
    Expectation {
        shift: i32,
        arg: ExprId,
    },
    Error,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
    /// Finite numeric value when this node is interned-0 foldable (JC7).
    pub interned: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct ExprArena {
    nodes: Vec<Expr>,
}

#[cfg(test)]
thread_local! {
    pub(super) static GROWING_PREFIXES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl ExprArena {
    pub(super) fn reserve(&mut self, additional: usize) {
        #[cfg(test)]
        if self.nodes.len() + additional > self.nodes.capacity() {
            GROWING_PREFIXES.update(|n| n + self.nodes.len());
        }
        self.nodes.reserve_exact(additional);
    }

    #[cfg(test)]
    pub(super) fn capacity(&self) -> usize {
        self.nodes.capacity()
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn alloc(&mut self, kind: ExprKind, span: Span) -> ExprId {
        self.alloc_interned(kind, span, None)
    }

    pub fn alloc_interned(&mut self, kind: ExprKind, span: Span, interned: Option<f64>) -> ExprId {
        let id = ExprId(self.nodes.len() as u32);
        #[cfg(test)]
        if self.nodes.len() == self.nodes.capacity() {
            GROWING_PREFIXES.update(|n| n + self.nodes.len());
        }
        self.nodes.push(Expr {
            kind,
            span,
            interned,
        });
        id
    }

    pub fn get(&self, id: ExprId) -> &Expr {
        &self.nodes[id.0 as usize]
    }

    /// A direct numeric assignment has no expression parents.
    pub(super) fn update_literal(&mut self, id: ExprId, value: f64) {
        let node = &mut self.nodes[id.0 as usize];
        debug_assert!(matches!(node.kind, ExprKind::Number) && value.is_finite());
        node.interned = Some(value);
    }

    /// Every expression in the arena, in allocation order.
    pub fn iter(&self) -> impl Iterator<Item = (ExprId, &Expr)> {
        self.nodes
            .iter()
            .enumerate()
            .map(|(i, expr)| (ExprId(i as u32), expr))
    }

    /// Visits `Ident` nodes only (not Call callees, not String/Number contents).
    pub fn walk_idents(&self, root: ExprId) -> impl Iterator<Item = IdentRef> + use<> {
        let mut out = Vec::new();
        self.visit_idents(root, &mut |reference| out.push(reference));
        out.into_iter()
    }

    pub(super) fn visit_idents(&self, id: ExprId, visit: &mut dyn FnMut(IdentRef)) {
        if crate::engine::control::cancelled() {
            return;
        }
        let expr = self.get(id);
        match &expr.kind {
            ExprKind::Ident {
                name,
                timing,
                ident_span,
                timing_span,
            } => {
                visit(IdentRef {
                    name: *name,
                    span: *ident_span,
                    timing: *timing,
                    timing_span: *timing_span,
                });
            }
            ExprKind::Number | ExprKind::String | ExprKind::Error => {}
            ExprKind::Unary { arg, .. } => self.visit_idents(*arg, visit),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.visit_idents(*lhs, visit);
                self.visit_idents(*rhs, visit);
            }
            ExprKind::Call { args, .. } => {
                for arg in args {
                    self.visit_idents(*arg, visit);
                }
            }
            ExprKind::PathNamespace { .. } => {}
            ExprKind::SteadyState { arg } | ExprKind::Expectation { arg, .. } => {
                self.visit_idents(*arg, visit);
            }
        }
    }
}

/// Identifier reference from an expression tree walk.
///
/// `span` is the identifier lexeme only; `timing_span` is `(+1)` including
/// parens when a lead/lag was present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentRef {
    pub name: Name,
    pub span: Span,
    pub timing: i32,
    pub timing_span: Option<Span>,
}
