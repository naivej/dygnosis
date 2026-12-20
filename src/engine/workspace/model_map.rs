//! Written model structure. Presentation metadata does not widen the parser.

use crate::engine::language::span::Span;

/// Complete recovered Dynare structure. Native MATLAB lines do not require
/// Dynare's statement semicolon; their arithmetic proof is a separate concern.
pub fn parser_complete(model: &crate::engine::language::model::Model) -> bool {
    model
        .invocation_analysis
        .as_ref()
        .is_none_or(|analysis| analysis.failure.is_none())
        && matches!(source_parse(model), SourceParse::Complete)
}

pub(crate) enum SourceParse {
    Recovered,
    Refused,
    Complete,
}

/// A refused callback can leave an intact written structure. Keeping it
/// separate from syntax recovery lets expansion project a partial map.
pub(crate) fn source_parse(model: &crate::engine::language::model::Model) -> SourceParse {
    let intact = model.parse_issues.is_empty()
        && model.mom_syntax.is_empty()
        && model.shape_refuses.is_empty()
        && model.conditional_forecast_paths.iter().all(|block| {
            block.parse_order.is_some()
                && block.shape_refuses.is_empty()
                && !block.rows.iter().any(|row| row.has_date_period)
        })
        && model
            .statements
            .iter()
            .all(|statement| statement.native || statement.complete);
    if !intact {
        SourceParse::Recovered
    } else if crate::engine::analysis::named_callbacks::collect(model).complete {
        SourceParse::Complete
    } else {
        SourceParse::Refused
    }
}

/// A verified portion in one written file. Separate include segments never
/// become one range merely because they share a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenSegment {
    pub file: Option<String>,
    pub span: Span,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceOccurrence {
    pub segments: Vec<WrittenSegment>,
    pub anchor: Option<WrittenSegment>,
    pub origin_frames: Vec<SourceFrame>,
}

/// Macro context with independently clipped written portions. The legacy
/// equation-origin envelope remains unchanged in `expand`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFrame {
    pub kind: String,
    pub variable: Option<String>,
    pub value: Option<String>,
    pub segments: Vec<WrittenSegment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EquationOccurrence {
    /// Expanded token position, unique in this revision even at repeated sites.
    pub id: usize,
    pub statement_id: usize,
    pub name: String,
    pub dimension: Option<String>,
    pub number: Option<usize>,
    pub active: bool,
    pub local: bool,
    pub static_only: bool,
    pub source: SourceOccurrence,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WrittenModelMap {
    /// Recovered structure remains available when counts are not authoritative.
    pub complete: bool,
    pub statements: Vec<SourceOccurrence>,
    pub native_ranges: Vec<WrittenSegment>,
    pub declarations: Vec<SourceOccurrence>,
    pub equations: Vec<EquationOccurrence>,
    /// Captured declaration type-event indices with proven token occurrences.
    pub type_events: Vec<(usize, SourceOccurrence)>,
    pub writes: Vec<SourceOccurrence>,
    pub statement_objects: Vec<OutlineOccurrence>,
    pub statement_children: Vec<OutlineOccurrence>,
}

/// A parsed object name, PAC target or component under its owning statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineOccurrence {
    pub statement_id: usize,
    pub name: String,
    pub source: SourceOccurrence,
}

/// Use parser token positions for both written files and expansion previews.
pub(crate) fn outline_occurrences(
    model: &crate::engine::language::model::Model,
    source: impl Fn(&std::ops::Range<usize>, &std::ops::Range<usize>) -> SourceOccurrence,
) -> (Vec<OutlineOccurrence>, Vec<OutlineOccurrence>) {
    use crate::engine::language::model::{NamedSlotOwner, PacTargetInfoRow};
    let unordered = std::cell::OnceCell::<std::collections::HashMap<_, _>>::new();
    let statement_at = |start: usize| {
        if model.ordered_statement_steps().is_some() {
            let end = model
                .statements
                .partition_point(|s| s.token_range.start <= start);
            return model
                .statements
                .get(end.checked_sub(1)?)
                .filter(|s| s.token_range.start == start)
                .map(|s| s.id);
        }
        // Public edits or overlapping rows can break parse order. Retain
        // last-start precedence and build the index only on first use.
        unordered
            .get_or_init(|| {
                model
                    .statements
                    .iter()
                    .map(|s| (s.token_range.start, s.id))
                    .collect()
            })
            .get(&start)
            .copied()
    };
    let mut objects = Vec::new();
    let mut children = Vec::new();
    let statement_by_span_start = |start: u32| {
        let index = model
            .statements
            .partition_point(|statement| statement.span.start < start);
        model
            .statements
            .get(index)
            .filter(|statement| statement.span.start == start)
            .map(|statement| statement.id)
    };
    let token_at_span = |range: &std::ops::Range<usize>, span: Span| {
        let tokens = &model.expanded_tokens[range.clone()];
        let offset = tokens.partition_point(|token| token.span.start < span.start);
        let index = range.start + offset;
        (index < range.end && model.expanded_tokens[index].span == span).then_some(index)
    };
    let token_starting_at = |range: &std::ops::Range<usize>, start: u32| {
        let tokens = &model.expanded_tokens[range.clone()];
        let offset = tokens.partition_point(|token| token.span.start < start);
        let index = range.start + offset;
        (index < range.end && model.expanded_tokens[index].span.start == start).then_some(index)
    };
    for slot in model.named_slots.iter().filter(|slot| slot.declaration) {
        let NamedSlotOwner::ModelCommand(index) = slot.owner else {
            continue;
        };
        let command = &model.semi_structural_commands[index];
        let Some(statement_id) = statement_at(command.parse_order) else {
            continue;
        };
        if command.callback_completed {
            let target = slot.order..slot.order + 1;
            objects.push(OutlineOccurrence {
                statement_id,
                name: model.name(slot.name).to_string(),
                source: source(&target, &target),
            });
        }
    }
    for block in &model.pac_target_info {
        let Some(statement_id) = statement_at(block.parse_order) else {
            continue;
        };
        if let Some(index) = block
            .active_tokens
            .clone()
            .find(|&index| model.expanded_tokens[index].span == block.name_span)
        {
            let target = index..index + 1;
            objects.push(OutlineOccurrence {
                statement_id,
                name: model.name(block.name).to_string(),
                source: source(&target, &target),
            });
        }
        for target in &block.target_tokens {
            let index = target.start + 1;
            let expression = &model.expanded_tokens[index..target.end];
            children.push(OutlineOccurrence {
                statement_id,
                name: format!(
                    "target {}",
                    crate::engine::language::parser::join_lexemes(&model.source, expression)
                ),
                source: source(target, &(index..index + 1)),
            });
        }
        for row in &block.rows {
            if let PacTargetInfoRow::Component(component) = row {
                let index = component.expression_tokens.start;
                let expression = &model.expanded_tokens[component.expression_tokens.clone()];
                children.push(OutlineOccurrence {
                    statement_id,
                    name: format!(
                        "component {}",
                        crate::engine::language::parser::join_lexemes(&model.source, expression)
                    ),
                    source: source(&component.active_tokens, &(index..index + 1)),
                });
            }
        }
    }
    for block in &model.shock_group_blocks {
        let Some(statement_id) = statement_by_span_start(block.span.start) else {
            continue;
        };
        if let Some(span) = block.group_span
            && let Some(index) = token_at_span(&model.statements[statement_id].token_range, span)
        {
            let target = index..index + 1;
            objects.push(OutlineOccurrence {
                statement_id,
                name: block.group.clone(),
                source: source(&target, &target),
            });
        }
        for group in &model.shock_groups[block.row_start..block.row_end] {
            let token_range = &model.statements[statement_id].token_range;
            let Some(selection) = token_at_span(token_range, group.label_span) else {
                continue;
            };
            let Some(first) = token_starting_at(token_range, group.span.start) else {
                continue;
            };
            let last_offset = model.expanded_tokens[token_range.clone()]
                .partition_point(|token| token.span.end <= group.span.end);
            let Some(last) = token_range
                .start
                .checked_add(last_offset)
                .and_then(|exclusive| exclusive.checked_sub(1))
            else {
                continue;
            };
            if last >= token_range.end || model.expanded_tokens[last].span.end != group.span.end {
                continue;
            }
            children.push(OutlineOccurrence {
                statement_id,
                name: group.label.clone(),
                source: source(&(first..last + 1), &(selection..selection + 1)),
            });
        }
    }
    for block in &model.init2shocks_blocks {
        let Some(statement_id) = statement_by_span_start(block.span.start) else {
            continue;
        };
        if let Some(span) = block.group_span
            && let Some(index) = token_at_span(&model.statements[statement_id].token_range, span)
        {
            let target = index..index + 1;
            objects.push(OutlineOccurrence {
                statement_id,
                name: block.group.clone(),
                source: source(&target, &target),
            });
        }
    }
    if model.occbin_constraints.is_empty() {
        return (objects, children);
    }
    for statement in model
        .statements
        .iter()
        .filter(|statement| statement.name == "occbin_constraints")
    {
        let from = model
            .occbin_constraints
            .partition_point(|constraint| constraint.parse_order < statement.token_range.start);
        for constraint in model.occbin_constraints[from..]
            .iter()
            .take_while(|constraint| constraint.parse_order < statement.token_range.end)
        {
            let Some(selection) = token_at_span(&statement.token_range, constraint.name_span)
            else {
                continue;
            };
            children.push(OutlineOccurrence {
                statement_id: statement.id,
                name: constraint.name.clone(),
                source: source(&constraint.name_tokens, &(selection..selection + 1)),
            });
        }
    }
    (objects, children)
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn outline_statement_lookup_only_tracks_named_owners() {
    use crate::engine::workspace::Workspace;
    use crate::retained_memory::{Owner, Scope};

    // Looking for named objects on every open used to allocate one hash
    // entry per ordinary statement, even when no object was present.
    for n in [1, 37, 1001] {
        let mut ws = Workspace::new();
        let plain = format!("var y; parameters b; {}model; y=b; end;", "b=1;".repeat(n));
        ws.update_document("plain.mod", &plain);
        let model = ws.get_model("plain.mod").unwrap();
        let owner = Owner::new();
        let empty = owner.peak_bytes();
        {
            let _scope = Scope::enter(owner.clone());
            let (objects, children) = outline_occurrences(model, |_, _| unreachable!());
            assert!(objects.is_empty() && children.is_empty());
        }
        assert_eq!(owner.peak_bytes(), empty);

        // The parse order, including repeated commands, must still choose
        // the same owner on immutable and publicly editable models.
        let command = "pac_model(model_name=pm,discount=b);";
        ws.update_document("named.mod", format!("{plain} {command}"));
        let model = ws.get_model("named.mod").unwrap();
        let mut editable = model.clone();
        editable.statements.reverse();
        for view in [model, &editable] {
            let (objects, _) = outline_occurrences(view, |_, _| SourceOccurrence::default());
            let object = objects.iter().find(|row| row.name == "pm").unwrap();
            assert_eq!(model.statements[object.statement_id].name, "pac_model");
        }
    }
}

/// Complete inventory of block branches the parser already recognizes.
pub const SUPPORTED_BLOCKS: &[&str] = &[
    "model",
    "model_replace",
    "steady_state_model",
    "initval",
    "endval",
    "histval",
    "filter_initial_state",
    "shocks",
    "mshocks",
    "heteroskedastic_shocks",
    "shock_paths",
    "perfect_foresight_controlled_paths",
    "conditional_forecast_paths",
    "estimated_params",
    "estimated_params_init",
    "estimated_params_bounds",
    "estimated_params_remove",
    "observation_trends",
    "deterministic_trends",
    "matched_moments",
    "matched_irfs",
    "matched_irfs_weights",
    "generate_irfs",
    "irf_calibration",
    "moment_calibration",
    "optim_weights",
    "osr_params_bounds",
    "ramsey_constraints",
    "homotopy_setup",
    "occbin_constraints",
    "svar_identification",
    "shock_groups",
    "init2shocks",
    "pac_target_info",
    "epilogue",
    "verbatim",
    "priors",
];

/// Category keys consumed by clients, with the approved tint defaults.
pub const BLOCK_CATEGORIES: &[(&str, &str)] = &[
    ("model.aggregate", "model"),
    ("model.heterogeneous", "model"),
    ("model_replace", "subtle"),
    ("steady_state_model", "subtle"),
    ("initval", "subtle"),
    ("endval.standard", "subtle"),
    ("endval.learnt_in", "subtle"),
    ("histval", "subtle"),
    ("filter_initial_state", "subtle"),
    ("shocks.standard", "subtle"),
    ("shocks.surprise", "subtle"),
    ("shocks.learnt_in", "subtle"),
    ("shocks.heterogeneous", "subtle"),
    ("mshocks.standard", "subtle"),
    ("mshocks.learnt_in", "subtle"),
    ("heteroskedastic_shocks", "subtle"),
    ("shock_paths.standard", "subtle"),
    ("shock_paths.learnt_in", "subtle"),
    ("perfect_foresight_controlled_paths.standard", "subtle"),
    ("perfect_foresight_controlled_paths.learnt_in", "subtle"),
    ("conditional_forecast_paths", "subtle"),
    ("estimated_params", "subtle"),
    ("estimated_params_init", "subtle"),
    ("estimated_params_bounds", "subtle"),
    ("estimated_params_remove", "subtle"),
    ("observation_trends", "subtle"),
    ("deterministic_trends", "subtle"),
    ("matched_moments", "subtle"),
    ("matched_irfs", "subtle"),
    ("matched_irfs_weights", "subtle"),
    ("generate_irfs", "subtle"),
    ("irf_calibration", "subtle"),
    ("moment_calibration", "subtle"),
    ("optim_weights", "subtle"),
    ("osr_params_bounds", "subtle"),
    ("ramsey_constraints", "subtle"),
    ("homotopy_setup", "subtle"),
    ("occbin_constraints", "subtle"),
    ("svar_identification", "subtle"),
    ("shock_groups", "subtle"),
    ("init2shocks", "subtle"),
    ("pac_target_info", "subtle"),
    ("epilogue", "subtle"),
    ("verbatim", "subtle"),
    ("priors", "subtle"),
];

pub(crate) fn is_supported_block(name: &str) -> bool {
    SUPPORTED_BLOCKS.contains(&name)
}

pub(crate) fn block_category(name: &str, subtype: Option<&str>) -> Option<&'static str> {
    let category = match name {
        "model" => {
            if subtype == Some("heterogeneous") {
                "model.heterogeneous"
            } else {
                "model.aggregate"
            }
        }
        "endval" => {
            if subtype == Some("learnt_in") {
                "endval.learnt_in"
            } else {
                "endval.standard"
            }
        }
        "shocks" => match subtype {
            Some("heterogeneous") => "shocks.heterogeneous",
            Some("learnt_in") => "shocks.learnt_in",
            Some("surprise") => "shocks.surprise",
            _ => "shocks.standard",
        },
        "mshocks" => {
            if subtype == Some("learnt_in") {
                "mshocks.learnt_in"
            } else {
                "mshocks.standard"
            }
        }
        "shock_paths" => {
            if subtype == Some("learnt_in") {
                "shock_paths.learnt_in"
            } else {
                "shock_paths.standard"
            }
        }
        "perfect_foresight_controlled_paths" => {
            if subtype == Some("learnt_in") {
                "perfect_foresight_controlled_paths.learnt_in"
            } else {
                "perfect_foresight_controlled_paths.standard"
            }
        }
        other => other,
    };
    BLOCK_CATEGORIES
        .iter()
        .find_map(|&(key, _)| (key == category).then_some(key))
}
