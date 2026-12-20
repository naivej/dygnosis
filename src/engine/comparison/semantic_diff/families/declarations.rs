use super::*;

fn dimension(model: &Model, written: &WrittenDeclaration) -> FieldState {
    FieldState::optional_text(
        written
            .declaration
            .heterogeneity
            .map(|(name, _)| model.name(name)),
    )
}

fn primary_written<'a>(
    table: &SymbolTable<'a>,
    side: Option<&RowSide>,
) -> Option<&'a WrittenDeclaration> {
    let model = table.model;
    let side = side?;
    let proof = side.provenance.as_ref()?;
    let order = proof.parse_order?;
    let statement = proof.statement_id?;
    let name = model.intern.lookup(&side.name)?;
    table
        .written_at(order, name)
        .iter()
        .copied()
        .find(|written| {
            written.statement_id == statement
                && (written.token_range.contains(&order) || written.token_range.end == order)
                && model.statements.get(statement).is_some_and(|parent| {
                    parent.id == statement
                        && parent.token_range.start <= written.token_range.start
                        && written.token_range.end <= parent.token_range.end
                })
        })
}

/// Enrich an existing primary object only when it owns this exact declaration.
pub(super) fn enrich_primary(
    tables: &[SymbolTable<'_>; 2],
    diff: &mut ModelDiff,
    claims: &mut TokenClaims,
) -> [BTreeSet<usize>; 2] {
    let (before, after) = (tables[0].model, tables[1].model);
    let mut owned = [BTreeSet::new(), BTreeSet::new()];
    for row in diff.semantic.rows.iter_mut().filter(|row| {
        row.family == SemanticFamily::Symbols && row.count_unit == CountUnit::FinalFact
    }) {
        let old = primary_written(&tables[0], row.before.as_ref());
        let new = primary_written(&tables[1], row.after.as_ref());
        if old.is_none() && new.is_none() {
            continue;
        }
        for (index, model, side, written, row_side) in [
            (0, before, Side::Before, old, &mut row.before),
            (1, after, Side::After, new, &mut row.after),
        ] {
            if let Some(written) = written {
                owned[index].insert(written.declaration.parse_order);
                claims.claim(side, written.statement_id, written.token_range.clone());
                if let Some(row_side) = row_side {
                    row_side.context = occurrences::statement_side(
                        model,
                        written.statement_id,
                        &row_side.name,
                        row_side.scope.clone(),
                    )
                    .context;
                }
            }
        }
        let field = FieldChange::new(
            "written_dimension",
            "Written declaration dimension",
            old.map(|written| dimension(before, written))
                .unwrap_or_else(FieldState::absent),
            new.map(|written| dimension(after, written))
                .unwrap_or_else(FieldState::absent),
        );
        if field.changed && !row.facets.contains(&ChangeFacet::Scope) {
            row.facets.push(ChangeFacet::Scope);
        }
        row.fields.push(field);
        let kind = FieldChange::new(
            "written_kind",
            "Written declaration kind",
            old.map(|written| FieldState::text(&written.written_kind))
                .unwrap_or_else(FieldState::absent),
            new.map(|written| FieldState::text(&written.written_kind))
                .unwrap_or_else(FieldState::absent),
        );
        if kind.changed && !row.facets.contains(&ChangeFacet::SymbolKind) {
            row.facets.push(ChangeFacet::SymbolKind);
        }
        row.fields.push(kind);
    }
    if let Some(coverage) = diff
        .coverage
        .families
        .iter_mut()
        .find(|entry| entry.family == SemanticFamily::Symbols)
    {
        coverage.fields.push("written_dimension".into());
        coverage.fields.push("written_kind".into());
        coverage.fields.sort();
        coverage.fields.dedup();
    }
    owned
}

// For ordinary declarations primary_context has claimed the tokens of
// every final name, and the primary symbol coverage includes every field
// below. Equal sequences under paired parents cannot add values or ranks.
pub(super) fn unchanged(
    pairs: &occurrences::ParentPairs<'_>,
    tables: &[SymbolTable<'_>; 2],
    owned: &[BTreeSet<usize>; 2],
    other: [&[CapturedFact]; 2],
) -> bool {
    let (old, new) = (
        &pairs.before.model.written_declarations,
        &pairs.after.model.written_declarations,
    );
    if old.len() != new.len() || !owned.iter().all(BTreeSet::is_empty) {
        return false;
    }
    for (table, facts) in tables.iter().zip(other) {
        // Other facts on the same parent could also depend on the order
        // among its children. Keep full detail for mixed producers.
        if table
            .model
            .fact_receipts
            .contains_key("written_declaration")
            || facts.iter().filter_map(parent_id).any(|id| {
                table
                    .model
                    .statements
                    .get(id)
                    .is_some_and(|s| s.kind == StatementKind::Declaration)
            })
        {
            return false;
        }
    }
    old.iter().zip(new).all(|(a, b)| {
        let (left, right) = (&a.declaration, &b.declaration);
        let name = pairs.before.model.name(left.name);
        matches!(
            a.written_kind.as_str(),
            "var" | "varexo" | "varexo_det" | "parameters"
        ) && a.written_kind == b.written_kind
            && name == pairs.after.model.name(right.name)
            && left.long_name == right.long_name
            && left.tex_name == right.tex_name
            && left.log_transform == right.log_transform
            && left.heterogeneity.is_none()
            && right.heterogeneity.is_none()
            && pairs.before_to_after.get(&a.statement_id) == Some(&b.statement_id)
            && tables.iter().zip([a, b]).all(|(table, written)| {
                table.contains(written.declaration.name)
                    && parent_at_order(table.model, written.declaration.parse_order)
                        == Some(written.statement_id)
                    && table
                        .model
                        .statements
                        .get(written.statement_id)
                        .is_some_and(|s| {
                            s.kind == StatementKind::Declaration && s.dimension.is_none()
                        })
            })
    })
}

#[cfg(test)]
thread_local! { static DETAILS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

pub(super) fn collect(
    table: &SymbolTable<'_>,
    facts: &mut Vec<CapturedFact>,
    owned: &BTreeSet<usize>,
) {
    let model = table.model;
    for (index, written) in model.written_declarations.iter().enumerate() {
        // This command sets a convention on an existing symbol. Its primary
        // predetermined field owns that fact; it declares no new symbol kind.
        let convention = written.written_kind == "predetermined_variables"
            && table.contains(written.declaration.name);
        if written.written_kind == "model_local_variable"
            || convention
            || owned.contains(&written.declaration.parse_order)
        {
            continue;
        }
        let name = model.name(written.declaration.name);
        #[cfg(test)]
        DETAILS.update(|count| count + 1);
        let mut value = fact(
            model,
            SemanticFamily::Symbols,
            "written_declaration",
            name,
            vec![name.into()],
            Some(written.declaration.parse_order),
            index,
        );
        // The retained WrittenDeclaration proves this per-object token owner.
        value.side = occurrences::statement_side(
            model,
            written.statement_id,
            name,
            value.side.scope.clone(),
        );
        if let Some(proof) = &mut value.side.provenance {
            proof.span = written.declaration.span;
            proof.parse_order = Some(written.declaration.parse_order);
        }
        field(
            &mut value,
            "written_dimension",
            dimension(model, written),
            ChangeFacet::Scope,
        );
        text(
            &mut value,
            "written_kind",
            &written.written_kind,
            ChangeFacet::SymbolKind,
        );
        field(
            &mut value,
            "long_name",
            FieldState::optional_text(written.declaration.long_name.as_deref()),
            ChangeFacet::Label,
        );
        field(
            &mut value,
            "tex_name",
            FieldState::optional_text(written.declaration.tex_name.as_deref()),
            ChangeFacet::Label,
        );
        field(
            &mut value,
            "log_transform",
            FieldState::boolean(written.declaration.log_transform),
            ChangeFacet::LogTransform,
        );
        value.claims.push(written.token_range.clone());
        facts.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_declarations_keep_their_claims_without_allocating_detail_rows() {
        // A calibration edit after long lists of names must not allocate
        // detail for each unchanged name or manufacture a Commands change.
        for n in [2, 13, 128] {
            let names = (0..n).map(|i| format!("x{i}")).collect::<Vec<_>>();
            let build = |names: &[String], separator: &str, value: usize| {
                crate::parse(&format!(
                    "var {}; parameters p; p={value}; model; x0=p; end;",
                    names.join(separator)
                ))
            };
            let before = build(&names, " ", 1);
            for separator in [" ", "\r\n", " /* α */ "] {
                let after = build(&names, separator, 2);
                DETAILS.set(0);
                let diff = crate::compare_models(&before, &after);
                assert_eq!(diff.changed_parameter_values.len(), 1);
                assert!(
                    diff.semantic.rows.iter().all(|row| !matches!(
                        row.family,
                        SemanticFamily::Symbols | SemanticFamily::Commands
                    )),
                    "{n}, {separator:?}"
                );
                assert_eq!(DETAILS.get(), 0, "{n}, {separator:?}");
            }
            let mut swapped = names.clone();
            swapped.swap(0, n - 1);
            let diff = crate::compare_models(&before, &build(&swapped, " ", 1));
            for name in [&names[0], &names[n - 1]] {
                assert!(
                    diff.semantic
                        .rows
                        .iter()
                        .any(|r| r.family == SemanticFamily::Symbols
                            && r.name == *name
                            && r.facets.contains(&ChangeFacet::Order)),
                    "{n}, {name}"
                );
            }
        }
    }
}
