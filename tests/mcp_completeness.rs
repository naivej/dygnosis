use std::collections::HashMap;

use dygnosis::{dynare_compare_models, dynare_equations, dynare_model_info};
use serde_json::{Value, json};

fn assert_incomplete_equations(result: &Value, status: &Value) {
    assert_eq!(result["status"], "incomplete", "{result}");
    assert_eq!(result["message"], status["message"]);
    assert_eq!(result["equations"], json!([]));
    assert!(result["count_gap"].is_null(), "{result}");
}

#[test]
fn equations_use_model_info_completeness_for_all_required_inputs() {
    for text in [
        "var y; model; y=1;\n@#include \"missing.inc\"\nend;",
        "var y; model; y=1;",
        "var y; model; y=@{unknown}; end;",
    ] {
        let expected = dynare_model_info(text, None, None);
        assert_eq!(expected["status"], "incomplete", "{expected}");
        for filter in [None, Some(0)] {
            assert_incomplete_equations(
                &dynare_equations(text, None, None, None, filter),
                &expected,
            );
        }
        let files = HashMap::from([("main.mod".to_string(), text.to_string())]);
        let mapped = dynare_model_info(text, Some("main.mod"), Some(&files));
        assert_incomplete_equations(
            &dynare_equations(text, Some("main.mod"), Some(&files), Some("y"), None),
            &mapped,
        );
    }
}

fn assert_incomplete_compare(result: Value) {
    assert_eq!(result["status"], "incomplete", "{result}");
    assert!(
        result["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
    assert!(
        result
            .as_object()
            .unwrap()
            .keys()
            .all(|key| matches!(key.as_str(), "status" | "message" | "inputs")),
        "diff claims escaped: {result}"
    );
    assert!(
        result["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .all(
                |input| matches!(input["side"].as_str(), Some("before" | "after"))
                    && input["incomplete_reasons"]
                        .as_array()
                        .is_some_and(|reasons| !reasons.is_empty())
            ),
        "{result}"
    );
}

#[test]
fn comparisons_withhold_all_claims_when_either_side_is_incomplete() {
    // Two distinct failures must name both sides. Validating just the first
    // failure can produce a misleading recovery action or expose navigation.
    let inputs = [
        "var y; model; y=1; end;",
        "var y; model; y=2;\n@#include \"missing.inc\"\nend;",
        "var y; model; y=2;",
        "var y; model; y=@{unknown}; end;",
    ];
    for (i, &before) in inputs.iter().enumerate() {
        for (j, &after) in inputs.iter().enumerate() {
            if i == 0 && j == 0 {
                continue;
            }
            let expected: Vec<_> = ["before", "after"]
                .into_iter()
                .zip([i, j])
                .filter_map(|(label, kind)| (kind != 0).then_some(label))
                .collect();
            let before_files = HashMap::from([("before.mod".to_string(), before.to_owned())]);
            let after_files = HashMap::from([("after.mod".to_string(), after.to_owned())]);
            for result in [
                dynare_compare_models(before, after, None, None, None, None, None),
                dynare_compare_models(
                    before,
                    after,
                    Some("before.mod"),
                    Some("after.mod"),
                    Some(&before_files),
                    Some(&after_files),
                    None,
                ),
            ] {
                let sides: Vec<_> = result["inputs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|input| input["side"].as_str().unwrap())
                    .collect();
                assert_eq!(sides, expected, "{i} / {j}: {result}");
                assert_incomplete_compare(result);
            }
        }
    }
}
#[test]
fn identical_roots_with_one_missing_include_do_not_claim_equation_changes() {
    let text = "var y; model;\n@#include \"body.inc\"\nend;";
    let full = HashMap::from([
        ("main.mod".to_string(), text.to_string()),
        ("body.inc".to_string(), "y=1;".to_string()),
    ]);
    let missing = HashMap::from([("main.mod".to_string(), text.to_string())]);
    for (before, after) in [(&full, &missing), (&missing, &full), (&missing, &missing)] {
        let result = dynare_compare_models(
            text,
            text,
            Some("main.mod"),
            Some("main.mod"),
            Some(before),
            Some(after),
            None,
        );
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("change arrays")
        );
        assert!(result["inputs"].to_string().contains("incomplete_reasons"));
        assert_incomplete_compare(result);
    }
    let complete = dynare_compare_models(
        text,
        text,
        Some("main.mod"),
        Some("main.mod"),
        Some(&full),
        Some(&full),
        None,
    );
    assert!(complete.get("status").is_none(), "{complete}");
    assert!(complete["added_equations"].as_array().unwrap().is_empty());
    assert!(complete["removed_equations"].as_array().unwrap().is_empty());
}
