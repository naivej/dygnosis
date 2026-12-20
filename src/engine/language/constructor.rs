//! Private pinned Parse constructor identities, evaluation, and display.
//! Callers own execution order, diagnostic ranges, and collection roots.

use crate::engine::language::expr::{BinOp, ExprId, ExprKind, ExprTable, UnOp};
use crate::engine::language::intern::Name;
use indexmap::IndexSet;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) type NodeId = usize;

#[derive(Clone, Debug)]
pub(crate) enum VarLhs {
    Variable(NodeId, (Name, i32)),
    Diff(NodeId, Box<[(Name, i32)]>),
    InvalidShape,
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum ComplementarityMatch {
    Triple(Name),
    NotAnInequality,
    BoundsNotConstant,
    Malformed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DataTreeScope {
    General,
    ShockPaths,
    Dynamic,
    SteadyState,
    Planner(usize),
    Epilogue,
    Occbin(usize),
    Heterogeneous(Name),
}

/// The caller's current data tree and already-known local evaluation value.
pub(crate) struct ConstructorContext {
    pub(crate) scope: DataTreeScope,
    pub(crate) ident_value: Option<f64>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum Node {
    Number(Arc<str>),
    Ident(Name, i32),
    PathNamespace(PathNamespace),
    Neg(NodeId),
    Binary(u8, NodeId, NodeId),
    Builtin(&'static str, Vec<NodeId>),
    Call(Name, Vec<NodeId>),
    SteadyState(NodeId),
    Expectation(i32, NodeId),
    Opaque(ExprId),
}

/// Namespace identities use the constructed lag and the pin's namespace kind.
/// Written aliases and lag expressions remain in the expression arena.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PathNamespace {
    kind: PathNamespaceKind,
    symbol: Name,
    lag: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PathNamespaceKind {
    Initval,
    SelfValue,
    Prev,
    LearntIn(PathLearningPeriod),
    Database(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PathLearningPeriod {
    Integer(i32),
    Date(String),
}

#[derive(Clone, Debug)]
pub(crate) struct PathValueFacts {
    pub(crate) max_lag: i64,
    pub(crate) self_variables: Vec<(Name, i32)>,
}

struct PathValueReach {
    symbol_lags: Vec<(Name, i64)>,
    has_unlagged_leaf: bool,
    self_variables: Vec<(Name, i32)>,
}

#[cfg(test)]
thread_local! {
    static SCOPE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Reading another operand in the same data tree must not reload its
// constants. Switching back to a previous tree must keep its identities.
#[test]
fn scope_lookup_work_tracks_changes_of_tree_instead_of_operand_count() {
    use crate::engine::language::parser::parse;
    for sections in [1, 3, 7] {
        let mut short = None;
        for count in [2, 18, 73] {
            let rhs = "a+b+".repeat(count);
            let mut source = "var y; parameters a b;".to_owned();
            for _ in 0..sections {
                source.push_str(&format!(
                    "model; y={rhs}a; end; steady_state_model; y={rhs}b; end;"
                ));
            }
            SCOPE_LOOKUPS.set(0);
            let parsed = parse(&source);
            assert_eq!(parsed.equations.len(), sections);
            let lookups = SCOPE_LOOKUPS.get();
            assert_eq!(
                *short.get_or_insert(lookups),
                lookups,
                "{sections} blocks, {count} pairs"
            );
        }
    }
}

pub(crate) struct ConstructorTree {
    // Insertion order is Dynare's construction order. A node's index is
    // its identity, including when the parser returns to an earlier tree.
    nodes: IndexSet<(DataTreeScope, Node)>,
    values: Vec<Option<f64>>,
    path_value_reach: HashMap<NodeId, PathValueReach>,
    scopes: HashMap<DataTreeScope, (NodeId, NodeId, NodeId)>,
    scope: DataTreeScope,
    zero: NodeId,
    one: NodeId,
    minus_one: NodeId,
}

impl Default for ConstructorTree {
    fn default() -> Self {
        let mut tree = Self {
            nodes: IndexSet::new(),
            values: Vec::new(),
            path_value_reach: HashMap::new(),
            scopes: HashMap::new(),
            scope: DataTreeScope::Dynamic,
            zero: 0,
            one: 0,
            minus_one: 0,
        };
        tree.select_scope(DataTreeScope::Dynamic);
        tree
    }
}

impl ConstructorTree {
    pub(super) fn reserve(&mut self, additional: usize) {
        self.nodes.reserve_exact(additional);
        self.values.reserve_exact(additional);
    }

    /// Dynare follows unary operations to the operand, except that a diff
    /// node denotes an auxiliary of its own.
    pub(crate) fn var_lhs(&self, mut id: NodeId) -> Option<VarLhs> {
        loop {
            match self.node(id) {
                Node::Ident(name, timing) => {
                    return Some(VarLhs::Variable(id, (*name, *timing)));
                }
                Node::Builtin("diff", args) => {
                    return Some(VarLhs::Diff(id, self.var_lhs_diff_refs(args)?));
                }
                Node::Neg(arg) | Node::SteadyState(arg) | Node::Expectation(_, arg) => id = *arg,
                Node::Builtin(_, args) if args.len() == 1 => id = args[0],
                Node::Opaque(_) | Node::PathNamespace(_) => return None,
                _ => return Some(VarLhs::InvalidShape),
            }
        }
    }

    fn var_lhs_diff_refs(&self, args: &[NodeId]) -> Option<Box<[(Name, i32)]>> {
        let mut pending = args.to_vec();
        let mut seen = HashSet::new();
        let mut refs = HashSet::new();
        while let Some(id) = pending.pop() {
            if crate::engine::control::cancelled() {
                return None;
            }
            if !seen.insert(id) {
                continue;
            }
            match self.node(id) {
                Node::Ident(name, timing) => {
                    refs.insert((*name, *timing));
                }
                Node::Neg(arg) | Node::SteadyState(arg) | Node::Expectation(_, arg) => {
                    pending.push(*arg)
                }
                Node::Binary(_, lhs, rhs) => pending.extend([*lhs, *rhs]),
                Node::Builtin(_, args) | Node::Call(_, args) => pending.extend(args),
                Node::Number(_) => {}
                Node::Opaque(_) | Node::PathNamespace(_) => return None,
            }
        }
        Some(refs.into_iter().collect())
    }

    /// The pin checks the general and dynamic trees before changing a
    /// symbol's type. Construction is append-only, even when a parent was
    /// simplified or the statement that supplied a read has been removed.
    pub(super) fn visit_type_change_reads(
        &self,
        mut from: usize,
        mut read: impl FnMut(Name),
    ) -> usize {
        while let Some((scope, node)) = self.nodes.get_index(from) {
            if from.is_multiple_of(256) && crate::engine::control::cancelled() {
                break;
            }
            if matches!(scope, DataTreeScope::General | DataTreeScope::Dynamic)
                && let Node::Ident(name, _) = node
            {
                read(*name);
            }
            from += 1;
        }
        from
    }

    pub(crate) fn variable(&self, id: NodeId) -> Option<(Name, i32)> {
        match *self.node(id) {
            Node::Ident(name, timing) => Some((name, timing)),
            _ => None,
        }
    }
    /// Variables surviving Parse construction, following the current model-local
    /// definitions. Each constructed node is visited once, including shared DAGs.
    pub(crate) fn variables(
        &self,
        root: NodeId,
        local: impl Fn(Name) -> Option<NodeId>,
    ) -> Vec<Name> {
        let mut pending = vec![root];
        let mut seen = HashSet::new();
        let mut names = HashSet::new();
        while let Some(id) = pending.pop() {
            if crate::engine::control::cancelled() {
                return Vec::new();
            }
            if !seen.insert(id) {
                continue;
            }
            match self.node(id) {
                Node::Ident(name, _) => {
                    if let Some(definition) = local(*name) {
                        pending.push(definition);
                    } else {
                        names.insert(*name);
                    }
                }
                Node::PathNamespace(reference) => {
                    names.insert(reference.symbol);
                }
                Node::Neg(arg) | Node::SteadyState(arg) | Node::Expectation(_, arg) => {
                    pending.push(*arg)
                }
                Node::Binary(_, lhs, rhs) => pending.extend([*lhs, *rhs]),
                Node::Builtin(_, args) | Node::Call(_, args) => pending.extend(args),
                Node::Number(_) | Node::Opaque(_) => {}
            }
        }
        names.into_iter().collect()
    }

    /// The pin matches the constructed inequality, after Parse identities.
    pub(crate) fn complementarity(
        &self,
        root: NodeId,
        endogenous: impl Fn(Name) -> bool,
        dynamic_bound: impl Fn(NodeId) -> bool,
    ) -> ComplementarityMatch {
        let Node::Binary(op, lhs, rhs) = *self.node(root) else {
            return ComplementarityMatch::NotAnInequality;
        };
        let greater = if op == BinOp::Gt as u8 || op == BinOp::Ge as u8 {
            true
        } else if op == BinOp::Lt as u8 || op == BinOp::Le as u8 {
            false
        } else {
            return ComplementarityMatch::NotAnInequality;
        };
        let target = |id| match *self.node(id) {
            Node::Ident(name, 0) if endogenous(name) => Some(name),
            _ => None,
        };
        for (candidate, bound) in [(lhs, rhs), (rhs, lhs)] {
            if let Some(name) = target(candidate) {
                return if dynamic_bound(bound) {
                    ComplementarityMatch::BoundsNotConstant
                } else {
                    ComplementarityMatch::Triple(name)
                };
            }
        }
        let Node::Binary(inner_op, lower, candidate) = *self.node(lhs) else {
            return ComplementarityMatch::Malformed;
        };
        let same_direction = if greater {
            inner_op == BinOp::Gt as u8 || inner_op == BinOp::Ge as u8
        } else {
            inner_op == BinOp::Lt as u8 || inner_op == BinOp::Le as u8
        };
        let Some(name) = target(candidate).filter(|_| same_direction) else {
            return ComplementarityMatch::Malformed;
        };
        if dynamic_bound(lower) || dynamic_bound(rhs) {
            ComplementarityMatch::BoundsNotConstant
        } else {
            ComplementarityMatch::Triple(name)
        }
    }

    pub(crate) fn complementarity_bounds(
        &self,
        root: NodeId,
        name: Name,
    ) -> (Option<NodeId>, Option<NodeId>) {
        let Node::Binary(op, lhs, rhs) = *self.node(root) else {
            unreachable!()
        };
        let greater = op == BinOp::Gt as u8 || op == BinOp::Ge as u8;
        if matches!(*self.node(lhs), Node::Ident(candidate, 0) if candidate == name) {
            return if greater {
                (Some(rhs), None)
            } else {
                (None, Some(rhs))
            };
        }
        if matches!(*self.node(rhs), Node::Ident(candidate, 0) if candidate == name) {
            return if greater {
                (None, Some(lhs))
            } else {
                (Some(lhs), None)
            };
        }
        let Node::Binary(_, lower, _) = *self.node(lhs) else {
            unreachable!()
        };
        if greater {
            (Some(rhs), Some(lower))
        } else {
            (Some(lower), Some(rhs))
        }
    }
    fn select_scope(&mut self, scope: DataTreeScope) {
        if self.scope == scope && !self.scopes.is_empty() {
            return;
        }
        #[cfg(test)]
        SCOPE_LOOKUPS.update(|n| n + 1);
        self.scope = scope;
        if let Some(&(zero, one, minus_one)) = self.scopes.get(&scope) {
            (self.zero, self.one, self.minus_one) = (zero, one, minus_one);
            return;
        }
        // Match initConstants order, including nodes used only for ordering.
        self.zero = self.intern(Node::Number("0".into()), Some(0.0));
        self.one = self.intern(Node::Number("1".into()), Some(1.0));
        self.intern(Node::Number("2".into()), Some(2.0));
        self.intern(Node::Number("3".into()), Some(3.0));
        self.minus_one = self.intern(Node::Neg(self.one), Some(-1.0));
        self.intern(Node::Number("NaN".into()), Some(f64::NAN));
        let infinity = self.intern(Node::Number("Inf".into()), Some(f64::INFINITY));
        self.intern(Node::Neg(infinity), Some(f64::NEG_INFINITY));
        self.intern(
            Node::Number("3.141592653589793".into()),
            Some(std::f64::consts::PI),
        );
        self.scopes
            .insert(scope, (self.zero, self.one, self.minus_one));
    }

    /// Follow only surviving constructor edges. Local definitions extend
    /// the live roots within their original data-tree scope. Preserve the
    /// work charge for each visit, including shared children.
    pub(crate) fn surviving_names<E>(
        &self,
        roots: impl IntoIterator<Item = ExprId>,
        normalized: &ExprTable<NodeId>,
        locals: &HashMap<(DataTreeScope, Name), ExprId>,
        mut visit: impl FnMut() -> Result<(), E>,
    ) -> Result<HashSet<Name>, E> {
        let mut names = HashSet::new();
        let mut pending: Vec<_> = roots
            .into_iter()
            .filter_map(|id| normalized.get(&id).copied())
            .collect();
        // A full-model walk usually visits most nodes. Only initialize
        // a bit per node when this costs no more than the pending roots.
        // A narrow query on a large graph pays only for nodes reached.
        const BITS: usize = usize::BITS as usize;
        let words = self.nodes.len().div_ceil(BITS);
        let mut visited = if words <= pending.len() {
            vec![0usize; words]
        } else {
            Vec::new()
        };
        let mut sparse = HashSet::new();
        while let Some(id) = pending.pop() {
            visit()?;
            if let Some(word) = visited.get_mut(id / BITS) {
                let mask = 1usize << (id % BITS);
                if *word & mask != 0 {
                    continue;
                }
                *word |= mask;
            } else if !sparse.insert(id) {
                continue;
            }
            let (context, node) = &self.nodes[id];
            match node {
                Node::Ident(name, _) => {
                    names.insert(*name);
                    if let Some(definition) = locals
                        .get(&(*context, *name))
                        .and_then(|expr| normalized.get(expr))
                    {
                        pending.push(*definition);
                    }
                }
                Node::Neg(arg) | Node::SteadyState(arg) | Node::Expectation(_, arg) => {
                    pending.push(*arg)
                }
                Node::Binary(_, lhs, rhs) => pending.extend([*lhs, *rhs]),
                Node::Builtin(_, args) | Node::Call(_, args) => pending.extend(args),
                Node::Number(_) | Node::Opaque(_) | Node::PathNamespace(_) => {}
            }
        }
        Ok(names)
    }

    pub(crate) fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id].1
    }
    pub(crate) fn value(&self, id: NodeId) -> Option<f64> {
        self.values[id]
    }
    pub(crate) fn opaque(&mut self, id: ExprId) -> NodeId {
        self.intern(Node::Opaque(id), None)
    }

    /// Children are already complete. Each written allocation does constant
    /// work plus its argument list; neither caller rebuilds an existing tree.
    pub(crate) fn construct<'a>(
        &mut self,
        id: ExprId,
        kind: &ExprKind,
        children: &ExprTable<NodeId>,
        literal: Option<(Arc<str>, Option<f64>)>,
        context: ConstructorContext,
        name: impl Fn(Name) -> &'a str,
    ) -> NodeId {
        self.select_scope(context.scope);
        match kind {
            ExprKind::Number => {
                let (text, value) = literal.expect("numeric constructor spelling");
                self.intern(Node::Number(text), value)
            }
            ExprKind::Ident { name, timing, .. } => {
                self.intern(Node::Ident(*name, *timing), context.ident_value)
            }
            ExprKind::PathNamespace { reference, lag } => {
                let lag = lag
                    .map(|id| self.match_integer(children[&id]))
                    .unwrap_or(Some(0));
                let Some(lag) = lag else {
                    return self.opaque(id);
                };
                let kind = match reference.namespace.as_deref() {
                    Some("init" | "initval") => PathNamespaceKind::Initval,
                    Some("self") => PathNamespaceKind::SelfValue,
                    Some("prev") => PathNamespaceKind::Prev,
                    Some("learnt_in") => {
                        let period = match reference.learnt_in.as_ref() {
                            Some(crate::engine::language::model::PeriodPoint::Integer(period)) => {
                                PathLearningPeriod::Integer(*period)
                            }
                            Some(crate::engine::language::model::PeriodPoint::Date(date)) => {
                                PathLearningPeriod::Date(path_learning_date(&date.constructor_text))
                            }
                            _ => return self.opaque(id),
                        };
                        PathNamespaceKind::LearntIn(period)
                    }
                    Some(database) => PathNamespaceKind::Database(database.into()),
                    None => return self.opaque(id),
                };
                self.intern(
                    Node::PathNamespace(PathNamespace {
                        kind,
                        symbol: reference.name,
                        lag,
                    }),
                    None,
                )
            }
            ExprKind::Unary { op, arg } => match op {
                UnOp::Pos => children[arg],
                UnOp::Neg => self.neg(children[arg]),
            },
            ExprKind::Binary { op, lhs, rhs } => self.binary(*op, children[lhs], children[rhs]),
            ExprKind::Call { callee, args } => {
                let args = args.iter().map(|id| children[id]).collect();
                if let Some(builtin) = builtin(name(*callee)) {
                    self.builtin(builtin, args)
                } else {
                    self.intern(Node::Call(*callee, args), None)
                }
            }
            ExprKind::SteadyState { arg } => {
                let arg = children[arg];
                if let Some(value) = self.values[arg] {
                    self.constant(value)
                } else {
                    self.intern(Node::SteadyState(arg), None)
                }
            }
            ExprKind::Expectation { shift, arg } => {
                self.intern(Node::Expectation(*shift, children[arg]), None)
            }
            ExprKind::String | ExprKind::Error => self.opaque(id),
        }
    }

    /// A canonical zero denominator is refused before 0/x or x/x identities.
    /// Refusal facts have no source or diagnostic policy: Parse owns those.
    pub(crate) fn division_numerator(&self, id: NodeId) -> Option<NodeId> {
        self.pair(id, BinOp::Div)
            .and_then(|(lhs, rhs)| (rhs == self.zero).then_some(lhs))
    }

    /// NumConstNode uses stoi, which reads a decimal integer prefix. It thus
    /// accepts written `1.0` and `1e2` as 1. Unary minus must wrap a number.
    pub(crate) fn match_integer(&self, id: NodeId) -> Option<i32> {
        match self.node(id) {
            Node::Number(text) => integer_prefix(text),
            Node::Neg(arg) => match self.node(*arg) {
                Node::Number(text) => integer_prefix(text)?.checked_neg(),
                _ => None,
            },
            _ => None,
        }
    }

    /// Collect only surviving self leaves. Lag argument children have already
    /// been consumed by namespace construction and are not collection edges.
    /// Reach is memoized by constructed root; symbol roles are read afresh at
    /// each stanza callback, since change_type does not change node identity.
    pub(crate) fn path_value_facts(
        &mut self,
        root: NodeId,
        lagged_symbol: impl Fn(Name) -> bool,
    ) -> PathValueFacts {
        if !self.path_value_reach.contains_key(&root) {
            let reach = self.collect_path_value_reach(root);
            self.path_value_reach.insert(root, reach);
        }
        let reach = &self.path_value_reach[&root];
        let max_lag = reach
            .symbol_lags
            .iter()
            .map(|(symbol, lag)| if lagged_symbol(*symbol) { *lag } else { 0 })
            .chain(reach.has_unlagged_leaf.then_some(0))
            .max()
            .unwrap_or(0);
        PathValueFacts {
            max_lag,
            self_variables: reach.self_variables.clone(),
        }
    }

    fn collect_path_value_reach(&self, root: NodeId) -> PathValueReach {
        let mut seen = HashSet::new();
        let mut symbol_lags = HashMap::new();
        let mut has_unlagged_leaf = false;
        let mut self_variables = HashSet::new();
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            match self.node(id) {
                Node::PathNamespace(reference) => {
                    let lag = -i64::from(reference.lag);
                    symbol_lags
                        .entry(reference.symbol)
                        .and_modify(|maximum: &mut i64| *maximum = (*maximum).max(lag))
                        .or_insert(lag);
                    if reference.kind == PathNamespaceKind::SelfValue {
                        self_variables.insert((reference.symbol, reference.lag));
                    }
                }
                Node::Neg(arg) | Node::SteadyState(arg) | Node::Expectation(_, arg) => {
                    pending.push(*arg);
                }
                Node::Binary(_, lhs, rhs) => pending.extend([*lhs, *rhs]),
                Node::Builtin(_, args) | Node::Call(_, args) => {
                    has_unlagged_leaf |= args.is_empty();
                    pending.extend(args);
                }
                _ => has_unlagged_leaf = true,
            }
        }
        PathValueReach {
            symbol_lags: symbol_lags.into_iter().collect(),
            has_unlagged_leaf,
            self_variables: self_variables.into_iter().collect(),
        }
    }

    /// The pin uses its JSON expression display in constructor refusals.
    /// Emit with an explicit stack, so a long written expression needs no
    /// recursive walk and no cached full string for every intermediate node.
    pub(crate) fn display<'a>(&self, id: NodeId, name: impl Fn(Name) -> &'a str) -> String {
        enum Part {
            Node(NodeId),
            Text(String),
        }
        let mut pending = vec![Part::Node(id)];
        let mut output = String::new();
        while let Some(part) = pending.pop() {
            let node = match part {
                Part::Text(text) => {
                    output.push_str(&text);
                    continue;
                }
                Part::Node(node) => node,
            };
            match self.node(node) {
                Node::Number(text) => output.push_str(text),
                Node::Ident(symbol, timing) => {
                    output.push_str(name(*symbol));
                    if *timing != 0 {
                        output.push_str(&format!("({timing})"));
                    }
                }
                Node::PathNamespace(reference) => {
                    match &reference.kind {
                        PathNamespaceKind::Initval => output.push_str("initval"),
                        PathNamespaceKind::SelfValue => output.push_str("self"),
                        PathNamespaceKind::Prev => output.push_str("prev"),
                        PathNamespaceKind::LearntIn(period) => {
                            output.push_str("learnt_in(");
                            match period {
                                PathLearningPeriod::Integer(period) => {
                                    output.push_str(&period.to_string());
                                }
                                PathLearningPeriod::Date(date) => output.push_str(date),
                            }
                            output.push(')');
                        }
                        PathNamespaceKind::Database(database) => output.push_str(database),
                    }
                    output.push('.');
                    output.push_str(name(reference.symbol));
                    if matches!(
                        reference.kind,
                        PathNamespaceKind::SelfValue | PathNamespaceKind::Database(_)
                    ) {
                        output.push_str(&format!("({})", reference.lag));
                    }
                }
                Node::Neg(arg) => {
                    output.push_str("(-");
                    pending.push(Part::Text(")".into()));
                    pending.push(Part::Node(*arg));
                    if self.precedence(*arg) < 100 {
                        output.push('(');
                        pending.insert(pending.len() - 2, Part::Text(")".into()));
                    }
                }
                Node::Binary(op, lhs, rhs) => {
                    let prec = self.precedence(node);
                    let power = *op == BinOp::Pow as u8;
                    let left_parens = self.precedence(*lhs) < prec
                        || (power && self.pair(*lhs, BinOp::Pow).is_some());
                    let right_parens = self.precedence(*rhs) < prec
                        || (power && self.pair(*rhs, BinOp::Pow).is_some())
                        || (self.precedence(*rhs) == prec
                            && (*op == BinOp::Sub as u8 || *op == BinOp::Div as u8));
                    if right_parens {
                        pending.push(Part::Text(")".into()));
                    }
                    pending.push(Part::Node(*rhs));
                    if right_parens {
                        pending.push(Part::Text("(".into()));
                    }
                    pending.push(Part::Text(binary_text(*op).into()));
                    if left_parens {
                        pending.push(Part::Text(")".into()));
                    }
                    pending.push(Part::Node(*lhs));
                    if left_parens {
                        pending.push(Part::Text("(".into()));
                    }
                }
                Node::Builtin(callee, args) => {
                    output.push_str(callee);
                    output.push('(');
                    pending.push(Part::Text(")".into()));
                    for (index, arg) in args.iter().enumerate().rev() {
                        pending.push(Part::Node(*arg));
                        if index > 0 {
                            pending.push(Part::Text(",".into()));
                        }
                    }
                }
                Node::Call(callee, args) => {
                    output.push_str(name(*callee));
                    output.push('(');
                    pending.push(Part::Text(")".into()));
                    for (index, arg) in args.iter().enumerate().rev() {
                        pending.push(Part::Node(*arg));
                        if index > 0 {
                            pending.push(Part::Text(",".into()));
                        }
                    }
                }
                Node::SteadyState(arg) | Node::Expectation(_, arg) => {
                    match *self.node(node) {
                        Node::Expectation(shift, _) => {
                            output.push_str(&format!("EXPECTATION({shift})("))
                        }
                        _ => output.push_str("STEADY_STATE("),
                    }
                    pending.push(Part::Text(")".into()));
                    pending.push(Part::Node(*arg));
                }
                Node::Opaque(_) => output.push('?'),
            }
        }
        output
    }

    fn precedence(&self, node: NodeId) -> u8 {
        match *self.node(node) {
            Node::Binary(op, _, _) => match op {
                op if op == BinOp::EqEq as u8 || op == BinOp::Ne as u8 => 1,
                op if op == BinOp::Lt as u8
                    || op == BinOp::Gt as u8
                    || op == BinOp::Le as u8
                    || op == BinOp::Ge as u8 =>
                {
                    2
                }
                op if op == BinOp::Add as u8 || op == BinOp::Sub as u8 => 3,
                op if op == BinOp::Mul as u8 || op == BinOp::Div as u8 => 4,
                _ => 5,
            },
            _ => 100,
        }
    }

    fn intern(&mut self, node: Node, value: Option<f64>) -> NodeId {
        let (id, inserted) = self.nodes.insert_full((self.scope, node));
        if inserted {
            self.values.push(value);
        } else if self.values[id].is_none() {
            self.values[id] = value;
        }
        id
    }

    fn constant(&mut self, value: f64) -> NodeId {
        if value < 0.0 {
            let positive = self.constant(-value);
            return self.intern(Node::Neg(positive), Some(value));
        }
        // AddPossiblyNegativeConstant uses sixteen significant digits. Literal
        // constants keep their spelling: `0.0` is not DataTree::Zero.
        let text = constant_text(value);
        let rounded = text.parse().ok().unwrap_or(value);
        self.intern(Node::Number(text.into()), Some(rounded))
    }

    fn neg(&mut self, arg: NodeId) -> NodeId {
        if arg == self.zero {
            return self.zero;
        }
        if let Node::Neg(inner) = *self.node(arg) {
            return inner;
        }
        // AddUnaryOp skips evaluation for a negative numeric literal.
        if !matches!(*self.node(arg), Node::Number(_))
            && let Some(value) = self.values[arg]
        {
            return self.constant(-value);
        }
        self.intern(Node::Neg(arg), self.values[arg].map(|v| -v))
    }

    fn pair(&self, node: NodeId, op: BinOp) -> Option<(NodeId, NodeId)> {
        match *self.node(node) {
            Node::Binary(code, lhs, rhs) if code == op as u8 => Some((lhs, rhs)),
            _ => None,
        }
    }

    fn binary(&mut self, op: BinOp, mut lhs: NodeId, mut rhs: NodeId) -> NodeId {
        match op {
            BinOp::Add => {
                if rhs == self.zero {
                    return lhs;
                }
                if lhs == self.zero {
                    return rhs;
                }
                if let Node::Neg(arg) = *self.node(rhs) {
                    return self.binary(BinOp::Sub, lhs, arg);
                }
                if let Node::Neg(arg) = *self.node(lhs) {
                    return self.binary(BinOp::Sub, rhs, arg);
                }
                if let Some((x, y)) = self.pair(lhs, BinOp::Sub)
                    && y == rhs
                {
                    return x;
                }
                if let Some((x, y)) = self.pair(rhs, BinOp::Sub)
                    && y == lhs
                {
                    return x;
                }
            }
            BinOp::Sub => {
                if rhs == self.zero {
                    return lhs;
                }
                if lhs == self.zero {
                    return self.neg(rhs);
                }
                if lhs == rhs {
                    return self.zero;
                }
                if let Node::Neg(arg) = *self.node(rhs) {
                    return self.binary(BinOp::Add, lhs, arg);
                }
                if let Some((x, y)) = self.pair(lhs, BinOp::Add) {
                    if y == rhs {
                        return x;
                    }
                    if x == rhs {
                        return y;
                    }
                }
            }
            BinOp::Mul => {
                if lhs == self.zero || rhs == self.zero {
                    return self.zero;
                }
                if lhs == self.one {
                    return rhs;
                }
                if rhs == self.one {
                    return lhs;
                }
                if lhs == self.minus_one {
                    return self.neg(rhs);
                }
                if rhs == self.minus_one {
                    return self.neg(lhs);
                }
                if let Some((x, y)) = self.pair(lhs, BinOp::Div)
                    && y == rhs
                {
                    return x;
                }
                if let Some((x, y)) = self.pair(rhs, BinOp::Div)
                    && y == lhs
                {
                    return x;
                }
            }
            BinOp::Div => {
                if rhs == self.one {
                    return lhs;
                }
                // A refused denominator must never be hidden by 0/x or x/x.
                if rhs == self.zero {
                    return self.intern(Node::Binary(op as u8, lhs, rhs), None);
                }
                if lhs == self.zero {
                    return self.zero;
                }
                if lhs == rhs {
                    return self.one;
                }
                if let Some((x, y)) = self.pair(rhs, BinOp::Div)
                    && x == self.one
                {
                    return self.binary(BinOp::Mul, lhs, y);
                }
                if let Some((x, y)) = self.pair(lhs, BinOp::Mul) {
                    if y == rhs {
                        return x;
                    }
                    if x == rhs {
                        return y;
                    }
                }
            }
            BinOp::Pow => {
                if rhs == self.zero {
                    return self.one;
                }
                if lhs == self.zero {
                    return self.zero;
                }
                if lhs == self.one {
                    return self.one;
                }
                if rhs == self.one {
                    return lhs;
                }
            }
            _ => {}
        }
        if matches!(op, BinOp::Add | BinOp::Mul) && lhs > rhs {
            std::mem::swap(&mut lhs, &mut rhs);
        }
        if let (Some(a), Some(b)) = (self.values[lhs], self.values[rhs]) {
            let value = match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => a / b,
                BinOp::Pow => a.powf(b),
                BinOp::Lt => (a < b) as u8 as f64,
                BinOp::Gt => (a > b) as u8 as f64,
                BinOp::Le => (a <= b) as u8 as f64,
                BinOp::Ge => (a >= b) as u8 as f64,
                BinOp::EqEq => (a == b) as u8 as f64,
                BinOp::Ne => (a != b) as u8 as f64,
            };
            return self.constant(value);
        }
        self.intern(Node::Binary(op as u8, lhs, rhs), None)
    }

    fn builtin(&mut self, callee: &'static str, mut args: Vec<NodeId>) -> NodeId {
        // ParsingDriver fills the one-argument normal distribution forms with
        // the canonical Zero and One nodes, not written decimal constants.
        if matches!(callee, "normcdf" | "normpdf") && args.len() == 1 {
            args.extend([self.zero, self.one]);
        }
        let mut negative = false;
        if matches!(callee, "log" | "log10") && args.len() == 1 {
            // AddLog/AddLog10 turn log(1/x) into -log(x). Each step consumes
            // one normalized division node, so deeply nested reciprocals do
            // not add a recursive collector walk.
            while let Some((numerator, denominator)) = self.pair(args[0], BinOp::Div) {
                if numerator != self.one {
                    break;
                }
                args[0] = denominator;
                negative = !negative;
            }
        }
        let node = if let Some(value) = self.call_value(callee, &args) {
            self.constant(value)
        } else {
            self.intern(Node::Builtin(callee, args), None)
        };
        if negative { self.neg(node) } else { node }
    }

    fn call_value(&self, callee: &str, args: &[NodeId]) -> Option<f64> {
        let value = self.values[*args.first()?]?;
        if matches!(callee, "normcdf" | "normpdf") && args.len() == 3 {
            let (mean, deviation) = (self.values[args[1]]?, self.values[args[2]]?);
            let standardized = (value - mean) / deviation;
            return Some(if callee == "normcdf" {
                0.5 * (1.0 + libm::erf(standardized / std::f64::consts::SQRT_2))
            } else {
                1.0 / (deviation
                    * (2.0 * std::f64::consts::PI).sqrt()
                    * (standardized.powi(2) / 2.0).exp())
            });
        }
        if args.len() == 2 {
            let other = self.values[args[1]]?;
            return match callee {
                "max" => Some(if value < other { other } else { value }),
                "min" => Some(if value > other { other } else { value }),
                _ => None,
            };
        }
        if args.len() != 1 {
            return None;
        }
        Some(match callee {
            "exp" => value.exp(),
            "log" => value.ln(),
            "log10" => value.log10(),
            "cos" => value.cos(),
            "sin" => value.sin(),
            "tan" => value.tan(),
            "acos" => value.acos(),
            "asin" => value.asin(),
            "atan" => value.atan(),
            "cosh" => value.cosh(),
            "sinh" => value.sinh(),
            "tanh" => value.tanh(),
            "acosh" => value.acosh(),
            "asinh" => value.asinh(),
            "atanh" => value.atanh(),
            "sqrt" => value.sqrt(),
            "cbrt" => value.cbrt(),
            "abs" => value.abs(),
            "erf" => libm::erf(value),
            "erfc" => libm::erfc(value),
            "sign" => {
                if value > 0.0 {
                    1.0
                } else if value < 0.0 {
                    -1.0
                } else {
                    0.0
                }
            }
            _ => return None,
        })
    }
}

fn integer_prefix(text: &str) -> Option<i32> {
    let bytes = text.as_bytes();
    let start = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let end = start
        + bytes[start..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
    (end > start).then(|| text[..end].parse().ok()).flatten()
}

/// DynareBison's date_expr action wraps the written DATE and appends each
/// offset token. Spaces and comments do not enter that generated identity.
pub(crate) fn path_learning_date(text: &str) -> String {
    let compact: String = crate::engine::language::lexer::tokenize(text)
        .iter()
        .filter(|token| token.kind != crate::engine::language::lexer::TokenKind::Eof)
        .map(|token| token.text(text))
        .collect();
    match compact.split_once('+') {
        Some((date, offsets)) => format!("dates('{date}')+{offsets}"),
        None => format!("dates('{compact}')"),
    }
}

/// DynareFlex recognizes these tokens without case, while an identifier or an
/// external function keeps its exact spelling. LN has the LOG semantic action.
fn builtin(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("ln") {
        return Some("log");
    }
    const BUILTINS: &[&str] = &[
        "exp", "log", "log10", "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh",
        "asinh", "acosh", "atanh", "sqrt", "cbrt", "max", "min", "abs", "sign", "normcdf",
        "normpdf", "erf", "erfc", "diff", "sum",
    ];
    BUILTINS
        .iter()
        .find(|builtin| name.eq_ignore_ascii_case(builtin))
        .copied()
}

fn binary_text(op: u8) -> &'static str {
    const TEXT: &[&str] = &["+", "-", "*", "/", "^", "<", ">", "<=", ">=", "==", "!="];
    TEXT[op as usize]
}

fn constant_text(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return "Inf".into();
    }
    if value == 0.0 {
        return "0".into();
    }
    let scientific = format!("{value:.15e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    let digits = mantissa.replace('.', "").trim_end_matches('0').to_string();
    if !(-4..16).contains(&exponent) {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!("{mantissa}e{exponent:+03}");
    }
    let point = exponent + 1;
    if point <= 0 {
        return format!("0.{}{digits}", "0".repeat((-point) as usize));
    }
    let point = point as usize;
    if point >= digits.len() {
        return format!("{digits}{}", "0".repeat(point - digits.len()));
    }
    format!("{}.{}", &digits[..point], &digits[point..])
}
