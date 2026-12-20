use super::*;
use crate::engine::comparison::{
    CompareSource, compare_models, compare_models_with_budgets, compare_models_with_sources,
};
use crate::engine::language::parser::parse;

fn row<'a>(
    diff: &'a crate::engine::comparison::ModelDiff,
    family: SemanticFamily,
    name: &str,
) -> &'a SemanticRow {
    diff.semantic
        .rows
        .iter()
        .find(|row| row.family == family && row.name == name)
        .expect("semantic row")
}

fn field<'a>(row: &'a SemanticRow, name: &str) -> &'a FieldChange {
    row.fields
        .iter()
        .find(|field| field.name == name)
        .expect("named field")
}

// Guards a full value walk per parameter or per semantic field, and the loss
// of calibration fields when the parameter exists on only one side.
#[test]
fn comparison_shares_final_values_for_changed_and_one_sided_parameters() {
    use crate::engine::analysis::model_info::ASSIGNED_NUMBER_PASSES;
    let before = parse("parameters p q gone unknown; p=1; q=2*p; gone=3; unknown=4;");
    let after = parse("parameters p q added unknown; p=2; q=2*p; added=5; unknown=opaque();");
    ASSIGNED_NUMBER_PASSES.with(|count| count.set(0));
    let diff = compare_models(&before, &after);
    assert_eq!(ASSIGNED_NUMBER_PASSES.with(std::cell::Cell::get), 2);
    let q = row(&diff, SemanticFamily::Parameters, "q");
    assert_eq!(field(q, "evaluated_value").numeric_difference, Some(2.0));
    let unknown = row(&diff, SemanticFamily::Parameters, "unknown");
    assert_eq!(
        field(unknown, "evaluated_value").after.state,
        ValueState::Unknown
    );
    for (name, side, value) in [("gone", true, 3.0), ("added", false, 5.0)] {
        let detail = field(row(&diff, SemanticFamily::Symbols, name), "evaluated_value");
        let selected = if side { &detail.before } else { &detail.after };
        assert_eq!(*selected, FieldState::number(Some(value)));
    }
}

// A value match cannot establish which assignment supplied a direct read.
#[test]
fn direct_parameter_producer_requires_the_displayed_assignment_on_both_sides() {
    fn parent(before: &str, after: &str, child: &str) -> Option<String> {
        let diff = compare_models(&parse(before), &parse(after));
        row(&diff, SemanticFamily::Parameters, child)
            .fields
            .iter()
            .find(|field| field.name == "dependent_on")
            .and_then(|field| match &field.before.value {
                Some(FieldValue::Text(value)) => Some(value.clone()),
                _ => None,
            })
    }
    // Copies of the same write before a read are harmless. A copy
    // after the read makes its producer different from the displayed one.
    for width in [1, 4, 19] {
        for trailing_parent in [false, true] {
            for barrier in ["", "steady;"] {
                let model = |value| {
                    let write = format!("p={value};");
                    format!(
                        "parameters p q; {} {barrier} q=p; {}",
                        write.repeat(width),
                        if trailing_parent {
                            write
                        } else {
                            String::new()
                        },
                    )
                };
                let expected = (!trailing_parent && barrier.is_empty()).then(|| "p".to_owned());
                assert_eq!(parent(&model(1), &model(2), "q"), expected);
            }
        }
    }
    let header = "parameters p q r; ";
    assert_eq!(
        parent(
            &format!("{header}p=1; q=p; r=2*p;"),
            &format!("{header}p=2; q=p; r=2*p;"),
            "q"
        ),
        Some("p".into())
    );
    assert_eq!(
        parent(
            &format!("{header}p=1; q=p; r=2*p;"),
            &format!("{header}p=2; q=p; r=2*p;"),
            "r"
        ),
        None
    );
    assert_eq!(
        parent(
            &format!("{header}p=1; q=p; p=1;"),
            &format!("{header}p=2; q=p; p=2;"),
            "q"
        ),
        None
    );
    assert_eq!(
        parent(
            &format!("{header}p=1; q=p;"),
            &format!("{header}p=2; q=p; p=2;"),
            "q"
        ),
        None
    );
    assert_eq!(
        parent(
            &format!("{header}p=1; steady; q=p;"),
            &format!("{header}p=2; steady; q=p;"),
            "q"
        ),
        None
    );
    assert_eq!(
        parent(
            &format!("{header}p=1; q=p; steady;"),
            &format!("{header}p=2; q=p; steady;"),
            "q"
        ),
        Some("p".into())
    );
}

#[test]
fn frbus_direct_calibration_reads_are_groupable() {
    let before = include_str!(
        "../../../../.agents/skills/use-dynare/references/examples/US_FRB08mx_rep.mod"
    );
    let after = before.replacen("tayp0   =       0.125", "tayp0   =       0.15", 1);
    assert_ne!(before, after, "fixture assignment must be changed");
    let diff = compare_models(&parse(before), &parse(&after));
    for name in ["tayp1", "tayp2", "tayp3"] {
        assert_eq!(
            field(row(&diff, SemanticFamily::Parameters, name), "dependent_on").before,
            FieldState::text("tayp0")
        );
    }
}

#[test]
fn parameter_expression_value_and_finite_difference_are_separate() {
    let before = parse("parameters p; p=1;");
    let after = parse("parameters p; p=1+0;");
    let diff = compare_models(&before, &after);
    let detail = row(&diff, SemanticFamily::Parameters, "p");
    assert!(field(detail, "expression").changed);
    assert!(!field(detail, "evaluated_value").changed);
    assert_eq!(
        field(detail, "evaluated_value").numeric_difference,
        Some(0.0)
    );
    assert_eq!(detail.pointer, "/changed_parameter_values/0");
    assert_eq!(detail.facets, vec![ChangeFacet::Expression]);

    let diff = compare_models(
        &parse("parameters p q; q=1; p=q;"),
        &parse("parameters p q; q=2; p=q;"),
    );
    let detail = row(&diff, SemanticFamily::Parameters, "p");
    assert!(!field(detail, "expression").changed);
    assert!(field(detail, "evaluated_value").changed);
    assert_eq!(
        field(detail, "evaluated_value").numeric_difference,
        Some(1.0)
    );
}

#[test]
fn numeric_tolerance_unknown_absent_zero_and_overflow_are_preserved() {
    let diff = compare_models(
        &parse("parameters p; p=1;"),
        &parse("parameters p; p=1.0000000000001;"),
    );
    assert!(
        !field(
            row(&diff, SemanticFamily::Parameters, "p"),
            "evaluated_value"
        )
        .changed
    );

    let diff = compare_models(&parse("parameters p;"), &parse("parameters p; p=0;"));
    let value = field(
        row(&diff, SemanticFamily::Parameters, "p"),
        "evaluated_value",
    );
    assert_eq!(value.before.state, ValueState::Absent);
    assert_eq!(value.after, FieldState::number(Some(0.0)));

    let diff = compare_models(
        &parse("parameters p; p=0;"),
        &parse("parameters p; p=unknown_function(1);"),
    );
    assert_eq!(
        field(
            row(&diff, SemanticFamily::Parameters, "p"),
            "evaluated_value"
        )
        .after
        .state,
        ValueState::Unknown
    );
    let diff = compare_models(
        &parse("parameters p; p=1e308;"),
        &parse("parameters p; p=-1e308;"),
    );
    assert_eq!(
        field(
            row(&diff, SemanticFamily::Parameters, "p"),
            "evaluated_value"
        )
        .numeric_difference,
        None
    );
    assert_eq!(
        FieldState::number(Some(f64::INFINITY)).state,
        ValueState::Unknown
    );
}

#[test]
fn log_and_convention_changes_have_independent_rows_without_structural_changes() {
    let diff = compare_models(
        &parse("var y; model; y=0; end;"),
        &parse("var(log) y; predetermined_variables y; model; y=0; end;"),
    );
    assert!(diff.symbols_changed.is_empty());
    assert!(diff.changed_equations.is_empty());
    let detail = row(&diff, SemanticFamily::Symbols, "y");
    assert!(field(detail, "log_transform").changed);
    assert!(field(detail, "predetermined").changed);
    assert_eq!(detail.pointer, "/semantic/rows/0");
    assert!(
        detail
            .facets
            .contains(&ChangeFacet::PredeterminedConvention)
    );
}

#[test]
fn metadata_absence_empty_and_duplicate_selection_preserve_structural_selection() {
    let diff = compare_models(&parse("var y;"), &parse("var y (long_name='');"));
    let detail = row(&diff, SemanticFamily::Symbols, "y");
    assert_eq!(field(detail, "long_name").before.state, ValueState::Absent);
    assert_eq!(field(detail, "long_name").after.state, ValueState::Empty);
    assert_eq!(detail.pointer, "/symbols_changed/0");

    let diff = compare_models(
        &parse("var y (long_name='First'); var y (long_name='Later');"),
        &parse("var y (long_name='First'); var y (long_name='Edited');"),
    );
    assert!(diff.symbols_changed.is_empty());
    assert!(
        !diff
            .semantic
            .rows
            .iter()
            .any(|row| row.pointer.starts_with("/symbols_changed/"))
    );
    let written = row(&diff, SemanticFamily::Symbols, "y");
    assert_eq!(
        field(written, "long_name").before,
        FieldState::text("Later")
    );
    assert_eq!(
        field(written, "long_name").after,
        FieldState::text("Edited")
    );
    assert!(field(written, "long_name").changed);
    assert_eq!(diff.semantic.rows.len(), 1);
}

#[test]
fn kind_dimension_and_added_parameter_calibration_are_retained() {
    let diff = compare_models(
        &parse("heterogeneity_dimension h; var(heterogeneity=h) y;"),
        &parse(
            "heterogeneity_dimension h; var(heterogeneity=h) y; change_type(parameters) y; y=0;",
        ),
    );
    let detail = row(&diff, SemanticFamily::Symbols, "y");
    assert!(field(detail, "kind").changed);
    assert!(field(detail, "dimension").changed);
    assert_eq!(
        detail.before.as_ref().unwrap().scope.dimension.as_deref(),
        Some("h")
    );
    assert_eq!(detail.after.as_ref().unwrap().scope.dimension, None);
    assert_eq!(
        field(detail, "evaluated_value").after,
        FieldState::number(Some(0.0))
    );

    let diff = compare_models(&parse(""), &parse("parameters p; p=0;"));
    let detail = row(&diff, SemanticFamily::Symbols, "p");
    assert_eq!(detail.pointer, "/added_parameters/0");
    assert_eq!(field(detail, "expression").after, FieldState::text("0"));
    assert_eq!(
        field(detail, "evaluated_value").after,
        FieldState::number(Some(0.0))
    );
}

#[test]
fn tag_fields_include_unchanged_flags_and_side_specific_names() {
    let diff = compare_models(
        &parse("var y; model; [name='Output', foo] y=1; end;"),
        &parse("var y; model; [name='Output', foo, bar='v'] y=1; end;"),
    );
    let detail = row(&diff, SemanticFamily::Equations, "Output");
    assert!(field(detail, "tags").changed);
    assert!(!field(detail, "expression").changed);
    let Some(FieldValue::Record(tags)) = &field(detail, "tags").after.value else {
        panic!("tag record");
    };
    assert_eq!(tags["foo"], FieldValue::Text(String::new()));
    assert_eq!(tags["bar"], FieldValue::Text("v".into()));
    assert_eq!(detail.pointer, "/changed_equations/0");
}

#[test]
fn shock_fields_preserve_period_value_order_and_exclude_locations() {
    let before = "varexo e; shocks; var e; periods 1 3:4; values 0 2; end;";
    let after = "varexo e; shocks(overwrite); var e; periods 1 3:4; values 0 3; end;";
    let old = parse(before);
    let new = parse(after);
    let diff = compare_models_with_sources(
        &old,
        &new,
        Some(CompareSource {
            text: before,
            origin_uri: Some("file:///before.mod"),
        }),
        Some(CompareSource {
            text: after,
            origin_uri: Some("file:///after.mod"),
        }),
    );
    let detail = diff
        .semantic
        .rows
        .iter()
        .find(|row| row.family == SemanticFamily::Shocks && field(row, "values").changed)
        .expect("shock values row");
    let values = field(detail, "values");
    assert_eq!(
        values.before.value,
        Some(FieldValue::List(vec![
            FieldValue::Text("0".into()),
            FieldValue::Text("2".into())
        ]))
    );
    assert_eq!(
        values.after.value,
        Some(FieldValue::List(vec![
            FieldValue::Text("0".into()),
            FieldValue::Text("3".into())
        ]))
    );
    assert!(!field(detail, "periods").changed);
    assert!(!detail.fields.iter().any(|field| {
        [
            "location",
            "group_location",
            "origin_uri",
            "source_span",
            "occurrence_id",
        ]
        .contains(&field.name.as_str())
    }));

    let same = compare_models_with_sources(
        &old,
        &old,
        Some(CompareSource {
            text: before,
            origin_uri: Some("file:///old.mod"),
        }),
        Some(CompareSource {
            text: before,
            origin_uri: Some("file:///new.mod"),
        }),
    );
    assert!(same.semantic.rows.is_empty());
}

#[test]
fn advertised_versions_and_pending_source_boundary_do_not_claim_completeness() {
    let diff = compare_models(&parse(""), &parse(""));
    let wire = diff.to_json();
    assert_eq!(wire["comparison_versions"]["semantic"], 1);
    assert_eq!(wire["semantic"]["schema_version"], 1);
    assert_eq!(wire["source_changes"]["schema_version"], 1);
    assert_eq!(wire["coverage"]["schema_version"], 1);
    assert_eq!(diff.source_changes.availability, Availability::NotAvailable);
    assert_eq!(diff.coverage.availability, Availability::Partial);
    assert_eq!(diff.coverage.source_boundary, "parsed_models_only");
}

#[test]
fn work_limits_accumulate_across_the_comparison_and_reject_overflow() {
    let mut semantic = SemanticDiff::new(ComparisonBudgets {
        token_alignment_cells: 6,
        source_alignment_cells: 4,
        ..ComparisonBudgets::default()
    });
    assert_eq!(
        semantic.charge_token_alignment(2, 2),
        Availability::Complete
    );
    assert_eq!(
        semantic.charge_token_alignment(1, 2),
        Availability::Complete
    );
    assert_eq!(
        semantic.charge_token_alignment(1, 1),
        Availability::LimitExceeded
    );
    assert_eq!(
        semantic.charge_source_alignment(2, 2),
        Availability::Complete
    );
    assert_eq!(
        semantic.charge_source_alignment(1, 1),
        Availability::LimitExceeded
    );
    assert_eq!(
        alignment_availability(usize::MAX, 2, usize::MAX),
        Availability::LimitExceeded
    );
}

fn reference(index: usize, side: Side) -> EquationReference {
    EquationReference {
        pointer: format!("/semantic/references/{index}"),
        symbol: "p".into(),
        side,
        equation_pointer: format!("/semantic/references/{index}"),
        equation_index: 0,
        label: "Output".into(),
        scope: ComparisonScope::aggregate(),
        occurrence: index,
        timing: TimingSide {
            name: "p".into(),
            class: "parameter".into(),
            written_offset: 0,
            converted_offset: 0,
            occurrence: index,
        },
        provenance: None,
    }
}

#[test]
fn output_limits_never_keep_references_to_omitted_semantic_equations() {
    let mut candidate = compare_models(&parse("parameters p; p=1;"), &parse("parameters p; p=2;"));
    let mut equation = SemanticRow::new(SemanticFamily::Equations, ChangeKind::Changed, "Output");
    equation.before = Some(RowSide::named("Output", ComparisonScope::aggregate()));
    equation.after = equation.before.clone();
    equation.fields.push(FieldChange::new(
        "condition",
        "Complementarity condition",
        FieldState::text(&"x".repeat(80)),
        FieldState::text(&"y".repeat(80)),
    ));
    let equation_pointer = candidate.semantic.push_row(equation);
    candidate.semantic.references = vec![reference(0, Side::Before), reference(1, Side::After)];
    for retained in &mut candidate.semantic.references {
        retained.equation_pointer = equation_pointer.clone();
    }
    candidate.semantic.rows[0].references = candidate
        .semantic
        .references
        .iter()
        .map(|reference| reference.pointer.clone())
        .collect();
    let full_bytes = candidate
        .semantic
        .rows
        .iter()
        .map(|row| serde_json::to_vec(row).unwrap().len())
        .chain(
            candidate
                .semantic
                .references
                .iter()
                .map(|reference| serde_json::to_vec(reference).unwrap().len()),
        )
        .sum::<usize>();
    for limit in (0..=full_bytes).step_by(17) {
        let mut diff = candidate.clone();
        diff.semantic.budgets.serialized_output_bytes = limit;
        enforce_output_budget(&mut diff);
        let bytes = diff
            .semantic
            .rows
            .iter()
            .map(|row| serde_json::to_vec(row).unwrap().len())
            .chain(
                diff.semantic
                    .references
                    .iter()
                    .map(|reference| serde_json::to_vec(reference).unwrap().len()),
            )
            .sum::<usize>();
        assert!(bytes <= limit, "detail exceeded byte cap {limit}");
        for reference in &diff.semantic.references {
            assert!(
                diff.semantic
                    .rows
                    .iter()
                    .any(|row| row.pointer == reference.equation_pointer),
                "dangling equation reference at byte cap {limit}"
            );
        }
        for row in &diff.semantic.rows {
            assert!(
                row.references.iter().all(|pointer| diff
                    .semantic
                    .references
                    .iter()
                    .any(|reference| reference.pointer == *pointer)),
                "dangling row reference at byte cap {limit}"
            );
        }
    }
}

#[test]
fn serialized_budget_reports_highlight_only_omission() {
    let model = |literal| {
        let expression = vec![format!("x+{literal}"); 40].join("+");
        parse(&format!(
            "var x y; model; x=1; [name='output'] y={expression}; end;"
        ))
    };
    let mut diff = compare_models(&model(1), &model(2));
    assert_eq!(diff.semantic.rows.len(), 1);
    let mut exact_row = diff.semantic.rows[0].clone();
    for expression in &mut exact_row.expressions {
        for side in [&mut expression.before, &mut expression.after]
            .into_iter()
            .flatten()
        {
            side.display_runs = None;
        }
    }
    let row_size = serde_json::to_vec(&exact_row).unwrap().len();
    diff.semantic.budgets.serialized_output_bytes = row_size - 1;
    enforce_output_budget(&mut diff);
    assert_eq!(
        diff.semantic.rows.len(),
        1,
        "plain expression fits the budget"
    );
    assert_eq!(diff.semantic.availability, Availability::Partial);
    assert!(
        diff.semantic
            .limits
            .iter()
            .any(|limit| limit.code == "highlight_output_limit" && limit.omitted == Some(1))
    );
    assert!(
        diff.semantic
            .limits
            .iter()
            .all(|limit| limit.code != "serialized_output_limit")
    );
}

#[test]
fn unchanged_symbols_need_no_display_fields_and_calibrations_keep_their_parent() {
    // A late calibration change used to rescan all assignments for its
    // parent and build all symbol fields. A timing-only change still has
    // to appear even when there is no structural declaration change.
    use super::fields::{PARAMETER_CANDIDATES, SYMBOL_FIELDS};
    use crate::engine::analysis::model_info::CALIBRATION_NAMES;
    for width in [3, 17, 103] {
        let names: Vec<_> = (0..width).map(|n| format!("p{n}")).collect();
        let workspace = |extra: &str, value| {
            let mut ws = crate::Workspace::new();
            let assignments = names
                .iter()
                .map(|name| format!("{name}={value};\n"))
                .collect::<String>();
            ws.update_document(
                "test.mod",
                format!(
                    "var y; {extra} parameters {};\n{assignments}model; y=p0; end;",
                    names.join(" ")
                ),
            );
            ws
        };
        let base = workspace("", 1);
        let before = base.get_model("test.mod").unwrap();
        for extra in ["", "predetermined_variables y;", "var(log) z;"] {
            let edited = workspace(extra, 2);
            let after = edited.get_model("test.mod").unwrap();
            SYMBOL_FIELDS.set(0);
            PARAMETER_CANDIDATES.set(0);
            CALIBRATION_NAMES.set(0);
            let diff = compare_models(before, after);
            assert_eq!(diff.changed_parameter_values.len(), width);
            // The structural merge has both interned keys. A displayed
            // calibration needs at most one name lookup per side.
            let reads = CALIBRATION_NAMES.get();
            assert!(
                reads <= 2 * width,
                "{reads} spelling lookups for {width} changes"
            );
            for name in &names {
                let change = row(&diff, SemanticFamily::Parameters, name);
                for (model, side) in [(before, &change.before), (after, &change.after)] {
                    let claim = side.as_ref().unwrap().provenance.as_ref().unwrap();
                    let statement = &model.statements[claim.statement_id.unwrap()];
                    assert_eq!(&statement.name, name);
                    assert!(statement.token_range.contains(&claim.parse_order.unwrap()));
                }
            }
            let symbols: Vec<_> = diff
                .semantic
                .rows
                .iter()
                .filter(|r| r.family == SemanticFamily::Symbols)
                .collect();
            if extra.is_empty() {
                assert!(symbols.is_empty());
            } else if extra.starts_with("predetermined") {
                assert!(field(row(&diff, SemanticFamily::Symbols, "y"), "predetermined").changed);
            } else {
                assert_eq!(
                    row(&diff, SemanticFamily::Symbols, "z").change,
                    ChangeKind::Added
                );
            }
            assert!(
                SYMBOL_FIELDS.get() <= 2 * symbols.len(),
                "{} field sets",
                SYMBOL_FIELDS.get()
            );
            assert!(
                PARAMETER_CANDIDATES.get() <= 2 * width,
                "{} statement visits",
                PARAMETER_CANDIDATES.get()
            );
        }
    }
}

#[test]
fn matching_and_condition_checks_share_the_counted_equation_text() {
    // Condition matching used to normalize both full catalogs again even
    // for a calibration edit. Bounds can change with an unchanged body.
    use crate::engine::comparison::NORMALIZED_EQUATIONS;
    for width in [1, 5, 43] {
        let names: Vec<_> = (0..width).map(|i| format!("y{i}")).collect();
        let make = |value, bound| {
            let body = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    if i == 0 {
                        format!("{name}=p _|_ -1 < {name} < {bound};")
                    } else {
                        format!("{name}=p;")
                    }
                })
                .collect::<String>();
            parse(&format!(
                "var {}; parameters p; p={value}; model; {body} end;",
                names.join(" ")
            ))
        };
        let before = make(1, 1);
        for bound in [1, 2] {
            let after = make(2, bound);
            NORMALIZED_EQUATIONS.set(0);
            let diff = compare_models(&before, &after);
            assert_eq!(diff.changed_parameter_values.len(), 1);
            assert!(diff.changed_equations.is_empty());
            let conditions = diff
                .semantic
                .rows
                .iter()
                .filter(|r| r.facets.contains(&ChangeFacet::Complementarity));
            assert_eq!(conditions.count(), usize::from(bound != 1));
            if bound == 1 {
                // Identical ordered rows require no pairing or normalization.
                // The parameter still owns its direct uses on both sides.
                assert_eq!(NORMALIZED_EQUATIONS.get(), 0, "{width} unchanged rows");
                assert_eq!(diff.semantic.references.len(), 2 * width);
            }
            assert!(
                NORMALIZED_EQUATIONS.get() <= 2 * width,
                "{} normalizations for {width} counted equations",
                NORMALIZED_EQUATIONS.get()
            );
        }
    }
}

#[test]
fn changing_one_parameter_only_builds_timing_for_reported_references() {
    // Comparing a calibration used to allocate timing and binding facts for
    // every unrelated use, including uses beyond the reference allowance.
    use super::equations::TIMING_SIDES;
    for repeats in [1, 3, 97] {
        let model = |p| {
            parse(&format!(
                "var y; parameters p q; p={p}; q=.5; model; y=q*y(-1){}; end;",
                "+p+q".repeat(repeats)
            ))
        };
        let (before, after) = (model(1), model(2));
        for limit in [0, 1, 4, repeats] {
            TIMING_SIDES.set(0);
            let diff = compare_models_with_budgets(
                &before,
                &after,
                None,
                None,
                ComparisonBudgets {
                    references_per_side: limit,
                    ..ComparisonBudgets::default()
                },
            );
            let kept = repeats.min(limit);
            let refs = &diff.semantic.references;
            assert_eq!(refs.len(), 2 * kept);
            let links = &row(&diff, SemanticFamily::Parameters, "p").references;
            assert_eq!(links.len(), refs.len());
            for (index, reference) in refs.iter().enumerate() {
                assert_eq!(reference.pointer, links[index]);
                assert_eq!(reference.symbol, "p");
                assert_eq!(
                    reference.side,
                    if index < kept {
                        Side::Before
                    } else {
                        Side::After
                    }
                );
                assert_eq!(reference.occurrence, 3 + 2 * (index % kept));
                assert_eq!(reference.timing.occurrence, reference.occurrence);
            }
            assert_eq!(
                diff.semantic
                    .limits
                    .iter()
                    .find(|l| l.code == "reference_limit")
                    .and_then(|l| l.omitted)
                    .unwrap_or(0),
                2 * (repeats - kept)
            );
            assert_eq!(
                TIMING_SIDES.get(),
                refs.len(),
                "width {repeats}, budget {limit}"
            );
        }
    }
}

#[test]
fn reference_caps_reindex_pointers_and_keep_row_links_valid() {
    let mut diff = compare_models(&parse("parameters p; p=1;"), &parse("parameters p; p=2;"));
    diff.semantic.budgets.references_per_side = 1;
    diff.coverage.availability = Availability::Complete;
    diff.semantic.references = vec![
        reference(0, Side::Before),
        reference(1, Side::Before),
        reference(2, Side::After),
        reference(3, Side::After),
    ];
    diff.semantic.rows[0].references = (0..4)
        .map(|index| format!("/semantic/references/{index}"))
        .collect();
    enforce_output_budget(&mut diff);
    assert_eq!(diff.semantic.references.len(), 2);
    assert_eq!(diff.semantic.references[1].side, Side::After);
    assert_eq!(
        diff.semantic.references[1].pointer,
        "/semantic/references/1"
    );
    assert_eq!(
        diff.semantic.references[1].equation_pointer,
        diff.semantic.references[1].pointer
    );
    assert_eq!(
        diff.semantic.rows[0].references,
        vec!["/semantic/references/0", "/semantic/references/1"]
    );
    assert_eq!(diff.semantic.rows[0].limits[0].omitted, Some(2));
    assert_eq!(diff.coverage.availability, Availability::Partial);
    assert!(
        diff.coverage
            .limits
            .iter()
            .any(|limit| limit.code == "reference_limit" && limit.omitted == Some(2))
    );
}

#[test]
fn zero_detail_budget_keeps_structural_rows_and_explicit_omission() {
    let diff = compare_models_with_budgets(
        &parse("parameters p; p=1;"),
        &parse("parameters p; p=2;"),
        None,
        None,
        ComparisonBudgets {
            serialized_output_bytes: 0,
            ..ComparisonBudgets::default()
        },
    );
    assert_eq!(diff.changed_parameter_values.len(), 1);
    assert!(diff.semantic.rows.is_empty());
    assert!(
        diff.semantic
            .limits
            .iter()
            .any(|limit| limit.code == "serialized_output_limit" && limit.omitted == Some(1))
    );
    assert_eq!(diff.semantic.availability, Availability::Partial);
}

#[test]
fn hunk_caps_keep_exact_captured_file_actions_and_count_omissions() {
    let mut diff = compare_models(&parse(""), &parse(""));
    diff.semantic.budgets.source_hunks = 1;
    let hunk = SourceHunk {
        before_start: 1,
        before_lines: 1,
        after_start: 1,
        after_lines: 1,
        lines: vec![SourceLine {
            role: TokenRole::Added,
            text: "// note".into(),
        }],
    };
    diff.source_changes.files = vec![SourceFileChange {
        pointer: "/source_changes/files/0".into(),
        change: ChangeKind::Changed,
        correspondence: SourceCorrespondence::SelectedRoots,
        before: Some(SourceFileSide {
            input_id: Some("before".into()),
            file_key: "root.mod".into(),
            exact_text_available: true,
        }),
        after: Some(SourceFileSide {
            input_id: Some("after".into()),
            file_key: "root.mod".into(),
            exact_text_available: true,
        }),
        availability: Availability::Complete,
        hunks: vec![hunk.clone(), hunk],
        omitted_hunks: None,
        limits: Vec::new(),
    }];
    enforce_output_budget(&mut diff);
    assert_eq!(diff.source_changes.files[0].hunks.len(), 1);
    assert_eq!(diff.source_changes.files[0].omitted_hunks, Some(1));
    assert!(
        diff.source_changes.files[0]
            .before
            .as_ref()
            .unwrap()
            .exact_text_available
    );
    assert_eq!(diff.source_changes.availability, Availability::Partial);
    diff.semantic.budgets.serialized_output_bytes = 0;
    enforce_output_budget(&mut diff);
    assert!(diff.source_changes.files[0].hunks.is_empty());
    assert_eq!(diff.source_changes.files[0].omitted_hunks, Some(2));
    assert!(
        diff.source_changes.files[0]
            .after
            .as_ref()
            .unwrap()
            .exact_text_available
    );
}

#[test]
fn all_existing_shock_forms_have_named_fields_at_their_structural_pointer() {
    let cases = [
        (
            "varexo e; shocks; var e; stderr 1; end;",
            "varexo e; shocks; var e; stderr 2; end;",
        ),
        (
            "varexo e; shocks(surprise); var e; periods 1; values 1; end;",
            "varexo e; shocks(surprise); var e; periods 1; values 2; end;",
        ),
        (
            "varexo e; mshocks(relative_to_initval); var e; periods 1; values 1; end;",
            "varexo e; mshocks(relative_to_initval); var e; periods 1; values 2; end;",
        ),
        (
            "varexo e; heteroskedastic_shocks; var e; periods 1; scales 1; end;",
            "varexo e; heteroskedastic_shocks; var e; periods 1; scales 2; end;",
        ),
        (
            "var y; varexo e; shock_paths; var e; periods 1; values 1; end;",
            "var y; varexo e; shock_paths; var e; periods 1; values 2; end;",
        ),
        (
            "var y; varexo e; endval(learnt_in=3); e=1; end;",
            "var y; varexo e; endval(learnt_in=3); e=2; end;",
        ),
        (
            "varexo e; shock_groups; group=e; end;",
            "varexo e u; shock_groups; group=e,u; end;",
        ),
        (
            "heterogeneity_dimension h; varexo(heterogeneity=h) e; shocks(heterogeneity=h); var e; stderr 1; end;",
            "heterogeneity_dimension h; varexo(heterogeneity=h) e; shocks(heterogeneity=h); var e; stderr 2; end;",
        ),
    ];
    for (before, after) in cases {
        let diff = compare_models(&parse(before), &parse(after));
        assert!(
            !diff.shock_setup_changes.is_empty(),
            "accepted shock fixture: {after}"
        );
        for (index, structural) in diff.shock_setup_changes.iter().enumerate() {
            let pointer = format!("/shock_setup_changes/{index}");
            let row = diff
                .semantic
                .rows
                .iter()
                .find(|row| row.pointer == pointer)
                .expect("one owned shock detail");
            assert_eq!(
                field(row, "form")
                    .after
                    .value
                    .as_ref()
                    .or(field(row, "form").before.value.as_ref()),
                Some(&FieldValue::Text(structural.form.clone()))
            );
            assert!(row.fields.iter().any(|field| field.changed));
            let statement = row
                .expressions
                .iter()
                .find(|detail| detail.field == "statement_text")
                .expect("retained shock statement text");
            assert_ne!(
                statement.before.as_ref().map(|side| &side.text),
                statement.after.as_ref().map(|side| &side.text)
            );
        }
        assert!(
            !diff
                .semantic
                .rows
                .iter()
                .any(|row| row.family == SemanticFamily::Commands),
            "shock instruction also appears in Commands: {after}"
        );
    }
}

#[test]
fn shock_scope_is_separate_from_target_domain_classification() {
    for (before, after, name, scope, target_domain) in [
        (
            "varexo e; shocks; var e; stderr 1; end;",
            "varexo e; shocks; var e; stderr 2; end;",
            "e",
            "aggregate",
            "exogenous",
        ),
        (
            "var y; varobs y; shocks; var y; stderr 1; end;",
            "var y; varobs y; shocks; var y; stderr 2; end;",
            "y",
            "aggregate",
            "measurement_error",
        ),
        (
            "heterogeneity_dimension h; varexo(heterogeneity=h) e; shocks(heterogeneity=h); var e; stderr 1; end;",
            "heterogeneity_dimension h; varexo(heterogeneity=h) e; shocks(heterogeneity=h); var e; stderr 2; end;",
            "e",
            "heterogeneous",
            "exogenous",
        ),
    ] {
        let diff = compare_models(&parse(before), &parse(after));
        let detail = row(&diff, SemanticFamily::Shocks, name);
        assert_eq!(detail.before.as_ref().unwrap().scope.domain, scope);
        assert_eq!(detail.after.as_ref().unwrap().scope.domain, scope);
        assert_eq!(
            field(detail, "domain").after,
            FieldState::text(target_domain)
        );
    }
}

#[test]
fn parser_ids_spans_and_navigation_provenance_do_not_create_value_changes() {
    let before = parse("var y (long_name='Output'); parameters p; p=1;");
    let mut after = before.clone();
    after.intern.intern("unrelated_interned_name");
    after.endogenous[0].span = crate::engine::language::span::Span { start: 1, end: 2 };
    after.endogenous[0].parse_order += 100;
    after.param_assignments[0].span = crate::engine::language::span::Span { start: 3, end: 4 };
    let diff = compare_models(&before, &after);
    assert!(diff.semantic.rows.is_empty());
}

#[test]
fn actual_final_detail_json_stays_within_budget_after_reference_limit_metadata() {
    let mut diff = compare_models(&parse("parameters p; p=1;"), &parse("parameters p; p=2;"));
    diff.semantic.references = vec![reference(0, Side::Before), reference(1, Side::Before)];
    diff.semantic.rows[0].references = vec![
        "/semantic/references/0".into(),
        "/semantic/references/1".into(),
    ];
    diff.semantic.budgets.references_per_side = 0;
    diff.semantic.budgets.serialized_output_bytes =
        serde_json::to_vec(&diff.semantic.rows[0]).unwrap().len();
    enforce_output_budget(&mut diff);
    let actual = diff
        .semantic
        .rows
        .iter()
        .map(|row| serde_json::to_vec(row).unwrap().len())
        .sum::<usize>()
        + diff
            .semantic
            .references
            .iter()
            .map(|reference| serde_json::to_vec(reference).unwrap().len())
            .sum::<usize>()
        + diff
            .source_changes
            .files
            .iter()
            .flat_map(|file| &file.hunks)
            .map(|hunk| serde_json::to_vec(hunk).unwrap().len())
            .sum::<usize>();
    assert!(actual <= diff.semantic.budgets.serialized_output_bytes);
    assert!(
        diff.semantic
            .limits
            .iter()
            .any(|limit| limit.code == "reference_limit")
    );
}

// A display copy must not displace exact highlights at the detail limit.
#[test]
fn display_runs_yield_before_exact_detail() {
    let before = parse("var y; parameters a b c; model; [name='eq'] y=a+b+c(-1); end;");
    let after = parse("var y; parameters a b c d; model; [name='eq'] y=a+d+c(-1); end;");
    let mut diff = compare_models(&before, &after);
    let mut exact = diff.clone();
    assert!(
        exact
            .semantic
            .rows
            .iter()
            .flat_map(|r| &r.expressions)
            .flat_map(|e| [&e.before, &e.after])
            .flatten()
            .any(|s| s.display_runs.is_some())
    );
    for side in exact
        .semantic
        .rows
        .iter_mut()
        .flat_map(|r| &mut r.expressions)
        .flat_map(|e| [&mut e.before, &mut e.after])
        .flatten()
    {
        side.display_runs = None;
    }
    diff.semantic.budgets.serialized_output_bytes = exact
        .semantic
        .rows
        .iter()
        .map(|r| serde_json::to_vec(r).unwrap().len())
        .chain(
            exact
                .semantic
                .references
                .iter()
                .map(|r| serde_json::to_vec(r).unwrap().len()),
        )
        .sum::<usize>();
    enforce_output_budget(&mut diff);
    assert_eq!(diff.semantic.rows, exact.semantic.rows);
    assert_eq!(diff.semantic.references, exact.semantic.references);
}

#[test]
fn display_runs_yield_after_reference_repair_grows_a_row() {
    let before = parse("var y; parameters a b c; model; [name='eq'] y=a+b+c(-1); end;");
    let after = parse("var y; parameters a b c; model; [name='eq'] y=a+c+c(-1); end;");
    let mut diff = compare_models(&before, &after);
    diff.source_changes.files.clear();
    assert_eq!(diff.semantic.rows.len(), 1);
    diff.semantic.references = vec![reference(0, Side::Before)];
    diff.semantic.rows[0].references = vec!["/semantic/references/0".into()];
    diff.semantic.budgets.references_per_side = 0;
    diff.semantic.budgets.serialized_output_bytes =
        serde_json::to_vec(&diff.semantic.rows[0]).unwrap().len();
    enforce_output_budget(&mut diff);
    assert_eq!(diff.semantic.rows.len(), 1);
    assert!(diff.semantic.references.is_empty());
    assert!(
        diff.semantic.rows[0]
            .limits
            .iter()
            .any(|limit| limit.code == "references_partial")
    );
}

#[test]
fn repaired_equation_links_and_display_runs_share_the_exact_json_cap() {
    // Pointer renumbering, escaped strings and UTF-8 highlights change the
    // number of bytes left after reference repair. Neither may exceed the cap.
    let model = |op| {
        parse(&format!(
            "var y; parameters a b c; model; [name='π \"rates\"'] y=a{op}b+c(-1); end;"
        ))
    };
    let original = compare_models(&model("+"), &model("-"));
    assert_eq!(original.semantic.rows.len(), 1);
    for count in [1, 2, 9, 13] {
        for keep in [0, 1, 4, count] {
            let mut diff = original.clone();
            diff.semantic.references = (0..count)
                .map(|i| {
                    reference(
                        i,
                        if i < count / 2 {
                            Side::Before
                        } else {
                            Side::After
                        },
                    )
                })
                .collect();
            diff.semantic.rows[0].references = diff
                .semantic
                .references
                .iter()
                .map(|r| r.pointer.clone())
                .collect();
            diff.semantic.budgets.references_per_side = keep;
            let size = |d: &crate::engine::comparison::ModelDiff| {
                d.semantic
                    .rows
                    .iter()
                    .map(|row| serde_json::to_vec(row).unwrap().len())
                    .chain(
                        d.semantic
                            .references
                            .iter()
                            .map(|r| serde_json::to_vec(r).unwrap().len()),
                    )
                    .sum::<usize>()
            };
            let mut generous = diff.clone();
            enforce_output_budget(&mut generous);
            let full = size(&generous);
            for cap in [0, full / 2, full - 1, full, full + 1] {
                let mut limited = diff.clone();
                limited.semantic.budgets.serialized_output_bytes = cap;
                enforce_output_budget(&mut limited);
                assert!(size(&limited) <= cap, "{count}, {keep}, {cap}");
                for pointer in limited.semantic.rows.iter().flat_map(|row| &row.references) {
                    assert!(
                        limited
                            .semantic
                            .references
                            .iter()
                            .any(|r| r.pointer == *pointer)
                    );
                }
                if cap >= full {
                    assert_eq!(limited.semantic.rows, generous.semantic.rows);
                    assert_eq!(limited.semantic.references, generous.semantic.references);
                }
            }
        }
    }
}
