//! Proven model-local declarations, definitions, and bound reads.
//!
//! Identities use expanded execution order. A written span alone cannot identify
//! a repeated macro execution. Source origins remain in the written model map.

use std::collections::{HashMap, HashSet};

use crate::engine::language::expr::{ExprId, ExprKind};
use crate::engine::language::intern::Name;
use crate::engine::language::model::Model;
use crate::engine::language::span::Span;

#[derive(Clone, Debug)]
pub struct LocalDeclaration {
    pub name: Name,
    pub span: Span,
    pub parse_order: usize,
    /// Index in `Model::written_declarations`, for verified source mapping.
    pub declaration_index: usize,
    pub tex_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LocalDefinition {
    pub name: Name,
    pub target_span: Span,
    pub parse_order: usize,
    /// First execution token after the completed definition.
    pub end_order: usize,
    pub dimension: Option<Name>,
    /// Index in `Model::written_equations`, including removed written rows.
    pub equation_index: usize,
    pub rhs_expr: ExprId,
    /// Index in this inventory's declaration list.
    pub declaration: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct LocalUse {
    pub name: Name,
    pub span: Span,
    pub full_span: Span,
    pub timing: i32,
    pub parse_order: usize,
    pub dimension: Option<Name>,
    pub equation_index: usize,
    /// Index in this inventory's definitions; absent for a declaration alone
    /// or the pinned quiet cross-tree case.
    pub definition: Option<usize>,
    pub declaration: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalBinding {
    pub name: Name,
    pub declaration: Option<usize>,
    pub definition: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct ModelLocals {
    pub declarations: Vec<LocalDeclaration>,
    pub definitions: Vec<LocalDefinition>,
    pub uses: Vec<LocalUse>,
}

impl ModelLocals {
    pub fn collect(model: &Model) -> Self {
        Self::collect_before(model, None)
    }

    pub(crate) fn collect_before(model: &Model, stop: Option<usize>) -> Self {
        let accepted_events =
            crate::engine::diagnostics::parse_preflight::accepted_symbol_events(model, stop);
        Self::collect_accepted(model, stop, &accepted_events)
    }

    pub(crate) fn collect_accepted(
        model: &Model,
        stop: Option<usize>,
        accepted_events: &crate::engine::diagnostics::parse_preflight::AcceptedEvents,
    ) -> Self {
        let mut facts = Self::default();
        let indexed = model.history.local_reads.as_deref();
        if indexed == Some(&[])
            && model.model_local_variables.is_empty()
            && model.valid_model_local_targets.is_empty()
        {
            return facts;
        }
        let mut declarations = HashMap::new();
        for (declaration_index, row) in model.written_declarations.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if row.written_kind != "model_local_variable" {
                continue;
            }
            let decl = &row.declaration;
            if !accepted_events.contains(&decl.symbol_type_context.index().saturating_sub(1)) {
                continue;
            }
            // A refused different-type declaration is not a local binding.
            let earlier = model
                .symbol_events_rev(decl.name)
                .find(|(index, _)| *index < decl.symbol_type_context.index().saturating_sub(1));
            if earlier.is_some_and(|(_, event)| event.kind.as_str() != "model_local_variable") {
                continue;
            }
            declarations
                .entry(decl.name)
                .or_insert(facts.declarations.len());
            facts.declarations.push(LocalDeclaration {
                name: decl.name,
                span: decl.span,
                parse_order: decl.parse_order,
                declaration_index,
                tex_name: decl.tex_name.clone(),
            });
        }
        let mut definitions = HashMap::new();
        for (equation_index, row) in model.written_equations.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            let eq = &row.equation;
            let Some(lhs) = eq
                .lhs_expr
                .filter(|lhs| model.valid_model_local_targets.contains(lhs))
            else {
                continue;
            };
            let ExprKind::Ident {
                name, ident_span, ..
            } = model.exprs.get(lhs).kind
            else {
                continue;
            };
            let Some(rhs_expr) = eq.rhs_expr else {
                continue;
            };
            if stop.is_some_and(|stop| eq.active_tokens.end + 1 > stop)
                || stop.is_some() && definitions.contains_key(&(row.dimension, name))
            {
                continue;
            }
            let index = facts.definitions.len();
            definitions.insert((row.dimension, name), index);
            facts.definitions.push(LocalDefinition {
                name,
                target_span: ident_span,
                parse_order: eq.parse_order,
                end_order: eq.active_tokens.end + 1,
                dimension: row.dimension,
                equation_index,
                rhs_expr,
                declaration: declarations.get(&name).copied(),
            });
        }
        let mut reads: Vec<_> = if let Some(indices) = indexed {
            indices
                .iter()
                .map(|&index| &model.model_expression_uses[index])
                .collect()
        } else {
            model
                .model_expression_uses
                .iter()
                .take_while(|_| !crate::engine::control::cancelled())
                .filter(|read| {
                    model.symbol_kind_in_context(read.name, read.context)
                        == Some("model_local_variable")
                })
                .collect()
        };
        if reads.is_empty() {
            return facts;
        }
        reads.sort_by_key(|read| read.parse_order);
        for (equation_index, row) in model.written_equations.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            let eq = &row.equation;
            let first = reads.partition_point(|read| read.parse_order < eq.active_tokens.start);
            let end = stop.map_or(eq.active_tokens.end, |s| s.min(eq.active_tokens.end));
            let candidates = &reads[first..];
            let candidates =
                &candidates[..candidates.partition_point(|read| read.parse_order < end)];
            if candidates.is_empty() {
                continue;
            }
            // Recovery can retain a read outside the completed expression.
            // Check tree membership only when this equation has candidates.
            #[cfg(test)]
            LOCAL_WALKS.update(|n| n + 1);
            let roots = [if eq.is_local { None } else { eq.lhs_expr }, eq.rhs_expr];
            let names: HashSet<_> = roots
                .into_iter()
                .flatten()
                .flat_map(|expr| {
                    model
                        .exprs
                        .walk_idents(expr)
                        .map(|read| (read.name, read.span))
                })
                .collect();
            for read in candidates
                .iter()
                .filter(|read| names.contains(&(read.name, read.span)))
            {
                let definition = definitions.get(&(row.dimension, read.name)).copied();
                // A definition already establishes this binding. Later explicit
                // metadata belongs to the same identity without making a bare
                // declaration available before its execution.
                let declaration = definition
                    .and_then(|index| facts.definitions[index].declaration)
                    .or_else(|| {
                        let &index = declarations.get(&read.name)?;
                        if facts.declarations[index].parse_order <= read.parse_order {
                            Some(index)
                        } else if indexed.is_none() {
                            // Owned declarations may have been reordered.
                            facts.declaration_before(read.name, read.parse_order)
                        } else {
                            None
                        }
                    });
                facts.uses.push(LocalUse {
                    name: read.name,
                    span: read.span,
                    full_span: read.full_span,
                    timing: read.timing,
                    parse_order: read.parse_order,
                    dimension: row.dimension,
                    equation_index,
                    definition,
                    declaration,
                });
            }
        }
        facts.uses.sort_by_key(|read| read.parse_order);
        facts
    }

    fn declaration_before(&self, name: Name, order: usize) -> Option<usize> {
        self.declarations
            .iter()
            .enumerate()
            .find(|(_, decl)| decl.name == name && decl.parse_order <= order)
            .map(|(index, _)| index)
    }

    /// Names available at a model-expression token. Explicit declarations are
    /// global; completed definitions are available only in their model scope.
    pub fn available(&self, dimension: Option<Name>, parse_order: usize) -> Vec<LocalBinding> {
        let mut names = HashSet::new();
        let mut bindings = Vec::new();
        for (index, decl) in self.declarations.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if decl.parse_order > parse_order || !names.insert(decl.name) {
                continue;
            }
            bindings.push(LocalBinding {
                name: decl.name,
                declaration: Some(index),
                definition: self.definitions.iter().position(|definition| {
                    definition.dimension == dimension && definition.name == decl.name
                }),
            });
        }
        for (index, definition) in self.definitions.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if definition.dimension != dimension
                || definition.end_order > parse_order
                || !names.insert(definition.name)
            {
                continue;
            }
            bindings.push(LocalBinding {
                name: definition.name,
                declaration: definition.declaration,
                definition: Some(index),
            });
        }
        bindings
    }
}

/// Whether a name can be used for a local declaration and definition target.
/// The pin's symbol production permits some keyword tokens; reserved functions,
/// expression operators, and non-symbol statement/block tokens remain excluded.
pub fn is_local_name(name: &str) -> bool {
    crate::engine::language::parser::is_model_local_name(name)
}

#[cfg(test)]
thread_local! {
    static LOCAL_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static SCOPE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn local_binding_checks_visit_only_equations_with_local_reads() {
    // Reading local bindings used to walk all expression trees, even if
    // no local was in scope. Repeated macro sites must retain each read.
    for width in [1, 9, 61] {
        for copies in [0, 1, 3] {
            let local = if copies == 0 {
                String::new()
            } else {
                format!("#t=p;\n@#for i in 1:{copies}\ny=t+y;\n@#endfor\n")
            };
            let text = format!(
                "var y; parameters p; model;\n{local}{}end;",
                "y=p*y(-1);\n".repeat(width)
            );
            let mut ws = crate::Workspace::new();
            ws.update_document("test.mod", &text);
            let model = ws.get_model("test.mod").unwrap();
            LOCAL_WALKS.set(0);
            let facts = ModelLocals::collect(model);
            assert_eq!(facts.definitions.len(), usize::from(copies > 0));
            assert_eq!(facts.uses.len(), copies);
            assert!(facts.uses.iter().all(|read| read.definition == Some(0)));
            assert!(
                facts
                    .uses
                    .windows(2)
                    .all(|pair| pair[0].parse_order < pair[1].parse_order)
            );
            assert!(
                LOCAL_WALKS.get() <= copies,
                "{} trees for {copies} local reads",
                LOCAL_WALKS.get()
            );
            let mut copy = model.clone();
            let rebuilt = ModelLocals::collect(&copy);
            let links = |f: &ModelLocals| {
                f.uses
                    .iter()
                    .map(|u| (u.parse_order, u.equation_index, u.definition, u.declaration))
                    .collect::<Vec<_>>()
            };
            assert_eq!(links(&facts), links(&rebuilt));
            copy.model_expression_uses.clear();
            assert!(ModelLocals::collect(&copy).uses.is_empty());
        }
    }
}

/// Current aggregate or dimension model body, including incomplete input.
/// `None` means outside a model body; `Some(None)` is the aggregate model.
pub fn scope_at_order(model: &Model, order: usize) -> Option<Option<Name>> {
    // An unfinished body may extend one token beyond its recorded range
    // at EOF. Ordinary cursor positions use the ordered parent index.
    let candidates = if model
        .expanded_tokens
        .get(order)
        .is_some_and(|token| token.kind == crate::engine::language::lexer::TokenKind::Eof)
    {
        model.statements.as_slice()
    } else {
        model.statement_candidates_at(order)
    };
    let statement = candidates.iter().find(|statement| {
        #[cfg(test)]
        SCOPE_VISITS.with(|count| count.set(count.get() + 1));
        if !matches!(statement.name.as_str(), "model" | "model_replace") {
            return false;
        }
        let body_end = statement
            .token_range
            .clone()
            .rev()
            .find(|&index| {
                model.expanded_tokens.get(index).is_some_and(|token| {
                    token.kind == crate::engine::language::lexer::TokenKind::Ident
                        && token.text(&model.source).eq_ignore_ascii_case("end")
                })
            })
            .unwrap_or_else(|| {
                statement.token_range.end
                    + usize::from(
                        !statement.complete
                            && model
                                .expanded_tokens
                                .get(statement.token_range.end)
                                .is_some_and(|token| {
                                    token.kind == crate::engine::language::lexer::TokenKind::Eof
                                }),
                    )
            });
        order >= statement.opener_range.end && order < body_end
    })?;
    Some(statement.dimension.as_ref().and_then(|name| {
        model
            .heterogeneous_models
            .iter()
            .find(|block| model.name(block.dimension) == name)
            .map(|block| block.dimension)
    }))
}
