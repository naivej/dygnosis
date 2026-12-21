use dygnosis::{Severity, analyze, parse};

// Declaration order cannot settle a disputed type or hide an independent warning.
#[test]
fn conflicting_types_withhold_only_advice_that_uses_the_conflict() {
    for names in ["var y; varexo y;", "varexo y; var y;"] {
        let text = format!("{names} varexo u; model; y=u; end; initval; y=1; u=1; end;");
        let rows = analyze(&parse(&text));
        assert!(rows.iter().any(|d| d.code == "E030"), "{text}");
        assert!(!rows.iter().any(|d| d.code == "W013"), "{text}");
        let warned: Vec<_> = rows
            .iter()
            .filter(|d| d.code == "W051")
            .map(|d| &text[d.span.start as usize..d.span.end as usize])
            .collect();
        assert_eq!(warned, ["u=1;"], "{text}");
    }
    for names in ["parameters u; varexo u;", "varexo u; parameters u;"] {
        let text = format!("var y; {names} model; y=1; y=2; end;");
        let rows = analyze(&parse(&text));
        for code in ["E030", "W013"] {
            assert!(rows.iter().any(|d| d.code == code), "{text}: {code}");
        }
    }
}

#[test]
fn a_failed_qualified_assignment_suppresses_only_its_own_calibration_warning() {
    // All iterations share one written span. A span-based filter used to hide
    // the unrelated W011s along with the refused assignment.
    for count in 2..=6 {
        let names: Vec<_> = (1..=count).map(|i| format!("p{i}")).collect();
        for invalid in 1..=count {
            let source = format!(
                "parameters {} u;\n@#for j in 1:{count}\n@#if j=={invalid}\n@#define R=\"pp.rho\"\n@#else\n@#define R=\"u\"\n@#endif\np@{{j}}=@{{R}};\n@#endfor\n",
                names.join(" ")
            );
            let rows = analyze(&parse(&source));
            assert_eq!(
                rows.iter().filter(|d| d.code == "E275").count(),
                1,
                "{source}: {rows:?}"
            );
            let warnings: Vec<_> = rows.iter().filter(|d| d.code == "W011").collect();
            assert_eq!(warnings.len(), count - 1, "{source}: {rows:?}");
            for (i, name) in names.iter().enumerate() {
                let assigned = format!("Parameter '{name}' assignment");
                assert_eq!(
                    warnings.iter().any(|w| w.message.contains(&assigned)),
                    i + 1 != invalid,
                    "{source}: {rows:?}"
                );
            }
        }
    }
}

#[test]
fn absent_and_empty_models_stop_at_different_stages() {
    // A missing model reaches Check and can reach Transform. An empty one
    // stops at the closing keyword, before later unused-name or writing notes.
    for count in 1..=5 {
        let vars: Vec<_> = (1..=count).map(|i| format!("x{i}")).collect();
        for exogenous in ["", "varexo shock;"] {
            let prefix = format!("var {}; {exogenous} parameters p; p=1;\n", vars.join(" "));
            let rows = analyze(&parse(&prefix));
            let errors: Vec<_> = rows
                .iter()
                .filter(|r| r.severity == Severity::Error)
                .map(|r| r.code.as_str())
                .collect();
            let expected = if exogenous.is_empty() {
                vec!["E186"; count]
            } else {
                vec!["E021"]
            };
            assert_eq!(errors, expected, "{prefix} {rows:?}");
            assert!(rows.iter().any(|r| r.code == "W022"), "{prefix}");
            for gap in ["", " /* end; */ ", "\r\n// y=0;\r\n"] {
                let source = format!("{prefix}model;{gap}end;");
                let rows = analyze(&parse(&source));
                let stop = rows.iter().find(|r| r.code == "E001").unwrap();
                assert_eq!(stop.span.start as usize, source.len() - 4, "{source}");
                assert!(
                    !rows
                        .iter()
                        .any(|r| matches!(r.code.as_str(), "E186" | "I209")),
                    "{source}"
                );
            }
        }
    }
}

#[test]
fn implicit_comparison_equations_count_once_and_only_stochastic_runs_warn() {
    // An equation need not have a displayed equality. Dropping these rows
    // changed both the transform count and stochastic derivative warnings.
    for op in [">=", "<=", "==", "!=", ">", "<"] {
        for count in 1..=4 {
            let names: Vec<_> = (1..=count).map(|i| format!("x{i}")).collect();
            let equations = names
                .iter()
                .map(|n| format!("{n} {op} 0;"))
                .collect::<String>();
            for run in ["", "stoch_simul;"] {
                let source = format!("var {}; model; {equations} end; {run}", names.join(" "));
                let rows = analyze(&parse(&source));
                assert!(
                    !rows
                        .iter()
                        .any(|r| matches!(r.code.as_str(), "E188" | "W013")),
                    "{source}: {rows:?}"
                );
                assert_eq!(
                    rows.iter().any(|r| r.code == "W200"),
                    !run.is_empty(),
                    "{source}: {rows:?}"
                );
                let extra = source.replace("model;", "model; x1=1;");
                assert!(
                    analyze(&parse(&extra)).iter().any(|r| r.code == "E188"),
                    "{extra}"
                );
            }
        }
    }
}

#[test]
fn only_an_executed_foresight_command_exempts_exogenous_initial_values() {
    // Text search missed solver variants and falsely promoted dormant text.
    for command in [
        "simul;",
        "perfect_foresight_setup(periods=10);",
        "perfect_foresight_solver;",
        "perfect_foresight_with_expectation_errors_solver;",
    ] {
        for active in [0, 1] {
            for value in ["0", ".5", "2"] {
                let source = format!(
                    "var y; varexo e; model; y=e; end;\ninitval; y=1; e={value}; end;\n@#if {active}\n{command}\n@#endif\n"
                );
                let model = parse(&source);
                assert_eq!(model.initval[1].expression.trim(), value, "{source}");
                let warnings = analyze(&model)
                    .into_iter()
                    .filter(|r| r.code == "W051")
                    .count();
                assert_eq!(warnings, 1 - active, "{source}");
            }
        }
    }
}

#[test]
fn comma_refusals_name_the_next_option_and_valid_lists_have_no_separator_repairs() {
    // Command arguments used to be treated as assignments needing semicolons.
    // Removing a comma must instead identify the next option at its written site.
    let options = ["order=1", "irf=10", "periods=5"];
    for left in options {
        for right in options {
            if left == right {
                continue;
            }
            for gap in [" ", "\r\n\t", " /* 😀 */ "] {
                let prefix = format!("var y; model; y=1; end; stoch_simul({left}");
                let valid = format!("{prefix},{gap}{right});");
                let bad = format!("{prefix}{gap}{right});");
                let valid_rows = analyze(&parse(&valid));
                assert!(
                    !valid_rows.iter().any(|r| r.code == "E001"
                        || r.message.contains("missing its terminating semicolon")),
                    "{valid}: {valid_rows:?}"
                );
                let rows = analyze(&parse(&bad));
                let name = right.split_once('=').unwrap().0;
                let row = rows
                    .iter()
                    .find(|d| d.code == "E001")
                    .unwrap_or_else(|| panic!("{bad}: {rows:?}"));
                assert_eq!(row.span.start as usize, prefix.len() + gap.len(), "{bad}");
                assert_eq!(
                    &bad[row.span.start as usize..row.span.end as usize],
                    name,
                    "{bad}"
                );
                assert_eq!(
                    row.message,
                    format!("syntax error, expected ',' before option '{name}' in 'stoch_simul'"),
                    "{bad}"
                );
            }
        }
    }
}

#[test]
fn only_a_real_forward_differentiation_option_withholds_the_plain_count_error() {
    // Raw text search let comments or inactive options suppress E188.
    for opener in [
        "model(differentiate_forward_vars);",
        "model_options(differentiate_forward_vars);\nmodel;",
    ] {
        for gap in [
            "",
            "/* differentiate_forward_vars */",
            "// differentiate_forward_vars\r\n",
        ] {
            for active in [0, 1] {
                let source = format!(
                    "var y z;\n{gap}\n@#if {active}\n{opener}\n@#else\nmodel;\n@#endif\ny=y(-1)+z;\nend;"
                );
                let rows = analyze(&parse(&source));
                assert_eq!(
                    rows.iter().any(|r| r.code == "E188"),
                    active == 0,
                    "{source}: {rows:?}"
                );
            }
        }
    }
}

#[test]
fn the_first_proven_zero_denominator_owns_the_refusal_on_either_side() {
    // The left side used to be skipped and a later equation blamed instead.
    for number in 1..=4 {
        for value in [number, number + 1] {
            for lhs in [true, false] {
                let fraction = format!("y/(x-{number})");
                let first = if lhs {
                    format!("{fraction}=0;")
                } else {
                    format!("0={fraction};")
                };
                let source = format!("var x y z; model; x={value}; {first} z=1/(x-{number}); end;");
                let rows = analyze(&parse(&source));
                let refusal = rows.iter().find(|r| r.code == "E189");
                assert_eq!(refusal.is_some(), value == number, "{source}: {rows:?}");
                if let Some(d) = refusal {
                    assert_eq!(
                        d.message, "Division by zero when substituting constants in equation 2",
                        "{source}"
                    );
                    let written = source.find(&format!("x-{number}")).unwrap();
                    assert!(
                        (d.span.start as usize..d.span.end as usize).contains(&written),
                        "{source}: {d:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn only_structural_shock_estimates_supply_an_irf_size() {
    // A measurement error estimate used to suppress W060 for a different,
    // exogenous shock whose size is still unknown.
    for irf in [1, 5, 20] {
        for size in [".1", "1", "2.5"] {
            for target in ["y", "e"] {
                let source = format!(
                    "var y; varexo e; varobs y; model; y=e; end; estimated_params; stderr {target}, {size}; end; stoch_simul(irf={irf});"
                );
                let rows = analyze(&parse(&source));
                assert_eq!(
                    rows.iter().any(|d| d.code == "W060"),
                    target == "y",
                    "{source}: {rows:?}"
                );
            }
        }
    }
}

#[test]
fn an_assignment_terminator_depends_on_whether_the_head_is_declared_yet() {
    // A helper assignment followed by a declared parameter was misdiagnosed
    // as a Dynare statement when the helper was declared only later.
    for gap in ["\n", "\r\n", " % note\r\n"] {
        for next in ["p", "other"] {
            for before in [false, true] {
                let declaration = "parameters helper;";
                let prefix = if before { declaration } else { "" };
                let suffix = if before { "" } else { declaration };
                let source = format!("parameters p;\n{prefix}\nhelper=1{gap}{next}=2;\n{suffix}\n");
                let rows = analyze(&parse(&source));
                assert_eq!(
                    rows.iter().any(|d| d.code == "E001"),
                    before,
                    "{source}: {rows:?}"
                );
                if !before {
                    let model = parse(&source);
                    assert!(
                        model
                            .param_assignments
                            .iter()
                            .all(|a| model.name(a.name) != "helper"),
                        "{source}"
                    );
                }
            }
        }
    }
}

#[test]
fn non_ascii_is_refused_only_in_a_live_declaration_identifier() {
    // A dropped trailing code point must not silently declare its ASCII
    // prefix. Unicode in a display name or skipped branch stays legal.
    for character in ['é', 'π', '界', '🚀'] {
        for command in ["var", "varexo", "parameters"] {
            for (name, live, refused) in [
                (format!("abc{character}"), 1, true),
                (format!("a{character}b"), 1, true),
                (format!("a{character}b"), 0, false),
                (format!("abc(long_name='a{character}b')"), 1, false),
            ] {
                let source = format!(
                    "// {character}\n@#if {live}\n{command} {name};\n@#endif\nvar y; model; y=1; end;"
                );
                let rows = analyze(&parse(&source));
                let invalid = rows.iter().find(|d| d.code == "E001");
                assert_eq!(invalid.is_some(), refused, "{source}: {rows:?}");
                if let Some(d) = invalid {
                    assert!(
                        source[d.span.start as usize..d.span.end as usize].contains(character),
                        "{source}: {d:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn unknown_characters_in_equations_and_shocks_point_to_the_actual_live_character() {
    // The lexer used to drop characters inside these blocks. A Unicode
    // comment or inactive statement must not attract or duplicate the error.
    for c in ['é', 'π', '界', '🚀'] {
        for block in [
            format!("model; y = caf{c}; end;"),
            format!("shocks; var caf{c}; stderr 0.1; end;"),
        ] {
            for active in [0, 1] {
                let source = format!("// {c}\nvar y; varexo e;\n@#if {active}\n{block}\n@#endif\n");
                let got = analyze(&parse(&source));
                let hits: Vec<_> = got
                    .iter()
                    .filter(|d| {
                        d.code == "E001" && d.message.contains("character unrecognized by lexer")
                    })
                    .collect();
                assert_eq!(hits.len(), active, "{source}: {got:?}");
                for d in hits {
                    assert_eq!(d.span.start as usize, source.rfind(c).unwrap());
                    assert_eq!(d.span.end - d.span.start, c.len_utf8() as u32);
                }
            }
        }
    }
}

#[test]
fn household_count_anchor_stays_with_its_dimension_and_level_of_proof() {
    // Plain counts can refuse. A model local leaves the count uncertain.
    // A square dimension must never borrow its neighbor's refusal or warning.
    for reversed in [false, true] {
        for local in [false, true] {
            for extra in [0, 1, 2] {
                let names = ["c", "c n", "c n k"][extra];
                let rhs = if local { "#q=1; c=q;" } else { "c=1;" };
                let mut blocks = [
                    format!("model(heterogeneity=h); {rhs} end;"),
                    "model(heterogeneity=f); z=1; end;".to_owned(),
                ];
                if reversed {
                    blocks.reverse();
                }
                let src = format!(
                    "heterogeneity_dimension h; heterogeneity_dimension f;\n\
                    var(heterogeneity=h) {names}; var(heterogeneity=f) z;\n{}",
                    blocks.join("\n")
                );
                let got = analyze(&parse(&src));
                let hits: Vec<_> = got
                    .iter()
                    .filter(|d| matches!(d.code.as_str(), "W208" | "E192"))
                    .collect();
                assert_eq!(hits.len(), usize::from(extra != 0), "{src}: {got:?}");
                for d in hits {
                    assert_eq!(d.code, if local { "W208" } else { "E192" }, "{src}");
                    assert_eq!(
                        d.span.start as usize,
                        src.find("model(heterogeneity=h)").unwrap()
                    );
                }
            }
        }
    }
}
