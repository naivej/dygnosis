use dygnosis::{
    compare_models, parse,
    semantic_diff::{ChangeKind, SemanticFamily, Side},
};

#[test]
fn named_regimes_pair_by_role_and_dimension_even_when_reordered() {
    // A position or the name alone used to pair the wrong regime or block.
    let roles = ["bind='LB'", "relax='LB'", "bind='UB'", "relax='UB'"];
    for (suffix, scope) in [("", None), ("(heterogeneity=h)", Some("h"))] {
        let make = |order: &[usize], changed: Option<usize>| {
            let mut s = format!("var y; heterogeneity_dimension h; model{suffix};");
            for &i in order {
                let value = if Some(i) == changed { 100 + i } else { i };
                s.push_str(&format!("[name='rate',{}] y={value};", roles[i]));
            }
            s.push_str("end;");
            parse(&s)
        };
        let before = make(&[0, 1, 2, 3], None);
        for rotate in 0..4 {
            for reverse in [false, true] {
                let mut order = [0, 1, 2, 3];
                order.rotate_left(rotate);
                if reverse {
                    order.reverse();
                }
                for changed in [None, Some(0), Some(1), Some(2), Some(3)] {
                    let after = make(&order, changed);
                    let diff = compare_models(&before, &after);
                    let rows = match scope {
                        None => &diff.changed_equations,
                        Some(dim) => {
                            assert!(diff.changed_equations.is_empty());
                            &diff
                                .heterogeneous_equations
                                .iter()
                                .find(|block| block.dimension == dim)
                                .unwrap()
                                .changed
                        }
                    };
                    assert_eq!(
                        rows.len(),
                        usize::from(changed.is_some()),
                        "{order:?} {changed:?} {scope:?}"
                    );
                    if let Some(i) = changed {
                        let row = &rows[0];
                        assert_eq!(row.dimension.as_deref(), scope);
                        assert_eq!(row.index_old, i);
                        assert_eq!(order[row.index_new], i);
                        assert_eq!(row.tags_old, row.tags_new);
                    }
                }
            }
        }
    }
}

#[test]
fn duplicate_cancellation_cannot_invent_a_unique_correspondence() {
    // Removing all equal copies must never turn an ambiguous role into a
    // changed pair. Each unmatched copy retains the correct source index.
    for count in 2..=6 {
        let make = |values: &[usize]| {
            let mut s = String::from("var r;model;");
            for value in values {
                s.push_str(&format!("[name='policy',bind='LB']r={value};"));
            }
            s.push_str("[name='policy',relax='LB']r=1;end;");
            parse(&s)
        };
        let before = make(&(0..count).collect::<Vec<_>>());
        for omitted in 0..count {
            for offset in 0..count {
                let mut values = (0..count).collect::<Vec<_>>();
                values[omitted] = 40;
                values.rotate_left(offset);
                let diff = compare_models(&before, &make(&values));
                assert!(diff.changed_equations.is_empty(), "{values:?}");
                assert_eq!(diff.removed_equations.len(), 1);
                assert_eq!(diff.added_equations.len(), 1);
                assert_eq!(diff.removed_equations[0].index, omitted);
                assert_eq!(values[diff.added_equations[0].index], 40);
                let [unmatched] = diff.unmatched_same_name.as_slice() else {
                    panic!("{values:?}")
                };
                assert_eq!(unmatched.removed, diff.removed_equations);
                assert_eq!(unmatched.added, diff.added_equations);
            }
        }
    }
}

#[test]
fn direct_local_uses_keep_each_side_and_counted_equation() {
    // Local edits must link repeated uses, keep the correct zero-based
    // counted row across static/local rows and leave residual commands quiet.
    for count in [1, 2, 9] {
        for uses in 1..=4 {
            let mut source = String::from("var y; model; #delta=1; [static] y=1; ");
            let rhs = vec!["delta"; uses].join("+");
            for i in 0..count {
                source.push_str(&format!("[name='rule{i}'] y={rhs}+{i};"));
            }
            source.push_str("end;");
            let diff = compare_models(
                &parse(&source),
                &parse(&source.replace("#delta=1", "#delta=8")),
            );
            let [row] = diff.semantic.rows.as_slice() else {
                panic!("{source}: {:?}", diff.semantic.rows)
            };
            assert_eq!(row.family, SemanticFamily::Symbols);
            assert_eq!(row.change, ChangeKind::Changed);
            assert_eq!(row.references.len(), 2 * count * uses);
            for side in [Side::Before, Side::After] {
                for i in 0..count {
                    let refs: Vec<_> = diff
                        .semantic
                        .references
                        .iter()
                        .filter(|r| r.side == side && r.equation_index == i)
                        .collect();
                    assert_eq!(refs.len(), uses, "{source} {side:?} {i}");
                    for r in refs {
                        assert_eq!(r.symbol, "delta");
                        assert!(row.references.contains(&r.pointer));
                        assert!(r.provenance.as_ref().unwrap().statement_id.is_some());
                    }
                }
            }
        }
    }
}

#[test]
fn a_shock_instruction_has_one_semantic_owner() {
    // Adding, deleting or editing one instruction must not also count its
    // unchanged block and separators as a Commands change.
    for n in [2, 5, 9] {
        let names = (0..n)
            .map(|i| format!("e{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let make = |index: usize, value: Option<usize>| {
            let mut source = format!("varexo {names}; shocks;\n");
            for i in 0..n {
                let v = if i == index { value } else { Some(i + 1) };
                if let Some(v) = v {
                    source.push_str(&format!("var e{i}={v};\n"));
                }
            }
            source.push_str("end;");
            parse(&source)
        };
        let base = make(n, None);
        for i in 0..n {
            for value in [Some(50), None] {
                let next = make(i, value);
                for (old, new) in [(&base, &next), (&next, &base)] {
                    let diff = compare_models(old, new);
                    assert_eq!(diff.shock_setup_changes.len(), 1, "{n} {i} {value:?}");
                    assert!(
                        !diff
                            .semantic
                            .rows
                            .iter()
                            .any(|row| row.family == SemanticFamily::Commands)
                    );
                }
            }
        }
    }
}

fn assert_greedy_matches(left: &[String], right: &[String]) {
    fn distance(a: &str, b: &str) -> usize {
        let mut row: Vec<_> = (0..=b.chars().count()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut old = i;
            row[0] = i + 1;
            for (j, cb) in b.chars().enumerate() {
                let cost = old + usize::from(ca != cb);
                old = row[j + 1];
                row[j + 1] = cost.min(row[j] + 1).min(old + 1);
            }
        }
        *row.last().unwrap()
    }
    let source = |rows: &[String]| parse(&format!("var y;model;{};end;", rows.join(";")));
    let before = source(left);
    let after = source(right);
    // The comparison consumes the public equation spelling (including spaces
    // inserted when the parser joins tokens), not the original input width.
    let bodies = |model| {
        dygnosis::equations(model)
            .into_iter()
            .map(|row| row.text.trim_end_matches(';').trim().to_owned())
            .collect::<Vec<_>>()
    };
    let left = bodies(&before);
    let right = bodies(&after);
    let mut candidates = Vec::new();
    for (i, a) in left.iter().enumerate() {
        for (j, b) in right.iter().enumerate() {
            let ratio = distance(a, b) as f64 / a.len().max(b.len()) as f64;
            if ratio < 0.4 {
                candidates.push((ratio, i, j));
            }
        }
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut expected = Vec::new();
    for (_, i, j) in candidates {
        if !expected.iter().any(|&(r, c)| r == i || c == j) {
            expected.push((i, j));
        }
    }
    expected.sort_unstable();
    let diff = compare_models(&before, &after);
    let actual: Vec<_> = diff
        .changed_equations
        .iter()
        .map(|row| (row.index_old, row.index_new))
        .collect();
    assert_eq!(actual, expected, "left={left:?}, right={right:?}");
}

#[test]
fn near_changes_keep_global_distance_order_and_source_ties() {
    // A local nearest-neighbor choice can steal a closer match from another
    // equation. Compare the public diff to an exhaustive, stable assignment.
    for padding in [0, 1, 22, 26, 29, 32] {
        let term = "+y".repeat(padding);
        for count in [2, 5, 17] {
            let make = |i| format!("y=y(-1)+{i}{term}");
            let left: Vec<_> = (0..count).map(make).collect();
            for rotation in [0, 1, count / 2] {
                for change in ["-", "+y*", "-10000000000*"] {
                    let right: Vec<_> = (0..count)
                        .map(|j| {
                            let i = (j + rotation) % count;
                            format!(
                                "y=y(-1){change}{}{term}",
                                if i % 3 == 1 { i - 1 } else { i }
                            )
                        })
                        .collect();
                    assert_greedy_matches(&left, &right);
                }
            }
        }
    }
}

#[test]
fn contested_equation_chains_follow_the_same_greedy_order_in_both_directions() {
    // A partner's best alternative may displace the previous best for
    // several steps. Unequal counts must leave only the correct rows unmatched.
    for (n, m) in [(1, 9), (3, 5), (17, 16), (41, 23)] {
        for seed in 0..8 {
            let rows = |count, sign| {
                (0..count)
                    .map(|i| {
                        let k = (seed + i * 7) % 11;
                        let lag = 1 + (seed + 3 * i) % 4;
                        let term = match k % 5 {
                            0 => "+y+y+y+y+y+y+y+y",
                            1 => "+€x",
                            2 => "+123456",
                            _ => "",
                        };
                        format!("y=y(-{lag}){sign}{k}{term}")
                    })
                    .collect::<Vec<_>>()
            };
            let a = rows(n, "+");
            let mut b = rows(m, "-");
            b.rotate_left(seed % m);
            if seed % 2 == 1 {
                b.reverse();
            }
            assert_greedy_matches(&a, &b);
            assert_greedy_matches(&b, &a);
        }
    }
}

#[test]
fn common_edits_cannot_bias_greedy_matches() {
    // Sharing a prefix or suffix can conceal a cheaper alignment across its
    // boundary. Preserve distance order, width thresholds and duplicate ties.
    let values = (1..=18).map(|i| format!("x{i}")).collect::<Vec<_>>();
    for repeated in [true, false] {
        for (a, b) in [
            ("+e", "-e"),
            ("+eps", "+rho*eps"),
            ("+x1", "+x11"),
            ("+a", "+123456*a"),
            ("+e", "+e+e"),
            ("*3", "*3333"),
        ] {
            for head in [false, true] {
                let side = |change: &str| {
                    values
                        .iter()
                        .enumerate()
                        .map(|(i, name)| {
                            let x = if repeated && i % 5 == 1 {
                                &values[i - 1]
                            } else {
                                name
                            };
                            if head {
                                format!("y=y(-1){change}+{x}")
                            } else {
                                format!("y={x}(-1){change}")
                            }
                        })
                        .collect::<Vec<_>>()
                };
                let left = side(a);
                let mut right = side(b);
                right.reverse();
                right.rotate_left(4);
                assert_greedy_matches(&left, &right);
                assert_greedy_matches(&right, &left);
            }
        }
    }
}
