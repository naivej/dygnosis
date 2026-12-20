use dygnosis::{ExprKind, Severity, analyze, parse, span::Span};

#[test]
fn powers_require_grouping_at_each_precedence_level() {
    // A refused equation must not retain a row or consume its successor.
    for (open, close) in [("", ""), ("(", ")"), ("exp(", ")"), ("log(1+(", "))")] {
        for space in ["", " ", " /* α */ ", "\r\n  "] {
            for (tree, grouped) in [("a^b^c", false), ("a^(b^c)", true), ("(a^b)^c", true)] {
                let expr = tree.replace('^', &format!("{space}^{space}"));
                let prefix = "var y z; parameters a b c; a=2; b=3; c=2;\nmodel;\n";
                let source = format!("{prefix}y={open}{expr}{close};\nz=1;\nend;");
                let model = parse(&source);
                let diagnostics = analyze(&model);
                let syntax: Vec<_> = diagnostics.iter().filter(|d| d.code == "E001").collect();
                if grouped {
                    assert!(syntax.is_empty(), "{source} {diagnostics:?}");
                } else {
                    let caret = source.rfind('^').unwrap();
                    assert_eq!(syntax.len(), 1, "{source} {diagnostics:?}");
                    assert_eq!(syntax[0].span, Span::new(caret, caret + 1), "{source}");
                    assert_eq!(
                        syntax[0].message, "syntax error, unexpected POWER",
                        "{source}"
                    );
                }
                assert_eq!(model.equations.len(), 1 + usize::from(grouped), "{source}");
                assert_eq!(model.equations.last().unwrap().lhs, "z", "{source}");
            }
        }
    }
}

#[test]
fn explicit_equal_sign_requires_a_complete_operand_even_after_trivia() {
    // A residual equation is legal. An explicit '=' changes that grammar.
    for tag in ["", "[name='row'] "] {
        for gap in ["", "\r\n", " /* 界 */ ", " % 0;\n"] {
            for (suffix, valid) in [("", true), ("=0", true), ("=", false)] {
                let prefix = format!("var y z; model; {tag}y{suffix}{gap}");
                let source = format!("{prefix}; z=1; end;");
                let model = parse(&source);
                let diagnostics = analyze(&model);
                assert_eq!(model.equations.len(), 1 + usize::from(valid), "{source}");
                assert_eq!(model.equations.last().unwrap().lhs, "z", "{source}");
                let syntax = diagnostics.iter().find(|d| d.code == "E001");
                assert_eq!(
                    syntax.map(|d| d.span),
                    (!valid).then(|| Span::new(prefix.len(), prefix.len() + 1)),
                    "{source} {diagnostics:?}"
                );
            }
        }
    }
}

#[test]
fn qualified_calls_retain_each_argument_and_reject_partial_groups() {
    // A package path must not swallow an argument, its role or its syntax error.
    for depth in 1..=4 {
        let callee = format!("{}solve_aux", "pkg.".repeat(depth));
        for count in 1..=4 {
            let mut args: Vec<_> = (1..=count).map(|i| format!("(y(-1)+{i})")).collect();
            let prefix = format!(
                "external_function(name={callee},nargs={count}); var y; model; y={callee}("
            );
            let source = format!("{prefix}{}); end;", args.join(", "));
            let model = parse(&source);
            let diagnostics = analyze(&model);
            assert!(
                !diagnostics.iter().any(|d| d.severity == Severity::Error),
                "{source} {diagnostics:?}"
            );
            let call = model.exprs.get(model.equations[0].rhs_expr.unwrap());
            let ExprKind::Call {
                callee: name,
                args: ids,
            } = &call.kind
            else {
                panic!("{source}")
            };
            assert_eq!(model.name(*name), callee, "{source}");
            assert_eq!(ids.len(), args.len(), "{source}");
            for (i, id) in ids.iter().enumerate() {
                let span = model.exprs.get(*id).span;
                assert!(
                    source[span.start as usize..span.end as usize]
                        .contains(&format!("y(-1)+{}", i + 1)),
                    "{source} {span:?}"
                );
            }
            for i in 0..count {
                let old = std::mem::replace(&mut args[i], "(y+)".into());
                let broken = format!("{prefix}{}); end;", args.join(", "));
                let diagnostics = analyze(&parse(&broken));
                assert!(
                    diagnostics.iter().any(|d| d.code == "E001"),
                    "{broken} {diagnostics:?}"
                );
                args[i] = old;
            }
        }
    }
}

#[test]
fn steady_state_type_refusals_follow_each_output_position() {
    // A forbidden role inside a list must point to the same name as a scalar
    // assignment. Successful lists must continue to define every output.
    for (prefix, target) in [
        ("var y; varexo shock; model; y=shock; end;", "shock"),
        ("var y; model; #bound=1; y=bound; end;", "bound"),
        ("var y gone; var_remove gone; model; y=0; end;", "gone"),
    ] {
        for outputs in [1, 2, 4] {
            for at in 0..outputs {
                let mut names: Vec<_> = (0..outputs).map(|i| format!("temp{i}")).collect();
                for invalid in [false, true] {
                    names[at] = if invalid { target } else { "y" }.into();
                    for separator in [", ", " "] {
                        let (lhs, rhs) = if outputs == 1 {
                            (names[0].clone(), "1")
                        } else {
                            (format!("[{}]", names.join(separator)), "bar(1)")
                        };
                        let head = format!("{prefix}\nsteady_state_model; ");
                        let source = format!("{head}{lhs}={rhs}; end;");
                        let model = parse(&source);
                        let diagnostics = analyze(&model);
                        let wrong = diagnostics.iter().find(|d| d.code == "E481");
                        let expected = invalid.then(|| {
                            let offset = head.len() + lhs.find(target).unwrap();
                            Span::new(offset, offset + target.len())
                        });
                        assert_eq!(wrong.map(|d| d.span), expected, "{source} {diagnostics:?}");
                        if !invalid {
                            assert_eq!(model.steady_state_equations.len(), 1, "{source}");
                            assert!(
                                !diagnostics
                                    .iter()
                                    .any(|d| d.severity == Severity::Error || d.code == "W042"),
                                "{source} {diagnostics:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn var_uniqueness_uses_constructed_identity_in_both_equation_orders() {
    // Identity ignores a surrounding unary wrapper. A diff keeps its argument's
    // constructed identity, including a surviving minus sign.
    for x in ["x", "x(0)", "+x", "x+0", "x+0*y(+1)"] {
        for wrap in ["", "log", "sqrt", "sin"] {
            for (other, duplicate) in [("diff(x)", true), ("diff(-x)", false), ("x", false)] {
                let lhs = format!("{wrap}(diff({x}))");
                for (a, b) in [(lhs.as_str(), other), (other, lhs.as_str())] {
                    let source = format!(
                        "var x y; varexo u v;\nvar_model(model_name=example,eqtags=['a','b']);\nmodel;\n[name='a'] {a}=0.7*x(-1)+u;\n[name='b'] {b}=0.7*y(-1)+v;\nend;"
                    );
                    let rows = analyze(&parse(&source));
                    assert_eq!(
                        rows.iter()
                            .any(|d| d.code == "E434" && d.message.contains("not unique")),
                        duplicate,
                        "{source} {rows:?}"
                    );
                    assert!(!rows.iter().any(|d| d.code == "E001"), "{source} {rows:?}");
                }
            }
        }
    }
}

#[test]
fn quoted_loop_values_and_zero_based_equation_selectors_refer_to_the_same_occurrence() {
    // A replayed loop value, a one-based MCP lookup or counting # locals as
    // equations all select the wrong execution of a shared written row.
    for order in [vec![3], vec![1, 2, 3], vec![4, 1, 5, 2, 3]] {
        let list = order
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let source = format!(
            "@#for j in [{list}]\nvar y@{{j}}(long_name='Output @{{j}}😀');\n@#endfor\nmodel;\n#zero=0;\n@#for j in [{list}]\n[name='eq@{{j}}',mcp='y@{{j}} > 0'] y@{{j}}=zero;\n@#endfor\nend;"
        );
        let model = parse(&source);
        for (index, n) in order.iter().enumerate() {
            let name = format!("eq{n}");
            assert_eq!(
                model.endogenous[index].long_name.as_ref(),
                Some(&format!("Output {n}😀")),
                "{source}"
            );
            let selected = dygnosis::dynare_equations(&source, None, None, None, Some(index));
            let named = dygnosis::dynare_equations(&source, None, None, Some(&name), None);
            assert_eq!(selected["equations"], named["equations"], "{source}");
            let equation = &selected["equations"][0];
            assert_eq!(equation["name"], name, "{source}");
            assert_eq!(equation["tags"]["mcp"], format!("y{n} > 0"), "{source}");
            assert_eq!(equation["index"], index, "{source}");
            assert_eq!(
                selected["count_gap"]["n_equations"],
                order.len(),
                "{source}"
            );
        }
        let past_end = dygnosis::dynare_equations(&source, None, None, None, Some(order.len()));
        assert!(
            past_end["equations"].as_array().is_some_and(Vec::is_empty),
            "{past_end}"
        );
    }
}
