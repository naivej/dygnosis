use dygnosis::{
    IdentClass, analyze, classify_variable_timing, dynare_model_info, equations, parse,
};

const KINDS: [(&str, IdentClass, &str); 4] = [
    ("var", IdentClass::Endogenous, "endogenous"),
    ("parameters", IdentClass::Parameter, "parameters"),
    ("varexo", IdentClass::Varexo, "exogenous"),
    ("varexo_det", IdentClass::VarexoDet, "exogenous"),
];

#[test]
fn every_retyping_path_gives_the_same_equation_timing_and_inventory_as_the_final_declaration() {
    // A declaration or trend's original kind leaked into some final views
    // after a second change or restoration. The extra equation keeps counts square.
    for declared in [
        "var",
        "varexo",
        "varexo_det",
        "parameters",
        "trend_var(growth_factor=1.01)",
        "log_trend_var(log_growth_factor=0.01)",
    ] {
        for (intermediate, _, _) in KINDS {
            for (last, class, section) in KINDS {
                let extra = if last == "var" { "other=0;" } else { "" };
                let source = format!(
                    "var y; {declared} other; change_type({intermediate}) other; change_type({last}) other; model; y=other; {extra} end;"
                );
                let model = parse(&source);
                let rows = equations(&model);
                let id = rows[0].idents.iter().find(|id| id.name == "other").unwrap();
                assert_eq!(id.class, class, "{source}");
                assert_eq!(id.timing_class.is_some(), last == "var", "{source}");
                assert_eq!(
                    classify_variable_timing(&model).contains_key("other"),
                    last == "var",
                    "{source}"
                );
                assert!(
                    !analyze(&model).iter().any(|d| d.code == "E188"),
                    "{source}"
                );
                let info = dynare_model_info(&source, None, None);
                for group in ["endogenous", "parameters", "exogenous"] {
                    let hits = info[group]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|n| *n == "other")
                        .count();
                    assert_eq!(hits, usize::from(group == section), "{source}: {group}");
                }
            }
        }
    }
}

#[test]
fn policy_instruments_use_the_current_kind_while_forecast_and_osr_lists_use_the_last_kind() {
    // An instrument is checked at its command. A list written before the
    // same change_type is checked against the final type.
    for (when_read, _, _) in KINDS {
        for (last, _, _) in KINDS {
            for policy in ["ramsey_model", "ramsey_policy", "discretionary_policy"] {
                let source = format!(
                    "var y; {when_read} pol; model(linear); y=0; end; planner_objective y^2; {policy}(instruments=(pol)); change_type({last}) pol;"
                );
                let rows = analyze(&parse(&source));
                assert!(!rows.iter().any(|d| d.code == "E101"), "{source}");
                assert_eq!(
                    rows.iter().any(|d| d.code == "E317"),
                    when_read != "var",
                    "{source} {rows:?}"
                );
            }
            for (list, required) in [("forecast", "var"), ("osr_params", "parameters")] {
                for before in [false, true] {
                    let change = format!("change_type({last}) pol;");
                    let command = format!("{list} pol;");
                    let body = if before {
                        format!("{command} {change}")
                    } else {
                        format!("{change} {command}")
                    };
                    let source = format!("var y; {when_read} pol; model; y=0; end; {body}");
                    let rows = analyze(&parse(&source));
                    assert!(!rows.iter().any(|d| d.code == "E239"), "{source}");
                    assert_eq!(
                        rows.iter().any(|d| d.code == "E240"),
                        last != required,
                        "{source}: {rows:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn policy_creation_and_later_type_changes_differ_from_a_wrong_type_at_creation() {
    // An implicit discount parameter must be known to later lists. A later
    // declaration must not repair the wrong type at discretionary_policy.
    let symbol = "optimal_policy_discount_factor";
    for (declared, _, _) in KINDS {
        for (last, _, _) in KINDS {
            for generated in [false, true] {
                let declaration = if generated {
                    String::new()
                } else {
                    format!("{declared} {symbol};")
                };
                let source = format!(
                    "var y pol; {declaration} model(linear); y=0; end; planner_objective y^2; discretionary_policy(instruments=(pol)); change_type({last}) {symbol}; forecast {symbol};"
                );
                let rows = analyze(&parse(&source));
                assert_eq!(
                    rows.iter().any(|d| d.code == "E378"),
                    !generated && declared != "parameters",
                    "{source}: {rows:?}"
                );
                if generated {
                    assert!(!rows.iter().any(|d| d.code == "E239"), "{source}");
                    assert_eq!(
                        rows.iter().any(|d| d.code == "E240"),
                        last != "var",
                        "{source}: {rows:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn implicit_names_are_registered_only_in_dynare_expressions() {
    // Native MATLAB text must neither create a Dynare declaration conflict
    // nor make an unknown list item look like a declared wrong type.
    for rhs in ["helper", "helper(1)", "helper(1)+helper(2)"] {
        for head in ["p", "native"] {
            for later in [
                "var",
                "varexo",
                "parameters",
                "varexo_det",
                "forecast",
                "osr_params",
            ] {
                let source = format!(
                    "parameters p;\n{head}={rhs};\n{later} helper; var y; model; y=0; end;"
                );
                let rows = analyze(&parse(&source));
                let list = matches!(later, "forecast" | "osr_params");
                let expected = match (head, list) {
                    ("p", true) => Some("E240"),
                    ("p", false) => Some("E030"),
                    (_, true) => Some("E239"),
                    _ => None,
                };
                let actual: Vec<_> = rows
                    .iter()
                    .map(|d| d.code.as_str())
                    .filter(|code| matches!(*code, "E030" | "E239" | "E240"))
                    .collect();
                assert_eq!(
                    actual,
                    expected.into_iter().collect::<Vec<_>>(),
                    "{source}: {rows:?}"
                );
            }
        }
    }
}

#[test]
fn dsge_weight_is_reserved_only_in_the_block_grammar() {
    // The same spelling must remain legal in a top-level assignment after
    // interpolation, but is not a usable identifier in block expressions.
    for name in ["dsge_prior_weight", "@{name}"] {
        for rhs in [name.to_string(), format!("({name}+1)"), format!("2*{name}")] {
            for (statement, reserved) in [
                (format!("p={rhs};"), false),
                (format!("model; y={rhs}; end;"), true),
                (format!("initval; y={rhs}; end;"), true),
                (format!("steady_state_model; y={rhs}; end;"), true),
            ] {
                let source = format!(
                    "@#define name=\"dsge_prior_weight\"\nvar y; parameters p; {statement}"
                );
                let rows = analyze(&parse(&source));
                assert_eq!(
                    rows.iter().any(|d| d.code == "E001"
                        && d.message.to_ascii_lowercase().contains("dsge_prior_weight")),
                    reserved,
                    "{source}: {rows:?}"
                );
            }
        }
    }
}

#[test]
fn local_names_are_distinct_in_each_dimension_and_must_be_defined_in_their_own_tree() {
    // An earlier dimension cannot shadow or define a model-local in another.
    for count in 1..=4 {
        let dims: Vec<_> = (1..=count).map(|i| format!("d{i}")).collect();
        for missing in 0..=count {
            let mut source = format!("heterogeneity_dimension {}; var y;\n", dims.join(","));
            for dim in &dims {
                source.push_str(&format!("var(heterogeneity={dim}) x{dim};\n"));
            }
            source.push_str("model; #local_a=1; y=local_a; end;\n");
            for (i, dim) in dims.iter().enumerate() {
                let local = if i + 1 == missing { "" } else { "#local_a=2;" };
                source.push_str(&format!(
                    "model(heterogeneity={dim}); {local} x{dim}=local_a; end;\n"
                ));
            }
            let model = parse(&source);
            let rows = analyze(&model);
            // A use after another tree has defined the name has no official
            // refusal. Keep the use unbound in the dimension lacking a definition.
            assert!(
                !rows
                    .iter()
                    .any(|d| matches!(d.code.as_str(), "E020" | "E030" | "E001")),
                "{source}: {rows:?}"
            );
            let facts = dygnosis::model_locals::ModelLocals::collect(&model);
            assert_eq!(facts.uses.len(), count + 1, "{source}");
            for usage in &facts.uses {
                let absent = missing > 0
                    && usage.dimension.map(|dim| model.name(dim))
                        == Some(dims[missing - 1].as_str());
                assert_eq!(usage.definition.is_none(), absent, "{source}: {usage:?}");
                if let Some(index) = usage.definition {
                    assert_eq!(
                        facts.definitions[index].dimension, usage.dimension,
                        "{source}"
                    );
                }
            }
            if missing == 0 {
                let early = source.replace("#local_a=1;", "");
                let rows = analyze(&parse(&early));
                assert_eq!(
                    rows.iter().filter(|d| d.code == "E020").count(),
                    1,
                    "{early}: {rows:?}"
                );
            }
        }
    }
}

#[test]
fn retyped_objectives_constraints_and_bounds_follow_the_kind_selected_before_use() {
    // The parser's original declaration once overruled change_type for these
    // commands. Exercise both directions and every intermediate standard kind.
    for (written, _, _) in KINDS {
        for (intermediate, _, _) in KINDS {
            for (effective, _, _) in KINDS {
                let exogenous = matches!(effective, "varexo" | "varexo_det");
                for (tail, code, refuses) in [
                    (
                        "ramsey_model; planner_objective candidate;",
                        "E251",
                        exogenous,
                    ),
                    (
                        "occbin_constraints; name 'limit'; bind candidate < 0; end;",
                        "E182",
                        exogenous,
                    ),
                    (
                        "osr_params_bounds; candidate, 0, 1; end;",
                        "E255",
                        effective != "parameters",
                    ),
                ] {
                    let source = format!(
                        "var y; {written} candidate; change_type({intermediate}) candidate; change_type({effective}) candidate; model; y=0; end; {tail}"
                    );
                    let rows = analyze(&parse(&source));
                    assert_eq!(
                        rows.iter().any(|d| d.code == code),
                        refuses,
                        "{code}: {source}\n{rows:?}"
                    );
                }
            }
        }
    }
}
