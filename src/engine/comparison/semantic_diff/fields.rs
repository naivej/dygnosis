use std::collections::BTreeMap;

use crate::engine::analysis::model_info::Calibration;
use crate::engine::comparison::{
    ModelDiff, ShockSetting, SymbolTable, normalize_equation, parameter_value_changed,
    same_expression,
};
use crate::engine::language::model::{Decl, Model};

use super::schema::*;

pub(super) fn populate(tables: &[SymbolTable<'_>; 2], diff: &mut ModelDiff) {
    let (before, after) = (tables[0].model, tables[1].model);
    parameters(tables, diff);
    symbols(tables, diff);
    equation_fields(diff);
    shocks(before, after, diff);
    diff.coverage.families = vec![
        coverage(
            SemanticFamily::Parameters,
            &["expression", "evaluated_value"],
        ),
        coverage(
            SemanticFamily::Symbols,
            &[
                "kind",
                "dimension",
                "long_name",
                "tex_name",
                "log_transform",
                "predetermined",
            ],
        ),
        FamilyCoverage {
            family: SemanticFamily::Equations,
            availability: Availability::Partial,
            fields: vec!["expression".into(), "tags".into()],
            limits: vec![ComparisonLimit::new(
                "equation_detail_pending",
                "Token, timing and reference detail is not available in this comparison stage.",
                "semantic_equations",
            )],
        },
        coverage(
            SemanticFamily::Shocks,
            &[
                "form",
                "role",
                "target",
                "block",
                "dimension",
                "domain",
                "written_target",
                "group",
                "group_explicit",
                "related_setup",
                "related_target",
                "references",
                "measure",
                "operation",
                "periods",
                "values",
                "learnt_in",
                "relative_to_initval",
                "released_exogenous",
                "overwrite",
                "status",
            ],
        ),
    ];
}

fn coverage(family: SemanticFamily, fields: &[&str]) -> FamilyCoverage {
    FamilyCoverage {
        family,
        availability: Availability::Complete,
        fields: fields.iter().map(|field| (*field).into()).collect(),
        limits: Vec::new(),
    }
}

fn assignment_expression(facts: Calibration<'_>) -> FieldState {
    facts
        .assignment
        .map(|assignment| FieldState::text(&assignment.expression))
        .unwrap_or_else(FieldState::absent)
}

fn evaluated_value(facts: Calibration<'_>) -> FieldState {
    if facts.assignment.is_none() {
        return FieldState::absent();
    }
    FieldState::number(facts.value)
}

fn parameters([old, new]: &[SymbolTable<'_>; 2], diff: &mut ModelDiff) {
    let (before, after) = (old.model, new.model);
    let changes = &diff.changed_parameter_values;
    let find_change = |name: &str| {
        changes
            .binary_search_by(|p| p.name.as_str().cmp(name))
            .ok()
            .map(|i| &changes[i])
    };
    for (index, change) in changes.iter().enumerate() {
        let left = old.values.named(before, &change.name);
        let right = new.values.named(after, &change.name);
        let mut row = SemanticRow::new(
            SemanticFamily::Parameters,
            ChangeKind::Changed,
            &change.name,
        );
        row.pointer = format!("/changed_parameter_values/{index}");
        row.before = Some(parameter_side(before, left, &change.name));
        row.after = Some(parameter_side(after, right, &change.name));
        let mut expression = FieldChange::new(
            "expression",
            "Assigned expression",
            assignment_expression(left),
            assignment_expression(right),
        );
        let same_text = same_expression(&change.old_raw, &change.new_raw);
        expression.changed = !same_text || expression.before.state != expression.after.state;
        let mut value = FieldChange::new(
            "evaluated_value",
            "Evaluated value",
            evaluated_value(left),
            evaluated_value(right),
        );
        value.changed = parameter_value_changed(change.old_value, change.new_value)
            || value.before.state != value.after.state;
        value.numeric_difference = match (change.old_value, change.new_value) {
            (Some(before), Some(after)) if before.is_finite() && after.is_finite() => {
                Some(after - before).filter(|difference| difference.is_finite())
            }
            _ => None,
        };
        if expression.changed {
            row.facets.push(ChangeFacet::Expression);
        }
        if value.changed {
            row.facets.push(ChangeFacet::ParameterValue);
        }
        row.fields = vec![expression, value];
        if same_text
            && change.old_value.is_some()
            && change.new_value.is_some()
            && parameter_value_changed(change.old_value, change.new_value)
            && let Some(parent) = left.producer.map(|id| before.name(id))
            && parent != change.name
            && right.producer.map(|id| after.name(id)) == Some(parent)
            && let Some(parent_change) = find_change(parent)
            && !same_expression(&parent_change.old_raw, &parent_change.new_raw)
        {
            row.fields.push(FieldChange::new(
                "dependent_on",
                "Dependent on",
                FieldState::text(parent),
                FieldState::text(parent),
            ));
        }
        diff.semantic.push_row(row);
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static SYMBOL_FIELDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static PARAMETER_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn parameter_side(model: &Model, facts: Calibration<'_>, name: &str) -> RowSide {
    let mut side = RowSide::named(name, ComparisonScope::global());
    side.provenance = facts.assignment.map(|assignment| OccurrenceProvenance {
        span: assignment.span,
        parse_order: Some(assignment.active_tokens.start),
        equation_id: None,
        statement_id: model
            .statement_candidates_at(assignment.active_tokens.start)
            .iter()
            .find(|statement| {
                #[cfg(test)]
                PARAMETER_CANDIDATES.update(|n| n + 1);
                !assignment.active_tokens.is_empty()
                    && statement.token_range.start <= assignment.active_tokens.start
                    && assignment.active_tokens.end <= statement.token_range.end
            })
            .map(|statement| statement.id),
    });
    side
}

fn symbol_side(table: &SymbolTable<'_>, decl: &Decl) -> RowSide {
    let model = table.model;
    let dimension = table
        .timing
        .symbols
        .heterogeneity(decl)
        .map(|name| model.name(name).to_string());
    let mut side = RowSide::named(
        model.name(decl.name),
        ComparisonScope {
            domain: if dimension.is_some() {
                "heterogeneous"
            } else {
                "aggregate"
            }
            .into(),
            dimension,
            block: None,
        },
    );
    side.provenance = Some(OccurrenceProvenance {
        span: decl.span,
        parse_order: Some(decl.parse_order),
        equation_id: None,
        statement_id: table
            .written_at(decl.parse_order, decl.name)
            .first()
            .map(|written| written.statement_id),
    });
    side
}

fn symbol_values<'a>(
    table: &SymbolTable<'a>,
    decl: Option<&'a Decl>,
) -> BTreeMap<&'static str, FieldState> {
    #[cfg(test)]
    SYMBOL_FIELDS.update(|n| n + 1);
    let Some(decl) = decl else {
        return BTreeMap::new();
    };
    let fields = table.fields(decl);
    BTreeMap::from([
        ("kind", FieldState::optional_text(Some(fields.kind))),
        ("dimension", FieldState::optional_text(fields.dimension)),
        ("long_name", FieldState::optional_text(fields.long_name)),
        ("tex_name", FieldState::optional_text(fields.tex_name)),
        ("log_transform", FieldState::boolean(decl.log_transform)),
        (
            "predetermined",
            FieldState::boolean(table.timing.is_predetermined(decl.name)),
        ),
    ])
}

fn symbols(tables: &[SymbolTable<'_>; 2], diff: &mut ModelDiff) {
    for (name, old_decl, new_decl) in tables[0].paired(&tables[1]) {
        let change = match (old_decl, new_decl) {
            (None, _) => ChangeKind::Added,
            (_, None) => ChangeKind::Removed,
            _ => ChangeKind::Changed,
        };
        // The sorted structural diff already compares kind, dimension
        // and both labels. Only the two independent flags can still differ.
        let pointer = symbol_structural_pointer(diff, name, change);
        if pointer.is_none()
            && let (Some(a), Some(b)) = (old_decl, new_decl)
            && a.log_transform == b.log_transform
            && tables[0].timing.is_predetermined(a.name)
                == tables[1].timing.is_predetermined(b.name)
        {
            continue;
        }
        let old_fields = symbol_values(&tables[0], old_decl);
        let new_fields = symbol_values(&tables[1], new_decl);
        let mut row = SemanticRow::new(SemanticFamily::Symbols, change, name);
        row.before = old_decl.map(|decl| symbol_side(&tables[0], decl));
        row.after = new_decl.map(|decl| symbol_side(&tables[1], decl));
        row.pointer = pointer.unwrap_or_default();
        for (field, label, facet) in [
            ("kind", "Symbol kind", ChangeFacet::SymbolKind),
            ("dimension", "Dimension", ChangeFacet::Scope),
            ("long_name", "Long name", ChangeFacet::Label),
            ("tex_name", "TeX label", ChangeFacet::Label),
            ("log_transform", "Log flag", ChangeFacet::LogTransform),
            (
                "predetermined",
                "Predetermined convention",
                ChangeFacet::PredeterminedConvention,
            ),
        ] {
            let detail = FieldChange::new(
                field,
                label,
                old_fields
                    .get(field)
                    .cloned()
                    .unwrap_or_else(FieldState::absent),
                new_fields
                    .get(field)
                    .cloned()
                    .unwrap_or_else(FieldState::absent),
            );
            if detail.changed && !row.facets.contains(&facet) {
                row.facets.push(facet);
            }
            row.fields.push(detail);
        }
        // A new/removed parameter or a kind transition has no shared
        // structural calibration row. Keep its calibration with its owning object row.
        if change != ChangeKind::Changed
            || diff
                .changed_parameter_values
                .binary_search_by(|parameter| parameter.name.as_str().cmp(name))
                .is_err()
        {
            let old = parameter_calibration(&tables[0], old_decl);
            let new = parameter_calibration(&tables[1], new_decl);
            if old.is_some() || new.is_some() {
                let (a, b) = (old.unwrap_or_default(), new.unwrap_or_default());
                row.fields.push(FieldChange::new(
                    "expression",
                    "Assigned expression",
                    assignment_expression(a),
                    assignment_expression(b),
                ));
                row.fields.push(FieldChange::new(
                    "evaluated_value",
                    "Evaluated value",
                    evaluated_value(a),
                    evaluated_value(b),
                ));
            }
        }
        diff.semantic.push_row(row);
    }
}

fn parameter_calibration<'a>(
    table: &SymbolTable<'a>,
    decl: Option<&Decl>,
) -> Option<Calibration<'a>> {
    let name = decl?.name;
    (table.timing.symbols.kind(name) == Some("parameters")).then(|| table.values.calibration(name))
}

fn symbol_structural_pointer(diff: &ModelDiff, name: &str, change: ChangeKind) -> Option<String> {
    if change == ChangeKind::Changed {
        return diff
            .symbols_changed
            .binary_search_by(|row| row.name.as_str().cmp(name))
            .ok()
            .map(|index| format!("/symbols_changed/{index}"));
    }
    let lists = if change == ChangeKind::Added {
        [
            ("added_endogenous", &diff.added_endogenous),
            ("added_exogenous", &diff.added_exogenous),
            ("added_parameters", &diff.added_parameters),
        ]
    } else {
        [
            ("removed_endogenous", &diff.removed_endogenous),
            ("removed_exogenous", &diff.removed_exogenous),
            ("removed_parameters", &diff.removed_parameters),
        ]
    };
    lists.into_iter().find_map(|(key, rows)| {
        rows.binary_search_by(|row| row.as_str().cmp(name))
            .ok()
            .map(|index| format!("/{key}/{index}"))
    })
}

fn tags(tags: &BTreeMap<String, String>) -> FieldState {
    FieldState::present(FieldValue::Record(
        tags.iter()
            .map(|(key, value)| (key.clone(), FieldValue::Text(value.clone())))
            .collect(),
    ))
}

fn equation_fields(diff: &mut ModelDiff) {
    let mut rows = Vec::new();
    equation_rows(
        &mut rows,
        "",
        &diff.added_equations,
        &diff.removed_equations,
        &diff.changed_equations,
    );
    for (index, group) in diff.heterogeneous_equations.iter().enumerate() {
        equation_rows(
            &mut rows,
            &format!("/heterogeneous_equations/{index}"),
            &group.added,
            &group.removed,
            &group.changed,
        );
    }
    for row in rows {
        diff.semantic.push_row(row);
    }
}

fn equation_side(
    name: Option<&str>,
    index: usize,
    domain: &str,
    dimension: Option<&str>,
) -> RowSide {
    let mut side = RowSide::named(
        name.unwrap_or("Equation"),
        ComparisonScope {
            domain: domain.into(),
            dimension: dimension.map(str::to_string),
            block: None,
        },
    );
    side.equation_index = Some(index);
    side
}

fn equation_rows(
    rows: &mut Vec<SemanticRow>,
    prefix: &str,
    added: &[crate::engine::comparison::IndexedEquation],
    removed: &[crate::engine::comparison::IndexedEquation],
    changed: &[crate::engine::comparison::EquationChange],
) {
    for (list, entries, change) in [
        ("added", added, ChangeKind::Added),
        ("removed", removed, ChangeKind::Removed),
    ] {
        for (index, equation) in entries.iter().enumerate() {
            let mut row = SemanticRow::new(
                SemanticFamily::Equations,
                change,
                equation.name.as_deref().unwrap_or("Equation"),
            );
            row.pointer = if prefix.is_empty() {
                format!("/{list}_equations/{index}")
            } else {
                format!("{prefix}/{list}/{index}")
            };
            let side = equation_side(
                equation.name.as_deref(),
                equation.index,
                &equation.domain,
                equation.dimension.as_deref(),
            );
            let expression = FieldState::text(&equation.text);
            let tag_values = tags(&equation.tags);
            if change == ChangeKind::Added {
                row.after = Some(side);
                row.fields = vec![
                    FieldChange::new("expression", "Expression", FieldState::absent(), expression),
                    FieldChange::new("tags", "Tags", FieldState::absent(), tag_values),
                ];
            } else {
                row.before = Some(side);
                row.fields = vec![
                    FieldChange::new("expression", "Expression", expression, FieldState::absent()),
                    FieldChange::new("tags", "Tags", tag_values, FieldState::absent()),
                ];
            }
            row.facets = vec![ChangeFacet::Expression, ChangeFacet::Tags];
            rows.push(row);
        }
    }
    for (index, equation) in changed.iter().enumerate() {
        let mut row = SemanticRow::new(
            SemanticFamily::Equations,
            ChangeKind::Changed,
            equation
                .name_new
                .as_deref()
                .or(equation.name_old.as_deref())
                .unwrap_or("Equation"),
        );
        row.pointer = if prefix.is_empty() {
            format!("/changed_equations/{index}")
        } else {
            format!("{prefix}/changed/{index}")
        };
        row.before = Some(equation_side(
            equation.name_old.as_deref(),
            equation.index_old,
            &equation.domain,
            equation.dimension.as_deref(),
        ));
        row.after = Some(equation_side(
            equation.name_new.as_deref(),
            equation.index_new,
            &equation.domain,
            equation.dimension.as_deref(),
        ));
        let mut expression = FieldChange::new(
            "expression",
            "Expression",
            FieldState::text(&equation.text_old),
            FieldState::text(&equation.text_new),
        );
        expression.changed =
            normalize_equation(&equation.text_old) != normalize_equation(&equation.text_new);
        let tag_values = FieldChange::new(
            "tags",
            "Tags",
            tags(&equation.tags_old),
            tags(&equation.tags_new),
        );
        if expression.changed {
            row.facets.push(ChangeFacet::Expression);
        }
        if tag_values.changed {
            row.facets.push(ChangeFacet::Tags);
        }
        row.fields = vec![expression, tag_values];
        rows.push(row);
    }
}

fn list(value: Option<&Vec<String>>) -> FieldState {
    value
        .map(|values| {
            FieldState::present(FieldValue::List(
                values.iter().cloned().map(FieldValue::Text).collect(),
            ))
        })
        .unwrap_or_else(FieldState::absent)
}

fn shock_values(setting: Option<&ShockSetting>) -> BTreeMap<&'static str, FieldState> {
    let Some(setting) = setting else {
        return BTreeMap::new();
    };
    let mut fields = BTreeMap::from([
        ("block", FieldState::text(&setting.block)),
        (
            "dimension",
            FieldState::optional_text(setting.heterogeneity.as_deref()),
        ),
        (
            "domain",
            FieldState::optional_text(setting.domain.as_deref()),
        ),
        (
            "written_target",
            FieldState::optional_text(setting.written_target.as_deref()),
        ),
        ("group", FieldState::optional_text(setting.group.as_deref())),
        (
            "related_setup",
            FieldState::optional_text(setting.related_setup.as_deref()),
        ),
        (
            "related_target",
            FieldState::optional_text(setting.related_target.as_deref()),
        ),
        ("references", list(setting.references.as_ref())),
        (
            "measure",
            FieldState::optional_text(setting.measure.as_deref()),
        ),
        (
            "operation",
            FieldState::optional_text(setting.operation.as_deref()),
        ),
        ("periods", list(setting.periods.as_ref())),
        ("values", list(setting.values.as_ref())),
        (
            "released_exogenous",
            FieldState::optional_text(setting.released_exogenous.as_deref()),
        ),
        ("overwrite", FieldState::boolean(setting.overwrite)),
        ("status", FieldState::text(&setting.status)),
    ]);
    fields.insert(
        "group_explicit",
        setting
            .group_explicit
            .map(FieldState::boolean)
            .unwrap_or_else(FieldState::absent),
    );
    fields.insert(
        "relative_to_initval",
        setting
            .relative_to_initval
            .map(FieldState::boolean)
            .unwrap_or_else(FieldState::absent),
    );
    fields.insert(
        "learnt_in",
        setting
            .learnt_in
            .as_ref()
            .map(|period| {
                FieldState::present(FieldValue::Record(BTreeMap::from([
                    ("kind".into(), FieldValue::Text(period.kind.clone())),
                    ("text".into(), FieldValue::Text(period.text.clone())),
                ])))
            })
            .unwrap_or_else(FieldState::absent),
    );
    fields
}

fn shock_side(name: &str, setting: &ShockSetting) -> RowSide {
    let mut side = RowSide::named(
        name,
        ComparisonScope {
            domain: if setting.heterogeneity.is_some() {
                "heterogeneous"
            } else {
                "aggregate"
            }
            .into(),
            dimension: setting.heterogeneity.clone(),
            block: Some(setting.block.clone()),
        },
    );
    side.occurrence = Some(setting.occurrence_id);
    side.provenance = setting.source_span.map(|span| OccurrenceProvenance {
        span,
        parse_order: setting.assignment_tokens.as_ref().map(|range| range.start),
        equation_id: None,
        statement_id: None,
    });
    side
}

fn shock_text(model: &Model, setting: &ShockSetting) -> Option<String> {
    let span = setting.source_span?;
    let text = model.source.get(span.start as usize..span.end as usize)?;
    // This is display context for an already paired instruction. Spans do not
    // establish correspondence, token ownership or additional model changes.
    let parent = model
        .statements
        .iter()
        .filter(|statement| {
            statement.complete
                && statement.name == setting.block.split('(').next().unwrap_or(&setting.block)
                && statement.span.start <= span.start
                && statement.span.end >= span.end
        })
        .min_by_key(|statement| statement.span.end - statement.span.start);
    let Some(parent) = parent.filter(|statement| statement.span != span) else {
        return Some(text.to_owned());
    };
    if parent.kind != crate::engine::language::model::StatementKind::Block {
        return model
            .source
            .get(parent.span.start as usize..parent.span.end as usize)
            .map(str::to_owned);
    }
    let opener = model.expanded_tokens.get(parent.opener_range.clone())?;
    let opener = model
        .source
        .get(opener.first()?.span.start as usize..opener.last()?.span.end as usize)?;
    let tokens = model.expanded_tokens.get(parent.token_range.clone())?;
    let closer = tokens.get(tokens.len().checked_sub(2)?..)?;
    let closer = model
        .source
        .get(closer.first()?.span.start as usize..closer.last()?.span.end as usize)?;
    Some(format!("{opener}\n{text}\n{closer}"))
}

fn shocks(before: &Model, after: &Model, diff: &mut ModelDiff) {
    for (index, change) in diff.shock_setup_changes.iter().enumerate() {
        let kind = match change.change.as_str() {
            "added" => ChangeKind::Added,
            "removed" => ChangeKind::Removed,
            _ => ChangeKind::Changed,
        };
        let mut row = SemanticRow::new(SemanticFamily::Shocks, kind, &change.target);
        row.count_unit = CountUnit::AcceptedOccurrence;
        row.pointer = format!("/shock_setup_changes/{index}");
        row.before = change
            .before
            .as_ref()
            .map(|setting| shock_side(&change.target, setting));
        row.after = change
            .after
            .as_ref()
            .map(|setting| shock_side(&change.target, setting));
        row.facets.push(ChangeFacet::ShockSetup);
        let old = shock_values(change.before.as_ref());
        let new = shock_values(change.after.as_ref());
        for (field, label) in [("form", "Form"), ("role", "Role"), ("target", "Target")] {
            let value = match field {
                "form" => &change.form,
                "role" => &change.role,
                _ => &change.target,
            };
            row.fields.push(FieldChange::new(
                field,
                label,
                if change.before.is_some() {
                    FieldState::text(value)
                } else {
                    FieldState::absent()
                },
                if change.after.is_some() {
                    FieldState::text(value)
                } else {
                    FieldState::absent()
                },
            ));
        }
        for (field, label) in [
            ("block", "Block"),
            ("dimension", "Dimension"),
            ("domain", "Domain"),
            ("written_target", "Written target"),
            ("group", "Shock group"),
            ("group_explicit", "Explicit group"),
            ("related_setup", "Related setup"),
            ("related_target", "Related target"),
            ("references", "Written references"),
            ("measure", "Measure"),
            ("operation", "Operation"),
            ("periods", "Periods"),
            ("values", "Values"),
            ("learnt_in", "Learning period"),
            ("relative_to_initval", "Relative to initial value"),
            ("released_exogenous", "Released exogenous"),
            ("overwrite", "Overwrite"),
            ("status", "Context status"),
        ] {
            row.fields.push(FieldChange::new(
                field,
                label,
                old.get(field).cloned().unwrap_or_else(FieldState::absent),
                new.get(field).cloned().unwrap_or_else(FieldState::absent),
            ));
        }
        let old_text = change
            .before
            .as_ref()
            .and_then(|setting| shock_text(before, setting));
        let new_text = change
            .after
            .as_ref()
            .and_then(|setting| shock_text(after, setting));
        // Partial text must not masquerade as an absent side of the instruction.
        if change.before.is_none() == old_text.is_none()
            && change.after.is_none() == new_text.is_none()
        {
            row.expressions.push(super::equations::expression_detail(
                &mut diff.semantic,
                "statement_text",
                old_text.as_deref(),
                new_text.as_deref(),
            ));
        }
        diff.semantic.push_row(row);
    }
}
