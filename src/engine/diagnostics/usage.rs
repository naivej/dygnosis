//! Private Check usage tree. The written arena and its references stay intact.
//!
//! Dynare 7.2 DataTree constructors simplify while parsing, before collection.
//! Reuse complete model names from immutable parses. Other roots share a
//! lazy constructor graph. Local definitions extend the collected names.

use std::collections::{HashMap, HashSet};

use crate::engine::language::constructor::{
    ConstructorContext, ConstructorTree, DataTreeScope, NodeId,
};
use crate::engine::language::expr::{ExprId, ExprKind, ExprTable};
use crate::engine::language::intern::Name;
use crate::engine::language::model::{
    Model, PacTargetComponentRow, PacTargetInfoRow, SemiStructuralKind, SemiStructuralValue,
};

pub(crate) struct Usage<'a> {
    model: &'a Model,
    live: std::cell::OnceCell<HashSet<Name>>,
    graph: std::cell::OnceCell<UsageGraph>,
}

struct UsageGraph {
    tree: ConstructorTree,
    normalized: ExprTable<NodeId>,
    locals: HashMap<(DataTreeScope, Name), ExprId>,
}

#[cfg(test)]
thread_local! {
    static SCOPE_WALKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static USAGE_BUILDS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static MODEL_WALKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

#[cfg(feature = "mcp-reuse")]
#[test]
fn check_usage_reuses_interned_external_function_names() {
    // Classifying each constructed call used to copy the whole callee
    // before looking up its builtin meaning. Only arguments are reads.
    use crate::retained_memory::{Owner, Scope};
    for calls in [1, 5, 19] {
        let peak = |width| {
            let name = format!("compute{}", "q".repeat(width));
            let rhs = vec![format!("{name}(x)"); calls].join("+");
            let model = crate::parse(&format!(
                "external_function(name={name},nargs=1); var y; parameters x; model; y={rhs}; end;"
            ));
            let owner = Owner::new();
            let usage = Usage::new(&model);
            let names = {
                let _guard = Scope::enter(owner.clone());
                usage.names(model.equations[0].rhs_expr)
            };
            assert_eq!(names.len(), 1);
            assert_eq!(model.name(*names.iter().next().unwrap()), "x");
            owner.peak_bytes()
        };
        assert_eq!(peak(0), peak(8192), "{calls} calls");
    }
}

#[cfg(feature = "mcp-reuse")]
#[test]
fn shared_constructor_walk_bounds_scratch_and_charges_each_visit() {
    // A table entry per visited node used more memory than the pending
    // model roots. Shrinking it must not skip charges for shared children
    // or leak an unvisited name into a single-root query.
    use crate::retained_memory::{Owner, Scope};
    for n in [127, 509, 2051] {
        let mut text = "var y; parameters x hidden; model;".to_owned();
        for k in 2..n + 2 {
            text.push_str(&format!("y=x+{k};"));
        }
        text.push_str("end;");
        let model = crate::parse(&text);
        let graph = UsageGraph::new(&model);
        let roots: Vec<_> = model.usage_roots().collect();
        assert_eq!(roots.len(), 2 * n);
        for selected in [&roots[1..2], roots.as_slice()] {
            let mut visits = 0;
            let owner = Owner::new();
            let names = {
                let _guard = Scope::enter(owner.clone());
                graph
                    .tree
                    .surviving_names(
                        selected.iter().copied(),
                        &graph.normalized,
                        &graph.locals,
                        || {
                            visits += 1;
                            Ok::<_, ()>(())
                        },
                    )
                    .unwrap()
            };
            let names: HashSet<_> = names.into_iter().map(|name| model.name(name)).collect();
            let (expected, work) = if selected.len() == 1 {
                (HashSet::from(["x"]), 3)
            } else {
                (HashSet::from(["x", "y"]), 4 * n)
            };
            assert_eq!(names, expected, "{n}");
            assert_eq!(visits, work, "{n}");
            let peak = owner.peak_bytes();
            assert!(
                peak <= 3 * std::mem::size_of::<NodeId>() * selected.len() + 512,
                "{peak} bytes visiting {} roots",
                selected.len()
            );
            let mut remaining = work - 1;
            let result = graph.tree.surviving_names(
                selected.iter().copied(),
                &graph.normalized,
                &graph.locals,
                || {
                    remaining = remaining.checked_sub(1).ok_or("stopped")?;
                    Ok(())
                },
            );
            assert_eq!(result, Err("stopped"), "{n}");
        }
    }
}

#[test]
fn usage_respects_skipped_binding_slots_and_scopes_of_new_roots() {
    // Parser scope already proves the tree of each real read. Binding targets
    // leave gaps, but must not shift following reads or become uses themselves.
    for width in [1, 3, 17] {
        let locals = (0..width)
            .map(|i| format!("#l{i}=p+{i};\n"))
            .collect::<String>();
        for steady in ["", "steady_state_model; y=q; end;"] {
            let text =
                format!("var y; varexo e; parameters p q; model;\n{locals} y=e+l0; end; {steady}");
            let mut model = crate::parse(&text);
            let name = |n| model.intern.lookup(n).unwrap();
            let (p, q, e, local) = (name("p"), name("q"), name("e"), name("l0"));
            SCOPE_WALKS.set(0);
            let usage = Usage::new(&model);
            assert!(
                usage
                    .model_names()
                    .is_superset(&HashSet::from([e, p, local])),
                "{text}"
            );
            assert!(!usage.model_names().contains(&q), "{text}");
            assert_eq!(
                usage.steady_state_names().contains(&q),
                !steady.is_empty(),
                "{text}"
            );
            assert_eq!(
                SCOPE_WALKS.get(),
                0,
                "revisited completed expression scopes in {text}"
            );
            // A library caller can append expressions without constructor
            // records. Infer that read's tree from its new owning equation.
            let template = model.equations[width].rhs_expr.unwrap();
            let span = model.exprs.get(template).span;
            let added = model.exprs.alloc(
                ExprKind::Ident {
                    name: local,
                    timing: 0,
                    ident_span: span,
                    timing_span: None,
                },
                span,
            );
            model.equations[width].rhs_expr = Some(added);
            let usage = Usage::new(&model);
            assert!(usage.model_names().contains(&p), "{text}");
            assert!(!usage.model_names().contains(&e), "{text}");
        }
    }
}

#[test]
fn workspace_checks_keep_the_surviving_names_without_rebuilding_the_tree() {
    // Unused parameters and exogenous variables depend on constructor
    // identity, not on spelling alone or the parameter's assigned value.
    use crate::engine::workspace::Workspace;
    for (term, used) in [
        ("p", true),
        ("0*p", false),
        ("0.0*p", true),
        ("p-p", false),
        ("p/p", false),
        ("exp(p)", true),
        ("(p+q)-q", true),
    ] {
        for (shock, live) in [("e", true), ("0*e", false)] {
            let mut ws = Workspace::new();
            for value in ["1", "0", "9"] {
                let source = format!(
                    "var y; varexo e; parameters p q; p={value}; q=.2; model; y=({term})+({shock}); end;"
                );
                ws.update_document("root.mod", source.clone());
                USAGE_BUILDS.set(0);
                let model = ws.effective_model_snapshot("root.mod").unwrap();
                let names = |model: &Model| {
                    let usage = Usage::new(model);
                    let has = |name| {
                        usage
                            .model_names()
                            .contains(&model.intern.lookup(name).unwrap())
                    };
                    (has("p"), has("e"))
                };
                assert_eq!(names(&model), (used, live), "{source}");
                let rows = super::analyze(&model);
                assert_eq!(
                    rows.iter().any(|d| d.code == "E021"),
                    !live,
                    "{source}: {rows:?}"
                );
                assert_eq!(
                    USAGE_BUILDS.get(),
                    0,
                    "{source}: re-constructed parsed equations"
                );
                let editable = crate::parse(&source);
                assert_eq!(names(&editable), (used, live), "{source}");
                let mut clone = (*model).clone();
                clone.equations.clear();
                assert_eq!(
                    names(&clone),
                    (false, false),
                    "stale roots on clone of {source}"
                );
            }
        }
    }
}

#[test]
fn live_names_are_shared_without_leaking_steady_state_or_pac_uses() {
    // Exogenous exemptions, model uses, and steady-state uses have distinct
    // scopes even when Check shares a single constructor graph.
    for term in ["p", "live", "0*p"] {
        for extra in [
            "",
            "steady_state_model; y=p; end;",
            "pac_model(model_name=pac_y,auxiliary_model_name=target_var,discount=p);",
        ] {
            let source = format!(
                "var y; varexo e; parameters p; p=.5; model; #live=p; y=e+{term}; end; {extra}"
            );
            let model = crate::parse(&source);
            USAGE_BUILDS.set(0);
            MODEL_WALKS.set(0);
            let rows = super::analyze(&model);
            assert!(
                !rows.iter().any(|row| row.code == "E021"),
                "{source} {rows:?}"
            );
            assert_eq!(
                rows.iter().any(|row| row.code == "W022"),
                term == "0*p" && !extra.starts_with("steady_state"),
                "{source} {rows:?}"
            );
            assert_eq!(USAGE_BUILDS.get(), 1, "{source}");
            assert_eq!(MODEL_WALKS.get(), 1, "{source}");
        }
    }
}

impl UsageGraph {
    fn new(model: &Model) -> Self {
        #[cfg(test)]
        USAGE_BUILDS.update(|n| n + 1);
        // AddLocalVariable belongs to one DataTree. A heterogeneous body may
        // define the same local name as the aggregate model with another RHS.
        let mut pending: Vec<_> = model
            .steady_state_equations
            .iter()
            .filter_map(|equation| equation.lhs_expr)
            .chain(
                model
                    .written_equations
                    .iter()
                    .filter(|row| row.equation.is_local)
                    .filter_map(|row| row.equation.lhs_expr),
            )
            .collect();
        let mut binding_targets = HashSet::new();
        while let Some(id) = pending.pop() {
            if crate::engine::control::cancelled() {
                break;
            }
            if !binding_targets.insert(id) {
                continue;
            }
            match &model.exprs.get(id).kind {
                ExprKind::Unary { arg, .. }
                | ExprKind::SteadyState { arg }
                | ExprKind::Expectation { arg, .. } => pending.push(*arg),
                ExprKind::Binary { lhs, rhs, .. } => pending.extend([*lhs, *rhs]),
                ExprKind::Call { args, .. } => pending.extend(args),
                _ => {}
            }
        }

        // All non-binding expressions in an intact arena already have a
        // captured scope. Public library callers can add new nodes, so infer
        // scopes from the owning roots when the two sets do not partition it.
        let infer_scopes = model.constructor_receipts.len() + binding_targets.len()
            != model.exprs.len()
            || binding_targets
                .iter()
                .any(|id| model.constructor_receipts.get(id).is_some());
        let mut locals = HashMap::new();
        let mut contexts = HashMap::new();
        let trees = std::iter::once((DataTreeScope::Dynamic, model.equations.as_slice())).chain(
            model.heterogeneous_models.iter().map(|block| {
                (
                    DataTreeScope::Heterogeneous(block.dimension),
                    block.equations.as_slice(),
                )
            }),
        );
        for (context, equations) in trees {
            if crate::engine::control::cancelled() {
                break;
            }
            for eq in equations {
                if crate::engine::control::cancelled() {
                    break;
                }
                if eq.is_local
                    && model.model_local_action_attempted(eq)
                    && let (Some(lhs), Some(rhs)) = (eq.lhs_expr, eq.rhs_expr)
                    && let ExprKind::Ident { name, .. } = model.exprs.get(lhs).kind
                {
                    locals.entry((context, name)).or_insert(rhs);
                }
                if !infer_scopes {
                    continue;
                }
                let mut pending: Vec<_> =
                    [eq.lhs_expr, eq.rhs_expr].into_iter().flatten().collect();
                while let Some(id) = pending.pop() {
                    if crate::engine::control::cancelled() {
                        break;
                    }
                    #[cfg(test)]
                    SCOPE_WALKS.update(|count| count + 1);
                    if contexts.insert(id, context).is_some() {
                        continue;
                    }
                    match &model.exprs.get(id).kind {
                        ExprKind::Unary { arg, .. }
                        | ExprKind::SteadyState { arg }
                        | ExprKind::Expectation { arg, .. } => pending.push(*arg),
                        ExprKind::Binary { lhs, rhs, .. } => pending.extend([*lhs, *rhs]),
                        ExprKind::Call { args, .. } => pending.extend(args),
                        _ => {}
                    }
                }
            }
        }
        if infer_scopes {
            let mut pending: Vec<_> = model
                .steady_state_equations
                .iter()
                .filter_map(|equation| {
                    equation
                        .rhs_expr
                        .map(|expr| (DataTreeScope::SteadyState, expr))
                })
                .chain(
                    model
                        .planner_objective_expr
                        .map(|expr| (DataTreeScope::Planner(0), expr)),
                )
                .collect();
            while let Some((context, id)) = pending.pop() {
                if crate::engine::control::cancelled() {
                    break;
                }
                if contexts.insert(id, context).is_some() {
                    continue;
                }
                match &model.exprs.get(id).kind {
                    ExprKind::Unary { arg, .. }
                    | ExprKind::SteadyState { arg }
                    | ExprKind::Expectation { arg, .. } => pending.push((context, *arg)),
                    ExprKind::Binary { lhs, rhs, .. } => {
                        pending.extend([(context, *lhs), (context, *rhs)])
                    }
                    ExprKind::Call { args, .. } => {
                        pending.extend(args.iter().map(|arg| (context, *arg)))
                    }
                    _ => {}
                }
            }
        }
        let mut usage = Self {
            tree: ConstructorTree::default(),
            normalized: ExprTable::default(),
            locals,
        };
        // The arena allocates children first. No recursive AST walk is needed,
        // and normalization work is bounded by the written arena size.
        for (id, expr) in model.exprs.iter() {
            if crate::engine::control::cancelled() {
                break;
            }
            // Path values have a separate persistent DataTree and never form
            // model usage roots. Parse already owns their constructor facts.
            let scope = model
                .constructor_receipts
                .get(&id)
                .map(|receipt| receipt.scope);
            if scope == Some(DataTreeScope::ShockPaths) {
                continue;
            }
            // Targets are written navigation nodes, not constructor reads.
            if binding_targets.contains(&id) {
                continue;
            }
            let literal = matches!(expr.kind, ExprKind::Number).then(|| {
                let text = model
                    .numeric_literal_texts
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| {
                        model.source[expr.span.start as usize..expr.span.end as usize].into()
                    });
                let value = model
                    .numeric_literals
                    .get(&id)
                    .copied()
                    .or_else(|| text.parse().ok());
                (text, value)
            });
            let context = scope
                .or_else(|| contexts.get(&id).copied())
                .unwrap_or(DataTreeScope::General);
            let ident_value = if let ExprKind::Ident { name, .. } = expr.kind {
                usage
                    .locals
                    .get(&(context, name))
                    .and_then(|rhs| usage.normalized.get(rhs))
                    .and_then(|n| usage.tree.value(*n))
            } else {
                None
            };
            let normalized = usage.tree.construct(
                id,
                &expr.kind,
                &usage.normalized,
                literal,
                ConstructorContext {
                    scope: context,
                    ident_value,
                },
                |name| model.name(name),
            );
            usage.normalized.insert(id, normalized);
        }
        usage
    }
}

impl<'a> Usage<'a> {
    pub(crate) fn new(model: &'a Model) -> Self {
        Self {
            model,
            live: Default::default(),
            graph: Default::default(),
        }
    }

    pub(crate) fn model_names(&self) -> &HashSet<Name> {
        if let Some(names) = self.model.history.model_names.as_ref() {
            return names;
        }
        self.live.get_or_init(|| {
            #[cfg(test)]
            MODEL_WALKS.update(|n| n + 1);
            self.names(self.model.usage_roots())
        })
    }

    pub(crate) fn exogenous_exemptions(&self) -> HashSet<Name> {
        let command_growth = self
            .model
            .semi_structural_commands
            .iter()
            .filter(|command| command.kind == SemiStructuralKind::PacModel)
            .flat_map(|command| &command.options)
            .filter_map(|option| match &option.value {
                SemiStructuralValue::Expression(expression)
                    if option.name.eq_ignore_ascii_case("growth") =>
                {
                    expression.expr
                }
                _ => None,
            });
        let component_growth = self
            .model
            .pac_target_info
            .iter()
            .flat_map(|block| &block.rows)
            .filter_map(|row| match row {
                PacTargetInfoRow::Component(component) => Some(component),
                _ => None,
            })
            .flat_map(|component| &component.rows)
            .filter_map(|row| match row {
                PacTargetComponentRow::Growth(expression) => expression.expr,
                _ => None,
            });
        let mut names = self.names(command_growth.chain(component_growth));
        names.extend(self.model.varexobs.iter().map(|observed| observed.name));
        names
    }

    /// Additional parameter uses from steady state. PAC discount and growth
    /// options do not add uses before transform substitutes them.
    pub(crate) fn steady_state_names(&self) -> HashSet<Name> {
        let mut names = self.names(
            self.model
                .steady_state_equations
                .iter()
                .filter_map(|eq| eq.rhs_expr),
        );
        for equation in &self.model.steady_state_equations {
            if crate::engine::control::cancelled() {
                return Default::default();
            }
            names.extend(
                equation
                    .steady_state_targets
                    .iter()
                    .map(|target| target.name),
            );
        }
        names
    }

    pub(crate) fn names(&self, roots: impl IntoIterator<Item = ExprId>) -> HashSet<Name> {
        self.collect_names(roots, || {
            if crate::engine::control::cancelled() {
                Err(
                    crate::engine::language::macro_expand::MacroEvalError::Limit(
                        "request cancelled",
                    ),
                )
            } else {
                Ok(())
            }
        })
        .unwrap_or_default()
    }

    pub(crate) fn names_budgeted(
        &self,
        roots: impl IntoIterator<Item = ExprId>,
        budget: &mut crate::engine::language::macro_expr::MacroBudget,
    ) -> Result<HashSet<Name>, crate::engine::language::macro_expand::MacroEvalError> {
        self.collect_names(roots, || budget.spend_work(1))
    }

    fn collect_names(
        &self,
        roots: impl IntoIterator<Item = ExprId>,
        visit: impl FnMut() -> Result<(), crate::engine::language::macro_expand::MacroEvalError>,
    ) -> Result<HashSet<Name>, crate::engine::language::macro_expand::MacroEvalError> {
        let mut roots = roots.into_iter().peekable();
        if roots.peek().is_none() {
            return Ok(HashSet::new());
        }
        let graph = self.graph.get_or_init(|| UsageGraph::new(self.model));
        graph
            .tree
            .surviving_names(roots, &graph.normalized, &graph.locals, visit)
    }
}
