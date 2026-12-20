use dygnosis::{analyze, check_e020, classify_variable_timing, equations, parse};

#[test]
fn predetermined_marks_follow_each_role_change_in_execution_order() {
    // Looking only at the last declaration both hides earlier E023s and
    // resurrects marks that ceased to apply when a variable became a parameter.
    for sequence in 0..3usize.pow(4) {
        let mut source = String::from("var capital;\n");
        let (mut endogenous, mut marked) = (true, false);
        // E023 reports the first refusal per name.
        let mut first_refusal = None;
        for position in 0..4 {
            match (sequence / 3usize.pow(position)) % 3 {
                0 => {
                    source.push_str("predetermined_variables ");
                    if endogenous {
                        marked = true;
                    } else {
                        first_refusal.get_or_insert(source.len());
                    }
                    source.push_str("capital;\n");
                }
                1 => {
                    source.push_str("change_type(parameters) capital;\n");
                    endogenous = false;
                    marked = false;
                }
                _ => {
                    source.push_str("change_type(var) capital;\n");
                    endogenous = true;
                }
            }
        }
        if !endogenous {
            source.push_str("change_type(var) capital;\n");
        }
        source.push_str("model; capital(+1)=capital(-1)+capital; end;");
        let model = parse(&source);
        let observed: Vec<_> = check_e020(&model)
            .iter()
            .filter(|d| d.code == "E023")
            .map(|d| d.span.start as usize)
            .collect();
        assert_eq!(
            observed,
            first_refusal.into_iter().collect::<Vec<_>>(),
            "{source}"
        );
        let shift = i32::from(marked);
        let offsets: Vec<_> = equations(&model)[0]
            .idents
            .iter()
            .map(|id| (id.timing, id.dynare_timing))
            .collect();
        assert_eq!(offsets, [1, -1, 0].map(|i| (i, i - shift)), "{source}");
        let timing = &classify_variable_timing(&model)["capital"];
        assert_eq!(timing.predetermined_convention, marked, "{source}");
        assert_eq!(timing.offsets, [-1 - shift, -shift, 1 - shift], "{source}");
    }
}

#[test]
fn a_command_spelling_in_a_model_is_an_identifier_in_expression_positions() {
    // Refuse the command at the unexpected name in both scopes without adding
    // a phantom equation. Its spelling is still legal as a model-local name.
    for dim in ["", "(heterogeneity=hh)"] {
        for name in ["a", "assets_long"] {
            for gap in [" ", "\r\n\t", " /* comment */ "] {
                for local in [false, true] {
                    let dimension = if dim.is_empty() {
                        ""
                    } else {
                        "heterogeneity_dimension hh;"
                    };
                    let prefix = format!("{dimension}var{dim} {name}; model{dim}; ");
                    let body = if local {
                        format!("#predetermined_variables{gap}=1; {name}=predetermined_variables;")
                    } else {
                        format!("predetermined_variables{gap}{name}; {name}=1;")
                    };
                    let source = format!("{prefix}{body} end;");
                    let model = parse(&source);
                    let errors: Vec<_> = analyze(&model)
                        .into_iter()
                        .filter(|d| d.code == "E001")
                        .map(|d| d.span.start as usize)
                        .collect();
                    let expected = (!local)
                        .then_some(prefix.len() + "predetermined_variables".len() + gap.len());
                    assert_eq!(errors, expected.into_iter().collect::<Vec<_>>(), "{source}");
                    assert!(model.predetermined.is_empty(), "{source}");
                    let rows = if dim.is_empty() {
                        &model.equations
                    } else {
                        &model.heterogeneous_models[0].equations
                    };
                    assert_eq!(
                        rows.iter().filter(|row| !row.is_local).count(),
                        1,
                        "{source}"
                    );
                    assert_eq!(
                        rows.iter().filter(|row| row.is_local).count(),
                        usize::from(local),
                        "{source}"
                    );
                }
            }
        }
    }
}
