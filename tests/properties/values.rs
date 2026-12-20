use dygnosis::{
    assigned_number, assignment_values::assignment_values, check_w011, check_w022, parse,
};

#[test]
fn generated_numbers_feed_dependent_calculations_without_changing_the_legacy_reader() {
    // The inlay and warning readers consume executed numeric tokens. The public
    // compatibility reader still only recognizes written numeric operands.
    for start in [0, 1, 7, 41] {
        for scale in [1, 2, 5] {
            for generated in [false, true] {
                let value = if generated {
                    "@{initial}".into()
                } else {
                    start.to_string()
                };
                let source = format!(
                    "@#define initial = {start}\nparameters base scaled;\nbase={value};\nscaled={scale}*base;\n"
                );
                let model = parse(&source);
                let values = assignment_values(&model);
                assert_eq!(values.len(), 2, "{source}");
                assert_eq!(values[0].written_plain_number, !generated, "{source}");
                assert_eq!(values[0].value, Some(f64::from(start)), "{source}");
                assert_eq!(values[1].value, Some(f64::from(start * scale)), "{source}");
                assert_eq!(
                    assigned_number(&model, "base"),
                    (!generated).then_some(f64::from(start)),
                    "{source}"
                );
                assert_eq!(
                    assigned_number(&model, "scaled"),
                    (!generated).then_some(f64::from(start * scale)),
                    "{source}"
                );
                assert!(check_w011(&model).is_empty(), "{source}");
            }
        }
    }
}

#[test]
fn unknown_assignments_are_reported_in_written_order_at_each_run_boundary() {
    // Hash iteration must not reorder W011. Overwriting an unknown before the
    // first command must clear its warning. Later assignments cannot erase it.
    for names in [
        ["alpha", "middle", "zeta"],
        ["zeta", "alpha", "middle"],
        ["middle", "zeta", "alpha"],
    ] {
        for repair in 0..=names.len() {
            for early_run in [true, false] {
                let mut source = format!("parameters {};\n", names.join(" "));
                let mut expected = Vec::new();
                for (i, name) in names.iter().enumerate() {
                    if early_run || i >= repair {
                        expected.push(source.len());
                    }
                    source.push_str(&format!("{name}=missing_{i};\n"));
                }
                if early_run {
                    source.push_str("steady;\n");
                }
                for name in &names[..repair] {
                    source.push_str(&format!("{name}=0;\n"));
                }
                source.push_str("steady;\n");
                let model = parse(&source);
                let spans: Vec<_> = check_w011(&model)
                    .iter()
                    .map(|d| d.span.start as usize)
                    .collect();
                assert_eq!(spans, expected, "{source}");
            }
        }
    }
}

#[test]
fn pac_options_and_dead_terms_are_not_live_equation_uses() {
    // PAC-only parameters changed semantics twice. Check accounts for a use
    // surviving expression construction, including a live local definition.
    for (name, other) in [("beta", "growth_rate"), ("growth_rate", "beta")] {
        for (term, used) in [
            ("0", false),
            ("0*local_value", false),
            ("local_value", true),
            (name, true),
        ] {
            for options in [
                "discount=beta, growth=growth_rate",
                "Discount=beta, Growth=growth_rate",
            ] {
                let source = format!(
                    "var y; varexo e; parameters {name} {other}; {name}=0.99; {other}=0.01; model; #local_value={name}; y=0.9*y(-1)+e+{other}+{term}; end; pac_model(model_name=pac_y, auxiliary_model_name=target_var, {options});"
                );
                let rows = check_w022(&parse(&source));
                let warned: Vec<_> = rows
                    .iter()
                    .map(|d| &source[d.span.start as usize..d.span.end as usize])
                    .collect();
                assert_eq!(
                    warned,
                    if used { vec![] } else { vec![name] },
                    "{source} {rows:?}"
                );
            }
        }
    }
}

#[test]
fn a_native_line_preserves_previous_inputs_only_after_a_complete_finite_scalar_proof() {
    // A partial expression or a call to a shadowed function once left stale
    // numbers visible. A proven independent helper must not erase earlier inputs.
    for value in 1i32..=4 {
        for (expression, result) in [
            ("-base^2", Some(-value * value)),
            ("base^2^3", Some(value.pow(6))),
            ("abs(-base)", Some(value)),
            ("sqrt(-base)", None),
            ("base/(base-base)", None),
            ("base*1e308*2", None),
            ("base+unknown", None),
            ("base; base=9", None),
            ("base$", None),
        ] {
            for prefix in ["", "abs=1;\n"] {
                for suffix in ["", " // note", " % trailing ; unknown=0"] {
                    let source = format!(
                        "{prefix}parameters base next_value; base={value};\nhelper={expression};{suffix}\nnext_value=base+1;"
                    );
                    let model = parse(&source);
                    let values = assignment_values(&model);
                    let expected = if !prefix.is_empty() && expression.starts_with("abs(") {
                        None
                    } else {
                        result
                    };
                    let pair = &values[values.len() - 2..];
                    assert_eq!(pair[0].value, expected.map(f64::from), "{source}");
                    assert_eq!(
                        pair[1].value,
                        expected.map(|_| f64::from(value + 1)),
                        "{source}"
                    );
                }
            }
        }
    }
}

#[test]
fn each_run_sees_only_the_last_assignment_to_each_parameter() {
    // A later repair clears the warning only if there was no run before
    // that repair. W011 also checks the final state, W122 requires a run.
    use dygnosis::{analyze, check_w122};
    for assignments in [
        ["a", "b", "a", "b"],
        ["a", "a", "b", "b"],
        ["b", "a", "b", "a"],
    ] {
        for run_mask in 0..16 {
            for error_mask in [0u8, 3, 5, 6, 9, 10, 12, 15] {
                let mut source = "var y; parameters a b;\n".to_owned();
                let mut latest = std::collections::BTreeMap::new();
                let mut expected = std::collections::BTreeSet::new();
                for (i, name) in assignments.iter().enumerate() {
                    let pos = source.len();
                    let (value, code) = if error_mask & (1 << i) == 0 {
                        (".5", "")
                    } else if i % 2 == 0 {
                        ("missing", "W011")
                    } else {
                        ("1/0", "W122")
                    };
                    source.push_str(&format!("{name}={value};\n"));
                    latest.insert(name, (code, pos));
                    if run_mask & (1 << i) != 0 {
                        expected.extend(latest.values().filter(|v| !v.0.is_empty()).copied());
                        source.push_str(if i % 2 == 0 { "steady;\n" } else { "CHECK;\n" });
                    }
                }
                expected.extend(latest.values().filter(|v| v.0 == "W011").copied());
                source.push_str("model; y=a*y(-1)+b; end;");
                let model = parse(&source);
                let mut separate = check_w011(&model);
                separate.extend(check_w122(&model));
                for rows in [separate, analyze(&model)] {
                    let mut actual: Vec<_> = rows
                        .iter()
                        .filter(|d| matches!(d.code.as_str(), "W011" | "W122"))
                        .map(|d| (d.code.as_str(), d.span.start as usize))
                        .collect();
                    actual.sort_unstable();
                    assert_eq!(
                        actual,
                        expected.iter().copied().collect::<Vec<_>>(),
                        "{source}"
                    );
                }
            }
        }
    }
}

#[test]
fn generated_numbers_do_not_replace_the_written_nonfinite_check() {
    // The evaluated macro literal is known to W011. The W122 reader only
    // folds the numeric text actually written at the source location.
    for zero in ["0", "@{zero}"] {
        for term in ["1/base", "log(base)", "(base-1)/base"] {
            let source = format!(
                "@#define zero=0\nvar y; parameters base a;\nbase={zero}; a={term};\nmodel; y=a*y(-1); end; steady;"
            );
            let model = parse(&source);
            assert!(check_w011(&model).is_empty(), "{source}");
            let hits = dygnosis::check_w122(&model);
            assert_eq!(hits.len(), usize::from(zero == "0"), "{source}: {hits:?}");
        }
    }
}

#[test]
fn hints_suppress_only_a_single_signed_literal_in_written_text() {
    // A short iterator must see the end of the written expression. A computed
    // value or an expansion equal to the same literal still needs its hint.
    for number in ["3", "3.", ".5", "4e-2"] {
        for sign in ["", "+", "-"] {
            for gap in ["", " ", "/* λ */", "// copy\r\n"] {
                for (body, plain) in [
                    (number.to_owned(), true),
                    (format!("({number})"), false),
                    (format!("{number} + 0"), false),
                    ("@{n}".to_owned(), false),
                ] {
                    let source =
                        format!("@#define n = 3\nparameters x;\nx={sign}{gap}{body}{gap};\n");
                    let model = parse(&source);
                    let values = assignment_values(&model);
                    assert_eq!(values.len(), 1, "{source}");
                    assert_eq!(values[0].written_plain_number, plain, "{source}");
                }
            }
        }
    }
}

#[test]
fn model_reads_and_steady_state_writes_are_independent_parameter_uses() {
    // W022 once described only the model block. A calibration read or an
    // initial value does not rescue an otherwise unused parameter, but either
    // side of a steady_state_model assignment counts.
    for name in ["base", "beta_2", "UPPER"] {
        for context in ["", "initval; y=P; end;", "shocks; var e; stderr P; end;"] {
            for (term, live) in [("e", false), ("P*0 + e", false), ("P+e", true)] {
                for (steady, uses) in [
                    ("", false),
                    ("steady_state_model; y=0; end;", false),
                    ("steady_state_model; y=P; end;", true),
                    ("steady_state_model; P=1; y=0; end;", true),
                    ("steady_state_model; [y,P]=helper(1); end;", true),
                ] {
                    let source=format!("var y; varexo e; parameters P; P=1; model; y={term}; end; {steady} {context}").replace('P',name);
                    let rows = check_w022(&parse(&source));
                    assert_eq!(
                        rows.len(),
                        usize::from(!(live || uses)),
                        "{source} {rows:?}"
                    );
                    if let Some(row) = rows.first() {
                        assert_eq!(
                            &source[row.span.start as usize..row.span.end as usize],
                            name
                        );
                        assert!(row.message.contains("steady_state_model"), "{row:?}");
                    }
                }
            }
        }
    }
}
